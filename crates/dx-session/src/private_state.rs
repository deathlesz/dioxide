//! Filesystem primitives for private state documents. Callers own lock scope.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use nix::fcntl::{Flock, FlockArg, OFlag};
use tempfile::NamedTempFile;

use crate::state::ensure_private_dir;

/// Lock a permanent file. It must not be unlinked, even when idle.
pub fn lock_exclusive(lock_path: &Path) -> io::Result<Flock<File>> {
    lock(lock_path, FlockArg::LockExclusive)
}

/// Lock a permanent file without waiting, reporting `ErrorKind::WouldBlock`
/// while another holder has it. Pollers retry under their own deadline.
pub fn try_lock_exclusive(lock_path: &Path) -> io::Result<Flock<File>> {
    lock(lock_path, FlockArg::LockExclusiveNonblock)
}

/// A FIFO can replace a checked path before open; never wait for its peer.
pub fn open_regular(path: &Path, options: &mut OpenOptions) -> io::Result<File> {
    let file = options
        .custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK).bits())
        .open(path)?;

    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }

    Ok(file)
}

fn lock(lock_path: &Path, mode: FlockArg) -> io::Result<Flock<File>> {
    private_parent(lock_path)?;
    let file = open_regular(
        lock_path,
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600),
    )?;
    file.set_permissions(Permissions::from_mode(0o600))?;

    Flock::lock(file, mode).map_err(|(_, error)| error.into())
}

/// Replace a document atomically, then sync its directory entry. If the final
/// sync fails, the replacement is already visible and is not rolled back.
pub fn publish(path: &Path, payload: &[u8]) -> io::Result<()> {
    let parent = private_parent(path)?;
    let mut temporary = NamedTempFile::new_in(parent)?;
    temporary
        .as_file()
        .set_permissions(Permissions::from_mode(0o600))?;
    temporary.write_all(payload)?;
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;

    File::open(parent)?.sync_all()
}

fn private_parent(path: &Path) -> io::Result<&Path> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing state directory"))?;
    ensure_private_dir(parent)?;

    Ok(parent)
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::Duration;

    use tempfile::TempDir;

    use super::{lock_exclusive, publish, try_lock_exclusive};

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn a_published_document_and_its_directory_are_owner_only() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("state/usage/ledger.jsonl");

        publish(&path, b"{\n}\n").expect("publish");

        assert_eq!(std::fs::read(&path).expect("read"), b"{\n}\n");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().expect("parent")), 0o700);
    }

    #[test]
    fn a_lock_file_is_created_owner_only_and_tightened() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("state/auth.lock");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("state dir");
        std::fs::write(&path, b"").expect("lock file");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");

        let guard = lock_exclusive(&path).expect("lock");

        assert_eq!(mode(&path), 0o600);
        drop(guard);
    }

    #[test]
    fn a_held_lock_makes_the_nonblocking_take_report_would_block() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("state/auth.lock");
        let held = lock_exclusive(&path).expect("lock");

        let error = try_lock_exclusive(&path).expect_err("the lock is held");

        assert_eq!(error.kind(), ErrorKind::WouldBlock);
        drop(held);
        assert!(try_lock_exclusive(&path).is_ok(), "the lock was released");
    }

    #[test]
    fn a_failed_publish_keeps_the_previous_state_and_no_temporary_file() {
        let dir = TempDir::new().expect("temp dir");
        let state = dir.path().join("state");
        let path = state.join("auth.json");

        // A directory where the document belongs makes the final replacement
        // fail after the temporary file is written.
        std::fs::create_dir_all(&path).expect("target directory");
        std::fs::write(path.join("old.json"), b"old").expect("old document");

        publish(&path, b"new").expect_err("publishing over a directory must fail");

        assert!(path.is_dir(), "the previous state was replaced");
        assert_eq!(std::fs::read(path.join("old.json")).expect("read"), b"old");
        assert_eq!(
            std::fs::read_dir(&state).expect("state directory").count(),
            1,
            "a failed publish left a temporary file behind"
        );
    }

    #[test]
    fn concurrent_writers_serialize_with_the_lock() {
        const WRITERS: usize = 4;

        let dir = TempDir::new().expect("temp dir");
        let state = dir.path().join("state");
        let lock_path = state.join("lock");
        let path = state.join("ledger.jsonl");
        publish(&path, b"").expect("empty ledger");

        let writers = (0..WRITERS)
            .map(|writer| {
                let lock_path = lock_path.clone();
                let path = path.clone();

                std::thread::spawn(move || {
                    let _lock = lock_exclusive(&lock_path).expect("lock");
                    let mut document = std::fs::read_to_string(&path).expect("read");

                    // Widen the read-modify-write window: without the lock
                    // each writer reads the same stale document.
                    std::thread::sleep(Duration::from_millis(20));
                    document.push_str(&format!("{writer}\n"));
                    publish(&path, document.as_bytes()).expect("publish");
                })
            })
            .collect::<Vec<_>>();

        for writer in writers {
            writer.join().expect("writer thread");
        }

        let document = std::fs::read_to_string(&path).expect("read");
        let mut lines = document.lines().collect::<Vec<_>>();
        lines.sort_unstable();
        assert_eq!(
            lines,
            (0..WRITERS)
                .map(|writer| writer.to_string())
                .collect::<Vec<_>>(),
            "writers lost each other's updates"
        );
    }
}
