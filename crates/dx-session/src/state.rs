//! XDG state directories for sessions, attachments, and the usage ledger.

use std::path::PathBuf;

use crate::config::EnvSource;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatePaths {
    pub root: PathBuf,
    pub sessions: PathBuf,
    pub usage: PathBuf,
}

#[derive(Debug, thiserror::Error)]
#[error("cannot locate a state directory; set XDG_STATE_HOME or HOME to an absolute path")]
pub struct StatePathError;

impl StatePaths {
    pub fn discover(env: &EnvSource) -> Result<Self, StatePathError> {
        let root = env
            .xdg_home("XDG_STATE_HOME", ".local/state")
            .ok_or(StatePathError)?
            .join("dx");

        Ok(Self {
            sessions: root.join("sessions"),
            usage: root.join("usage"),
            root,
        })
    }

    pub fn session_dir(&self, id: &str) -> PathBuf {
        self.sessions.join(id)
    }

    pub fn journal_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("journal.jsonl")
    }

    pub fn attachment_dir(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("attachments")
    }

    pub fn metrics_path(&self, id: &str) -> PathBuf {
        self.session_dir(id).join("metrics.v1.jsonl")
    }

    pub fn usage_ledger(&self) -> PathBuf {
        self.usage.join("ledger.jsonl")
    }

    pub fn usage_lock(&self) -> PathBuf {
        self.usage.join("lock")
    }
}

/// Wall-clock Unix seconds for local sidecar records and CLI display.
pub fn unix_seconds() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

/// Create a directory with private permissions.
pub fn ensure_private_dir(path: &std::path::Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    set_mode(path, 0o700)
}

/// Create or tighten a private file.
/// Create or tighten a private file.
///
/// Creates the file when it does not exist; tightening the mode of a missing
/// file fails, which would break every caller that creates its file lazily.
pub fn ensure_private_file(path: &std::path::Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }

    if !path.exists() {
        use std::os::unix::fs::OpenOptionsExt;

        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
    }

    set_mode(path, 0o600)
}

pub fn open_private_append(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;

    if let Some(parent) = path.parent() {
        ensure_private_dir(parent)?;
    }

    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .mode(0o600)
        .open(path)?;

    set_mode(path, 0o600)?;

    Ok(file)
}

fn set_mode(path: &std::path::Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{StatePaths, ensure_private_dir};
    use crate::config::EnvSource;

    #[test]
    fn state_paths_require_an_absolute_base() {
        for (xdg, home, expected) in [
            (Some("/state"), Some("/home/user"), Some("/state/dx")),
            (
                Some(""),
                Some("/home/user"),
                Some("/home/user/.local/state/dx"),
            ),
            (
                Some("relative"),
                Some("/home/user"),
                Some("/home/user/.local/state/dx"),
            ),
            (None, Some("/home/user"), Some("/home/user/.local/state/dx")),
            (None, Some("relative"), None),
            (Some("relative"), None, None),
            (None, None, None),
        ] {
            let values: BTreeMap<_, _> = [("XDG_STATE_HOME", xdg), ("HOME", home)]
                .into_iter()
                .filter_map(|(key, value)| Some((key.to_owned(), value?.to_owned())))
                .collect();
            let paths = StatePaths::discover(&EnvSource::Map(values));

            match expected {
                Some(root) => assert_eq!(paths.unwrap().root, std::path::Path::new(root)),
                None => assert!(paths.is_err()),
            }
        }
    }

    #[test]
    fn private_directories_use_owner_only_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let nested = dir.path().join("state");
        ensure_private_dir(&nested).unwrap();

        assert_eq!(
            std::fs::metadata(&nested).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
}
