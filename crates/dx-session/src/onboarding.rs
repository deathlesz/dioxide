//! First-run onboarding state.
//!
//! `$XDG_STATE_HOME/dx/onboarding.json` records whether the user finished or
//! skipped the guided first-run flow. A missing or malformed document means
//! onboarding has not been answered, so an unconfigured launch offers it
//! again. The document is versioned JSON, owner-only and atomically published.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::private_state;
use crate::state::StatePaths;

/// File name inside the dx state directory.
pub(crate) const FILE_NAME: &str = "onboarding.json";

const VERSION: u32 = 1;
const MAX_BYTES: usize = 1024;

/// How the first-run setup was answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OnboardingStatus {
    Skipped,
    Completed,
}

#[derive(Debug, Serialize, Deserialize)]
struct OnboardingFile {
    version: u32,
    status: OnboardingStatus,
}

/// The onboarding document inside the dx state directory.
pub(crate) fn path(paths: &StatePaths) -> PathBuf {
    paths.root.join(FILE_NAME)
}

fn read_document(file: &Path) -> std::io::Result<Option<Vec<u8>>> {
    let metadata = match std::fs::symlink_metadata(file) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };

    if !metadata.is_file() || metadata.len() > MAX_BYTES as u64 {
        return Ok(None);
    }

    let bytes = std::fs::read(file)?;

    Ok((bytes.len() <= MAX_BYTES).then_some(bytes))
}

fn parse(bytes: &[u8]) -> Option<OnboardingStatus> {
    let file: OnboardingFile = serde_json::from_slice(bytes).ok()?;

    (file.version == VERSION).then_some(file.status)
}

/// Read the recorded answer, ignoring a missing or malformed file.
pub fn status(paths: &StatePaths) -> Option<OnboardingStatus> {
    let bytes = read_document(&path(paths)).ok().flatten()?;

    parse(&bytes)
}

/// Write the answer atomically, owner-only.
pub fn record(paths: &StatePaths, status: OnboardingStatus) -> std::io::Result<()> {
    let payload = serde_json::to_vec_pretty(&OnboardingFile {
        version: VERSION,
        status,
    })
    .map_err(std::io::Error::other)?;

    private_state::publish(&path(paths), &payload)
}

/// Record the answer from a blocking worker.
pub async fn record_async(paths: StatePaths, status: OnboardingStatus) -> Result<(), String> {
    tokio::task::spawn_blocking(move || record(&paths, status))
        .await
        .map_err(|error| format!("cannot record onboarding state: {error}"))?
        .map_err(|error| format!("cannot record onboarding state: {error}"))
}

/// Whether a terminal launch should offer guided onboarding.
///
/// A configured credential or model means the installation is already set up.
/// A recorded answer, completed or skipped, stops the automatic offer; the
/// user can reopen onboarding explicitly.
pub fn should_offer(
    paths: &StatePaths,
    model: Option<&str>,
    auth: &crate::AuthSources,
    resumed: bool,
) -> bool {
    !resumed
        && status(paths).is_none()
        && !auth.any_authenticated()
        && model.is_none_or(|model| model.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::{OnboardingStatus, parse, path, record, should_offer, status};
    use crate::config::EnvSource;
    use crate::state::StatePaths;
    use crate::{AuthSources, auth, providers::Route};

    fn paths(dir: &tempfile::TempDir) -> StatePaths {
        StatePaths::discover(&EnvSource::Map(std::collections::BTreeMap::from([(
            "XDG_STATE_HOME".to_owned(),
            dir.path().display().to_string(),
        )])))
        .expect("state paths")
    }

    fn connected(route: Route) -> AuthSources {
        let mut auth = AuthSources::default();
        match route {
            Route::OpenRouter => auth.openrouter = auth::AuthSource::Stored,
            Route::OpencodeGo => auth.opencode_go = auth::AuthSource::Stored,
            Route::ChatGpt => auth.chatgpt = auth::AuthSource::Stored,
            Route::Litellm => auth.litellm = auth::AuthSource::Stored,
        }
        auth
    }

    #[test]
    fn onboarding_offers_only_for_an_unconfigured_unresumed_installation() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);

        assert!(should_offer(&paths, None, &AuthSources::default(), false));
        assert!(should_offer(
            &paths,
            Some("   "),
            &AuthSources::default(),
            false
        ));
        assert!(!should_offer(
            &paths,
            Some("litellm:vendor/model"),
            &AuthSources::default(),
            false
        ));
        for route in Route::ALL {
            assert!(
                !should_offer(&paths, None, &connected(route), false),
                "{route:?} is configured"
            );
        }
        assert!(!should_offer(&paths, None, &AuthSources::default(), true));
    }

    #[test]
    fn a_recorded_answer_suppresses_the_automatic_offer() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);

        for answer in [OnboardingStatus::Skipped, OnboardingStatus::Completed] {
            record(&paths, answer).expect("record");
            assert_eq!(status(&paths), Some(answer));
            assert!(!should_offer(&paths, None, &AuthSources::default(), false));
        }
    }

    #[test]
    fn a_recorded_answer_round_trips_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);

        record(&paths, OnboardingStatus::Completed).expect("record");

        let file = path(&paths);
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&paths.root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(status(&paths), Some(OnboardingStatus::Completed));
    }

    #[test]
    fn malformed_or_wrong_version_files_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        std::fs::create_dir_all(&paths.root).unwrap();

        for body in [
            "not json",
            r#"{"version":2,"status":"skipped"}"#,
            r#"{"version":1,"status":"unknown"}"#,
            r#"{"version":1}"#,
        ] {
            std::fs::write(path(&paths), body).unwrap();
            assert_eq!(parse(body.as_bytes()), None, "{body}");
            assert_eq!(status(&paths), None, "{body}");
            assert!(should_offer(&paths, None, &AuthSources::default(), false));
        }
    }
}
