//! Small filesystem helpers shared by the file tools.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use dx_core::tool::ToolError;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Largest file `edit_file` and `apply_patch` will load to rewrite it.
///
/// Both replace a file's entire contents, so the whole file has to be held in
/// memory and read again to be rewritten. This is independent of
/// [`crate::read::MAX_BYTES`], which bounds only the excerpt one `read_file`
/// call returns.
pub(crate) const MAX_TEXT_BYTES: u64 = 8 * 1024 * 1024;

/// Run whole-file filesystem work on a blocking thread.
///
/// Filesystem calls do not yield, so running one directly inside `execute`
/// blocks the runtime worker and the agent's cancel `select!` cannot preempt it.
/// Off the runtime, a cancelled call reports as indeterminate and the blocking
/// thread finishes on its own: that is why a write is never retried, its effect
/// may already be on disk.
pub(crate) async fn blocking<T, F>(work: F) -> Result<T, ToolError>
where
    F: FnOnce() -> Result<T, ToolError> + Send + 'static,
    T: Send + 'static,
{
    match tokio::task::spawn_blocking(work).await {
        Ok(result) => result,
        Err(error) => Err(ToolError::Failed(format!(
            "the file operation did not complete: {error}"
        ))),
    }
}

/// Refuse to mutate a path whose leaf is a symbolic link.
///
/// Symlinked parent directories remain usable: coding mode is not a filesystem
/// confinement boundary. A leaf link is rejected whether it is live or dangling
/// because either way the name does not identify the file being changed.
pub(crate) fn reject_leaf_symlink(path: &Path) -> Result<(), String> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(format!(
            "{} is a symbolic link; refusing to write through it",
            path.display()
        )),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

/// Write `contents` to `path` through a temporary file in the same directory so
/// a crash cannot leave a half-written file behind.
///
/// The temporary file is synced before the rename and the directory after it, so
/// the published contents are on disk and not merely in the page cache.
pub(crate) fn write_atomically(
    path: &Path,
    contents: &str,
    create_parents: bool,
) -> io::Result<()> {
    reject_leaf_symlink(path).map_err(io::Error::other)?;

    let parent = prepare_parent(path, create_parents)?;
    let existing_mode = match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_file() => Some(mode_of(&metadata)),
        Ok(metadata) if metadata.is_dir() => {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                format!("{} is a directory", path.display()),
            ));
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ));
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(io::Error::new(
                error.kind(),
                format!("cannot inspect {}: {error}", path.display()),
            ));
        }
    };

    publish_replacement(path, &temp_path(path), parent, contents, existing_mode)
}

fn publish_replacement(
    path: &Path,
    temp: &Path,
    parent: &Path,
    contents: &str,
    existing_mode: Option<u32>,
) -> io::Result<()> {
    // An exclusive-create failure does not give us ownership of this path.
    let file = create_temp_file(temp, existing_mode.is_some())?;
    let result =
        write_temp(&file, contents, existing_mode).and_then(|()| std::fs::rename(temp, path));

    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }

    if result.is_ok() {
        sync_published_directory(parent);
    }

    result
}

/// Resolve the directory a write lands in, creating it when that is allowed.
///
/// The temporary file has to live in the destination directory: the rename that
/// publishes it must stay on one filesystem to be atomic.
fn prepare_parent(path: &Path, create_parents: bool) -> io::Result<&Path> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));

    if !parent.exists() {
        if create_parents {
            std::fs::create_dir_all(parent)?;
        } else {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("directory {} does not exist", parent.display()),
            ));
        }
    }

    Ok(parent)
}

/// Fill a temporary file and flush it to disk before it is published.
///
/// A replacement starts owner-only and only gains the destination's mode after
/// the bytes are written, so a restrictive file is never widened while its
/// replacement is in progress. A new destination passes `None` and keeps the mode
/// its creation got from the umask.
fn write_temp(mut file: &std::fs::File, contents: &str, mode: Option<u32>) -> io::Result<()> {
    use std::io::Write;

    file.write_all(contents.as_bytes())?;
    file.flush()?;

    if let Some(mode) = mode {
        set_file_mode(file, mode)?;
    }

    file.sync_all()
}

/// Create the replacement temp file.
///
/// A replacement starts at `0o600`; a brand-new destination keeps the umask
/// default. `create_new` refuses a name that is already taken or a symlink.
fn create_temp_file(path: &Path, replacement: bool) -> io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();

    options.write(true).create_new(true);

    #[cfg(unix)]
    if replacement {
        use std::os::unix::fs::OpenOptionsExt;

        options.mode(0o600);
    }

    let _ = replacement;

    options.open(path)
}

/// Identity of an existing file, used to reject two spellings of one target.
pub(crate) fn file_identity(path: &Path) -> io::Result<Option<(u64, u64)>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        match std::fs::metadata(path) {
            Ok(metadata) => Ok(Some((metadata.dev(), metadata.ino()))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    #[cfg(not(unix))]
    {
        let _ = path;

        Ok(None)
    }
}

/// Canonical location a not-yet-created file would occupy.
///
/// Resolves the deepest existing ancestor so aliases through symlinked parents
/// compare equal before either destination exists.
pub(crate) fn creation_target(path: &Path) -> io::Result<PathBuf> {
    let mut ancestor = path;
    let mut missing = Vec::new();

    loop {
        match std::fs::canonicalize(ancestor) {
            Ok(mut canonical) => {
                for component in missing.iter().rev() {
                    canonical.push(component);
                }

                return Ok(canonical);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(name) = ancestor.file_name() else {
                    return Err(error);
                };

                missing.push(name.to_os_string());
                ancestor = ancestor
                    .parent()
                    .filter(|parent| !parent.as_os_str().is_empty())
                    .unwrap_or_else(|| Path::new("."));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Flush the directory a published file landed in, so the name survives a crash.
///
/// The rename already published the contents. A filesystem that refuses a
/// directory sync, or a writable-but-unreadable directory, must not turn a
/// successful write into a reported failure; the durability gap is not something
/// the caller can act on.
fn sync_published_directory(parent: &Path) {
    let _ = sync_directory(parent);
}

/// Sync a directory so the rename inside it survives a crash.
#[cfg(unix)]
fn sync_directory(path: &Path) -> io::Result<()> {
    std::fs::File::open(path)?.sync_all()
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> io::Result<()> {
    Ok(())
}

/// Create a new file without replacing a destination that appeared after
/// validation. The temporary file lives in the destination directory, so the
/// final `persist_noclobber` is an atomic same-filesystem operation.
///
/// A new destination takes the mode the umask allows, like the direct creation
/// `write_atomically` would do, and is flushed before the directory entry that
/// names it, so the reported bytes are on disk.
pub(crate) fn write_new_atomically(
    path: &Path,
    contents: &str,
    create_parents: bool,
) -> io::Result<()> {
    reject_leaf_symlink(path).map_err(io::Error::other)?;

    let parent = prepare_parent(path, create_parents)?;
    let temp = new_temp_file(parent)?;

    write_temp(temp.as_file(), contents, None)?;

    let result = match temp.persist_noclobber(path) {
        Ok(_) => Ok(()),
        Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} already exists", path.display()),
        )),
        Err(error) => Err(error.error),
    };

    if result.is_ok() {
        sync_published_directory(parent);
    }

    result
}

/// Create the temporary file a new destination is built in.
///
/// The mode asked for is the one a direct creation asks for, so the kernel's umask
/// decides the result: a restrictive umask is respected and a new file ends up with
/// the same permissions `write_atomically` gives one.
#[cfg(unix)]
fn new_temp_file(parent: &Path) -> io::Result<tempfile::NamedTempFile> {
    use std::os::unix::fs::PermissionsExt;

    tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o666))
        .tempfile_in(parent)
}

#[cfg(not(unix))]
fn new_temp_file(parent: &Path) -> io::Result<tempfile::NamedTempFile> {
    tempfile::NamedTempFile::new_in(parent)
}

fn temp_path(path: &Path) -> PathBuf {
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "file".to_owned());
    let temp_name = format!(".{name}.dx-tmp-{}-{counter}", std::process::id());

    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(temp_name),
        _ => PathBuf::from(temp_name),
    }
}

#[cfg(unix)]
fn mode_of(metadata: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;

    metadata.permissions().mode()
}

#[cfg(not(unix))]
fn mode_of(_metadata: &std::fs::Metadata) -> u32 {
    0
}

/// Set a mode on the open file, never on a name that could be re-pointed.
#[cfg(unix)]
fn set_file_mode(file: &std::fs::File, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    file.set_permissions(std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_file_mode(_file: &std::fs::File, _mode: u32) -> io::Result<()> {
    Ok(())
}

/// The metadata of a regular file, refused before it is opened otherwise.
///
/// Opening a FIFO for reading blocks until a writer appears and a character
/// device such as `/dev/zero` never ends, so a byte budget cannot bound either
/// read. The lookup follows symlinks, so a link to a regular file still works.
/// `None` means the path does not exist; the open that follows reports it in
/// the wording that suits the caller. Other inspection errors propagate.
pub(crate) fn regular_file_metadata(path: &Path) -> Result<Option<std::fs::Metadata>, String> {
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Err(format!("{} is a directory", path.display())),
        Ok(metadata) if !metadata.is_file() => {
            Err(format!("{} is not a regular file", path.display()))
        }
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(format!("cannot inspect {}: {error}", path.display())),
    }
}

/// Why a bounded read refused to return bytes.
#[derive(Debug)]
pub(crate) enum BoundedReadError {
    Io(io::Error),
    TooLarge,
}

/// Read a stream while refusing to buffer more than `limit` bytes.
///
/// Reads at most `limit + 1` bytes so an endless or growing stream cannot push
/// the buffer past the limit before the overflow is reported.
pub(crate) fn read_bounded<R: io::Read>(
    mut reader: R,
    limit: u64,
) -> Result<Vec<u8>, BoundedReadError> {
    let mut bytes = Vec::new();

    reader
        .by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(BoundedReadError::Io)?;

    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
        return Err(BoundedReadError::TooLarge);
    }

    Ok(bytes)
}

/// Read a whole UTF-8 file to rewrite it, under `read_file`'s guards.
///
/// `edit_file` and `apply_patch` replace a file's entire contents, so the whole
/// file is loaded, bounded by [`MAX_TEXT_BYTES`] on the metadata length and
/// again on the descriptor read so a growing file cannot exceed it. A leaf
/// symlink is refused separately by [`reject_leaf_symlink`], and non-UTF-8
/// content is reported as an actionable error.
pub(crate) fn read_text(path: &Path) -> Result<String, String> {
    if let Some(metadata) = regular_file_metadata(path)? {
        let length = metadata.len();

        if length > MAX_TEXT_BYTES {
            return Err(format!(
                "{} is {length} bytes; editing a whole file is limited to {MAX_TEXT_BYTES} bytes",
                path.display()
            ));
        }
    }

    let file = std::fs::File::open(path).map_err(|error| read_error(path, error))?;
    let bytes = read_bounded(file, MAX_TEXT_BYTES).map_err(|error| match error {
        BoundedReadError::TooLarge => format!(
            "{} exceeds the {MAX_TEXT_BYTES}-byte limit for editing a whole file while it was \
             being read",
            path.display()
        ),
        BoundedReadError::Io(error) => read_error(path, error),
    })?;

    String::from_utf8(bytes).map_err(|_| {
        format!(
            "{} is not valid UTF-8; this tool only handles text files",
            path.display()
        )
    })
}

fn read_error(path: &Path, error: io::Error) -> String {
    match error.kind() {
        io::ErrorKind::NotFound => format!("{} does not exist", path.display()),
        io::ErrorKind::IsADirectory => format!("{} is a directory", path.display()),
        _ => format!("cannot read {}: {error}", path.display()),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        BoundedReadError, blocking, create_temp_file, publish_replacement, read_bounded,
        reject_leaf_symlink, temp_path, write_atomically, write_new_atomically,
    };

    #[cfg(target_os = "linux")]
    const UMASK_PROBE: &str = "DX_FSUTIL_UMASK_PROBE";

    #[cfg(target_os = "linux")]
    const UMASK_TEST: &str = "fsutil::tests::a_new_file_keeps_the_umask_default_mode";

    #[test]
    fn refuses_to_create_missing_parents_by_default() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("nested/deeper/file.txt");

        let error = write_atomically(&target, "hello", false).expect_err("missing parent");

        assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        assert!(!target.exists());
    }

    #[test]
    fn creates_parents_when_asked() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("nested/deeper/file.txt");

        write_atomically(&target, "hello", true).expect("write succeeds");

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "hello");
    }

    #[cfg(unix)]
    #[test]
    fn rejects_existing_and_dangling_leaf_symlinks() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("target.txt");
        let live = dir.path().join("live.txt");
        let dangling = dir.path().join("dangling.txt");

        std::fs::write(&target, "old").unwrap();
        std::os::unix::fs::symlink("target.txt", &live).unwrap();
        std::os::unix::fs::symlink("missing.txt", &dangling).unwrap();

        assert!(reject_leaf_symlink(&live).is_err());
        assert!(reject_leaf_symlink(&dangling).is_err());
        assert!(reject_leaf_symlink(&target).is_ok());
        assert!(write_atomically(&live, "new", false).is_err());
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
        assert!(
            std::fs::symlink_metadata(&dangling)
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }

    /// A temp name another process already occupies is never followed.
    ///
    /// Regression: the temp file was created with `std::fs::write`, which
    /// truncates and follows a symbolic link, so a symlink planted at the temp
    /// name redirected the write into a file of the planter's choosing.
    #[cfg(unix)]
    #[test]
    fn a_planted_symlink_at_the_temp_name_is_not_followed() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("file.txt");
        let planted = dir.path().join("planted.txt");
        let temp = temp_path(&target);

        std::fs::write(&target, "old").unwrap();
        std::fs::write(&planted, "untouched").unwrap();
        std::os::unix::fs::symlink(&planted, &temp).unwrap();

        let error = publish_replacement(&target, &temp, dir.path(), "new", None)
            .expect_err("the name is taken");

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_link(&temp).unwrap(), planted);
        assert_eq!(std::fs::read_to_string(&planted).unwrap(), "untouched");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    }

    #[test]
    fn a_regular_file_at_the_temp_name_survives_a_collision() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("destination");
        let temp = dir.path().join("occupied");
        std::fs::write(&target, "old").unwrap();
        std::fs::write(&temp, "another writer").unwrap();

        let error = publish_replacement(&target, &temp, dir.path(), "new", None).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&temp).unwrap(), "another writer");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    }

    #[test]
    fn a_failed_rename_removes_the_temp_the_writer_created() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("directory");
        let temp = dir.path().join("owned-temp");
        std::fs::create_dir(&target).unwrap();

        assert!(publish_replacement(&target, &temp, dir.path(), "new", None).is_err());
        assert!(target.is_dir());
        assert!(!temp.exists());
    }

    /// A destination survives a write whose temp file cannot be created.
    #[cfg(unix)]
    #[test]
    fn a_destination_keeps_its_bytes_when_the_temp_cannot_be_created() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let readonly = dir.path().join("readonly");
        let target = readonly.join("file.txt");

        std::fs::create_dir(&readonly).unwrap();
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o500)).unwrap();

        let result = write_atomically(&target, "new", false);

        std::fs::set_permissions(&readonly, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert!(
            result.is_err(),
            "a write into a read-only directory succeeded"
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "old");
    }

    #[test]
    fn persist_noclobber_rejects_a_file_created_before_persistence() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("created.txt");

        std::fs::write(&target, "winner").unwrap();

        let error = write_new_atomically(&target, "loser", false)
            .expect_err("must not clobber an existing destination");

        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "winner");
    }

    #[cfg(unix)]
    #[test]
    fn a_replacement_temp_starts_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let replacement = dir.path().join("replacement");
        let file = create_temp_file(&replacement, true).expect("create replacement temp");

        let mode = file.metadata().unwrap().permissions().mode() & 0o777;

        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn a_restrictive_destination_keeps_its_mode_after_replacement() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("secret.txt");

        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();

        write_atomically(&target, "new", false).expect("write");

        assert_eq!(
            std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");
    }

    /// The umask decides a new file's mode, exactly as it decides the mode of a
    /// `write_atomically` destination that does not exist yet.
    ///
    /// The umask belongs to the whole process, so the check runs in a child of
    /// this test that a shell gives the restrictive umask first; changing it here
    /// would race every other test in this binary.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_new_file_keeps_the_umask_default_mode() {
        if std::env::var_os(UMASK_PROBE).is_some() {
            assert_new_file_modes_under_a_restrictive_umask();

            return;
        }

        let exe = std::env::current_exe().expect("the test binary");
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!(
                "umask 077; exec \"$0\" {UMASK_TEST} --exact --nocapture"
            ))
            .arg(exe)
            .env(UMASK_PROBE, "1")
            .output()
            .expect("run the umask probe");

        assert!(
            output.status.success(),
            "the umask probe failed:\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );

        // A probe that matched no test would pass without checking anything.
        assert!(
            String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "the umask probe ran no test:\n{}",
            String::from_utf8_lossy(&output.stdout)
        );
    }

    #[cfg(target_os = "linux")]
    fn assert_new_file_modes_under_a_restrictive_umask() {
        use std::os::unix::fs::PermissionsExt;

        let umask = process_umask().expect("the process umask");

        assert_eq!(
            umask, 0o077,
            "the probe did not inherit the restrictive umask"
        );

        let dir = tempfile::tempdir().expect("temp dir");
        let created = dir.path().join("created.txt");
        let written = dir.path().join("written.txt");

        write_new_atomically(&created, "new", false).expect("create the missing file");
        write_atomically(&written, "new", false).expect("write the missing file");

        let created_mode = std::fs::metadata(&created).unwrap().permissions().mode() & 0o777;
        let written_mode = std::fs::metadata(&written).unwrap().permissions().mode() & 0o777;

        assert_eq!(created_mode, 0o666 & !umask, "a new file ignored the umask");
        assert_eq!(
            created_mode, written_mode,
            "the two writers disagree about a new file's mode"
        );
    }

    /// The process umask as the kernel reports it: reading it needs no `unsafe`
    /// `umask` call, which the workspace forbids.
    #[cfg(target_os = "linux")]
    fn process_umask() -> Option<u32> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let line = status.lines().find(|line| line.starts_with("Umask:"))?;

        u32::from_str_radix(line.trim_start_matches("Umask:").trim(), 8).ok()
    }

    /// Dropping the await, as the agent's cancel `select!` does, leaves the blocking
    /// work running to its end. That is why a cancelled call is indeterminate and
    /// never replayed: its effect is already real.
    #[tokio::test]
    async fn a_cancelled_await_leaves_the_blocking_work_running() {
        use dx_core::tool::ToolError;

        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("written.txt");
        let (started, started_rx) = tokio::sync::oneshot::channel();
        let (release, released) = std::sync::mpsc::channel::<()>();
        let write_target = target.clone();

        let work = tokio::spawn(blocking(move || {
            started.send(()).ok();
            released.recv().expect("the write was released");

            std::fs::write(&write_target, "done")
                .map_err(|error| ToolError::Failed(error.to_string()))
        }));

        started_rx.await.expect("the blocking work started");

        assert!(!work.is_finished(), "the blocking work was not slow enough");
        work.abort();
        let _ = work.await;
        assert!(
            !target.exists(),
            "the write finished before it was released"
        );

        release.send(()).expect("release the write");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);

        while !target.exists() {
            assert!(
                std::time::Instant::now() < deadline,
                "the cancelled blocking write never finished"
            );
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        assert_eq!(
            std::fs::read_to_string(&target).expect("written file"),
            "done"
        );
    }

    #[test]
    fn read_bounded_refuses_a_stream_past_the_limit() {
        use std::io::Read;

        let exact = std::io::repeat(b'x').take(8);
        let bytes = read_bounded(exact, 8).expect("exact limit fits");
        assert_eq!(bytes, vec![b'x'; 8]);

        let over = std::io::repeat(b'x').take(9);
        assert!(matches!(
            read_bounded(over, 8),
            Err(BoundedReadError::TooLarge)
        ));
    }

    #[test]
    fn replaces_contents_without_leaving_temp_files() {
        let dir = tempfile::tempdir().expect("temp dir");
        let target = dir.path().join("file.txt");

        std::fs::write(&target, "old").unwrap();
        write_atomically(&target, "new", false).expect("write succeeds");

        assert_eq!(std::fs::read_to_string(&target).unwrap(), "new");

        let entries = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(entries, vec!["file.txt".to_owned()]);
    }
}
