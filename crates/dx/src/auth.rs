//! Local API keys and ChatGPT subscription credentials.
//!
//! `auth.json` lives in the dx state directory, is created owner-only, and is
//! written atomically. The environment variable for a provider always wins over
//! a stored key, and signing in or forgetting one provider leaves the other untouched.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use dx_core::Secret;
use serde::{Deserialize, Serialize};

use crate::private_state;
use crate::state::StatePaths;

pub const AUTH_FILE: &str = "auth.json";

/// The provider ids `auth.json` keys its slots by, as routing defines them.
pub use crate::providers::{GOOGLE, OPENCODE_GO, OPENROUTER};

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
#[derive(Clone, PartialEq, Eq)]
pub struct Auth {
    pub key: Option<String>,
    pub source: AuthSource,
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auth")
            .field("key", &self.key.as_ref().map(|_| "***"))
            .field("source", &self.source)
            .finish()
    }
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
    google: Option<ProviderAuth>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    chatgpt: Option<ChatGptRegistration>,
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
            GOOGLE => Some(&mut self.google),
            _ => None,
        }
    }

    fn stored(&self, provider: &str) -> Option<&ProviderAuth> {
        match normalize(provider)? {
            OPENROUTER => self.openrouter.as_ref(),
            OPENCODE_GO => self.opencode_go.as_ref(),
            GOOGLE => self.google.as_ref(),
            _ => None,
        }
    }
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
///
/// Google is reachable under two names because both spellings are in common
/// use; the first one wins when both are set.
pub fn environment_variables(provider: &str) -> Option<&'static [&'static str]> {
    match normalize(provider)? {
        OPENROUTER => Some(&["OPENROUTER_API_KEY"]),
        OPENCODE_GO => Some(&["OPENCODE_GO_API_KEY"]),
        GOOGLE => Some(&["GOOGLE_API_KEY", "GEMINI_API_KEY"]),
        _ => None,
    }
}

/// Every variable a provider credential can come from, including the OpenAI
/// key no API-key route here reads but a provider client might.
///
/// MCP `pass_env` may not name any of these: a server gets its own credentials,
/// not the ones dx authenticates with.
pub const RESERVED_CREDENTIAL_VARIABLES: &[&str] = dx_core::CREDENTIAL_VARIABLES;

/// The provider's environment credential in force, with the name it came from.
pub fn environment_credential(provider: &str) -> Option<(&'static str, String)> {
    environment_variables(provider)?
        .iter()
        .find_map(|variable| {
            std::env::var(variable)
                .ok()
                .filter(|value| !value.trim().is_empty())
                .map(|value| (*variable, value))
        })
}

/// Whether a provider name is one `auth.json` holds a key for.
pub fn is_known_provider(provider: &str) -> bool {
    normalize(provider).is_some()
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("{path} is not a readable credentials file ({source}); delete it and run /login again")]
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

    #[error("unknown provider `{0}`; use openrouter, opencode-go, google, or chatgpt")]
    UnknownProvider(String),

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
const MAX_API_KEY_LEN: usize = 4096;

/// The credentials file inside the dx state directory.
pub fn path(paths: &StatePaths) -> PathBuf {
    paths.root.join(AUTH_FILE)
}

/// Read one API key without echoing it.
///
/// A terminal gets the same masked prompt as `/login <provider>`: nothing typed
/// appears on screen, and Escape or Ctrl-C cancel. Any other stdin is read as
/// one line, which is how a headless `dx login <route>` is fed. Either way the
/// key never enters argv, the environment, a log line, or the terminal.
pub fn masked_api_key(provider: &'static str) -> Result<Secret, AuthError> {
    use std::io::IsTerminal;

    if std::io::stdin().is_terminal() {
        masked_terminal_key(provider)
    } else {
        stdin_api_key()
    }
}

/// Read one line from stdin for a login that has no terminal to prompt on.
///
/// The newline comes off and the line moves into the secret, so this keeps no
/// second copy of the key.
fn stdin_api_key() -> Result<Secret, AuthError> {
    use std::io::{BufRead, Read};

    // Bounded before the read: a login fed a stream instead of a line stops at
    // the longest key `validate_api_key` accepts.
    let mut line = String::new();
    let read = std::io::stdin()
        .lock()
        .take(MAX_API_KEY_LEN as u64 + 2)
        .read_line(&mut line)
        .map_err(|source| AuthError::Read {
            path: PathBuf::from("stdin"),
            source,
        })?;

    if read == 0 {
        return Err(AuthError::InvalidKey);
    }

    let end = line.trim_end_matches(&['\r', '\n'][..]).len();
    line.truncate(end);

    if line.trim().is_empty() {
        return Err(AuthError::InvalidKey);
    }

    Ok(Secret::new(line))
}

/// Read one API key from an interactive terminal without echoing it.
fn masked_terminal_key(provider: &'static str) -> Result<Secret, AuthError> {
    use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, read};
    use crossterm::terminal::{disable_raw_mode, enable_raw_mode};
    use std::io::Write;

    let label =
        crate::providers::Route::from_id(provider).map_or(provider, crate::providers::Route::label);

    struct RawMode;
    impl Drop for RawMode {
        fn drop(&mut self) {
            let _ = disable_raw_mode();
        }
    }

    // Echo goes off before the prompt exists, so no keystroke can be echoed
    // between the prompt appearing and the read loop starting.
    enable_raw_mode().map_err(|_| AuthError::Terminal)?;
    let _raw = RawMode;
    print!("API key for {label} (hidden): ");

    std::io::stdout()
        .flush()
        .map_err(|source| AuthError::Write {
            path: PathBuf::from("stdout"),
            source,
        })?;
    let mut key = Secret::default();
    let result = loop {
        match read() {
            Ok(Event::Key(key_event)) if key_event.kind == KeyEventKind::Press => {
                match key_event.code {
                    KeyCode::Enter if !key.expose().trim().is_empty() => {
                        break Ok(std::mem::take(&mut key));
                    }
                    KeyCode::Esc => break Err(AuthError::Cancelled),
                    KeyCode::Char('c') if key_event.modifiers.contains(KeyModifiers::CONTROL) => {
                        break Err(AuthError::Cancelled);
                    }
                    KeyCode::Backspace => {
                        key.pop();
                    }
                    KeyCode::Char(character)
                        if !key_event.modifiers.contains(KeyModifiers::CONTROL) =>
                    {
                        key.push_str(character.encode_utf8(&mut [0; 4]));
                    }
                    _ => {}
                }
            }
            Ok(Event::Paste(value)) => key.push_str(&value),
            Ok(_) => {}
            Err(_) => break Err(AuthError::Terminal),
        }
    };
    drop(_raw);
    println!();

    result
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
            key: Some(key.to_owned()),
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
pub fn stored_key(path: &Path, provider: &str) -> Result<Option<String>, AuthError> {
    let normalized = normalize(provider)
        .ok_or_else(|| AuthError::UnknownProvider(provider.trim().to_owned()))?;
    let file = read_document(path)?;
    let Some(file) = file else {
        return Ok(None);
    };

    Ok(file
        .stored(normalized)
        .map(|stored| stored.api_key.expose().to_owned())
        .filter(|key| !key.trim().is_empty()))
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
pub(crate) fn save(path: &Path, provider: &str, api_key: &str) -> Result<(), AuthError> {
    let _lock = lock_document(path)?;
    let mut file = read_document(path)?.unwrap_or_default();

    file.version = AUTH_VERSION;

    let Some(slot) = file.slot(provider) else {
        return Err(AuthError::UnknownProvider(provider.trim().to_owned()));
    };

    *slot = Some(ProviderAuth {
        api_key: Secret::new(api_key),
    });

    write_document(path, &file)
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

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::{
        AuthError, AuthSource, GOOGLE, OPENCODE_GO, OPENROUTER, path, remove, resolve, save,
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
            stored_key(&file, OPENROUTER).expect("read").as_deref(),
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
            stored_key(&file, OPENROUTER).expect("read").as_deref(),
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
                key: Some("sk-or-env".to_owned()),
                source: AuthSource::Environment,
            }
        );
        assert_eq!(
            resolve(&paths, OPENROUTER, None).expect("resolve"),
            super::Auth {
                key: Some("sk-or-stored".to_owned()),
                source: AuthSource::Stored,
            }
        );
        assert_eq!(
            resolve(&paths, OPENROUTER, Some("  ")).expect("resolve"),
            super::Auth {
                key: Some("sk-or-stored".to_owned()),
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
                key: Some("oc_sk_env".to_owned()),
                source: AuthSource::Environment,
            }
        );
        // An OpenRouter variable says nothing about the Go credential.
        assert_eq!(
            resolve(&paths, OPENCODE_GO, None).expect("resolve"),
            super::Auth {
                key: Some("oc_sk_stored".to_owned()),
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
            stored_key(&file, OPENCODE_GO).expect("read").as_deref(),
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
            stored_key(&file, OPENROUTER).expect("read").as_deref(),
            Some("sk-or-old")
        );
        assert_eq!(stored_key(&file, OPENCODE_GO).expect("read"), None);

        // Saving Go keeps the old OpenRouter key in place.
        save(&file, OPENCODE_GO, "oc_sk_new").expect("save");

        assert_eq!(
            stored_key(&file, OPENROUTER).expect("read").as_deref(),
            Some("sk-or-old")
        );
        assert_eq!(
            stored_key(&file, OPENCODE_GO).expect("read").as_deref(),
            Some("oc_sk_new")
        );
    }

    #[test]
    fn a_file_written_before_google_existed_still_reads_its_keys() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(&dir);
        let file = path(&paths);

        crate::state::ensure_private_dir(&paths.root).unwrap();
        std::fs::write(
        &file,
        "{\n  \"version\": 1,\n  \"openrouter\": {\n    \"api_key\": \"sk-or-old\"\n  },\n  \"opencode_go\": {\n    \"api_key\": \"oc_sk-old\"\n  }\n}\n",
    )
    .unwrap();

        assert_eq!(stored_key(&file, GOOGLE).expect("read"), None);

        save(&file, GOOGLE, "fake-google-key").expect("save");

        assert_eq!(
            stored_key(&file, GOOGLE).expect("read").as_deref(),
            Some("fake-google-key")
        );
        assert_eq!(
            stored_key(&file, OPENROUTER).expect("read").as_deref(),
            Some("sk-or-old")
        );
        assert_eq!(
            stored_key(&file, OPENCODE_GO).expect("read").as_deref(),
            Some("oc_sk-old")
        );

        // Removing the Google key leaves a readable version-1 document that
        // still holds the other two routes.
        remove(&file, GOOGLE).expect("remove");

        assert_eq!(stored_key(&file, GOOGLE).expect("read"), None);
        assert_eq!(
            stored_key(&file, OPENROUTER).expect("read").as_deref(),
            Some("sk-or-old")
        );
        assert_eq!(
            stored_key(&file, OPENCODE_GO).expect("read").as_deref(),
            Some("oc_sk-old")
        );
    }

    #[test]
    fn the_google_key_variables_are_reported_in_precedence_order() {
        assert_eq!(
            super::environment_variables(GOOGLE),
            Some(&["GOOGLE_API_KEY", "GEMINI_API_KEY"][..])
        );
        assert_eq!(super::normalize("google"), Some(GOOGLE));
        assert_eq!(super::normalize(" Gemini "), None);
    }

    #[test]
    fn only_key_routes_are_credential_targets() {
        for (typed, expected) in [
            ("openrouter", Some(OPENROUTER)),
            (" OpenRouter ", Some(OPENROUTER)),
            ("opencode", Some(OPENCODE_GO)),
            ("opencode_go", Some(OPENCODE_GO)),
            (" opencode-go ", Some(OPENCODE_GO)),
            ("google", Some(GOOGLE)),
            ("chatgpt", None),
            ("gemini", None),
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
            crate::providers::Route::Google,
        ] {
            for variable in super::environment_variables(route.id()).expect("known route") {
                assert!(
                    super::RESERVED_CREDENTIAL_VARIABLES.contains(variable),
                    "{variable} is missing from the reserved list"
                );
            }
        }
        assert!(
            super::RESERVED_CREDENTIAL_VARIABLES.contains(&"OPENAI_API_KEY"),
            "the OpenAI key a client may read is missing from the reserved list"
        );
    }

    #[test]
    fn the_debug_representation_never_reveals_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let auth = resolve(&paths(&dir), OPENROUTER, Some("sk-or-secret")).expect("resolve");

        assert!(!format!("{auth:?}").contains("sk-or-secret"));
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
            stored_key(&file, OPENROUTER).expect("read").as_deref(),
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
            stored_key(&file, OPENCODE_GO).expect("read").as_deref(),
            Some("oc_sk_stored")
        );
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}
