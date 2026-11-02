//! Per-project trust decisions.
//!
//! A project's configuration may define MCP servers, select the provider
//! endpoint, widen the skill mount set, or choose the notifier command. None of
//! that is safe to take from a directory the user merely opened, so the project
//! layer is restricted by default and only applies in full once the user has
//! trusted that project.
//!
//! Trust is recorded per canonical project root in `trust.json`, owner-only and
//! written atomically, and it is bound to the hash of the project configuration
//! it was granted for. A later change to that file asks again: otherwise a
//! `git pull` could quietly add a server that runs at startup under a decision
//! the user made about different content.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::private_state;
use crate::state::StatePaths;

pub const TRUST_FILE: &str = "trust.json";

const TRUST_VERSION: u32 = 1;

/// Whether a project's configuration may be applied in full for this run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ProjectTrust {
    /// Project configuration is restricted to ordinary settings.
    #[default]
    Restricted,
    /// The user trusted this project's configuration.
    Trusted,
}

impl ProjectTrust {
    pub fn is_trusted(self) -> bool {
        self == Self::Trusted
    }
}

/// What the store knows about one project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrustState {
    /// The project was trusted and its configuration is unchanged since.
    Trusted,
    /// No decision was recorded for this project.
    Absent,
    /// The project was trusted, but its configuration has changed since.
    Changed,
}

impl TrustState {
    pub fn is_trusted(self) -> bool {
        self == Self::Trusted
    }
}

/// One recorded decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustEntry {
    /// When the decision was recorded, in Unix seconds.
    pub trusted_at: u64,
    /// Hash of the project configuration file as it was when trusted.
    ///
    /// `None` records that the project was trusted while it had no
    /// configuration file at all.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_sha256: Option<String>,
}

/// The on-disk document.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct TrustFile {
    version: u32,
    #[serde(default)]
    projects: BTreeMap<String, TrustEntry>,
}

impl Default for TrustFile {
    fn default() -> Self {
        Self {
            version: TRUST_VERSION,
            projects: BTreeMap::new(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TrustError {
    #[error("{path} is not a readable trust file ({source}); delete it to start over")]
    Malformed {
        path: PathBuf,
        source: Box<dyn std::error::Error + Send + Sync>,
    },

    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },

    #[error("cannot save {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
}

/// The trust file inside the dx state directory.
pub fn path(paths: &StatePaths) -> PathBuf {
    paths.root.join(TRUST_FILE)
}

/// Read the whole document, treating a missing file as empty.
fn read(path: &Path) -> Result<TrustFile, TrustError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(TrustFile::default()),
        Err(source) => {
            return Err(TrustError::Read {
                path: path.to_owned(),
                source,
            });
        }
    };

    serde_json::from_slice(&bytes).map_err(|error| TrustError::Malformed {
        path: path.to_owned(),
        source: Box::new(error),
    })
}

/// Write the document owner-only and atomically.
fn write(path: &Path, file: &TrustFile) -> Result<(), TrustError> {
    let payload = serde_json::to_vec_pretty(file).map_err(|error| TrustError::Write {
        path: path.to_owned(),
        source: std::io::Error::other(error),
    })?;

    private_state::publish(path, &payload).map_err(|source| TrustError::Write {
        path: path.to_owned(),
        source,
    })
}

fn lock(path: &Path) -> Result<nix::fcntl::Flock<std::fs::File>, TrustError> {
    let lock_path = path.with_extension("lock");

    #[cfg(test)]
    if let Some(hook) = tests::BEFORE_LOCK.take() {
        hook();
    }

    let guard = private_state::lock_exclusive(&lock_path).map_err(|source| TrustError::Write {
        path: lock_path,
        source,
    })?;

    #[cfg(test)]
    if let Some(hook) = tests::AFTER_LOCK.take() {
        hook();
    }

    Ok(guard)
}

/// The trust key for a project root.
///
/// The root is canonicalized when it can be, so a symlinked or relative launch
/// path names the same entry as the real directory. A root that cannot be
/// canonicalized is used as given rather than skipped: refusing to record a
/// decision would make the prompt reappear forever.
pub fn project_key(root: &Path) -> String {
    std::fs::canonicalize(root)
        .unwrap_or_else(|_| root.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Whether `root` is trusted for the observed configuration snapshot.
pub fn state(
    paths: &StatePaths,
    root: &Path,
    config: Option<&str>,
) -> Result<TrustState, TrustError> {
    let file = read(&path(paths))?;
    let key = project_key(root);

    let Some(entry) = file.projects.get(&key) else {
        return Ok(TrustState::Absent);
    };

    match (&entry.config_sha256, config) {
        (None, None) => Ok(TrustState::Trusted),
        (Some(recorded), Some(current)) if recorded == current => Ok(TrustState::Trusted),
        // A file appeared, disappeared, or changed content since the decision.
        _ => Ok(TrustState::Changed),
    }
}

/// Record a decision for `root` against the approved configuration snapshot.
pub fn record(
    paths: &StatePaths,
    root: &Path,
    config: Option<&str>,
    now: u64,
) -> Result<(), TrustError> {
    let path = path(paths);
    let _lock = lock(&path)?;
    let mut file = read(&path)?;

    file.version = TRUST_VERSION;
    file.projects.insert(
        project_key(root),
        TrustEntry {
            trusted_at: now,
            config_sha256: config.map(str::to_owned),
        },
    );

    write(&path, &file)
}

/// Forget a decision, returning whether one was recorded.
pub fn revoke(paths: &StatePaths, root: &Path) -> Result<bool, TrustError> {
    let path = path(paths);
    let _lock = lock(&path)?;
    let mut file = read(&path)?;
    let removed = file.projects.remove(&project_key(root)).is_some();

    if removed {
        write(&path, &file)?;
    }

    Ok(removed)
}

/// Every recorded project, in path order.
pub fn list(paths: &StatePaths) -> Result<BTreeMap<String, TrustEntry>, TrustError> {
    Ok(read(&path(paths))?.projects)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::TempDir;

    use super::{
        ProjectTrust, TrustError, TrustState, list, path, project_key, record, revoke, state,
    };
    use crate::state::StatePaths;

    fn paths() -> (TempDir, StatePaths) {
        let dir = TempDir::new().expect("temp dir");
        let paths = StatePaths::discover(&crate::config::EnvSource::Map(
            std::collections::BTreeMap::from([(
                "XDG_STATE_HOME".to_owned(),
                dir.path().display().to_string(),
            )]),
        ))
        .expect("state paths");

        (dir, paths)
    }

    #[test]
    fn a_project_with_no_decision_is_absent() {
        let (_dir, paths) = paths();

        assert_eq!(
            state(&paths, Path::new("/work/repo"), Some("abc")).expect("state"),
            TrustState::Absent
        );
        assert!(!TrustState::Absent.is_trusted());
    }

    #[test]
    fn a_recorded_decision_is_reused_while_the_configuration_is_unchanged() {
        let (_dir, paths) = paths();

        record(&paths, Path::new("/work/repo"), Some("abc"), 1_700_000_000).expect("record");

        assert_eq!(
            state(&paths, Path::new("/work/repo"), Some("abc")).expect("state"),
            TrustState::Trusted
        );
        assert!(TrustState::Trusted.is_trusted());
    }

    #[test]
    fn changing_the_configuration_asks_again() {
        let (_dir, paths) = paths();

        record(&paths, Path::new("/work/repo"), Some("abc"), 1_700_000_000).expect("record");

        // Different content, a file that appeared, and a file that vanished all
        // mean the decision was made about something else.
        for current in [Some("def"), None] {
            assert_eq!(
                state(&paths, Path::new("/work/repo"), current).expect("state"),
                TrustState::Changed,
                "{current:?}"
            );
        }

        record(&paths, Path::new("/work/repo"), None, 1_700_000_001).expect("record");

        assert_eq!(
            state(&paths, Path::new("/work/repo"), Some("abc")).expect("state"),
            TrustState::Changed
        );
        assert_eq!(
            state(&paths, Path::new("/work/repo"), None).expect("state"),
            TrustState::Trusted
        );
    }

    #[test]
    fn trust_does_not_extend_to_a_sibling_with_a_shared_prefix() {
        let (_dir, paths) = paths();

        record(&paths, Path::new("/work/repo"), Some("abc"), 1).expect("record");

        assert_eq!(
            state(&paths, Path::new("/work/repo-other"), Some("abc")).expect("state"),
            TrustState::Absent
        );
        assert_eq!(
            state(&paths, Path::new("/work/repo/nested"), Some("abc")).expect("state"),
            TrustState::Absent
        );
    }

    #[test]
    fn revoking_removes_only_that_project() {
        let (_dir, paths) = paths();

        record(&paths, Path::new("/work/one"), None, 1).expect("record");
        record(&paths, Path::new("/work/two"), None, 2).expect("record");

        assert!(revoke(&paths, Path::new("/work/one")).expect("revoke"));
        assert!(!revoke(&paths, Path::new("/work/one")).expect("revoke twice"));

        let listed = list(&paths).expect("list");

        assert_eq!(listed.len(), 1);
        assert!(listed.contains_key("/work/two"));
    }

    type LockHook = std::cell::Cell<Option<Box<dyn FnOnce()>>>;

    thread_local! {
        pub(super) static BEFORE_LOCK: LockHook = const { std::cell::Cell::new(None) };
        pub(super) static AFTER_LOCK: LockHook = const { std::cell::Cell::new(None) };
    }

    #[test]
    fn a_queued_trust_update_preserves_a_concurrent_revocation() {
        use std::sync::mpsc;
        use std::time::Duration;

        const WAIT: Duration = Duration::from_secs(5);
        let (_dir, paths) = paths();
        let first = Path::new("/work/first");
        let second = Path::new("/work/second");
        record(&paths, first, Some("first"), 1).unwrap();

        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (revoked_tx, revoked_rx) = mpsc::channel();
        let revoker = std::thread::spawn({
            let paths = paths.clone();
            move || {
                AFTER_LOCK.set(Some(Box::new(move || {
                    locked_tx.send(()).unwrap();
                    release_rx.recv_timeout(WAIT).expect("release revocation");
                })));
                revoked_tx.send(revoke(&paths, first)).unwrap();
            }
        });
        locked_rx.recv_timeout(WAIT).expect("revocation holds lock");

        let (queued_tx, queued_rx) = mpsc::channel();
        let (recorded_tx, recorded_rx) = mpsc::channel();
        let recorder = std::thread::spawn({
            let paths = paths.clone();
            move || {
                BEFORE_LOCK.set(Some(Box::new(move || queued_tx.send(()).unwrap())));
                recorded_tx
                    .send(record(&paths, second, Some("second"), 2))
                    .unwrap();
            }
        });
        // The recorder reached the lock boundary while revoke holds it. If
        // record read before locking, its document still includes `first`.
        queued_rx.recv_timeout(WAIT).expect("record reached lock");
        release_tx.send(()).unwrap();
        assert!(
            revoked_rx
                .recv_timeout(WAIT)
                .expect("revocation finished")
                .unwrap()
        );
        recorded_rx
            .recv_timeout(WAIT)
            .expect("record finished")
            .unwrap();
        revoker.join().unwrap();
        recorder.join().unwrap();

        assert_eq!(
            state(&paths, first, Some("first")).unwrap(),
            TrustState::Absent
        );
        assert_eq!(
            state(&paths, second, Some("second")).unwrap(),
            TrustState::Trusted
        );
    }

    #[test]
    fn files_are_private_and_publication_leaves_a_stale_temporary_alone() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, paths) = paths();
        let file = path(&paths);
        let stale = file.with_extension("json.tmp");
        let lock = file.with_extension("lock");
        std::fs::create_dir_all(&paths.root).unwrap();
        std::fs::write(&stale, b"stale payload").unwrap();
        std::fs::write(&lock, b"").unwrap();
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).unwrap();

        record(&paths, Path::new("/work/repo"), None, 1).expect("record");

        assert_eq!(std::fs::read(stale).unwrap(), b"stale payload");
        assert_eq!(std::fs::read_dir(&paths.root).unwrap().count(), 3);
        for path in [&file, &lock] {
            let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{}: {mode:o}", path.display());
        }

        let parent = file.parent().expect("parent");
        let parent_mode = std::fs::metadata(parent)
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;

        assert_eq!(parent_mode, 0o700, "{parent_mode:o}");
    }

    #[test]
    fn malformed_data_is_reported_and_not_overwritten() {
        let (_dir, paths) = paths();
        let project = Path::new("/work/repo");
        let bytes = b"{ not json";

        std::fs::create_dir_all(&paths.root).expect("state dir");
        std::fs::write(path(&paths), bytes).expect("write");

        for error in [
            state(&paths, project, None).expect_err("malformed"),
            record(&paths, project, None, 1).expect_err("malformed"),
            revoke(&paths, project).expect_err("malformed"),
        ] {
            assert!(matches!(error, TrustError::Malformed { .. }), "{error:?}");
            assert!(error.to_string().contains("trust.json"), "{error}");
        }
        assert_eq!(std::fs::read(path(&paths)).unwrap(), bytes);
    }

    #[test]
    fn a_canonical_root_and_its_symlink_share_one_entry() {
        let (dir, paths) = paths();
        let real = dir.path().join("real");
        let link = dir.path().join("link");

        std::fs::create_dir_all(&real).expect("real dir");
        std::os::unix::fs::symlink(&real, &link).expect("symlink");

        record(&paths, &real, None, 1).expect("record");

        assert_eq!(
            state(&paths, &link, None).expect("state"),
            TrustState::Trusted
        );
        assert_eq!(project_key(&real), project_key(&link));
    }

    #[test]
    fn the_default_is_restricted() {
        assert_eq!(ProjectTrust::default(), ProjectTrust::Restricted);
        assert!(ProjectTrust::Trusted.is_trusted());
        assert!(!ProjectTrust::Restricted.is_trusted());
    }
}
