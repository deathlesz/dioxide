//! The TUI's remembered model selection.
//!
//! `$XDG_STATE_HOME/dx/last_model.json` stores the canonical `route:model-id`
//! pin of the last successfully applied selection. Only the terminal interface
//! reads or writes it: headless runs still require an explicit or configured
//! model. The document is versioned JSON, written owner-only and atomically
//! through the private-state primitives.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::model_select::ModelPin;
use crate::private_state;
use crate::providers::Route;
use crate::state::StatePaths;

/// File name inside the dx state directory.
pub(crate) const FILE_NAME: &str = "last_model.json";

const VERSION: u32 = 1;
const MAX_BYTES: usize = 4 * 1024;

#[derive(Debug, Serialize, Deserialize)]
struct LastModelFile {
    version: u32,
    model: String,
}

/// The remembered-model document inside the dx state directory.
pub(crate) fn path(paths: &StatePaths) -> PathBuf {
    paths.root.join(FILE_NAME)
}

/// Parse a remembered-model document, or `None` when it is malformed, a
/// different version, or not a canonical pin.
///
/// A malformed file is ignored rather than reported: the TUI simply starts
/// model-less and the next applied selection overwrites it.
fn parse(bytes: &[u8]) -> Option<ModelPin> {
    let file: LastModelFile = serde_json::from_slice(bytes).ok()?;

    if file.version != VERSION {
        return None;
    }

    ModelPin::parse(&file.model).ok()
}

/// Read the remembered model from disk, ignoring a missing or malformed file.
pub(crate) fn load(paths: &StatePaths) -> Option<ModelPin> {
    let bytes = read_document(&path(paths)).ok().flatten()?;

    parse(&bytes)
}

/// The remembered model when one is stored and its route is authenticated.
///
/// An unauthenticated remembered route is ignored: the TUI starts model-less
/// and never auto-picks across routes.
pub(crate) fn load_authenticated(
    paths: &StatePaths,
    auth: &crate::AuthSources,
) -> Option<ModelPin> {
    let pin = load(paths)?;

    route_authenticated(auth, pin.route).then_some(pin)
}

/// Whether one route's credential is currently configured, by the source table
/// a frontend already resolved.
pub(crate) fn route_authenticated(auth: &crate::AuthSources, route: Route) -> bool {
    let source = match route {
        Route::OpenRouter => auth.openrouter,
        Route::OpencodeGo => auth.opencode_go,
        Route::ChatGpt => auth.chatgpt,
        Route::Litellm => auth.litellm,
    };

    source != crate::auth::AuthSource::Missing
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

/// Write the remembered model atomically, owner-only.
pub(crate) fn remember(paths: &StatePaths, pin: &ModelPin) -> std::io::Result<()> {
    let payload = serde_json::to_vec_pretty(&LastModelFile {
        version: VERSION,
        model: pin.to_string(),
    })
    .map_err(std::io::Error::other)?;

    private_state::publish(&path(paths), &payload)
}

/// Write the remembered model from a blocking worker, reporting failures as a
/// warning string a runtime actor can publish without failing the selection.
pub(crate) async fn remember_async(paths: StatePaths, pin: ModelPin) -> Result<(), String> {
    tokio::task::spawn_blocking(move || remember(&paths, &pin))
        .await
        .map_err(|error| format!("cannot remember the selected model: {error}"))?
        .map_err(|error| format!("cannot remember the selected model: {error}"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::{load, parse, path, remember};
    use crate::config::EnvSource;
    use crate::model_select::ModelPin;
    use crate::state::StatePaths;

    fn paths(dir: &tempfile::TempDir) -> StatePaths {
        StatePaths::discover(&EnvSource::Map(std::collections::BTreeMap::from([(
            "XDG_STATE_HOME".to_owned(),
            dir.path().display().to_string(),
        )])))
        .expect("state paths")
    }

    #[test]
    fn a_remembered_model_round_trips_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let pin = ModelPin::parse("litellm:vendor/model").unwrap();

        remember(&paths, &pin).expect("remember");

        assert_eq!(load(&paths), Some(pin));
        let file = path(&paths);
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&paths.root).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn malformed_or_wrong_version_files_are_ignored() {
        for body in [
            "not json",
            r#"{"version":2,"model":"openrouter:vendor/model"}"#,
            r#"{"version":1,"model":"openai:vendor/model"}"#,
            r#"{"version":1,"model":"bare"}"#,
            r#"{"version":1}"#,
        ] {
            assert_eq!(parse(body.as_bytes()), None, "{body}");
        }
    }

    #[test]
    fn a_selection_that_is_not_canonical_is_never_stored() {
        let pin = ModelPin::parse("opencode-go:vendor/model").unwrap();
        let json = serde_json::to_string(&super::LastModelFile {
            version: super::VERSION,
            model: pin.to_string(),
        })
        .unwrap();
        let parsed = parse(json.as_bytes()).expect("canonical pin");

        assert_eq!(parsed, pin);
        assert_eq!(parsed.to_string(), "opencode-go:vendor/model");
    }
}
