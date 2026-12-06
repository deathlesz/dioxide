//! Host preflight shared by the codemode integration tests.

use std::path::PathBuf;
use std::time::Duration;

use dx_core::sandbox::SandboxError;
use dx_sandbox::Bubblewrap;
use tokio::process::Command;

fn required() -> bool {
    std::env::var("DX_SANDBOX_TESTS").as_deref() == Ok("required")
}

pub fn fixture(name: &str) -> Option<PathBuf> {
    match std::env::var_os(name) {
        Some(path) => {
            let path = PathBuf::from(path);
            assert!(
                path.is_file(),
                "{name} does not name a test artifact: {path:?}"
            );
            Some(path)
        }
        None if required() => panic!(
            "DX_SANDBOX_TESTS=required needs {name}; build the static worker and probe as \
             described in README Development, then export DX_TEST_CODEMODE_WORKER and \
             DX_TEST_CODEMODE_PROBE"
        ),
        None => {
            eprintln!("skipping codemode test without {name}");
            None
        }
    }
}

pub async fn backend_or_skip() -> Option<Bubblewrap> {
    let sandbox = match Bubblewrap::discover() {
        Ok(sandbox) => sandbox,
        Err(SandboxError::Unavailable(_)) if !required() => return None,
        Err(error) => panic!("Bubblewrap preflight: {error}"),
    };
    let bash = std::env::split_paths(&std::env::var_os("PATH").expect("PATH"))
        .map(|dir| dir.join("bash"))
        .find(|path| path.is_absolute() && path.is_file())
        .expect("an absolute bash on PATH");

    // Confirm namespace support without attempting to run the test artifact.
    let output = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new("bwrap")
            .args([
                "--unshare-all",
                "--unshare-user",
                "--disable-userns",
                "--clearenv",
                "--ro-bind",
                "/",
                "/",
                "--chdir",
                "/",
                "--",
            ])
            .arg(bash)
            .args(["-c", ":"])
            .env("LC_ALL", "C")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("Bubblewrap preflight timed out")
    .expect("spawn Bubblewrap preflight");
    if output.status.success() {
        return Some(sandbox);
    }

    let stderr = String::from_utf8_lossy(&output.stderr).to_ascii_lowercase();
    if !required()
        && [
            "no permissions to create",
            "no permissions to creating",
            "creating new namespace failed",
            "setting up uid map",
            "setting up gid map",
        ]
        .iter()
        .any(|reason| stderr.contains(reason))
    {
        eprintln!("skipping codemode test: {stderr}");
        return None;
    }

    panic!("Bubblewrap preflight failed: {stderr}");
}
