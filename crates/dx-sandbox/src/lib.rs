//! Linux planning sandbox.
//!
//! The selected backend is Bubblewrap. Planning commands see the whole host as
//! a read-only tree: the root and potentially writable submounts are bound
//! read-only. Already read-only submounts stay read-only in the new user
//! namespace. Host writes fail with `EROFS`, except in private `/tmp` and
//! `/var/tmp` directories that are discarded when the command ends. A scratch
//! directory the host lacks is left out, since the read-only root already keeps
//! anything from being created there. The project and read-scope roots are
//! re-bound after the scratch tmpfs so a
//! project living under `/tmp` stays readable. Network and host sockets are
//! unusable: `--unshare-all` removes the interfaces and the seccomp filter
//! denies `socket`, `connect`, and `io_uring_setup`. There is no unsandboxed
//! fallback.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ffi::OsString;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;

use async_trait::async_trait;
use dx_core::sandbox::{Sandbox, SandboxError, SandboxedCommand, SandboxedProcess};
use tokio::process::Command;

mod codemode;

/// Bubblewrap-backed planning sandbox.
#[derive(Debug, Clone)]
pub struct Bubblewrap {
    program: PathBuf,
}

impl Bubblewrap {
    /// Use a specific `bwrap` executable.
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
        }
    }

    /// Find `bwrap` on `PATH`.
    pub fn discover() -> Result<Self, SandboxError> {
        verify_seccomp_target()?;

        let path = std::env::var_os("PATH").ok_or_else(|| {
            SandboxError::Unavailable("PATH is not set, so bubblewrap cannot be located".to_owned())
        })?;

        for directory in std::env::split_paths(&path) {
            let candidate = directory.join("bwrap");

            if is_executable(&candidate) {
                return Ok(Self::new(candidate));
            }
        }

        Err(SandboxError::Unavailable(
            "bubblewrap (`bwrap`) is not installed; install it through Nix or the system package \
             manager before using plan mode"
                .to_owned(),
        ))
    }
}

#[async_trait]
impl Sandbox for Bubblewrap {
    fn name(&self) -> &'static str {
        "bubblewrap"
    }

    async fn spawn(&self, command: SandboxedCommand) -> Result<SandboxedProcess, SandboxError> {
        if command.program.trim().is_empty() {
            return Err(SandboxError::Launch(
                "the sandboxed program must not be empty".to_owned(),
            ));
        }

        verify_seccomp_target()?;

        let cwd = std::fs::canonicalize(&command.cwd).map_err(|error| {
            SandboxError::Launch(format!(
                "cannot resolve the working directory {}: {error}",
                command.cwd.display()
            ))
        })?;

        let mounts = canonical_mounts(&command.read_only_paths)?;
        let host = host_mounts()?;
        let scratch = existing_scratch_dirs(Path::new("/"));

        // Descriptors are inheritable from the first `clear_cloexec` below until the
        // `drop`s after `spawn`, so every launch is serialized: a launch that forked
        // inside another launch's window would hand its child a writable host-root
        // descriptor. Declaring the guard before every descriptor-owning local makes
        // each `?` early return drop those descriptors first, so they stay inside the
        // window on every path. No `.await` may appear while it is held.
        let _launch_window = LAUNCH_WINDOW
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        let root = File::open("/").map_err(|error| {
            SandboxError::Launch(format!("cannot pin the host root for reading: {error}"))
        })?;
        let mount_files = open_mounts(&mounts)?;
        let (host, host_files) = open_optional_mounts(&host);

        let seccomp = write_seccomp_filter()?;
        let seccomp_fd = clear_cloexec(&seccomp)?;
        let root_fd = clear_cloexec(&root)?;
        let mut keep = host_files
            .iter()
            .map(clear_cloexec)
            .collect::<Result<Vec<_>, _>>()?;

        keep.extend(
            mount_files
                .iter()
                .map(clear_cloexec)
                .collect::<Result<Vec<_>, _>>()?,
        );
        keep.push(root_fd);
        keep.push(seccomp_fd);

        let host_entries = host
            .iter()
            .zip(host_files.iter())
            .map(|(mount, file)| (file.as_raw_fd(), mount.as_path()))
            .collect::<Vec<_>>();
        let mount_entries = mounts
            .iter()
            .zip(mount_files.iter())
            .map(|(mount, file)| (file.as_raw_fd(), mount.as_path()))
            .collect::<Vec<_>>();
        let env = sandbox_env(&command.env);
        let args = profile_args(
            &cwd,
            &command.program,
            &command.args,
            LaunchScope {
                root_fd,
                host_mounts: &host_entries,
                read_only_mounts: &mount_entries,
                scratch_dirs: &scratch,
                seccomp_fd,
            },
        );

        let bash = find_program("bash").ok_or_else(|| {
            SandboxError::Unavailable(
                "bash is required to close inherited descriptors before starting bubblewrap"
                    .to_owned(),
            )
        })?;
        let mut process = Command::new(bash);
        let keep_list = keep
            .iter()
            .map(i32::to_string)
            .collect::<Vec<_>>()
            .join(" ");

        process
            .arg("-c")
            .arg(CLOSE_INHERITED_SCRIPT)
            .arg("dx-sandbox")
            .arg(&self.program)
            .args(args)
            .env_clear()
            .envs(env.iter().map(|(name, value)| (name, value)))
            .env("DX_KEEP_FDS", keep_list)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(unix)]
        {
            process.process_group(0);
        }

        let child = process.spawn().map_err(|error| {
            SandboxError::Launch(format!(
                "cannot start bubblewrap ({}): {error}",
                self.program.display()
            ))
        })?;

        // The child inherited copies of these descriptors at exec. Closing the
        // parent copies now prevents a long-lived sandbox from pinning them.
        drop(root);
        drop(host_files);
        drop(mount_files);
        drop(seccomp);

        Ok(SandboxedProcess { child })
    }
}

/// Canonicalize, de-duplicate, and remove nested mounts. Mount parents before
/// children so a project under `/tmp` is not hidden by the scratch tmpfs.
fn canonical_mounts(paths: &[PathBuf]) -> Result<Vec<PathBuf>, SandboxError> {
    let mut unique = BTreeSet::new();

    for path in paths {
        let canonical = std::fs::canonicalize(path).map_err(|error| {
            SandboxError::Launch(format!(
                "cannot resolve the read-only path {}: {error}",
                path.display()
            ))
        })?;

        if canonical == Path::new("/") {
            return Err(SandboxError::Unsupported(
                "refusing to mount the entire host root read-only".to_owned(),
            ));
        }

        unique.insert(canonical);
    }

    let mut sorted = unique.into_iter().collect::<Vec<_>>();

    sorted.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });

    let mut mounts: Vec<PathBuf> = Vec::new();

    for path in sorted {
        if !mounts.iter().any(|parent| path.starts_with(parent)) {
            mounts.push(path);
        }
    }

    Ok(mounts)
}

fn open_mounts(mounts: &[PathBuf]) -> Result<Vec<File>, SandboxError> {
    mounts
        .iter()
        .map(|path| {
            File::open(path).map_err(|error| {
                SandboxError::Launch(format!(
                    "cannot pin the read-only path {}: {error}",
                    path.display()
                ))
            })
        })
        .collect()
}

/// Host submounts that need an explicit read-only bind.
///
/// The recursive root bind carries already read-only submounts with it;
/// Linux locks their `MNT_READONLY` flag when copying mounts into the new
/// user namespace. Keep separate binds for mounts not already read-only.
fn host_mounts() -> Result<Vec<PathBuf>, SandboxError> {
    let text = std::fs::read_to_string("/proc/self/mountinfo").map_err(|error| {
        SandboxError::Unavailable(format!(
            "cannot enumerate host mount points to make them read-only: {error}"
        ))
    })?;

    Ok(parse_mountinfo(&text))
}

/// Parse the mount point (field 5) and per-mount options (field 6).
///
/// Mount points are octal-escaped. Return parents before children, even when
/// a writable child has a read-only parent that doesn't need a separate bind.
fn parse_mountinfo(text: &str) -> Vec<PathBuf> {
    let mut mounts = BTreeSet::new();

    for line in text.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(mount_point) = fields.nth(4) else {
            continue;
        };

        // The superblock options after `-` don't establish MNT_READONLY.
        if fields
            .next()
            .is_some_and(|options| options.split(',').any(|flag| flag == "ro"))
        {
            continue;
        }

        let path = PathBuf::from(unescape_mount_field(mount_point));

        if path != Path::new("/") {
            mounts.insert(path);
        }
    }

    let mut mounts = mounts.into_iter().collect::<Vec<_>>();

    mounts.sort_by(|left, right| {
        left.components()
            .count()
            .cmp(&right.components().count())
            .then_with(|| left.cmp(right))
    });

    mounts
}

fn unescape_mount_field(field: &str) -> String {
    let mut out = String::with_capacity(field.len());
    let mut chars = field.chars();

    while let Some(character) = chars.next() {
        if character != '\\' {
            out.push(character);

            continue;
        }

        let digits = chars.clone().take(3).collect::<String>();

        match digits.as_str() {
            "040" => {
                out.push(' ');
                chars.next();
                chars.next();
                chars.next();
            }
            "011" => {
                out.push('\t');
                chars.next();
                chars.next();
                chars.next();
            }
            "012" => {
                out.push('\n');
                chars.next();
                chars.next();
                chars.next();
            }
            "134" => {
                out.push('\\');
                chars.next();
                chars.next();
                chars.next();
            }
            _ => out.push('\\'),
        }
    }

    out
}

fn open_optional_mounts(mounts: &[PathBuf]) -> (Vec<PathBuf>, Vec<File>) {
    let mut kept = Vec::new();
    let mut files = Vec::new();

    for mount in mounts {
        let Ok(file) = File::open(mount) else {
            continue;
        };

        kept.push(mount.clone());
        files.push(file);
    }

    (kept, files)
}

/// The writable scratch directories, as absolute sandbox paths.
pub const SCRATCH_DIRS: [&str; 2] = ["/tmp", "/var/tmp"];

/// The scratch directories that exist under `root`.
///
/// Bubblewrap needs an existing mount point for a tmpfs and cannot create one
/// on the read-only host root, so a missing directory (a Nix build sandbox has
/// no `/var/tmp`) would fail every launch. Leaving it out widens nothing: the
/// read-only root already keeps anything from being created at that path.
fn existing_scratch_dirs(root: &Path) -> Vec<&'static Path> {
    SCRATCH_DIRS
        .iter()
        .map(Path::new)
        .filter(|dir| root.join(dir.strip_prefix("/").unwrap_or(dir)).exists())
        .collect()
}

/// The descriptors one launch binds into the sandbox.
///
/// The host root, potentially writable submounts, and read-only roots are pinned
/// before the fork so the child can bind them by descriptor. The seccomp filter
/// is pinned the same way.
struct LaunchScope<'a> {
    root_fd: i32,
    host_mounts: &'a [(i32, &'a Path)],
    read_only_mounts: &'a [(i32, &'a Path)],
    scratch_dirs: &'a [&'a Path],
    seccomp_fd: i32,
}

/// The bubblewrap argument vector for the planning profile.
///
/// Kept pure so the shape can be asserted without starting a sandbox: the host
/// root is bound read-only first, then potentially writable submounts, then
/// fresh `/proc` and `/dev`, then writable scratch tmpfs, and only then the
/// fd-pinned read-only roots (so a project under `/tmp` stays visible).
/// The environment is deliberately not part of the argument vector: bubblewrap
/// inherits it from the wrapper process, so a secret is never published in
/// `/proc/<pid>/cmdline`.
fn profile_args(
    cwd: &Path,
    program: &str,
    args: &[String],
    scope: LaunchScope<'_>,
) -> Vec<OsString> {
    let LaunchScope {
        root_fd,
        host_mounts,
        read_only_mounts,
        scratch_dirs,
        seccomp_fd,
    } = scope;
    let mut profile: Vec<OsString> = vec![
        "--die-with-parent".into(),
        "--unshare-all".into(),
        // `--unshare-all` only tries a user namespace. Require it for the
        // mount flag locks on read-only submounts we don't bind explicitly.
        "--unshare-user".into(),
        "--ro-bind-fd".into(),
        root_fd.to_string().into(),
        "/".into(),
    ];

    for (fd, mount) in host_mounts {
        profile.push("--ro-bind-fd".into());
        profile.push(fd.to_string().into());
        profile.push(mount.as_os_str().to_owned());
    }

    profile.extend([
        "--proc".into(),
        "/proc".into(),
        "--dev".into(),
        "/dev".into(),
    ]);

    // The only writable locations; each is discarded with the sandbox.
    for dir in scratch_dirs {
        profile.push("--tmpfs".into());
        profile.push(dir.as_os_str().to_owned());
    }

    for (fd, mount) in read_only_mounts {
        profile.push("--ro-bind-fd".into());
        profile.push(fd.to_string().into());
        profile.push(mount.as_os_str().to_owned());
    }

    profile.extend([
        "--chdir".into(),
        cwd.as_os_str().to_owned(),
        "--seccomp".into(),
        seccomp_fd.to_string().into(),
    ]);

    profile.push("--".into());
    profile.push(program.into());

    for argument in args {
        profile.push(argument.into());
    }

    profile
}

/// Wrapper that closes inherited descriptors in the child, then starts bubblewrap.
///
/// The list is computed here, after the fork, and as an allowlist: a concurrent
/// `Bubblewrap::spawn` can make its own descriptors inheritable after this launch
/// decided what to keep, and no parent-side enumeration can name them. Walking the
/// child's own descriptors closes whatever arrived, whenever it was opened. The glob
/// is fully expanded before the loop body runs, so the descriptor the glob used for
/// `/proc/self/fd` is already closed; an entry that vanished just fails to close.
const CLOSE_INHERITED_SCRIPT: &str = "\
for path in /proc/self/fd/*; do
  n=${path##*/}
  case $n in '' | *[!0-9]*) continue ;; esac
  if [ \"$n\" -le 2 ]; then continue; fi
  case \" $DX_KEEP_FDS \" in *\" $n \"*) continue ;; esac
  eval \"exec $n>&-\" 2>/dev/null || true
done
unset DX_KEEP_FDS
exec \"$@\"";

/// Serializes the window in which one launch's descriptors are inheritable.
///
/// `clear_cloexec` applies to the whole process, so a launch that forks while
/// another launch is between `clear_cloexec` and its `drop`s inherits host-root
/// descriptors that it never opened. The child-side allowlist above is the
/// backup; this keeps the leak from happening at all.
static LAUNCH_WINDOW: Mutex<()> = Mutex::new(());

fn clear_cloexec(file: &File) -> Result<i32, SandboxError> {
    use std::os::fd::AsFd;
    use std::os::fd::AsRawFd;

    nix::fcntl::fcntl(
        file.as_fd(),
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
    )
    .map_err(|error| {
        SandboxError::Launch(format!("cannot prepare an inherited descriptor: {error}"))
    })?;

    Ok(file.as_raw_fd())
}

/// Environment visible to the planning process.
///
/// Callers already filter credentials; this removes host-session locations that
/// would be meaningless or misleading in the sandbox and supplies a private
/// home and scratch directory.
fn sandbox_env(env: &BTreeMap<String, String>) -> Vec<(String, String)> {
    const DROP: &[&str] = &[
        "TMPDIR",
        "TERM",
        "SSH_AUTH_SOCK",
        "DBUS_SESSION_BUS_ADDRESS",
        "WAYLAND_DISPLAY",
        "DISPLAY",
        "NIX_REMOTE",
    ];

    let mut values = env
        .iter()
        .filter(|(name, _)| {
            !DROP.contains(&name.as_str()) && !dx_core::is_credential_variable(name)
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect::<Vec<_>>();
    // `HOME` and the `XDG_*` variables pass through, so `~`, global git config,
    // and XDG paths resolve the same way they do on the host.
    let home = env
        .get("HOME")
        .cloned()
        .unwrap_or_else(|| "/tmp".to_owned());

    values.push(("HOME".to_owned(), home));
    values.push(("TMPDIR".to_owned(), "/tmp".to_owned()));
    values.push(("TERM".to_owned(), "dumb".to_owned()));
    values.sort_by(|left, right| left.0.cmp(&right.0));

    values
}

/// Write a raw cBPF program in the format `seccomp_export_bpf` produces.
///
/// Denying `socket`/`connect` also blocks connections to Unix sockets that
/// happen to live inside a read-only mount. Denying `io_uring_setup` prevents
/// using io_uring as a path-check side channel.
fn write_seccomp_filter() -> Result<File, SandboxError> {
    write_filter(&seccomp_program())
}

fn write_filter(program: &[u8]) -> Result<File, SandboxError> {
    use std::io::{Seek, SeekFrom, Write};

    let mut file = tempfile::tempfile()
        .map_err(|error| SandboxError::Launch(format!("cannot create a seccomp file: {error}")))?;

    file.write_all(program).map_err(|error| {
        SandboxError::Launch(format!("cannot write the seccomp filter: {error}"))
    })?;
    file.seek(SeekFrom::Start(0)).map_err(|error| {
        SandboxError::Launch(format!("cannot rewind the seccomp file: {error}"))
    })?;

    Ok(file)
}

const SECCOMP_RET_ERRNO: u32 = 0x0005_0000;
const SECCOMP_RET_ALLOW: u32 = 0x7fff_0000;
const SECCOMP_RET_KILL_PROCESS: u32 = 0x8000_0000;
const EPERM: u32 = 1;
const AUDIT_ARCH_X86_64: u32 = 0xc000_003e;
const AUDIT_ARCH_AARCH64: u32 = 0xc000_00b7;

fn verify_seccomp_target() -> Result<(), SandboxError> {
    if denied_syscalls(target_audit_arch()).is_empty() {
        return Err(SandboxError::Unsupported(format!(
            "the plan-mode sandbox supports only x86_64 and aarch64, not {}",
            std::env::consts::ARCH
        )));
    }

    Ok(())
}

/// The syscall numbers below are only meaningful for the architecture the
/// filter is built for. Without an explicit `seccomp_data.arch` check a process
/// entering through the i386 compat ABI on x86_64 (where `socket` is
/// `socketcall == 102` and `socket == 359`) would run with none of the numbers
/// matching and keep its sockets.
fn seccomp_program() -> Vec<u8> {
    seccomp_program_for(target_audit_arch())
}

fn seccomp_program_for(arch: u32) -> Vec<u8> {
    build_seccomp(
        arch,
        denied_syscalls(arch)
            .iter()
            .map(|&syscall| (syscall, EPERM)),
    )
}

fn build_seccomp(arch: u32, denied: impl IntoIterator<Item = (u32, u32)>) -> Vec<u8> {
    let mut instructions = Vec::new();

    // Load seccomp_data.arch, skip the kill when it matches, then load
    // seccomp_data.nr.
    push_instruction(&mut instructions, 0x20, 0, 0, 4);
    push_instruction(&mut instructions, 0x15, 1, 0, arch);
    push_instruction(&mut instructions, 0x06, 0, 0, SECCOMP_RET_KILL_PROCESS);
    push_instruction(&mut instructions, 0x20, 0, 0, 0);

    // x32 shares the x86-64 audit architecture but uses a separate ABI.
    if arch == AUDIT_ARCH_X86_64 {
        push_instruction(&mut instructions, 0x45, 0, 1, 0x4000_0000); // BPF_JSET
        push_instruction(&mut instructions, 0x06, 0, 0, SECCOMP_RET_KILL_PROCESS);
    }

    for (syscall, errno) in denied {
        // if nr == syscall: fall through to the ERRNO return; else skip it.
        push_instruction(&mut instructions, 0x15, 0, 1, syscall);
        push_instruction(&mut instructions, 0x06, 0, 0, SECCOMP_RET_ERRNO | errno);
    }

    push_instruction(&mut instructions, 0x06, 0, 0, SECCOMP_RET_ALLOW);

    instructions
}

/// The `AUDIT_ARCH_*` value in `seccomp_data.arch` for the target architecture.
fn target_audit_arch() -> u32 {
    #[cfg(all(target_arch = "x86_64", target_pointer_width = "64"))]
    {
        AUDIT_ARCH_X86_64
    }

    #[cfg(target_arch = "aarch64")]
    {
        AUDIT_ARCH_AARCH64
    }

    #[cfg(not(any(
        all(target_arch = "x86_64", target_pointer_width = "64"),
        target_arch = "aarch64"
    )))]
    {
        // The sandbox is only supported on Linux x86_64/aarch64 for now.
        0
    }
}

fn push_instruction(out: &mut Vec<u8>, code: u16, jt: u8, jf: u8, k: u32) {
    out.extend_from_slice(&code.to_ne_bytes());
    out.push(jt);
    out.push(jf);
    out.extend_from_slice(&k.to_ne_bytes());
}

/// x86_64 and aarch64 syscall numbers for the socket family and io_uring.
fn denied_syscalls(arch: u32) -> &'static [u32] {
    match arch {
        AUDIT_ARCH_X86_64 => &[425, 41, 53, 42, 49, 50, 43, 288],
        AUDIT_ARCH_AARCH64 => &[425, 198, 199, 200, 201, 202, 203, 242],
        _ => &[], // Discovery rejects unsupported targets.
    }
}

fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;

    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);

        if is_executable(&candidate) {
            return Some(candidate);
        }
    }

    None
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    path.metadata()
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{
        CLOSE_INHERITED_SCRIPT, LaunchScope, clear_cloexec, existing_scratch_dirs, find_program,
        parse_mountinfo, profile_args, sandbox_env, seccomp_program_for,
    };

    /// Open a file with `FD_CLOEXEC` cleared, so a child keeps the descriptor
    /// unless it closes it deliberately.
    fn open_inheritable(path: &Path) -> std::fs::File {
        std::fs::write(path, "contents").unwrap();
        let file = std::fs::File::open(path).unwrap();

        clear_cloexec(&file).unwrap();

        file
    }

    // Evaluate the emitted classic BPF against the first two words of
    // seccomp_data, without invoking any syscall under an alternate ABI.
    fn filter_action(program: &[u8], arch: u32, nr: u32) -> u32 {
        let mut pc = 0;
        let mut a = 0;
        loop {
            let insn = &program[pc * 8..(pc + 1) * 8];
            let op = u16::from_ne_bytes(insn[..2].try_into().unwrap());
            let k = u32::from_ne_bytes(insn[4..].try_into().unwrap());
            pc += 1;
            match op {
                0x20 => a = [nr, arch][k as usize / 4],
                0x15 => pc += usize::from(if a == k { insn[2] } else { insn[3] }),
                0x45 => pc += usize::from(if a & k != 0 { insn[2] } else { insn[3] }),
                0x06 => return k,
                _ => panic!("unsupported BPF opcode {op:#x}"),
            }
        }
    }

    #[test]
    fn planning_filter_rejects_unsupported_abis_and_denies_native_socket_operations() {
        const X86: u32 = 0xc000_003e;
        const ARM: u32 = 0xc000_00b7;
        const KILL: u32 = 0x8000_0000;
        const DENY: u32 = 0x0005_0001;
        const ALLOW: u32 = 0x7fff_0000;
        for (target, arch, nr, expected) in [
            (X86, X86, 0, ALLOW),
            (ARM, ARM, 63, ALLOW),
            (X86, X86, 41, DENY),
            (ARM, ARM, 198, DENY),
            (X86, X86, 425, DENY),
            (ARM, ARM, 425, DENY),
            (X86, ARM, 41, KILL),
            (ARM, X86, 198, KILL),
            (X86, X86, 0x4000_0029, KILL),
            (X86, X86, 0x4000_0000, KILL),
            (ARM, ARM, 0x4000_0000, ALLOW),
        ] {
            assert_eq!(
                filter_action(&seccomp_program_for(target), arch, nr),
                expected,
                "target={target:#x}, arch={arch:#x}, nr={nr:#x}"
            );
        }
    }

    #[test]
    fn mountinfo_keeps_rebinds_in_parent_order_and_skips_read_only_mounts() {
        let text = "36 32 8:3 / /run/user/1000 rw,nosuid - tmpfs tmpfs rw\n\
                    32 25 8:3 / /run/user ro,nosuid - tmpfs tmpfs rw\n\
                    31 25 0:28 / /nix/store rw - ext4 /dev/nvme0n1p2 ro\n\
                    28 25 0:27 / /tmp/a\\040b rw,errors=remount-ro - ext4 /dev/nvme0n1p2 rw\n\
                    25 1 0:26 / / rw - ext4 /dev/nvme0n1p2 rw\n";
        let mounts = parse_mountinfo(text);

        assert_eq!(
            mounts,
            vec![
                PathBuf::from("/nix/store"),
                PathBuf::from("/tmp/a b"),
                PathBuf::from("/run/user/1000"),
            ],
            "the root is bound separately and parents come first: {mounts:?}"
        );
    }

    #[test]
    fn the_profile_binds_the_host_then_scratch_then_read_only_roots() {
        let host = Path::new("/nix/store");
        let project = Path::new("/tmp/project");
        let args = profile_args(
            Path::new("/tmp/project"),
            "/run/current-system/sw/bin/bash",
            &["-c".to_owned(), "true".to_owned()],
            LaunchScope {
                root_fd: 3,
                host_mounts: &[(4, host)],
                read_only_mounts: &[(5, project)],
                scratch_dirs: &[Path::new("/tmp"), Path::new("/var/tmp")],
                seccomp_fd: 6,
            },
        )
        .into_iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
        let position = |needle: &str| {
            args.iter()
                .position(|arg| arg == needle)
                .unwrap_or_else(|| panic!("missing {needle} in {args:?}"))
        };

        assert_eq!(args[0], "--die-with-parent");
        assert!(args.contains(&"--unshare-all".to_owned()));
        assert!(!args.contains(&"--clearenv".to_owned()), "{args:?}");
        assert!(!args.contains(&"--setenv".to_owned()), "{args:?}");
        assert!(position("--unshare-user") < position("--ro-bind-fd"));
        assert_eq!(args[position("--ro-bind-fd") + 1], "3");
        assert_eq!(args[position("--ro-bind-fd") + 2], "/");
        assert!(position("/nix/store") < position("--tmpfs"), "{args:?}");
        assert!(
            position("/tmp") < position("/tmp/project"),
            "the read-only project rebind must come after the scratch tmpfs: {args:?}"
        );
        assert_eq!(args[args.len() - 4], "--");
        assert_eq!(args[args.len() - 3], "/run/current-system/sw/bin/bash");
        assert_eq!(args[args.len() - 2], "-c");
        assert_eq!(args[args.len() - 1], "true");
    }

    /// Bubblewrap cannot create a tmpfs mount point on the read-only root, so a
    /// scratch directory the host lacks must not be mounted.
    #[test]
    fn only_scratch_directories_the_host_has_are_mounted() {
        let root = tempfile::tempdir().unwrap();

        std::fs::create_dir(root.path().join("tmp")).unwrap();
        std::fs::create_dir(root.path().join("var")).unwrap();

        let scratch = existing_scratch_dirs(root.path());

        assert_eq!(scratch, [Path::new("/tmp")]);

        let args = profile_args(
            Path::new("/"),
            "true",
            &[],
            LaunchScope {
                root_fd: 3,
                host_mounts: &[],
                read_only_mounts: &[],
                scratch_dirs: &scratch,
                seccomp_fd: 4,
            },
        );
        let tmpfs = args
            .windows(2)
            .filter(|pair| pair[0] == "--tmpfs")
            .map(|pair| pair[1].clone())
            .collect::<Vec<_>>();

        assert_eq!(tmpfs, ["/tmp"], "{args:?}");

        std::fs::create_dir(root.path().join("var/tmp")).unwrap();

        assert_eq!(
            existing_scratch_dirs(root.path()),
            [Path::new("/tmp"), Path::new("/var/tmp")]
        );
    }

    #[test]
    fn the_sandbox_keeps_home_and_drops_session_sockets() {
        let mut env = std::collections::BTreeMap::new();

        env.insert("HOME".to_owned(), "/home/u".to_owned());
        env.insert("XDG_CONFIG_HOME".to_owned(), "/home/u/.config".to_owned());
        env.insert("SSH_AUTH_SOCK".to_owned(), "/run/ssh".to_owned());
        env.insert("OPENROUTER_API_KEY".to_owned(), "sk-or-secret".to_owned());
        env.insert("OPENAI_API_KEY".to_owned(), "sk-openai-secret".to_owned());
        env.insert("OPENCODE_GO_API_KEY".to_owned(), "oc_sk-secret".to_owned());
        env.insert("PATH".to_owned(), "/usr/bin".to_owned());
        env.insert(
            "DX_CHATGPT_SAMPLE_TOKEN".to_owned(),
            "chatgpt-secret".to_owned(),
        );

        let values = sandbox_env(&env);
        let get = |name: &str| {
            values
                .iter()
                .find(|(candidate, _)| candidate == name)
                .map(|(_, value)| value.as_str())
        };

        assert_eq!(get("HOME"), Some("/home/u"));
        assert_eq!(get("XDG_CONFIG_HOME"), Some("/home/u/.config"));
        assert_eq!(get("PATH"), Some("/usr/bin"));
        assert_eq!(get("TMPDIR"), Some("/tmp"));
        assert_eq!(get("TERM"), Some("dumb"));
        assert_eq!(get("SSH_AUTH_SOCK"), None);
        assert_eq!(get("OPENROUTER_API_KEY"), None);
        assert_eq!(get("OPENCODE_GO_API_KEY"), None);
        assert_eq!(get("OPENAI_API_KEY"), None);
        assert_eq!(get("DX_CHATGPT_SAMPLE_TOKEN"), None);
    }

    /// A descriptor that reaches the wrapper's child without being named by the
    /// launcher must be closed anyway: this is the concurrent-spawn race, where
    /// another launch makes its host-root descriptor inheritable after this
    /// launch decided what to keep.
    #[test]
    fn inherited_descriptors_are_closed_unless_kept() {
        use std::os::fd::AsRawFd;

        let dir = tempfile::tempdir().unwrap();
        let leaked = open_inheritable(&dir.path().join("leaked.txt"));
        let kept = open_inheritable(&dir.path().join("kept.txt"));
        let leaked_fd = leaked.as_raw_fd();
        let kept_fd = kept.as_raw_fd();

        assert_ne!(leaked_fd, kept_fd);

        let probe = format!(
            "for fd in {leaked_fd} {kept_fd}; do \
                 if [ -e /proc/self/fd/$fd ]; then echo \"$fd open\"; \
                 else echo \"$fd closed\"; fi; \
             done"
        );
        let bash = find_program("bash").expect("bash is required to verify descriptor closing");
        let output = std::process::Command::new(bash)
            .arg("-c")
            .arg(CLOSE_INHERITED_SCRIPT)
            .arg("dx-sandbox")
            .arg("bash")
            .arg("-c")
            .arg(&probe)
            .env("DX_KEEP_FDS", kept_fd.to_string())
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout).into_owned();

        assert!(output.status.success(), "{text}");
        assert!(
            text.contains(&format!("{leaked_fd} closed")),
            "an unnamed descriptor must be closed: {text}"
        );
        assert!(
            text.contains(&format!("{kept_fd} open")),
            "a kept descriptor must survive: {text}"
        );
    }

    #[test]
    fn nested_mounts_are_collapsed() {
        let dir = tempfile::tempdir().unwrap();
        let child = dir.path().join("child");
        std::fs::create_dir(&child).unwrap();

        let mounts = super::canonical_mounts(&[child.clone(), dir.path().to_path_buf()]).unwrap();

        assert_eq!(mounts.len(), 1);
        assert_eq!(mounts[0], std::fs::canonicalize(dir.path()).unwrap());
    }
}
