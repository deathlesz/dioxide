//! Empty-root worker isolation; deliberately independent of planning mounts.

use std::fs::{File, OpenOptions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::process::Stdio;

use dx_core::sandbox::{SandboxError, SandboxedProcess};
use nix::fcntl::OFlag;
use tokio::process::Command;

use crate::{
    AUDIT_ARCH_AARCH64, AUDIT_ARCH_X86_64, Bubblewrap, CLOSE_INHERITED_SCRIPT, EPERM,
    LAUNCH_WINDOW, build_seccomp, clear_cloexec, denied_syscalls, find_program, target_audit_arch,
    verify_seccomp_target, write_filter,
};

const EXECUTABLE: &str = "/runtime/dx-codemode-worker";

impl Bubblewrap {
    /// Mount the static companion in an otherwise empty, read-only root.
    pub async fn spawn_codemode(&self, worker: &Path) -> Result<SandboxedProcess, SandboxError> {
        verify_seccomp_target()?;
        let path = worker.to_owned();
        let pinned = tokio::task::spawn_blocking(move || pin_worker(&path))
            .await
            .map_err(launch)??;
        let bash = find_program("bash")
            .ok_or_else(|| launch("bash is required to close launcher descriptors"))?;

        let _launch_window = LAUNCH_WINDOW
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        // Both inheritable descriptors must close before the launch lock drops,
        // including on error. Keep these bindings after the lock guard.
        let worker = pinned;
        let seccomp = write_filter(&worker_filter())?;
        let seccomp_fd = clear_cloexec(&seccomp)?.to_string();
        let worker_fd = clear_cloexec(&worker)?.to_string();

        let close_descriptors = format!(
            "[ -r /proc/self/fd ] && [ -x /proc/self/fd ] || exit 1\n{CLOSE_INHERITED_SCRIPT}"
        );
        let child = Command::new(bash)
            .args(["-c", &close_descriptors, "dx-codemode-launcher"])
            .arg(&self.program)
            .args([
                "--die-with-parent",
                "--new-session",
                "--unshare-all",
                "--unshare-user",
                "--disable-userns",
                "--clearenv",
                "--dir",
                "/runtime",
                "--ro-bind-fd",
                &worker_fd,
                EXECUTABLE,
                "--remount-ro",
                "/",
                "--chdir",
                "/",
                "--seccomp",
                &seccomp_fd,
                "--",
                EXECUTABLE,
            ])
            .env_clear()
            .env("DX_KEEP_FDS", format!("{seccomp_fd} {worker_fd}"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(launch)?;

        Ok(SandboxedProcess { child })
    }
}

fn pin_worker(path: &Path) -> Result<File, SandboxError> {
    // Don't follow a replacement symlink or block on a FIFO. Validate the
    // same descriptor that is passed to Bubblewrap, not the pathname again.
    let file = OpenOptions::new()
        .read(true)
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)
        .map_err(launch)?;
    let metadata = file.metadata().map_err(launch)?;

    if !metadata.is_file() || metadata.len() == 0 || metadata.mode() & 0o111 == 0 {
        return Err(launch("worker must be a nonempty executable regular file"));
    }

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
