//! Empty-root worker isolation; deliberately independent of planning mounts.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::OnceLock;

use dx_core::sandbox::{SandboxError, SandboxedProcess};
use goblin::elf::{Elf, header};
use nix::sys::{resource, stat};
use tokio::process::Command;

use crate::{
    AUDIT_ARCH_AARCH64, AUDIT_ARCH_X86_64, Bubblewrap, CLOSE_INHERITED_SCRIPT, EPERM,
    LAUNCH_WINDOW, build_seccomp, clear_cloexec, denied_syscalls, find_program, target_audit_arch,
    verify_seccomp_target, write_filter,
};

const EXECUTABLE: &str = "/runtime/dx";
const LIBRARIES: &str = "/runtime/lib";
const MAX_ELF_BYTES: u64 = 512 * 1024 * 1024;

impl Bubblewrap {
    /// Relaunch this executable with only its pinned runtime closure mounted.
    /// This does not start anything when runtime layout discovery fails.
    pub async fn spawn_codemode(&self, args: &[&str]) -> Result<SandboxedProcess, SandboxError> {
        verify_seccomp_target()?;
        static LAYOUT: OnceLock<Result<RuntimeLayout, String>> = OnceLock::new();
        let layout = tokio::task::spawn_blocking(|| {
            LAYOUT
                .get_or_init(|| RuntimeLayout::discover().map_err(|error| error.to_string()))
                .as_ref()
                .map_err(|error| launch(error.clone()))
        })
        .await
        .map_err(launch)??;
        let bash = find_program("bash")
            .ok_or_else(|| launch("bash is required to close launcher descriptors"))?;

        let _launch_window = LAUNCH_WINDOW
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let seccomp = write_filter(&worker_filter())?;
        let seccomp_fd = clear_cloexec(&seccomp)?;
        let mut keep = vec![seccomp_fd.to_string()];
        let mounts = layout
            .files
            .iter()
            .map(|(destination, file)| Ok((destination, file.try_clone().map_err(launch)?)))
            .collect::<Result<Vec<_>, SandboxError>>()?;
        let mut profile: Vec<OsString> = [
            "--die-with-parent",
            "--new-session",
            "--unshare-all",
            "--unshare-user",
            "--disable-userns",
            "--clearenv",
            "--dir",
            LIBRARIES,
        ]
        .into_iter()
        .map(Into::into)
        .collect();
        for (destination, file) in &mounts {
            let fd = clear_cloexec(file)?.to_string();
            profile.extend(["--ro-bind-fd".into(), fd.clone().into(), destination.into()]);
            keep.push(fd);
        }
        profile.extend([
            "--remount-ro".into(),
            "/".into(),
            "--chdir".into(),
            "/".into(),
            "--seccomp".into(),
            seccomp_fd.to_string().into(),
            "--".into(),
        ]);
        if let Some(loader) = &layout.loader {
            profile.extend([
                loader.into(),
                "--inhibit-cache".into(),
                "--library-path".into(),
                LIBRARIES.into(),
            ]);
        }
        profile.push(EXECUTABLE.into());
        profile.extend(args.iter().map(OsString::from));

        let close_descriptors = format!(
            "[ -r /proc/self/fd ] && [ -x /proc/self/fd ] || exit 1\n{CLOSE_INHERITED_SCRIPT}"
        );
        let child = Command::new(bash)
            .args(["-c", &close_descriptors, "dx-codemode-launcher"])
            .arg(&self.program)
            .args(profile)
            .env_clear()
            .env("DX_KEEP_FDS", keep.join(" "))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(if cfg!(test) {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .kill_on_drop(true)
            .spawn()
            .map_err(launch)?;
        Ok(SandboxedProcess { child })
    }
}

/// Set before creating the QuickJS heap or parsing any worker messages.
pub fn limit_codemode_worker() -> Result<(), SandboxError> {
    const LIMIT: u64 = 256 * 1024 * 1024;
    if Path::new("/proc/self").exists() || !Path::new(EXECUTABLE).is_file() {
        return Err(launch("private worker entry requires the isolated runtime"));
    }
    let (soft, hard) = resource::getrlimit(resource::Resource::RLIMIT_AS).map_err(launch)?;
    resource::setrlimit(
        resource::Resource::RLIMIT_AS,
        soft.min(LIMIT),
        hard.min(LIMIT),
    )
    .map_err(launch)
}

fn pin(path: impl AsRef<Path>) -> Result<File, SandboxError> {
    // A changed mapping path must not stall discovery by becoming a FIFO.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::fcntl::OFlag::O_NONBLOCK.bits())
        .open(path)
        .map_err(launch)?;
    Identity::of(&file)?;
    Ok(file)
}

fn launch(error: impl std::fmt::Display) -> SandboxError {
    SandboxError::Launch(format!("codemode sandbox: {error}"))
}

fn worker_filter() -> Vec<u8> {
    let arch = target_audit_arch();
    // clone, clone3, fork, vfork, unshare, setns, ptrace, process_vm_readv,
    // process_vm_writev, execveat. Initial execve is required by Bubblewrap.
    // With no process creation, replacing the sole worker cannot start a second
    // process or escape the inherited mount namespace or syscall filter.
    let (creation, extra): (&[u32], &[u32]) = match arch {
        AUDIT_ARCH_X86_64 => (&[56, 435, 57, 58], &[272, 308, 101, 310, 311, 322]),
        AUDIT_ARCH_AARCH64 => (&[220, 435], &[97, 268, 117, 270, 271, 281]),
        _ => (&[], &[]),
    };
    build_seccomp(
        arch,
        denied_syscalls(arch)
            .iter()
            .chain(extra)
            .map(|&nr| (nr, EPERM))
            // Match a kernel process-count ceiling, including for threads.
            .chain(
                creation
                    .iter()
                    .map(|&nr| (nr, nix::errno::Errno::EAGAIN as u32)),
            ),
    )
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Identity {
    major: u64,
    minor: u64,
    inode: u64,
}

impl Identity {
    fn of(file: &File) -> Result<Self, SandboxError> {
        let metadata = file.metadata().map_err(launch)?;
        if !metadata.is_file() || metadata.len() > MAX_ELF_BYTES {
            return Err(launch("runtime mapping is not a bounded regular file"));
        }
        Ok(Self {
            major: stat::major(metadata.dev()),
            minor: stat::minor(metadata.dev()),
            inode: metadata.ino(),
        })
    }
}

struct ElfMetadata {
    interpreter: Option<String>,
    needed: Vec<String>,
    soname: Option<String>,
}

impl ElfMetadata {
    fn read(file: &mut File) -> Result<Self, SandboxError> {
        let mut bytes = Vec::new();
        file.seek(SeekFrom::Start(0)).map_err(launch)?;
        file.take(MAX_ELF_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(launch)?;
        if bytes.len() as u64 > MAX_ELF_BYTES {
            return Err(launch("runtime ELF exceeds size limit"));
        }
        let elf = Elf::parse(&bytes).map_err(launch)?;
        let machine = match target_audit_arch() {
            AUDIT_ARCH_X86_64 => header::EM_X86_64,
            AUDIT_ARCH_AARCH64 => header::EM_AARCH64,
            _ => return Err(launch("unsupported runtime architecture")),
        };
        if !elf.is_64 || !elf.little_endian || elf.header.e_machine != machine {
            return Err(launch("unsupported runtime ELF format"));
        }
        Ok(Self {
            interpreter: elf.interpreter.map(str::to_owned),
            needed: elf.libraries.into_iter().map(str::to_owned).collect(),
            soname: elf.soname.map(str::to_owned),
        })
    }
}

struct MappedElf {
    file: File,
    path: PathBuf,
    metadata: ElfMetadata,
}
struct RuntimeLayout {
    files: Vec<(PathBuf, File)>,
    loader: Option<PathBuf>,
}

impl RuntimeLayout {
    fn discover() -> Result<Self, SandboxError> {
        let mut exe = pin("/proc/self/exe")?;
        let exe_id = Identity::of(&exe)?;
        let mappings = executable_mappings()?;
        if !mappings.contains_key(&exe_id) {
            return Err(launch(
                "running executable identity not present in ELF mappings",
            ));
        }
        let metadata = ElfMetadata::read(&mut exe)?;
        let mut files = vec![(PathBuf::from(EXECUTABLE), exe)];
        let Some(interpreter) = metadata.interpreter else {
            if !metadata.needed.is_empty() {
                return Err(launch("executable has dependencies but no ELF interpreter"));
            }
            return Ok(Self {
                files,
                loader: None,
            });
        };
        let loader_name = match target_audit_arch() {
            AUDIT_ARCH_X86_64 => "ld-linux-x86-64.so.2",
            AUDIT_ARCH_AARCH64 => "ld-linux-aarch64.so.1",
            _ => return Err(launch("unsupported runtime interpreter architecture")),
        };
        let loader_path = Path::new(&interpreter);
        if !loader_path.is_absolute()
            || loader_path.file_name().and_then(|s| s.to_str()) != Some(loader_name)
        {
            return Err(launch(
                "unsupported ELF interpreter (requires glibc or a static binary)",
            ));
        }
        let loader_identity = Identity::of(&pin(loader_path)?)?;
        let loaded = mappings
            .into_iter()
            .filter(|(id, _)| *id != exe_id)
            .map(|(id, path)| {
                let mut file = pin(&path)?;
                if Identity::of(&file)? != id {
                    return Err(launch("loaded runtime file no longer matches its mapping"));
                }
                let metadata = ElfMetadata::read(&mut file)?;
                Ok((
                    id,
                    MappedElf {
                        file,
                        path,
                        metadata,
                    },
                ))
            })
            .collect::<Result<BTreeMap<_, _>, _>>()?;
        if !loaded.contains_key(&loader_identity) {
            return Err(launch(
                "ELF interpreter is not loaded from the expected file identity",
            ));
        }

        // Resolve only the transitive dependency closure. Auxiliary mappings
        // (e.g. preloads) never become mounts merely because they were loaded.
        let mut queue: VecDeque<String> = metadata.needed.into();
        queue.push_front(loader_name.to_owned());
        let mut mounted = BTreeSet::new();
        while let Some(name) = queue.pop_front() {
            if !safe_library_name(&name) {
                return Err(launch("unsupported ELF dependency name"));
            }
            if !mounted.insert(name.clone()) {
                continue;
            }
            let mut candidates = loaded.iter().filter(|(_, elf)| {
                elf.metadata.soname.as_deref() == Some(&name)
                    || elf.path.file_name().and_then(|name| name.to_str()) == Some(&name)
            });
            let (id, library) = candidates
                .next()
                .ok_or_else(|| launch(format!("missing loaded ELF dependency {name}")))?;
            if candidates.next().is_some() || (name == loader_name && *id != loader_identity) {
                return Err(launch(format!("ambiguous loaded ELF dependency {name}")));
            }
            files.push((
                Path::new(LIBRARIES).join(name),
                library.file.try_clone().map_err(launch)?,
            ));
            queue.extend(library.metadata.needed.iter().cloned());
        }

        Ok(Self {
            files,
            loader: Some(Path::new(LIBRARIES).join(loader_name)),
        })
    }
}

fn safe_library_name(name: &str) -> bool {
    !matches!(name, "" | "." | "..")
        && name.len() <= 255
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-_.+".contains(&c))
}

fn executable_mappings() -> Result<BTreeMap<Identity, PathBuf>, SandboxError> {
    let maps = File::open("/proc/self/maps").map_err(launch)?;
    let mut mappings = BTreeMap::new();
    for (index, line) in BufReader::new(maps).lines().enumerate() {
        if index >= 8192 {
            return Err(launch("too many runtime mappings"));
        }
        let line = line.map_err(launch)?;
        let mut rest = line.as_str();
        let mut field = || {
            let (value, tail) = rest
                .trim_start()
                .split_once(' ')
                .unwrap_or((rest.trim_start(), ""));
            rest = tail;
            value
        };
        let _range = field();
        let access = field();
        let _offset = field();
        let device = field();
        let inode: u64 = field().parse().map_err(launch)?;
        let path = rest.trim_start();
        if access.as_bytes().get(2) != Some(&b'x') || inode == 0 {
            continue;
        }
        if !path.starts_with('/') || path.ends_with(" (deleted)") || path.contains("\\012") {
            return Err(launch("unsupported path in executable ELF mappings"));
        }
        let (major, minor) = device
            .split_once(':')
            .ok_or_else(|| launch("invalid runtime mapping device"))?;
        let id = Identity {
            major: u64::from_str_radix(major, 16).map_err(launch)?,
            minor: u64::from_str_radix(minor, 16).map_err(launch)?,
            inode,
        };
        let previous = mappings.insert(id, PathBuf::from(path));
        if previous.is_some_and(|previous| previous != Path::new(path)) {
            return Err(launch("multiple paths for a runtime ELF mapping"));
        }
    }
    Ok(mappings)
}

#[cfg(test)]
mod tests;
