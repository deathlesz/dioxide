//! Local API keys and ChatGPT subscription credentials.
//!
//! `auth.json` lives in the dx state directory, is created owner-only, and is
//! written atomically. The environment variable for a provider always wins over
//! a stored key, and signing in or forgetting one provider leaves the other untouched.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use dx_core::Secret;
use serde::{Deserialize, Serialize};

use crate::AuthSources;
use crate::config::{EnvSource, Settings};
use crate::private_state;
use crate::state::StatePaths;

pub const AUTH_FILE: &str = "auth.json";

/// The provider ids `auth.json` keys its slots by, as routing defines them.
pub use crate::providers::{LITELLM, OPENCODE_GO, OPENROUTER};

const AUTH_VERSION: u32 = 1;

/// Where the active credential came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AuthSource {
    /// The provider's environment variable is set.
    Environment,
    /// The credential is stored in auth.json.
    Stored,
    /// No credential is configured.
    #[default]
    Missing,
}

/// The credential in effect for one provider.
///
/// The key is a [`Secret`], so its `Debug` never reveals it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Auth {
    pub key: Option<Secret>,
    pub source: AuthSource,
}

/// The on-disk document. Deliberately not `Debug`: it holds the raw keys.
///
/// The `version` stays `1` for the later route additions: an older file simply
/// lacks the field and reads as "nothing stored for that provider".
#[derive(Default, Serialize, Deserialize)]
struct AuthFile {
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    openrouter: Option<ProviderAuth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    opencode_go: Option<ProviderAuth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chatgpt: Option<ChatGptRegistration>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    litellm: Option<LitellmAuth>,
}

/// The LiteLLM slot: an API key and an optional remembered gateway URL in the
/// canonical `<root>/v1` form.
#[derive(Clone, Default, Serialize, Deserialize)]
struct LitellmAuth {
    api_key: Secret,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    base_url: Option<String>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct ChatGptRegistration {
    pub host_id: String,
    #[serde(default)]
    operation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<ChatGptGrant>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ChatGptGrant {
    pub client_id: String,
    pub subject: String,
    pub revision: String,
    pub tokens: Option<ChatGptTokens>,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ChatGptTokens {
    pub access_token: Secret,
    pub refresh_token: Secret,
    pub scopes: Vec<String>,
    pub expires_at: u64,
}

pub(crate) fn revision() -> String {
    uuid::Uuid::new_v4().to_string()
}

pub(crate) fn read_chatgpt(path: &Path) -> Result<Option<ChatGptRegistration>, AuthError> {
    Ok(read_document(path)?.and_then(|file| file.chatgpt))
}

#[cfg(test)]
pub(crate) fn begin_chatgpt_login(path: &Path) -> Result<ChatGptRegistration, AuthError> {
    let lock = lock_document(path)?;
    begin_chatgpt_login_locked(path, &lock)
}

pub(crate) fn begin_chatgpt_login_locked(
    path: &Path,
    lock: &DocumentLock,
) -> Result<ChatGptRegistration, AuthError> {
    update_chatgpt_locked(path, lock, |registration| {
        if registration.host_id.is_empty() {
            registration.host_id = format!("urn:uuid:{}", revision());
        }
        registration.operation = revision();
        Ok(registration.clone())
    })
}

#[cfg(test)]
pub(crate) fn finish_chatgpt_login(
    path: &Path,
    pending: &ChatGptRegistration,
    grant: ChatGptGrant,
) -> Result<(), AuthError> {
    let lock = lock_document(path)?;
    finish_chatgpt_login_locked(path, pending, grant, &lock)
}

pub(crate) fn finish_chatgpt_login_locked(
    path: &Path,
    pending: &ChatGptRegistration,
    grant: ChatGptGrant,
    lock: &DocumentLock,
) -> Result<(), AuthError> {
    update_chatgpt_locked(path, lock, |registration| {
        if registration.operation != pending.operation || registration.host_id != pending.host_id {
            return Err(AuthError::Superseded);
        }
        registration.grant = Some(grant);
        registration.operation = revision();
        Ok(())
    })
}

#[cfg(test)]
pub(crate) fn logout_chatgpt(path: &Path) -> Result<(), AuthError> {
    let lock = lock_document(path)?;
    logout_chatgpt_locked(path, &lock)
}

pub(crate) fn logout_chatgpt_locked(path: &Path, lock: &DocumentLock) -> Result<(), AuthError> {
    update_chatgpt_locked(path, lock, |registration| {
        registration.operation = revision();
        registration.grant = None;
        Ok(())
    })
}

fn update_chatgpt_locked<T>(
    path: &Path,
    _lock: &DocumentLock,
    update: impl FnOnce(&mut ChatGptRegistration) -> Result<T, AuthError>,
) -> Result<T, AuthError> {
    let mut file = read_document(path)?.unwrap_or_default();
    file.version = AUTH_VERSION;
    let result = update(
        file.chatgpt
            .get_or_insert_with(ChatGptRegistration::default),
    )?;
    write_document(path, &file)?;
    Ok(result)
}

pub(crate) fn write_chatgpt_locked(
    path: &Path,
    registration: ChatGptRegistration,
    _lock: &DocumentLock,
) -> Result<(), AuthError> {
    let mut file = read_document(path)?.unwrap_or_default();
    file.version = AUTH_VERSION;
    file.chatgpt = Some(registration);
    write_document(path, &file)
}

/// Replace the credentials file owner-only and atomically: a reader sees either
/// the old document or the new one and never a half-written key, so `/logout`
/// cannot leave an unparseable file behind if the process dies mid-write.
///
/// The serialized document holds raw keys, so it is wiped after the write.
fn write_document(path: &Path, file: &AuthFile) -> Result<(), AuthError> {
    let payload = serde_json::to_vec_pretty(file).map_err(|_| AuthError::Write {
        path: path.to_owned(),
        source: std::io::Error::other("cannot serialize credentials"),
    })?;
    let payload = zeroize::Zeroizing::new(payload);

    private_state::publish(path, &payload).map_err(|source| AuthError::Write {
        path: path.to_owned(),
        source,
    })
}

#[derive(Serialize, Deserialize)]
struct ProviderAuth {
    api_key: Secret,
}

impl AuthFile {
    fn slot(&mut self, provider: &str) -> Option<&mut Option<ProviderAuth>> {
        match normalize(provider)? {
            OPENROUTER => Some(&mut self.openrouter),
            OPENCODE_GO => Some(&mut self.opencode_go),
            _ => None,
        }
    }

    fn stored(&self, provider: &str) -> Option<&ProviderAuth> {
        match normalize(provider)? {
            OPENROUTER => self.openrouter.as_ref(),
            OPENCODE_GO => self.opencode_go.as_ref(),
            _ => None,
        }
    }

    fn litellm_key(&self) -> Option<Secret> {
        self.litellm
            .as_ref()
            .map(|slot| slot.api_key.clone())
            .filter(|key| !key.expose().trim().is_empty())
    }
}

/// The LiteLLM credential state stored in one `auth.json` document, as read
/// under a single read or returned from under the write lock.
///
/// `base_url` is the canonical `<root>/v1` form when present. The key is a
/// [`Secret`], so its derived `Debug` never reveals it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiteLlmStored {
    pub key: Option<Secret>,
    pub base_url: Option<String>,
}

/// The effective LiteLLM key and endpoint resolved together from one
/// `auth.json` read: the key and the saved URL always come from the same
/// document revision. The key is a [`Secret`], so its derived `Debug` never
/// reveals it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LiteLlmCredentials {
    /// The active key: a non-empty environment key beats a stored key.
    pub key: Option<Secret>,
    pub key_source: AuthSource,
    /// The canonical effective `<root>/v1` endpoint:
    /// `LITELLM_BASE_URL` > saved URL > fallback.
    pub url: String,
    /// Whether `LITELLM_BASE_URL` supplied `url`.
    pub url_from_env: bool,
    /// The canonical URL saved in `auth.json` (whether or not it is in effect).
    pub stored_url: Option<String>,
}

impl LiteLlmStored {
    /// Whether the stored key is non-empty after trimming.
    fn key(&self) -> Option<&str> {
        self.key
            .as_ref()
            .map(Secret::expose)
            .filter(|key| !key.trim().is_empty())
    }
}

/// Apply environment overrides and the config fallback to one stored snapshot.
///
/// This is pure so the same precedence applies to the startup read, the save
/// result, and the post-logout state without touching the document again.
pub fn effective_litellm_credentials(
    stored: LiteLlmStored,
    env_key: Option<&str>,
    env_url: Option<&str>,
    fallback_url: &str,
) -> Result<LiteLlmCredentials, String> {
    let env_key = env_key.filter(|key| !key.trim().is_empty());
    let (key, key_source) = match (env_key, stored.key()) {
        (Some(key), _) => (Some(Secret::new(key)), AuthSource::Environment),
        (None, Some(_)) => (stored.key.clone(), AuthSource::Stored),
        (None, None) => (None, AuthSource::Missing),
    };
    let env_url = env_url.map(str::trim).filter(|url| !url.is_empty());
    let saved = stored
        .base_url
        .map(|url| url.trim().to_owned())
        .filter(|url| !url.is_empty());
    let (url, url_from_env) = match (env_url, saved.as_deref()) {
        (Some(env_url), _) => (
            dx_litellm::url::LiteLlmUrl::parse(env_url)
                .map(|url| url.canonical())
                .map_err(|error| format!("LITELLM_BASE_URL: {error}"))?,
            true,
        ),
        (None, Some(saved)) => (
            dx_litellm::url::LiteLlmUrl::parse(saved)
                .map(|url| url.canonical())
                .map_err(|error| {
                    format!(
                        "invalid saved LiteLLM URL in auth.json: {error}; re-save it with `dx \
                         login litellm --url <URL>`"
                    )
                })?,
            false,
        ),
        (None, None) => (fallback_url.to_owned(), false),
    };

    Ok(LiteLlmCredentials {
        key,
        key_source,
        url,
        url_from_env,
        stored_url: saved,
    })
}

/// Resolve the LiteLLM key and endpoint from one consistent `auth.json` read.
///
/// Precedence: `LITELLM_API_KEY` > stored key, and `LITELLM_BASE_URL` > saved
/// URL > `fallback_url`. Invalid URLs are reported without echoing the input
/// (a saved URL may carry credentials in userinfo or a query string).
pub fn resolve_litellm_credentials(
    paths: &StatePaths,
    env_key: Option<&str>,
    env_url: Option<&str>,
    fallback_url: &str,
) -> Result<LiteLlmCredentials, String> {
    let stored = stored_litellm(&path(paths)).map_err(|error| error.to_string())?;

    effective_litellm_credentials(stored, env_key, env_url, fallback_url)
}

/// Read the whole LiteLLM slot from one document read, canonicalizing its URL.
fn stored_litellm(file: &Path) -> Result<LiteLlmStored, AuthError> {
    stored_litellm_from(file, read_document(file)?.as_ref())
}

/// Read the committed LiteLLM slot (key and optional canonical URL) so a caller
/// can restore it when a later step of the same update fails.
pub fn stored_litellm_slot(path: &Path) -> Result<LiteLlmStored, AuthError> {
    stored_litellm(path)
}

/// Write the LiteLLM slot back exactly as `stored` describes, replacing whatever
/// is on disk.
///
/// Used to roll back a live update whose endpoint installation failed after the
/// credential was saved, so `auth.json` and the running session never disagree.
pub fn restore_litellm(path: &Path, stored: &LiteLlmStored) -> Result<(), AuthError> {
    let _lock = lock_document(path)?;
    let mut file = read_document(path)?.unwrap_or_default();

    file.version = AUTH_VERSION;
    file.litellm = stored.key.as_ref().map(|key| LitellmAuth {
        api_key: key.clone(),
        base_url: stored.base_url.clone(),
    });

    write_document(path, &file)
}

fn stored_litellm_from(
    file: &Path,
    document: Option<&AuthFile>,
) -> Result<LiteLlmStored, AuthError> {
    let Some(slot) = document.and_then(|file| file.litellm.as_ref()) else {
        return Ok(LiteLlmStored::default());
    };
    let key = Some(slot.api_key.clone()).filter(|key| !key.expose().trim().is_empty());
    let base_url = match slot.base_url.as_deref().map(str::trim) {
        Some(raw) if !raw.is_empty() => Some(
            dx_litellm::url::LiteLlmUrl::parse(raw)
                .map(|url| url.canonical())
                .map_err(|error| {
                    // The rejected URL is never echoed: it may carry
                    // credentials in userinfo or a query string.
                    AuthError::InvalidUrl(format!(
                        "invalid saved LiteLLM URL in {}: {error}; re-save it with `dx login \
                         litellm --url <URL>`",
                        file.display()
                    ))
                })?,
        ),
        _ => None,
    };

    Ok(LiteLlmStored { key, base_url })
}

/// Read the stored LiteLLM gateway URL, if one was saved by `/login` or
/// `dx login litellm --url`.
pub fn stored_litellm_base_url(path: &Path) -> Result<Option<String>, AuthError> {
    Ok(stored_litellm(path)?.base_url)
}

/// Resolve the LiteLLM endpoint after `config::resolve`: the saved `auth.json`
/// URL wins over the resolved config-or-default fallback, and both are
/// validated into canonical `<root>/v1` form.
///
/// An invalid saved URL is reported rather than skipped, so a user can repair
/// it with `dx login litellm --url <URL>` instead of silently talking to
/// another endpoint. The rejected URL is never echoed: it may carry
/// credentials in userinfo or a query string.
pub fn resolve_litellm_base_url(paths: &StatePaths, fallback: &str) -> Result<String, String> {
    resolve_litellm_credentials(paths, None, None, fallback).map(|credentials| credentials.url)
}

/// Canonicalize a provider name for credential storage, or `None` when it names
/// no route `auth.json` holds a key for.
///
/// The name table lives in [`crate::model_select`]: trimming, case folding, and
/// the accepted aliases are decided there, and the subscription route is left
/// out because it signs in instead of storing a key.
pub fn normalize(provider: &str) -> Option<&'static str> {
    crate::model_select::credential_route(provider).map(crate::providers::Route::id)
}

/// The environment variables that override a stored key, in precedence order.
pub fn environment_variables(provider: &str) -> Option<&'static [&'static str]> {
    match normalize(provider)? {
        OPENROUTER => Some(&["OPENROUTER_API_KEY"]),
        OPENCODE_GO => Some(&["OPENCODE_GO_API_KEY"]),
        LITELLM => Some(&["LITELLM_API_KEY"]),
        _ => None,
    }
}

/// Whether a variable is reserved from MCP servers because a provider
/// credential or private account id can come from it.
///
/// MCP `pass_env` may not name any of these: a server gets its own credentials,
/// not the ones dx authenticates with.
pub fn is_reserved_credential_variable(variable: &str) -> bool {
    dx_core::is_credential_variable(variable)
}

/// The provider's environment credential in force, with the name it came from.
pub fn environment_credential(provider: &str) -> Option<(&'static str, Secret)> {
    environment_variables(provider)?
        .iter()
        .find_map(|variable| {
            std::env::var(variable)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map(|value| (*variable, Secret::new(value)))
        })
}

/// Whether a provider name is one `auth.json` holds a key for.
pub fn is_known_provider(provider: &str) -> bool {
    normalize(provider).is_some()
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error(
        "{path} is not a readable credentials file ({source}); delete it and sign in again with \
         `dx login <provider>` or `/login`"
    )]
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

    #[error("ChatGPT sign-in was superseded by another login or logout")]
    Superseded,

    #[error("unknown provider `{0}`; use openrouter, opencode-go, chatgpt, or litellm")]
    UnknownProvider(String),

    #[error("invalid LiteLLM URL: {0}")]
    InvalidUrl(String),

    #[error("cannot read the API key from the terminal")]
    Terminal,

    #[error("API key entry cancelled")]
    Cancelled,

    #[error("Enter a non-empty API key on one line")]
    InvalidKey,

    #[error("API key is longer than {MAX_API_KEY_LEN} characters")]
    KeyTooLong,
}

/// The longest key entry accepts, so a login that is fed a stream rather than a
/// typed line cannot grow unbounded.
pub const MAX_API_KEY_LEN: usize = 4096;

/// The credentials file inside the dx state directory.
pub fn path(paths: &StatePaths) -> PathBuf {
    paths.root.join(AUTH_FILE)
}

/// Trim and accept one API key, or reject what cannot travel on one line.
///
/// The dashboard and the command line share this check, so a pasted multi-line
/// value fails at entry instead of inside a request builder later.
pub fn validate_api_key(key: &str) -> Result<&str, AuthError> {
    let key = key.trim();

    if key.is_empty() || key.chars().any(char::is_control) {
        return Err(AuthError::InvalidKey);
    }

    if key.len() > MAX_API_KEY_LEN {
        return Err(AuthError::KeyTooLong);
    }

    Ok(key)
}

/// Resolve the credential in effect for one provider: the environment wins over
/// a stored key.
pub fn resolve(
    paths: &StatePaths,
    provider: &str,
    environment: Option<&str>,
) -> Result<Auth, AuthError> {
    if !is_known_provider(provider) {
        return Err(AuthError::UnknownProvider(provider.trim().to_owned()));
    }
    if let Some(key) = environment.filter(|key| !key.trim().is_empty()) {
        return Ok(Auth {
            key: Some(Secret::new(key)),
            source: AuthSource::Environment,
        });
    }

    match stored_key(&path(paths), provider)? {
        Some(key) => Ok(Auth {
            key: Some(key),
            source: AuthSource::Stored,
        }),
        None => Ok(Auth {
            key: None,
            source: AuthSource::Missing,
        }),
    }
}

/// Read the stored key for one provider, if any.
pub fn stored_key(path: &Path, provider: &str) -> Result<Option<Secret>, AuthError> {
    let normalized = normalize(provider)
        .ok_or_else(|| AuthError::UnknownProvider(provider.trim().to_owned()))?;
    let file = read_document(path)?;
    let Some(file) = file else {
        return Ok(None);
    };

    if normalized == LITELLM {
        return Ok(file.litellm_key());
    }

    Ok(file
        .stored(normalized)
        .map(|stored| stored.api_key.clone())
        .filter(|key| !key.expose().trim().is_empty()))
}

/// Read and validate the document, or `None` when the file does not exist.
fn read_document(path: &Path) -> Result<Option<AuthFile>, AuthError> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => zeroize::Zeroizing::new(bytes),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(AuthError::Read {
                path: path.to_owned(),
                source: error,
            });
        }
    };
    let file: AuthFile = serde_json::from_slice(&bytes).map_err(|error| AuthError::Malformed {
        path: path.to_owned(),
        source: format!(
            "invalid JSON document at line {}, column {}",
            error.line(),
            error.column()
        )
        .into(),
    })?;

    if file.version != AUTH_VERSION {
        return Err(AuthError::Malformed {
            path: path.to_owned(),
            source: format!(
                "unsupported credentials version {} (expected {AUTH_VERSION})",
                file.version
            )
            .into(),
        });
    }

    Ok(Some(file))
}

/// Save one provider's key owner-only and atomically, leaving the others intact.
pub fn save(path: &Path, provider: &str, api_key: &str) -> Result<(), AuthError> {
    let _lock = lock_document(path)?;
    let mut file = read_document(path)?.unwrap_or_default();

    file.version = AUTH_VERSION;

    if normalize(provider) == Some(LITELLM) {
        let existing_url = file.litellm.take().and_then(|slot| slot.base_url);
        file.litellm = Some(LitellmAuth {
            api_key: Secret::new(api_key),
            base_url: existing_url,
        });

        return write_document(path, &file);
    }

    let Some(slot) = file.slot(provider) else {
        return Err(AuthError::UnknownProvider(provider.trim().to_owned()));
    };

    *slot = Some(ProviderAuth {
        api_key: Secret::new(api_key),
    });

    write_document(path, &file)
}

/// Save the LiteLLM key and, when given, its normalized gateway URL.
///
/// A `None` URL keeps whatever URL is already stored (or stores nothing when
/// none is), matching a blank answer at the URL prompt. A `Some` URL is
/// validated and stored in canonical `<root>/v1` form beside the key. Returns
/// the committed key and URL from under the same document lock, so a caller
/// never has to re-read the file to learn what was written.
pub fn save_litellm(
    path: &Path,
    api_key: &str,
    base_url: Option<&str>,
) -> Result<LiteLlmStored, AuthError> {
    let normalized = match base_url {
        Some(raw) if !raw.trim().is_empty() => Some(
            dx_litellm::url::LiteLlmUrl::parse(raw)
                .map(|url| url.canonical())
                .map_err(|error| AuthError::InvalidUrl(error.to_string()))?,
        ),
        _ => None,
    };
    let _lock = lock_document(path)?;
    let mut file = read_document(path)?.unwrap_or_default();

    file.version = AUTH_VERSION;

    let existing_url = file.litellm.take().and_then(|slot| slot.base_url);
    let committed_url = normalized.or(existing_url);
    file.litellm = Some(LitellmAuth {
        api_key: Secret::new(api_key),
        base_url: committed_url,
    });
    let committed = stored_litellm_from(path, Some(&file))?;

    write_document(path, &file)?;

    Ok(committed)
}

/// Save the LiteLLM key and optional gateway URL under one lock and return the
/// effective credentials built from the committed document and the environment.
pub fn save_litellm_credentials(
    paths: &StatePaths,
    api_key: &str,
    base_url: Option<&str>,
    env_key: Option<&str>,
    env_url: Option<&str>,
    fallback_url: &str,
) -> Result<LiteLlmCredentials, String> {
    let committed = save_litellm(&path(paths), api_key, base_url).map_err(|e| e.to_string())?;

    effective_litellm_credentials(committed, env_key, env_url, fallback_url)
}

/// Remove the LiteLLM key and saved URL under the document lock and return the
/// effective credentials that remain (only environment overrides and the
/// config-or-default fallback).
pub fn remove_litellm_credentials(
    paths: &StatePaths,
    env_key: Option<&str>,
    env_url: Option<&str>,
    fallback_url: &str,
) -> Result<LiteLlmCredentials, String> {
    let file = path(paths);
    let lock = lock_document(&file).map_err(|e| e.to_string())?;
    remove_locked(&file, LITELLM, &lock).map_err(|e| e.to_string())?;
    drop(lock);

    effective_litellm_credentials(LiteLlmStored::default(), env_key, env_url, fallback_url)
}

/// Remove the LiteLLM key and saved URL asynchronously and return the
/// effective credentials that remain.
pub async fn remove_litellm_credentials_async(
    paths: &StatePaths,
    env_key: Option<&str>,
    env_url: Option<&str>,
    fallback_url: &str,
) -> Result<LiteLlmCredentials, String> {
    let file = path(paths);
    let lock = lock_document_async(&file)
        .await
        .map_err(|e| e.to_string())?;
    tokio::task::spawn_blocking(move || remove_locked(&file, LITELLM, &lock))
        .await
        .map_err(|_| "credentials worker stopped".to_owned())?
        .map_err(|e| e.to_string())?;

    effective_litellm_credentials(LiteLlmStored::default(), env_key, env_url, fallback_url)
}

/// Remove one provider's stored key, leaving any other providers untouched.
pub fn remove(path: &Path, provider: &str) -> Result<(), AuthError> {
    let lock = lock_document(path)?;

    remove_locked(path, provider, &lock)
}

/// Remove one key from the interface without parking the driver task.
///
/// A ChatGPT refresh holds the same document lock across network I/O, so the
/// wait for it runs on the blocking pool under a deadline and the
/// read-modify-write follows it there. A refresh that already has the lock
/// finishes first, the same way it does against the blocking path, so neither
/// update is lost. A lock that is still held at the deadline is reported
/// instead of waited out.
pub(crate) async fn remove_async(path: &Path, provider: &'static str) -> Result<(), AuthError> {
    let lock = lock_document_async(path).await?;
    let file = path.to_owned();

    tokio::task::spawn_blocking(move || remove_locked(&file, provider, &lock))
        .await
        .map_err(|_| AuthError::Write {
            path: path.to_owned(),
            source: std::io::Error::other("credentials worker stopped"),
        })?
}

fn remove_locked(path: &Path, provider: &str, _lock: &DocumentLock) -> Result<(), AuthError> {
    let Some(mut file) = read_document(path)? else {
        return Ok(());
    };

    if normalize(provider) == Some(LITELLM) {
        if file.litellm.take().is_none() {
            return Ok(());
        }

        return write_document(path, &file);
    }

    let Some(slot) = file.slot(provider) else {
        return Err(AuthError::UnknownProvider(provider.trim().to_owned()));
    };

    if slot.take().is_none() {
        return Ok(());
    }

    write_document(path, &file)
}

pub(crate) type DocumentLock = nix::fcntl::Flock<std::fs::File>;

/// Lock the credentials file, waiting for another writer to finish.
///
/// The caller holds the guard across its read-modify-write, so two writers never
/// publish from the same stale document.
fn lock_document(path: &Path) -> Result<DocumentLock, AuthError> {
    lock_document_with(path, private_state::lock_exclusive)
}

fn try_lock_document(path: &Path) -> Result<DocumentLock, AuthError> {
    lock_document_with(path, private_state::try_lock_exclusive)
}

fn lock_document_with(
    path: &Path,
    acquire: fn(&Path) -> std::io::Result<DocumentLock>,
) -> Result<DocumentLock, AuthError> {
    let lock_path = path.with_extension("lock");

    acquire(&lock_path).map_err(|source| AuthError::Write {
        path: lock_path,
        source,
    })
}

/// Acquire the same lock from a task that must not block.
///
/// A ChatGPT refresh holds it across network I/O, so the wait polls on the
/// blocking pool and gives up at the deadline with a reported error instead of
/// parking a worker thread. The caller still holds the guard across its whole
/// read-modify-write, so the serialization with refresh is unchanged.
pub(crate) async fn lock_document_async(path: &Path) -> Result<DocumentLock, AuthError> {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(20);
    tokio::time::timeout_at(deadline, async {
        loop {
            let owned = path.to_owned();
            let result = tokio::task::spawn_blocking(move || try_lock_document(&owned))
                .await
                .map_err(|_| AuthError::Write {
                    path: path.to_owned(),
                    source: std::io::Error::other("credential lock worker stopped"),
                })?;
            match result {
                Err(AuthError::Write { ref source, .. })
                    if source.kind() == ErrorKind::WouldBlock =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                other => return other,
            }
        }
    })
    .await
    .map_err(|_| AuthError::Write {
        path: path.to_owned(),
        source: std::io::Error::new(
            ErrorKind::TimedOut,
            "credentials are locked by another operation",
        ),
    })?
}

pub fn chatgpt_connected(path: &Path) -> Result<bool, AuthError> {
    Ok(read_chatgpt(path)?
        .and_then(|registration| registration.grant)
        .is_some_and(|grant| grant.tokens.is_some()))
}

/// The credential sources in effect after applying auth, plus where the
/// effective LiteLLM URL came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppliedAuth {
    pub sources: AuthSources,
    /// The credential-store or environment layer that selected the effective
    /// LiteLLM URL, even when its value equals the configured/default URL.
    pub litellm_url_source: Option<AuthSource>,
}

struct ResolvedAuth {
    openrouter: Auth,
    opencode_go: Auth,
    litellm: LiteLlmCredentials,
    chatgpt_connected: bool,
}

impl ResolvedAuth {
    fn sources(&self) -> AuthSources {
        AuthSources {
            openrouter: self.openrouter.source,
            opencode_go: self.opencode_go.source,
            chatgpt: if self.chatgpt_connected {
                AuthSource::Stored
            } else {
                AuthSource::Missing
            },
            litellm: self.litellm.key_source,
        }
    }

    fn litellm_url_source(&self) -> Option<AuthSource> {
        if self.litellm.url_from_env {
            Some(AuthSource::Environment)
        } else if self.litellm.stored_url.is_some() {
            Some(AuthSource::Stored)
        } else {
            None
        }
    }
}

fn resolve_auth(
    paths: &StatePaths,
    openrouter_env: Option<&str>,
    opencode_go_env: Option<&str>,
    litellm_env_key: Option<&str>,
    litellm_env_url: Option<&str>,
    litellm_fallback_url: &str,
) -> Result<ResolvedAuth, String> {
    let openrouter =
        resolve(paths, OPENROUTER, openrouter_env).map_err(|error| error.to_string())?;
    let opencode_go =
        resolve(paths, OPENCODE_GO, opencode_go_env).map_err(|error| error.to_string())?;
    // Key and gateway come from one auth.json read so a concurrent login can
    // never pair one revision's key with another revision's endpoint.
    let litellm = resolve_litellm_credentials(
        paths,
        litellm_env_key,
        litellm_env_url,
        litellm_fallback_url,
    )?;
    let chatgpt_connected = chatgpt_connected(&path(paths)).map_err(|error| error.to_string())?;

    Ok(ResolvedAuth {
        openrouter,
        opencode_go,
        litellm,
        chatgpt_connected,
    })
}

/// Apply stored credentials to resolved settings without printing.
///
/// Each provider's environment variable (already read into `settings`) always
/// wins; `auth.json` only fills in when that variable is absent. A malformed
/// store or invalid saved LiteLLM URL is returned so each frontend maps it to
/// its own error surface.
pub fn apply_auth(settings: &mut Settings, paths: &StatePaths) -> Result<AppliedAuth, String> {
    let resolved = resolve_auth(
        paths,
        settings.openrouter_api_key.as_ref().map(Secret::expose),
        settings.opencode_go_api_key.as_ref().map(Secret::expose),
        settings.litellm_api_key.as_ref().map(Secret::expose),
        settings.litellm_base_url_env.as_deref(),
        &settings.litellm_base_url_config,
    )?;
    let sources = resolved.sources();
    let litellm_url_source = resolved.litellm_url_source();
    let chatgpt_connected = resolved.chatgpt_connected;

    settings.chatgpt_auth_path = chatgpt_connected.then(|| path(paths));
    settings.openrouter_api_key = resolved.openrouter.key;
    settings.opencode_go_api_key = resolved.opencode_go.key;
    settings.litellm_api_key = resolved.litellm.key;
    settings.litellm_base_url = resolved.litellm.url;

    Ok(AppliedAuth {
        sources,
        litellm_url_source,
    })
}

/// Resolve typed credential sources from one environment and the credentials
/// store without applying them to settings.
///
/// Doctor uses this to keep diagnosing credentials when configuration cannot
/// be resolved; routes and precedence stay shared with [`apply_auth`].
pub fn resolve_sources(paths: &StatePaths, env: &EnvSource) -> Result<AuthSources, String> {
    let openrouter_env = env.get("OPENROUTER_API_KEY");
    let opencode_go_env = env.get("OPENCODE_GO_API_KEY");
    let litellm_env_key = env.get("LITELLM_API_KEY");
    let litellm_env_url = env.get("LITELLM_BASE_URL");
    let resolved = resolve_auth(
        paths,
        openrouter_env.as_deref(),
        opencode_go_env.as_deref(),
        litellm_env_key.as_deref(),
        litellm_env_url.as_deref(),
        dx_litellm::DEFAULT_BASE_URL,
    )?;

    Ok(resolved.sources())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::{
        AuthError, AuthSource, LITELLM, OPENCODE_GO, OPENROUTER, path, remove, resolve, save,
        stored_key,
    };
    use crate::config::EnvSource;
    use crate::state::StatePaths;

    #[test]
    fn logout_supersedes_login() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("auth.json");
        let pending = super::begin_chatgpt_login(&file).unwrap();
        super::logout_chatgpt(&file).unwrap();
        assert!(matches!(
            super::finish_chatgpt_login(
                &file,
                &pending,
                super::ChatGptGrant {
                    client_id: "issued".into(),
                    subject: "subject".into(),
                    tokens: None,
                    revision: "new".into(),
                }
            ),
            Err(AuthError::Superseded)
        ));
        let next = super::begin_chatgpt_login(&file).unwrap();
        assert_eq!(pending.host_id, next.host_id);
        assert!(next.host_id.starts_with("urn:uuid:"));
        assert!(next.grant.is_none());
    }

    fn paths(dir: &tempfile::TempDir) -> StatePaths {
        StatePaths::discover(&EnvSource::Map(std::collections::BTreeMap::from([(
            "XDG_STATE_HOME".to_owned(),
            dir.path().display().to_string(),
        )])))
        .expect("state paths")
    }

    #[test]
    fn a_saved_key_round_trips_with_owner_only_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let file = path(&paths);

        save(&file, OPENROUTER, "sk-or-stored").expect("save");

        assert_eq!(
            stored_key(&file, OPENROUTER)
                .expect("read")
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("sk-or-stored")
        );

        let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
        let parent = std::fs::metadata(paths.root.as_path())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;

        assert_eq!(mode, 0o600);
        assert_eq!(parent, 0o700);
    }

    #[test]
    fn saving_again_overwrites_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let file = path(&paths);

        save(&file, OPENROUTER, "first").expect("save");
        save(&file, OPENROUTER, "second").expect("save");

        assert_eq!(
            stored_key(&file, OPENROUTER)
                .expect("read")
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("second")
        );
        assert!(!file.with_extension("json.tmp").exists());
    }

    #[test]
    fn the_environment_wins_over_a_stored_key() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);

        save(&path(&paths), OPENROUTER, "sk-or-stored").expect("save");

        assert_eq!(
            resolve(&paths, OPENROUTER, Some("sk-or-env")).expect("resolve"),
            super::Auth {
                key: Some(dx_core::Secret::new("sk-or-env")),
                source: AuthSource::Environment,
            }
        );
        assert_eq!(
            resolve(&paths, OPENROUTER, None).expect("resolve"),
            super::Auth {
                key: Some(dx_core::Secret::new("sk-or-stored")),
                source: AuthSource::Stored,
            }
        );
        assert_eq!(
            resolve(&paths, OPENROUTER, Some("  ")).expect("resolve"),
            super::Auth {
                key: Some(dx_core::Secret::new("sk-or-stored")),
                source: AuthSource::Stored,
            }
        );
    }

    #[test]
    fn the_go_environment_variable_wins_over_a_stored_go_key() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);

        save(&path(&paths), OPENCODE_GO, "oc_sk_stored").expect("save");

        assert_eq!(
            resolve(&paths, OPENCODE_GO, Some("oc_sk_env")).expect("resolve"),
            super::Auth {
                key: Some(dx_core::Secret::new("oc_sk_env")),
                source: AuthSource::Environment,
            }
        );
        // An OpenRouter variable says nothing about the Go credential.
        assert_eq!(
            resolve(&paths, OPENCODE_GO, None).expect("resolve"),
            super::Auth {
                key: Some(dx_core::Secret::new("oc_sk_stored")),
                source: AuthSource::Stored,
            }
        );
    }

    #[test]
    fn a_missing_file_means_no_credential() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);

        assert_eq!(
            resolve(&paths, OPENROUTER, None).expect("resolve"),
            super::Auth {
                key: None,
                source: AuthSource::Missing,
            }
        );
    }

    #[test]
    fn a_malformed_file_names_the_path_and_suggests_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let file = path(&paths);

        crate::state::ensure_private_dir(&paths.root).unwrap();
        std::fs::write(&file, "{not json").unwrap();

        let error = stored_key(&file, OPENROUTER).expect_err("malformed");
        let message = format!("{error}");

        assert!(matches!(error, AuthError::Malformed { .. }));
        assert!(message.contains("auth.json"), "{message}");
        assert!(message.contains("delete it"), "{message}");
        assert!(message.contains("`dx login <provider>`"), "{message}");
        assert!(message.contains("`/login`"), "{message}");
    }

    #[test]
    fn removal_forgets_only_the_named_provider() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let file = path(&paths);

        save(&file, OPENROUTER, "sk-or-stored").expect("save");
        save(&file, OPENCODE_GO, "oc_sk_stored").expect("save");
        remove(&file, OPENROUTER).expect("remove");

        // A readable document, not a truncated one: `stored_key` fails on a
        // malformed file, and the key itself must be gone.
        assert_eq!(stored_key(&file, OPENROUTER).expect("read"), None);
        assert_eq!(
            stored_key(&file, OPENCODE_GO)
                .expect("read")
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("oc_sk_stored")
        );
        assert!(file.exists());

        let document = std::fs::read_to_string(&file).expect("read the file");

        assert!(!document.contains("sk-or-stored"), "{document}");
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert!(!file.with_extension("json.tmp").exists());

        remove(&file, OPENROUTER).expect("removal is idempotent");
        remove(&file, OPENCODE_GO).expect("remove");
        assert_eq!(stored_key(&file, OPENCODE_GO).expect("read"), None);
    }

    #[test]
    fn a_file_written_before_go_existed_still_reads_its_openrouter_key() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let file = path(&paths);

        crate::state::ensure_private_dir(&paths.root).unwrap();
        std::fs::write(
            &file,
            "{\n  \"version\": 1,\n  \"openrouter\": {\n    \"api_key\": \"sk-or-old\"\n  }\n}\n",
        )
        .unwrap();

        assert_eq!(
            stored_key(&file, OPENROUTER)
                .expect("read")
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("sk-or-old")
        );
        assert_eq!(stored_key(&file, OPENCODE_GO).expect("read"), None);

        // Saving Go keeps the old OpenRouter key in place.
        save(&file, OPENCODE_GO, "oc_sk_new").expect("save");

        assert_eq!(
            stored_key(&file, OPENROUTER)
                .expect("read")
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("sk-or-old")
        );
        assert_eq!(
            stored_key(&file, OPENCODE_GO)
                .expect("read")
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("oc_sk_new")
        );
    }

    #[test]
    fn only_key_routes_are_credential_targets() {
        for (typed, expected) in [
            ("openrouter", Some(OPENROUTER)),
            (" OpenRouter ", Some(OPENROUTER)),
            ("opencode", Some(OPENCODE_GO)),
            ("opencode_go", Some(OPENCODE_GO)),
            (" opencode-go ", Some(OPENCODE_GO)),
            ("litellm", Some(LITELLM)),
            (" LiteLLM ", Some(LITELLM)),
            ("chatgpt", None),
            ("anthropic", None),
        ] {
            assert_eq!(super::normalize(typed), expected, "{typed:?}");
        }
    }

    #[test]
    fn an_unknown_provider_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&paths(&dir));

        assert!(matches!(
            save(&file, "anthropic", "key"),
            Err(AuthError::UnknownProvider(_))
        ));
        assert!(matches!(
            stored_key(&file, "anthropic"),
            Err(AuthError::UnknownProvider(_))
        ));
    }

    #[test]
    fn every_provider_credential_variable_is_reserved_from_mcp_servers() {
        // The subscription route signs in instead of reading an environment
        // key, so it contributes no variable.
        for route in [
            crate::providers::Route::OpenRouter,
            crate::providers::Route::OpencodeGo,
            crate::providers::Route::Litellm,
        ] {
            for variable in super::environment_variables(route.id()).expect("known route") {
                assert!(
                    super::is_reserved_credential_variable(variable),
                    "{variable} is missing from the reserved list"
                );
            }
        }
        for variable in ["OPENAI_API_KEY", "DX_CHATGPT_SAMPLE_TOKEN"] {
            assert!(
                super::is_reserved_credential_variable(variable),
                "{variable} is missing from the reserved list"
            );
        }
        assert!(!super::is_reserved_credential_variable(
            "DX_CHATGPT_SAMPLE_KEY"
        ));
    }

    #[test]
    fn the_debug_representation_never_reveals_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let auth = resolve(&paths(&dir), OPENROUTER, Some("sk-or-secret")).expect("resolve");

        assert!(!format!("{auth:?}").contains("sk-or-secret"));
    }

    #[test]
    fn a_litellm_key_and_url_round_trip_and_normalize() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let file = path(&paths);

        super::save_litellm(&file, "sk-litellm-secret", Some("gateway.local:4000/")).expect("save");

        assert_eq!(
            stored_key(&file, LITELLM)
                .expect("read")
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("sk-litellm-secret")
        );
        assert_eq!(
            super::stored_litellm_base_url(&file)
                .expect("url")
                .as_deref(),
            Some("http://gateway.local:4000/v1")
        );
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn saving_a_litellm_key_alone_keeps_the_stored_url() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&paths(&dir));

        super::save_litellm(&file, "first", Some("https://gw.example.com/proxy/")).expect("save");
        save(&file, LITELLM, "second").expect("save key only");

        assert_eq!(
            stored_key(&file, LITELLM)
                .unwrap()
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("second")
        );
        assert_eq!(
            super::stored_litellm_base_url(&file).unwrap().as_deref(),
            Some("https://gw.example.com/proxy/v1")
        );

        super::save_litellm(&file, "third", None).expect("blank keeps url");

        assert_eq!(
            stored_key(&file, LITELLM)
                .unwrap()
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("third")
        );
        assert_eq!(
            super::stored_litellm_base_url(&file).unwrap().as_deref(),
            Some("https://gw.example.com/proxy/v1")
        );
    }

    #[test]
    fn an_invalid_litellm_url_is_refused_without_touching_other_providers() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&paths(&dir));

        save(&file, OPENROUTER, "sk-or-stored").expect("save");
        let error = super::save_litellm(&file, "key", Some("http://user:pw@gw.example.com"))
            .expect_err("userinfo rejected");

        assert!(matches!(error, AuthError::InvalidUrl(_)), "{error}");
        assert!(!error.to_string().contains("pw"), "{error}");
        assert_eq!(stored_key(&file, LITELLM).unwrap(), None);
        assert_eq!(
            stored_key(&file, OPENROUTER)
                .unwrap()
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("sk-or-stored")
        );
    }

    #[test]
    fn removing_litellm_clears_both_key_and_url_and_leaves_others() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&paths(&dir));

        save(&file, OPENROUTER, "sk-or-stored").expect("save");
        super::save_litellm(&file, "sk-litellm", Some("http://localhost:4000")).expect("save");
        remove(&file, LITELLM).expect("remove");

        assert_eq!(stored_key(&file, LITELLM).unwrap(), None);
        assert_eq!(super::stored_litellm_base_url(&file).unwrap(), None);
        assert_eq!(
            stored_key(&file, OPENROUTER)
                .unwrap()
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("sk-or-stored")
        );
        let document = std::fs::read_to_string(&file).unwrap();
        assert!(!document.contains("sk-litellm"), "{document}");
        assert!(!document.contains("localhost:4000"), "{document}");
    }

    #[test]
    fn resolve_litellm_base_url_prefers_the_saved_url_and_reports_invalid_ones() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let file = path(&paths);
        let fallback = "http://localhost:4000/v1";

        assert_eq!(
            super::resolve_litellm_base_url(&paths, fallback).unwrap(),
            fallback
        );
        super::save_litellm(&file, "key", Some("https://gw.example.com")).expect("save");
        assert_eq!(
            super::resolve_litellm_base_url(&paths, fallback).unwrap(),
            "https://gw.example.com/v1"
        );

        // A corrupted saved URL is an error naming the auth file, not a silent fallback.
        crate::state::ensure_private_dir(&paths.root).unwrap();
        std::fs::write(
            &file,
            "{\n  \"version\": 1,\n  \"litellm\": {\n    \"api_key\": \"key\",\n    \"base_url\": \"not a url\"\n  }\n}\n",
        )
        .unwrap();
        let error = super::resolve_litellm_base_url(&paths, fallback).expect_err("invalid");

        assert!(error.contains("auth.json"), "{error}");
        assert!(error.contains("dx login litellm --url"), "{error}");
    }

    #[test]
    fn a_saved_slot_can_be_restored_after_a_failed_live_update() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let file = path(&paths);

        super::save_litellm(&file, "sk-old", Some("https://old.example.com")).expect("save");
        let previous = super::stored_litellm_slot(&file).expect("read the committed slot");
        assert_eq!(
            previous.key.as_ref().map(dx_core::Secret::expose),
            Some("sk-old")
        );
        assert_eq!(
            previous.base_url.as_deref(),
            Some("https://old.example.com/v1")
        );

        // A later save replaces the slot; restoring the snapshot turns it back.
        super::save_litellm(&file, "sk-new", Some("https://new.example.com")).expect("save");
        super::restore_litellm(&file, &previous).expect("restore");

        assert_eq!(
            stored_key(&file, LITELLM)
                .unwrap()
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("sk-old")
        );
        assert_eq!(
            super::stored_litellm_base_url(&file).unwrap().as_deref(),
            Some("https://old.example.com/v1")
        );
    }

    #[test]
    fn an_invalid_saved_url_never_echoes_a_secret_in_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let file = path(&paths);
        let canary = "CANARY-URL-SECRET-0123456789";

        crate::state::ensure_private_dir(&paths.root).unwrap();
        for saved in [
            format!("http://user:{canary}@gw.example.com/v1"),
            format!("https://gw.example.com/v1?api_key={canary}"),
        ] {
            std::fs::write(
                &file,
                format!(
                    "{{\"version\": 1, \"litellm\": {{\"api_key\": \"key\", \"base_url\": \"{saved}\"}}}}"
                ),
            )
            .unwrap();
            let error =
                super::resolve_litellm_credentials(&paths, None, None, "http://localhost:4000/v1")
                    .expect_err("invalid saved url");
            let message = error.to_string();

            assert!(!message.contains(canary), "secret leaked: {message}");
            assert!(
                message.contains(&file.display().to_string()),
                "the message names the credentials file: {message}"
            );
            assert!(message.contains("dx login litellm --url"), "{message}");
        }
    }

    #[test]
    fn litellm_credentials_debug_output_redacts_the_key() {
        let canary = "sk-litellm-CANARY-KEY-0123456789";
        let stored = super::LiteLlmStored {
            key: Some(dx_core::Secret::new(canary)),
            base_url: Some("https://gw.example.com/v1".to_owned()),
        };
        let credentials = super::effective_litellm_credentials(
            stored.clone(),
            None,
            None,
            "http://localhost:4000/v1",
        )
        .expect("credentials");

        assert!(!format!("{stored:?}").contains(canary));
        assert!(!format!("{credentials:?}").contains(canary));
        assert!(format!("{credentials:?}").contains("https://gw.example.com/v1"));
    }

    /// A ChatGPT refresh holds the document lock across network I/O, so `/logout`
    /// for an API key must report the wait instead of parking the driver task.
    #[tokio::test(start_paused = true)]
    async fn an_api_key_logout_reports_a_lock_held_by_a_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let file = path(&paths(&dir));

        save(&file, OPENROUTER, "sk-or-stored").expect("save");
        save(&file, OPENCODE_GO, "oc_sk_stored").expect("save");

        // Stands in for a refresh: takes the lock, then holds it until released.
        let (acquired, ready) = std::sync::mpsc::channel();
        let (release, held) = std::sync::mpsc::channel::<()>();
        let holder = {
            let file = file.clone();

            std::thread::spawn(move || {
                let lock = super::lock_document(&file).expect("hold the lock");
                acquired.send(()).expect("report the held lock");
                let _ = held.recv_timeout(std::time::Duration::from_secs(5));
                drop(lock);
            })
        };
        ready.recv().expect("the refresh took the lock");

        let started = std::time::Instant::now();
        let error = super::remove_async(&file, OPENROUTER)
            .await
            .expect_err("a held lock is reported, not waited out");

        assert!(
            matches!(error, AuthError::Write { ref source, .. } if source.kind() == std::io::ErrorKind::TimedOut),
            "{error}"
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "logout took {:?}",
            started.elapsed()
        );
        assert!(!format!("{error}").contains("sk-or-stored"), "{error}");

        // The refused logout left the document exactly as it was.
        assert_eq!(
            stored_key(&file, OPENROUTER)
                .expect("read")
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("sk-or-stored")
        );

        release.send(()).expect("release the lock");
        holder.join().expect("the refresh thread");

        super::remove_async(&file, OPENROUTER)
            .await
            .expect("logout after the refresh finished");

        // Only the named provider's key is gone; the other stays in a readable file.
        assert_eq!(stored_key(&file, OPENROUTER).expect("read"), None);
        assert_eq!(
            stored_key(&file, OPENCODE_GO)
                .expect("read")
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("oc_sk_stored")
        );
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    fn test_env(dir: &tempfile::TempDir) -> std::collections::BTreeMap<String, String> {
        let base = dir.path().display().to_string();

        std::collections::BTreeMap::from([
            ("HOME".to_owned(), base.clone()),
            (
                "XDG_CONFIG_HOME".to_owned(),
                dir.path().join("config").display().to_string(),
            ),
            (
                "XDG_CONFIG_DIRS".to_owned(),
                dir.path().join("xdg").display().to_string(),
            ),
            ("XDG_STATE_HOME".to_owned(), base),
            (
                "XDG_CACHE_HOME".to_owned(),
                dir.path().join("cache").display().to_string(),
            ),
        ])
    }

    fn settings_from_env(dir: &tempfile::TempDir, env: &EnvSource) -> crate::config::Settings {
        let root = crate::root::RootInfo {
            path: dir.path().to_path_buf(),
            source: crate::root::RootSource::LaunchDir,
        };
        let config = crate::config::ConfigPaths::discover(&root.path, None, env);
        let snapshot = crate::config::ProjectConfigSnapshot::load(&config.project).unwrap();

        crate::config::resolve(
            root.clone(),
            root.path,
            &config,
            &crate::config::CliOverrides::default(),
            env,
            false,
            (&snapshot, crate::trust::ProjectTrust::Trusted),
        )
        .expect("resolve settings")
    }

    #[test]
    fn applying_auth_reports_sources_and_litellm_url_provenance() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        crate::state::ensure_private_dir(&paths.root).unwrap();
        let document = serde_json::json!({
            "version": 1,
            "openrouter": {"api_key": "stored-or"},
            "opencode_go": {"api_key": "stored-go"},
            "litellm": {
                "api_key": "stored-litellm",
                "base_url": "https://gateway.example.com"
            },
            "chatgpt": {
                "host_id": "urn:uuid:test",
                "operation": "operation",
                "grant": {
                    "client_id": "client",
                    "subject": "subject",
                    "revision": "revision",
                    "tokens": {
                        "access_token": "access",
                        "refresh_token": "refresh",
                        "scopes": [],
                        "expires_at": 1
                    }
                }
            }
        });
        let auth_path = path(&paths);

        std::fs::write(
            &auth_path,
            serde_json::to_vec(&document).expect("serialize auth"),
        )
        .unwrap();
        let mut values = test_env(&dir);
        values.insert("OPENROUTER_API_KEY".to_owned(), "env-or".to_owned());
        let env = EnvSource::Map(values);
        let mut settings = settings_from_env(&dir, &env);

        let applied = super::apply_auth(&mut settings, &paths).expect("apply auth");
        let expected = crate::AuthSources {
            openrouter: AuthSource::Environment,
            opencode_go: AuthSource::Stored,
            chatgpt: AuthSource::Stored,
            litellm: AuthSource::Stored,
        };

        assert_eq!(applied.sources, expected);
        assert_eq!(applied.litellm_url_source, Some(AuthSource::Stored));
        assert_eq!(
            expected.for_route(crate::providers::Route::OpenRouter),
            AuthSource::Environment
        );
        assert_eq!(
            expected.for_route(crate::providers::Route::OpencodeGo),
            AuthSource::Stored
        );
        assert_eq!(
            expected.for_route(crate::providers::Route::ChatGpt),
            AuthSource::Stored
        );
        assert_eq!(
            expected.for_route(crate::providers::Route::Litellm),
            AuthSource::Stored
        );
        assert_eq!(
            settings
                .openrouter_api_key
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("env-or")
        );
        assert_eq!(
            settings
                .opencode_go_api_key
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("stored-go")
        );
        assert_eq!(
            settings
                .litellm_api_key
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("stored-litellm")
        );
        assert_eq!(settings.litellm_base_url, "https://gateway.example.com/v1");
        assert_eq!(
            settings.chatgpt_auth_path.as_deref(),
            Some(auth_path.as_path())
        );
        assert_eq!(
            super::resolve_sources(&paths, &env).expect("resolve sources"),
            expected
        );
    }

    #[test]
    fn applying_auth_reports_environment_and_missing_sources() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let mut values = test_env(&dir);

        values.insert("LITELLM_API_KEY".to_owned(), "env-litellm".to_owned());
        values.insert(
            "LITELLM_BASE_URL".to_owned(),
            "https://env.example.com".to_owned(),
        );
        let env = EnvSource::Map(values);
        let mut settings = settings_from_env(&dir, &env);
        let applied = super::apply_auth(&mut settings, &paths).expect("apply auth");
        let expected = crate::AuthSources {
            openrouter: AuthSource::Missing,
            opencode_go: AuthSource::Missing,
            chatgpt: AuthSource::Missing,
            litellm: AuthSource::Environment,
        };

        assert_eq!(applied.sources, expected);
        assert_eq!(applied.litellm_url_source, Some(AuthSource::Environment));
        assert_eq!(
            settings
                .litellm_api_key
                .as_ref()
                .map(dx_core::Secret::expose),
            Some("env-litellm")
        );
        assert_eq!(settings.litellm_base_url, "https://env.example.com/v1");
        assert!(settings.chatgpt_auth_path.is_none());
        assert_eq!(
            super::resolve_sources(&paths, &env).expect("resolve sources"),
            expected
        );
    }
}
