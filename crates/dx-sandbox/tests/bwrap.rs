//! Host-capability tests for the selected Bubblewrap backend.
//!
//! These tests exercise real namespaces, mounts, and seccomp. Only a recognised
//! host limitation skips them: `bwrap` is not installed, or the kernel refuses
//! the namespaces it needs. Every other unusable host fails the run. Set
//! `DX_SANDBOX_TESTS=required` to turn the recognised limitations into
//! failures too. A Nix build sandbox may leave the variable unset.

#[path = "support/host.rs"]
mod host;

use std::collections::BTreeMap;
use std::path::PathBuf;

use dx_core::sandbox::{Sandbox, SandboxError, SandboxedCommand};
use dx_sandbox::Bubblewrap;
use tempfile::TempDir;
use tokio::io::AsyncWriteExt;

/// Whether the host-capability tests must run rather than skip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SandboxTestMode {
    Required,
    Optional,
}

/// What a probe of this host observed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SandboxHostState {
    Ready,
    /// `bwrap` is not installed (or `PATH` is unset), so nothing can be pinned.
    BwrapMissing,
    /// `bwrap` is installed but the kernel or container denies the namespaces
    /// a sandbox needs.
    NamespacesDenied,
    /// The sandbox failed for a reason the tests do not recognise.
    OtherFailure,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SandboxTestDecision {
    Run,
    Skip(&'static str),
    Fail(&'static str),
}

/// Why an unrecognised probe failure refuses the run in either mode.
const UNRECOGNISED_FAILURE: &str =
    "the sandbox backend failed for a reason the tests do not recognise";

/// Decide between running, skipping, and failing for one host.
///
/// A skip needs a positive signal that the host cannot provide a sandbox at
/// all; an unrecognised failure fails the run in both modes, and `required`
/// mode accepts no skip at all.
fn decide(mode: SandboxTestMode, host: SandboxHostState) -> SandboxTestDecision {
    match (mode, host) {
        (_, SandboxHostState::Ready) => SandboxTestDecision::Run,
        (SandboxTestMode::Optional, SandboxHostState::BwrapMissing) => {
            SandboxTestDecision::Skip("bubblewrap (`bwrap`) is not installed")
        }
        (SandboxTestMode::Optional, SandboxHostState::NamespacesDenied) => {
            SandboxTestDecision::Skip("this host does not allow the namespaces bubblewrap needs")
        }
        (SandboxTestMode::Optional, SandboxHostState::OtherFailure) => {
            SandboxTestDecision::Fail(UNRECOGNISED_FAILURE)
        }
        (SandboxTestMode::Required, SandboxHostState::BwrapMissing) => SandboxTestDecision::Fail(
            "DX_SANDBOX_TESTS=required, and bubblewrap (`bwrap`) is not installed",
        ),
        (SandboxTestMode::Required, SandboxHostState::NamespacesDenied) => {
            SandboxTestDecision::Fail(
                "DX_SANDBOX_TESTS=required, and this host does not allow the namespaces \
                 bubblewrap needs",
            )
        }
        (SandboxTestMode::Required, SandboxHostState::OtherFailure) => {
            SandboxTestDecision::Fail(UNRECOGNISED_FAILURE)
        }
    }
}

fn classify_probe_failure(detail: &str) -> SandboxHostState {
    if host::namespace_setup_denied(detail) {
        return SandboxHostState::NamespacesDenied;
    }

    SandboxHostState::OtherFailure
}

/// `discover` only reports `Unavailable` when `bwrap` cannot be located.
fn classify_discover_error(error: &SandboxError) -> SandboxHostState {
    match error {
        SandboxError::Unavailable(_) => SandboxHostState::BwrapMissing,
        SandboxError::Launch(_) | SandboxError::Unsupported(_) => SandboxHostState::OtherFailure,
    }
}

fn mode() -> SandboxTestMode {
    let required = |name: &str| std::env::var(name).ok().as_deref() == Some("required");

    if required("DX_SANDBOX_TESTS") || required("DX_TEST_SANDBOX_REQUIRED") {
        return SandboxTestMode::Required;
    }

    SandboxTestMode::Optional
}

/// Probe the backend with a trivial command.
///
/// `Bubblewrap::discover` only proves the binary exists. A Nix build sandbox
/// has the binary on `PATH` but may forbid user namespaces, so a probe is the
/// only reliable way to learn whether this host can run a sandbox.
async fn probe(backend: &Bubblewrap) -> (SandboxHostState, String) {
    let fixture = Fixture::new();

    match backend.spawn(fixture.command("true")).await {
        Ok(process) => match process.child.wait_with_output().await {
            Ok(output) if output.status.success() => (SandboxHostState::Ready, String::new()),
            Ok(output) => {
                let detail = combined(&output);

                (classify_probe_failure(&detail), detail)
            }
            Err(error) => (SandboxHostState::OtherFailure, error.to_string()),
        },
        Err(error) => (SandboxHostState::OtherFailure, error.to_string()),
    }
}

async fn backend_or_skip() -> Option<Bubblewrap> {
    let (state, detail, backend) = match Bubblewrap::discover() {
        Ok(backend) => {
            let (state, detail) = probe(&backend).await;

            (state, detail, Some(backend))
        }
        Err(error) => (classify_discover_error(&error), error.to_string(), None),
    };

    match decide(mode(), state) {
        SandboxTestDecision::Run => Some(backend.expect("a ready host has a backend")),
        SandboxTestDecision::Skip(reason) => {
            eprintln!("skipping the sandbox tests: {reason}");

            None
        }
        SandboxTestDecision::Fail(reason) => panic!(
            "the sandbox tests cannot run on this host ({:?} mode): {reason}: {detail}",
            mode()
        ),
    }
}

#[test]
fn only_a_recognised_host_limitation_skips_the_suite() {
    use SandboxHostState::*;
    use SandboxTestDecision::*;
    use SandboxTestMode::*;

    let cases = [
        (Optional, Ready, Run),
        (
            Optional,
            BwrapMissing,
            Skip("bubblewrap (`bwrap`) is not installed"),
        ),
        (
            Optional,
            NamespacesDenied,
            Skip("this host does not allow the namespaces bubblewrap needs"),
        ),
        (Optional, OtherFailure, Fail(UNRECOGNISED_FAILURE)),
        (Required, Ready, Run),
        (
            Required,
            BwrapMissing,
            Fail("DX_SANDBOX_TESTS=required, and bubblewrap (`bwrap`) is not installed"),
        ),
        (
            Required,
            NamespacesDenied,
            Fail(
                "DX_SANDBOX_TESTS=required, and this host does not allow the namespaces \
                 bubblewrap needs",
            ),
        ),
        (Required, OtherFailure, Fail(UNRECOGNISED_FAILURE)),
    ];

    for (mode, host, expected) in cases {
        assert_eq!(decide(mode, host), expected, "{mode:?} on {host:?}");
    }
}

#[test]
fn loopback_permission_denial_only_skips_in_optional_mode() {
    let state =
        classify_probe_failure(" bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted\n");

    assert!(matches!(
        decide(SandboxTestMode::Optional, state),
        SandboxTestDecision::Skip(_)
    ));
    assert!(matches!(
        decide(SandboxTestMode::Required, state),
        SandboxTestDecision::Fail(_)
    ));
}

#[test]
fn only_namespace_denials_are_recognised_in_probe_output() {
    let cases = [
        (
            "bwrap: No permissions to create a new namespace, likely because the kernel does not \
             allow non-privileged user namespaces.",
            SandboxHostState::NamespacesDenied,
        ),
        (
            "bwrap: Creating new namespace failed, likely because the kernel does not support user \
             namespaces.",
            SandboxHostState::NamespacesDenied,
        ),
        (
            "bwrap: setting up uid map: Permission denied",
            SandboxHostState::NamespacesDenied,
        ),
        (
            "bwrap: Can't mount proc on /newroot/proc: Invalid argument",
            SandboxHostState::OtherFailure,
        ),
        (
            "bwrap: loopback: Failed RTM_NEWADDR: Invalid argument",
            SandboxHostState::OtherFailure,
        ),
        ("", SandboxHostState::OtherFailure),
    ];

    for (detail, expected) in cases {
        assert_eq!(classify_probe_failure(detail), expected, "{detail}");
    }
}

fn find_program(name: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;

    for directory in std::env::split_paths(&path) {
        let candidate = directory.join(name);

        if candidate.is_file() {
            return Some(candidate);
        }
    }

    None
}

fn bash() -> PathBuf {
    find_program("bash").expect("bash must be on PATH for sandbox tests")
}

struct Fixture {
    project: TempDir,
    extra: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let project = TempDir::new().expect("project");
        let extra = TempDir::new().expect("extra");
        let home = project.path().join("home");

        std::fs::create_dir(&home).unwrap();
        std::fs::write(project.path().join("file.txt"), "hello").unwrap();
        std::fs::write(extra.path().join("extra.txt"), "extra").unwrap();
        std::fs::write(home.join("notes.txt"), "home-contents").unwrap();

        Self { project, extra }
    }

    /// A home directory inside the read-only project bind. A real home lives on
    /// a host submount, which is read-only for the same reason.
    fn home(&self) -> PathBuf {
        self.project.path().join("home")
    }

    fn command(&self, script: &str) -> SandboxedCommand {
        let mut env = BTreeMap::new();

        env.insert(
            "PATH".to_owned(),
            std::env::var("PATH").expect("sandbox tests require PATH"),
        );
        env.insert("LANG".to_owned(), "C.UTF-8".to_owned());
        env.insert("HOME".to_owned(), self.home().display().to_string());
        env.insert("EXTRA".to_owned(), self.extra.path().display().to_string());

        SandboxedCommand {
            program: bash().display().to_string(),
            args: vec!["-c".to_owned(), script.to_owned()],
            cwd: self.project.path().to_path_buf(),
            env,
            // The host is already read-only. Only restore fixtures hidden by scratch tmpfs.
            read_only_paths: vec![
                self.project.path().to_path_buf(),
                self.extra.path().to_path_buf(),
            ],
        }
    }

    async fn run(&self, script: &str) -> Option<std::process::Output> {
        self.run_with(script, None).await
    }

    async fn run_with(&self, script: &str, input: Option<&str>) -> Option<std::process::Output> {
        let backend = backend_or_skip().await?;
        let mut process = backend
            .spawn(self.command(script))
            .await
            .expect("sandbox starts");

        if let Some(input) = input {
            let mut stdin = process.child.stdin.take().expect("stdin");
            stdin.write_all(input.as_bytes()).await.unwrap();
            stdin.shutdown().await.unwrap();
        }

        process.child.wait_with_output().await.ok()
    }
}

fn stdout(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &std::process::Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn combined(output: &std::process::Output) -> String {
    format!("{} {}", stdout(output), stderr(output))
}

#[tokio::test]
async fn project_and_approved_extra_paths_are_read_only() {
    let fixture = Fixture::new();

    let Some(output) = fixture
        .run("cat file.txt; cat \"$EXTRA/extra.txt\"; echo nope > file.txt 2>&1 || echo write-project-denied")
        .await
    else {
        return;
    };

    assert!(stdout(&output).contains("hello"), "{}", stderr(&output));
    assert!(stdout(&output).contains("extra"), "{}", stderr(&output));
    assert!(stdout(&output).contains("write-project-denied"));
    assert_eq!(
        std::fs::read_to_string(fixture.project.path().join("file.txt")).unwrap(),
        "hello"
    );
}

#[tokio::test]
async fn the_whole_host_is_readable_but_writes_are_refused() {
    let fixture = Fixture::new();

    let Some(output) = fixture
        .run(
            "head -1 /etc/passwd; cat \"$HOME/notes.txt\"; \
             test -r \"$BASH\" && echo bash-readable; \
             echo nope > \"$HOME/notes.txt\" 2>&1 || echo home-read-only; \
             echo nope > /etc/passwd 2>&1 || echo etc-read-only; \
             mktemp \"${BASH%/*}/dx-probe.XXXXXX\" 2>&1 || echo bin-read-only; \
             echo nope > /var/dx-probe 2>&1 || echo var-read-only; \
             touch /tmp/dx-probe && echo scratch-writable",
        )
        .await
    else {
        return;
    };
    let text = combined(&output);

    assert!(
        text.contains("root:"),
        "the host passwd is readable: {text}"
    );
    assert!(text.contains("home-contents"), "{text}");
    assert!(text.contains("bash-readable"), "{text}");
    assert!(text.contains("home-read-only"), "{text}");
    assert!(text.contains("etc-read-only"), "{text}");
    assert!(text.contains("bin-read-only"), "{text}");
    assert!(text.contains("var-read-only"), "{text}");
    assert!(text.contains("scratch-writable"), "{text}");
    assert_eq!(
        std::fs::read_to_string(fixture.home().join("notes.txt")).unwrap(),
        "home-contents",
        "the host home directory was never written"
    );
}

#[tokio::test]
async fn the_scratch_directory_is_private_and_discarded() {
    let fixture = Fixture::new();

    let Some(first) = fixture
        .run("touch /tmp/dx-scratch && test -e /tmp/dx-scratch && echo scratch-ok")
        .await
    else {
        return;
    };
    let Some(second) = fixture
        .run("test -e /tmp/dx-scratch && echo leaked || echo scratch-fresh")
        .await
    else {
        return;
    };

    assert!(stdout(&first).contains("scratch-ok"), "{}", stderr(&first));
    assert!(
        stdout(&second).contains("scratch-fresh"),
        "the scratch file outlived its command: {}",
        stdout(&second)
    );
    assert!(
        !std::path::Path::new("/tmp/dx-scratch").exists(),
        "the host /tmp was written"
    );
}

#[tokio::test]
async fn the_read_only_root_cannot_be_remounted_writable() {
    let fixture = Fixture::new();

    let Some(output) = fixture
        .run("mount -o remount,rw / 2>&1 || echo remount-denied")
        .await
    else {
        return;
    };
    let text = combined(&output);

    assert!(text.contains("remount-denied"), "{text}");
}

#[tokio::test]
async fn host_submounts_stay_read_only() {
    const FIXTURE_ENV: &str = "DX_TEST_BWRAP_SUBMOUNTS";

    let Ok(root) = std::env::var(FIXTURE_ENV) else {
        if backend_or_skip().await.is_none() {
            return;
        }

        // Use a mount point outside the inner sandbox's scratch directories.
        // Nix builders might not have /mnt, but their temp dir is under /build.
        let temp;
        let root = if std::path::Path::new("/mnt").is_dir() {
            PathBuf::from("/mnt")
        } else {
            temp = TempDir::new().expect("fixture mount point");
            temp.path().canonicalize().unwrap()
        };
        assert!(!root.starts_with("/tmp") && !root.starts_with("/var/tmp"));

        // The nested writable mount must still be protected even though its
        // parent already has per-mount `ro`. Both mounts are disposable.
        let writable = root.join("rw");
        let output = tokio::process::Command::new(find_program("bwrap").expect("bwrap on PATH"))
            .args([
                "--unshare-all",
                "--unshare-user",
                "--die-with-parent",
                "--ro-bind",
                "/",
                "/",
                "--proc",
                "/proc",
                "--dev",
                "/dev",
                "--chdir",
                "/",
                "--tmpfs",
            ])
            .arg(&root)
            .arg("--dir")
            .arg(root.join("fixture"))
            .arg("--tmpfs")
            .arg(&writable)
            .arg("--remount-ro")
            .arg(&root)
            .args(["--setenv", FIXTURE_ENV])
            .arg(&root)
            // The inner launcher writes its seccomp filter to a temp file.
            .args(["--setenv", "TMPDIR"])
            .arg(&writable)
            .arg("--")
            .arg(bash())
            .args([
                "-ec",
                r#"
                    echo fixture > "$TMPDIR/probe"
                    exec "$1" --exact host_submounts_stay_read_only --nocapture
                "#,
                "submount-fixture",
            ])
            .arg(std::env::current_exe().expect("test executable"))
            .output()
            .await
            .expect("start fixture namespace");

        assert!(output.status.success(), "{}", combined(&output));
        return;
    };

    let mountinfo = std::fs::read_to_string("/proc/self/mountinfo").unwrap();
    for (path, expected) in [(root.clone(), "ro"), (format!("{root}/rw"), "rw")] {
        assert!(
            mountinfo.lines().any(|line| {
                let mut fields = line.split_ascii_whitespace();
                fields.nth(4) == Some(path.as_str())
                    && fields.next().and_then(|options| options.split(',').next()) == Some(expected)
            }),
            "fixture mount {path} must start {expected}"
        );
    }

    let script = r#"
            set -eu
            export LC_ALL=C
            test -d "$1/fixture"
            test "$(cat "$1/rw/probe")" = fixture
            for path in "$1" "$1/rw"; do
                if error=$( ( : > "$path/new-file" ) 2>&1); then
                    echo "unexpected writable mount: $path" >&2
                    exit 1
                fi
                case "$error" in
                    *'Read-only file system'*) ;;
                    *) echo "$error" >&2; exit 1 ;;
                esac
            done

            # Get mount capabilities, and test that remount works on a
            # mount we own, so failure below cannot be due to a broken probe.
            unshare --user --map-root-user --mount -- "$BASH" -ec '
                mount -t tmpfs none /tmp
                mount -o remount,bind,ro /tmp
                mount -o remount,bind,rw /tmp
                : > /tmp/control
                if mount -o remount,bind,rw "$1"; then
                    echo "read-only host submount could be remounted" >&2
                    exit 1
                fi
            ' remount-probe "$1"
        "#;
    let command = SandboxedCommand {
        program: bash().display().to_string(),
        args: vec![
            "-c".to_owned(),
            script.to_owned(),
            "submount-probe".to_owned(),
            root,
        ],
        cwd: PathBuf::from("/"),
        env: BTreeMap::from([("PATH".to_owned(), std::env::var("PATH").expect("PATH"))]),
        // Do not let an explicit read-only scope bind cover the tested mounts.
        read_only_paths: Vec::new(),
    };

    let process = Bubblewrap::discover()
        .expect("Bubblewrap inside fixture")
        .spawn(command)
        .await
        .expect("sandbox starts inside fixture");
    let output = process.child.wait_with_output().await.unwrap();

    assert!(output.status.success(), "{}", combined(&output));
}

#[tokio::test]
async fn a_project_under_tmp_stays_readable_after_the_scratch_tmpfs() {
    // `TempDir` already places the project under /tmp; the read-only rebind has
    // to happen after the scratch tmpfs masks the host scratch directory.
    let fixture = Fixture::new();
    assert!(
        fixture
            .project
            .path()
            .starts_with(std::env::temp_dir().as_path().join(""))
            || fixture.project.path().starts_with("/tmp"),
        "the fixture is expected under /tmp: {}",
        fixture.project.path().display()
    );

    let Some(output) = fixture.run("cat file.txt").await else {
        return;
    };

    assert!(stdout(&output).contains("hello"), "{}", stderr(&output));
}

#[tokio::test]
async fn network_and_unix_socket_creation_are_denied() {
    let fixture = Fixture::new();

    let Some(output) = fixture
        .run(
            "if (exec 3<>/dev/tcp/127.0.0.1/9) 2>/dev/null; then echo network-escape; else \
             echo network-denied; fi; \
             python3 -c 'import socket; socket.socket()' 2>&1 || echo socket-denied",
        )
        .await
    else {
        return;
    };
    let text = combined(&output);

    assert!(text.contains("network-denied"), "{text}");
    assert!(
        text.contains("socket-denied") || text.contains("PermissionError"),
        "{text}"
    );
}

#[tokio::test]
async fn environment_credentials_are_dropped_from_the_sandbox() {
    let fixture = Fixture::new();
    let Some(backend) = backend_or_skip().await else {
        return;
    };
    let mut command = fixture.command("test -z \"$OPENROUTER_API_KEY\" && echo credentials-hidden");

    command
        .env
        .insert("OPENROUTER_API_KEY".to_owned(), "secret".to_owned());
    let process = backend.spawn(command).await.expect("sandbox starts");
    let output = process.child.wait_with_output().await.unwrap();
    let text = combined(&output);

    assert!(text.contains("credentials-hidden"), "{text}");
    assert!(!text.contains("secret"), "{text}");
}

#[tokio::test]
async fn environment_values_are_not_published_in_the_sandbox_argv() {
    let fixture = Fixture::new();
    let Some(backend) = backend_or_skip().await else {
        return;
    };
    let secret = "sk-or-v1-argv-probe-secret";
    let mut command = fixture.command("printf 'seen:%s\\n' \"$DX_TEST_SECRET\"; sleep 1");

    command
        .env
        .insert("DX_TEST_SECRET".to_owned(), secret.to_owned());

    let process = backend.spawn(command).await.expect("sandbox starts");
    let pid = process.child.id().expect("sandbox pid");
    let mut argv_seen = false;

    for _ in 0..200 {
        if let Ok(bytes) = std::fs::read(format!("/proc/{pid}/cmdline")) {
            let text = String::from_utf8_lossy(&bytes);

            if text.contains("--seccomp") {
                argv_seen = true;
                assert!(
                    !text.contains(secret),
                    "the environment value leaked into argv: {text}"
                );
                break;
            }
        }

        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    assert!(argv_seen, "the sandbox command did not reach bubblewrap");

    let output = process.child.wait_with_output().await.unwrap();
    let text = combined(&output);

    assert!(text.contains(&format!("seen:{secret}")), "{text}");
}

#[tokio::test]
async fn io_uring_setup_is_denied_by_seccomp() {
    if find_program("python3").is_none() {
        return;
    }

    let fixture = Fixture::new();
    let Some(output) = fixture
        .run(
            "python3 -c 'import ctypes; libc=ctypes.CDLL(None, use_errno=True); \
             r=libc.syscall(425, 0, 0); e=ctypes.get_errno(); print(r, e); \
             raise SystemExit(0 if e == 1 else 1)'",
        )
        .await
    else {
        return;
    };

    assert!(output.status.success(), "{}", combined(&output));
}

#[tokio::test]
async fn inherited_descriptors_are_not_exposed() {
    let fixture = Fixture::new();
    let leaked = fixture.project.path().join("leaked.txt");

    std::fs::write(&leaked, "leaked").unwrap();

    let file = std::fs::File::open(&leaked).unwrap();
    let raw = {
        use std::os::fd::AsRawFd;

        file.as_raw_fd()
    };

    nix::fcntl::fcntl(
        &file,
        nix::fcntl::FcntlArg::F_SETFD(nix::fcntl::FdFlag::empty()),
    )
    .unwrap();

    let Some(backend) = backend_or_skip().await else {
        return;
    };

    let mut command = fixture.command(&format!(
        "if [ -e /proc/self/fd/{raw} ]; then cat /proc/self/fd/{raw}; else echo fd-closed; fi"
    ));
    command.read_only_paths.push(leaked.clone());

    let process = backend.spawn(command).await.expect("sandbox starts");
    let output = process.child.wait_with_output().await.unwrap();
    let text = combined(&output);

    assert!(
        text.contains("fd-closed") || !text.contains("leaked"),
        "{text}"
    );
    drop(file);
}

#[tokio::test]
async fn stdio_pipes_work_for_a_fake_server() {
    let fixture = Fixture::new();
    let Some(output) = fixture
        .run_with("read line; printf 'server:%s\\n' \"$line\"", Some("ping\n"))
        .await
    else {
        return;
    };

    assert!(
        stdout(&output).contains("server:ping"),
        "{}",
        combined(&output)
    );
}

#[tokio::test]
async fn dropping_the_child_cleans_up_the_sandbox() {
    let Some(backend) = backend_or_skip().await else {
        return;
    };
    let fixture = Fixture::new();
    let command = fixture.command("sleep 30");

    let mut process = backend.spawn(command).await.expect("sandbox starts");

    process.child.start_kill().expect("kill");
    let status = tokio::time::timeout(std::time::Duration::from_secs(5), process.child.wait())
        .await
        .expect("cleanup bound")
        .expect("wait");

    use std::os::unix::process::ExitStatusExt;

    assert!(!status.success() || status.signal().is_some());
}
