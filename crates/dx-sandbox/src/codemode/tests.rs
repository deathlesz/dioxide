use std::io;
use std::path::Path;

use super::Bubblewrap;

const PROBE: &str = "codemode::tests::inside_worker_probe";

#[tokio::test]
async fn missing_bubblewrap_does_not_run_the_worker() {
    let sandbox = Bubblewrap::new("/no-such-codemode-bwrap");
    let child = sandbox
        .spawn_codemode(&["--exact", PROBE])
        .await
        .unwrap()
        .child;
    let output = child.wait_with_output().await.unwrap();
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
}

#[tokio::test]
async fn launches_current_elf_with_no_host_root_or_environment() {
    let required = std::env::var("DX_SANDBOX_TESTS").as_deref() == Ok("required");
    let sandbox = match Bubblewrap::discover() {
        Ok(sandbox) => sandbox,
        Err(dx_core::sandbox::SandboxError::Unavailable(_)) if !required => return,
        Err(error) => panic!("{error}"),
    };
    let child = sandbox
        .spawn_codemode(&["--test-threads=1", "--exact", PROBE, "--nocapture"])
        .await
        .unwrap()
        .child;
    let output = tokio::time::timeout(std::time::Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    if !required
        && [
            "no permissions to create",
            "no permissions to creating",
            "creating new namespace failed",
            "setting up uid map",
            "setting up gid map",
        ]
        .iter()
        .any(|reason| stderr.to_ascii_lowercase().contains(reason))
    {
        return;
    }
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("isolated worker probe passed"), "{stdout}");
}

#[test]
fn inside_worker_probe() {
    if !Path::new("/runtime/dx").is_file() {
        return;
    }
    // Newer Bubblewrap inserts a synthetic PWD after --clearenv.
    assert!(std::env::vars_os().all(|(name, value)| name == "PWD" && value == "/"));
    struct Raw(i32);
    impl std::os::fd::IntoRawFd for Raw {
        fn into_raw_fd(self) -> i32 {
            self.0
        }
    }
    for fd in 3..256 {
        assert_eq!(
            nix::unistd::close(Raw(fd)),
            Err(nix::errno::Errno::EBADF),
            "fd {fd} was open"
        );
    }
    assert_eq!(std::env::current_dir().unwrap(), Path::new("/"));
    let root: Vec<_> = std::fs::read_dir("/")
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(root, ["runtime"]);
    assert!(!Path::new("/proc/self").exists());
    assert!(!Path::new("/dev/null").exists());
    assert!(std::fs::write("/not-writable", "probe").is_err());
    assert_eq!(
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap_err()
            .kind(),
        io::ErrorKind::PermissionDenied
    );
    assert_eq!(
        std::process::Command::new("/runtime/dx")
            .spawn()
            .unwrap_err()
            .kind(),
        io::ErrorKind::WouldBlock
    );
    println!("isolated worker probe passed");
}
