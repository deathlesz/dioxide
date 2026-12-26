//! Neutral credential state and credential-file operations.

use super::subscriptions::{AuthKind, AuthSnapshot};
use crate::providers::Route;

/// The neutral credential state for a runtime watcher, including the
/// effective LiteLLM gateway the session is routed to.
pub(super) fn snapshot(
    sources: &crate::AuthSources,
    litellm_endpoint: String,
    litellm_endpoint_from_env: bool,
    litellm_saved_url: Option<String>,
) -> AuthSnapshot {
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
        litellm: kind(sources.litellm),
        litellm_endpoint: Some(litellm_endpoint),
        litellm_endpoint_from_env,
        litellm_saved_url,
    }
}

/// The environment override for one provider, which always wins over a stored
/// key.
pub(super) fn environment_key(provider: &str) -> Option<Secret> {
    crate::auth::environment_credential(provider).map(|(_, key)| key)
}

/// Store one provider's validated key and return the key that is active.
pub(super) fn save_api_key(
    paths: &crate::state::StatePaths,
    provider: &str,
    key: Secret,
) -> Result<Option<Secret>, String> {
    let validated = crate::auth::validate_api_key(key.expose()).map_err(|e| e.to_string())?;
    crate::auth::save(&crate::auth::path(paths), provider, validated).map_err(|e| e.to_string())?;

    Ok(Some(
        environment_key(provider).unwrap_or_else(|| Secret::new(validated)),
    ))
}

/// Store the LiteLLM key and, when given, its normalized gateway URL.
///
/// Returns the effective credentials built from the committed document under
/// the same lock: the active key (environment wins), the effective URL to
/// install on the live routing provider, and the saved URL from that write.
pub(super) fn save_litellm_key(
    paths: &crate::state::StatePaths,
    key: Secret,
    url: Option<String>,
    env_url: Option<&str>,
    fallback_url: &str,
) -> Result<crate::auth::LiteLlmCredentials, String> {
    let key = crate::auth::validate_api_key(key.expose()).map_err(|e| e.to_string())?;
    let env_key = environment_key(crate::auth::LITELLM);

    crate::auth::save_litellm_credentials(
        paths,
        key,
        url.as_deref(),
        env_key.as_ref().map(Secret::expose),
        env_url,
        fallback_url,
    )
}

/// Remove the LiteLLM key and saved URL, returning the still-active key (only
/// the environment override) and the endpoint left in force.
pub(super) async fn remove_litellm_key(
    paths: &crate::state::StatePaths,
    env_url: Option<&str>,
    fallback_url: &str,
) -> Result<crate::auth::LiteLlmCredentials, String> {
    let env_key = environment_key(crate::auth::LITELLM);

    crate::auth::remove_litellm_credentials_async(
        paths,
        env_key.as_ref().map(Secret::expose),
        env_url,
        fallback_url,
    )
    .await
}

/// Remove one provider's stored key and return the environment override, if any.
pub(super) async fn remove_api_key(
    paths: &crate::state::StatePaths,
    route: Route,
) -> Result<Option<Secret>, String> {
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
