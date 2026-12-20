//! Neutral credential state and credential-file operations.

use super::subscriptions::{AuthKind, AuthSnapshot};
use crate::providers::Route;

/// The neutral credential state for a runtime watcher.
pub(super) fn snapshot(sources: &crate::AuthSources) -> AuthSnapshot {
    fn kind(source: crate::auth::AuthSource) -> AuthKind {
        match source {
            crate::auth::AuthSource::Environment => AuthKind::Environment,
            crate::auth::AuthSource::Stored => AuthKind::Stored,
            crate::auth::AuthSource::Missing => AuthKind::Missing,
        }
    }

    AuthSnapshot {
        openrouter: kind(sources.openrouter),
        opencode_go: kind(sources.opencode_go),
        chatgpt: kind(sources.chatgpt),
    }
}

/// The environment override for one provider, which always wins over a stored
/// key.
pub(super) fn environment_key(provider: &str) -> Option<String> {
    crate::auth::environment_credential(provider).map(|(_, key)| key)
}

/// Store one provider's validated key and return the key that is active.
pub(super) fn save_api_key(
    paths: &crate::state::StatePaths,
    provider: &str,
    key: Secret,
) -> Result<Option<String>, String> {
    let key = crate::auth::validate_api_key(key.expose()).map_err(|e| e.to_string())?;
    crate::auth::save(&crate::auth::path(paths), provider, key).map_err(|e| e.to_string())?;

    Ok(Some(
        environment_key(provider).unwrap_or_else(|| key.to_owned()),
    ))
}

/// Remove one provider's stored key and return the environment override, if any.
pub(super) async fn remove_api_key(
    paths: &crate::state::StatePaths,
    route: Route,
) -> Result<Option<String>, String> {
    crate::auth::remove_async(&crate::auth::path(paths), route.id())
        .await
        .map_err(|e| e.to_string())?;

    Ok(environment_key(route.id()))
}

/// Remove the ChatGPT subscription credential.
pub(super) async fn logout_chatgpt(paths: &crate::state::StatePaths) -> Result<(), String> {
    crate::chatgpt_auth::logout(&crate::auth::path(paths))
        .await
        .map_err(|e| e.to_string())
}

pub(super) use dx_core::Secret;
