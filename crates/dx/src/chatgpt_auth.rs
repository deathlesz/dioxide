//! Local Sign in with ChatGPT. OAuth inputs and responses never enter the agent transcript.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url};
use serde::{Deserialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    time::{Instant, timeout, timeout_at},
};

use crate::auth::{self, ChatGptGrant, ChatGptRegistration, ChatGptTokens};
use dx_core::Secret;
use dx_http::ProxyPolicy;
use dx_http::client::{ClientPolicy, build_client_with_proxy};

const ISSUER: &str = "https://auth.openai.com";
const AUTHORIZE: &str = "https://auth.openai.com/api/accounts/authorize";
const TOKEN: &str = "https://auth.openai.com/api/accounts/oauth/token";
const JWKS: &str = "https://auth.openai.com/.well-known/jwks.json";
const RESOURCE: &str = "https://api.openai.com/v1";
const INITIAL: &str = "dynamic_agent_client";
const SCOPES: &str =
    "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
const REQUIRED: [&str; 3] = [
    "offline_access",
    "resource.invoke",
    "chatgpt.tokens.use.direct",
];
const CALLBACK: &str = "/auth/callback";
const MAX_CALLBACK: usize = 8192;
const TIME_LIMIT: Duration = Duration::from_secs(300);
const CONNECTION_LIMIT: Duration = Duration::from_secs(2);
/// The page one accepted loopback connection is answered with once it matches.
const ACK: &str = concat!(
    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\n",
    "Referrer-Policy: no-referrer\r\nConnection: close\r\n\r\n",
    "You may close this tab and return to dx.\n",
);
pub(crate) const CONNECTED: &str = concat!(
    "Connected to ChatGPT. Eligible requests on the ChatGPT route use your plan. ",
    "Manage usage: https://chatgpt.com/settings/usage",
);
pub(crate) const SIGNED_OUT: &str =
    "Signed out locally. To revoke access remotely, disconnect dx in ChatGPT Settings.";

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Store(#[from] auth::AuthError),
    #[error("ChatGPT sign-in requires an interactive terminal on stdin and stdout")]
    Terminal,
    #[error("ChatGPT sign-in was cancelled")]
    Cancelled,
    #[error("ChatGPT sign-in timed out; start a new login")]
    Deadline,
    #[error("ChatGPT sign-in was denied; approve ChatGPT plan use to connect")]
    Denied,
    #[error("ChatGPT sign-in is required; run `dx login chatgpt` or `/login chatgpt`")]
    Reconnect,
    #[error("OpenAI did not confirm the expected ChatGPT account or permissions")]
    Identity,
    #[error(
        "ChatGPT credential service could not complete the request: {0}; try again, or run `dx login chatgpt` if it persists"
    )]
    Service(String),
}

impl Error {
    /// A transport, status, or decoding failure, kept short and free of
    /// credentials.
    fn service(detail: impl std::fmt::Display) -> Self {
        Self::Service(detail.to_string())
    }
}

pub(crate) struct Attempt {
    pub url: Url,
    redirect: String,
    port: u16,
    state: String,
    nonce: String,
    verifier: String,
    pending: ChatGptRegistration,
    listener: Option<TcpListener>,
    deadline: Instant,
}

pub(crate) async fn begin(path: PathBuf) -> Result<Attempt, Error> {
    begin_with_port(path, 1455).await
}

async fn begin_with_port(path: PathBuf, preferred_port: u16) -> Result<Attempt, Error> {
    let lock = auth::lock_document_async(&path).await?;
    let pending = auth::begin_chatgpt_login_locked(&path, &lock)?;
    drop(lock);
    let listener = match TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, preferred_port)).await {
        Ok(listener) => Some(listener),
        Err(_) => TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .ok(),
    };
    let port = listener
        .as_ref()
        .and_then(|l| l.local_addr().ok())
        .map_or(preferred_port, |a| a.port());
    let redirect = format!("http://127.0.0.1:{port}{CALLBACK}");
    let state = auth::revision();
    let nonce = auth::revision();
    let verifier = format!("{}{}", auth::revision(), auth::revision());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = Url::parse(AUTHORIZE)
        .map_err(|error| Error::service(format!("the authorize URL is invalid: {error}")))?;
    let client = pending
        .grant
        .as_ref()
        .map_or(INITIAL, |g| g.client_id.as_str());
    url.query_pairs_mut().extend_pairs([
        ("client_id", client),
        ("ext_agent_host_id", &pending.host_id),
        ("response_type", "code"),
        ("redirect_uri", &redirect),
        ("scope", SCOPES),
        ("resource", RESOURCE),
        ("state", &state),
        ("nonce", &nonce),
        ("code_challenge_method", "S256"),
        ("code_challenge", &challenge),
    ]);
    if pending.grant.is_none() {
        url.query_pairs_mut().append_pair("agent_name_hint", "dx");
    }
    Ok(Attempt {
        url,
        redirect,
        port,
        state,
        nonce,
        verifier,
        pending,
        listener,
        deadline: Instant::now() + TIME_LIMIT,
    })
}

struct Code {
    value: Secret,
    client: String,
}

enum Callback {
    Code(Code),
    Denied,
}

/// The callback parameters one request must match.
///
/// Owned and cloneable so each accepted loopback connection can validate its
/// own request in its own task instead of borrowing the attempt.
struct CallbackGuard {
    redirect: String,
    state: String,
    port: u16,
    /// The client ID a stored grant binds; `None` accepts the browser's choice.
    client: Option<String>,
}

impl CallbackGuard {
    fn parse(&self, raw: &str) -> Option<Callback> {
        let query = raw.strip_prefix(&self.redirect)?.strip_prefix('?')?;

        if raw.len() > MAX_CALLBACK
            || query.contains('#')
            || raw
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return None;
        }

        let url = Url::parse(raw).ok()?;
        let mut fields = std::collections::BTreeMap::new();

        for (key, value) in url.query_pairs() {
            if fields.insert(key, value).is_some() {
                return None;
            }
        }

        if !bool::from(fields.get("state")?.as_bytes().ct_eq(self.state.as_bytes())) {
            return None;
        }

        if fields.contains_key("error") {
            return (!fields.contains_key("code")).then_some(Callback::Denied);
        }

        let client = match (&self.client, fields.get("client_id")) {
            (Some(expected), None) => expected.as_str(),
            (Some(expected), Some(id)) if expected.as_str() == id.as_ref() => id.as_ref(),
            (None, Some(id)) => id.as_ref(),
            _ => return None,
        };

        let code = fields.get("code")?;

        if client.is_empty() || client == INITIAL || code.is_empty() {
            return None;
        }

        Some(Callback::Code(Code {
            value: Secret::new(code.to_string()),
            client: client.to_owned(),
        }))
    }
}

impl Attempt {
    /// The parameters shared with each loopback connection.
    fn guard(&self) -> CallbackGuard {
        CallbackGuard {
            redirect: self.redirect.clone(),
            state: self.state.clone(),
            port: self.port,
            client: self
                .pending
                .grant
                .as_ref()
                .map(|grant| grant.client_id.clone()),
        }
    }

    fn callback(&self, raw: &str) -> Option<Callback> {
        self.guard().parse(raw)
    }

    async fn listen(&self) -> Callback {
        let Some(listener) = &self.listener else {
            return std::future::pending().await;
        };

        let guard = Arc::new(self.guard());
        let (callbacks, mut found) = mpsc::unbounded_channel();

        loop {
            // Cloned up front so the accept arm never borrows the receiver.
            let reporter = callbacks.clone();

            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((conn, _)) = accepted else {
                        return std::future::pending().await;
                    };

                    // A local process can hold silent connections open for the
                    // whole limit, so each one is answered in its own task and
                    // cannot delay the real callback.
                    tokio::spawn(serve(Arc::clone(&guard), conn, reporter));
                }
                Some(callback) = found.recv() => return callback,
            }
        }
    }

    pub async fn finish(
        self,
        path: PathBuf,
        paste: mpsc::Receiver<Secret>,
        proxy: &ProxyPolicy,
    ) -> Result<(), Error> {
        self.finish_with(path, paste, Service::official(proxy)?)
            .await
    }

    async fn finish_with(
        self,
        path: PathBuf,
        paste: mpsc::Receiver<Secret>,
        service: Service,
    ) -> Result<(), Error> {
        timeout_at(self.deadline, self.complete(path, paste, service))
            .await
            .map_err(|_| Error::Deadline)?
    }

    /// Take the first callback from the browser or the paste fallback, then
    /// exchange its code and store the grant.
    async fn complete(
        mut self,
        path: PathBuf,
        mut paste: mpsc::Receiver<Secret>,
        service: Service,
    ) -> Result<(), Error> {
        let callback = tokio::select! {
            callback = self.listen() => callback,
            callback = self.pasted(&mut paste) => callback?,
        };

        self.listener = None;

        let Callback::Code(code) = callback else {
            return Err(Error::Denied);
        };

        let response = exchange(
            &service,
            &[
                ("grant_type", "authorization_code"),
                ("client_id", &code.client),
                ("code", code.value.expose()),
                ("code_verifier", &self.verifier),
                ("redirect_uri", &self.redirect),
                ("resource", RESOURCE),
            ],
        )
        .await?;

        let id_token = response
            .id_token
            .as_ref()
            .map(Secret::expose)
            .ok_or(Error::Identity)?;
        let subject = verify(&service, id_token, &code.client, Some(&self.nonce)).await?;

        if self
            .pending
            .grant
            .as_ref()
            .is_some_and(|grant| grant.subject != subject)
        {
            return Err(Error::Identity);
        }

        let grant = ChatGptGrant {
            client_id: code.client,
            subject,
            revision: auth::revision(),
            tokens: Some(response.tokens()?),
        };
        let lock = auth::lock_document_async(&path).await?;
        auth::finish_chatgpt_login_locked(&path, &self.pending, grant, &lock)?;

        Ok(())
    }

    /// Wait for a pasted callback URL until the paste channel closes.
    async fn pasted(&self, paste: &mut mpsc::Receiver<Secret>) -> Result<Callback, Error> {
        while let Some(input) = paste.recv().await {
            if let Some(callback) = self.callback(input.expose()) {
                return Ok(callback);
            }
        }

        Err(Error::Cancelled)
    }
}

/// Answer one loopback connection: a matching callback acknowledges the browser
/// and reaches the sign-in, anything else is dropped without a reply.
async fn serve(
    guard: Arc<CallbackGuard>,
    mut conn: TcpStream,
    found: mpsc::UnboundedSender<Callback>,
) {
    let matched = timeout(CONNECTION_LIMIT, match_request(&guard, &mut conn)).await;
    let Ok(Some(callback)) = matched else {
        return;
    };

    let _ = timeout(Duration::from_millis(200), conn.write_all(ACK.as_bytes())).await;
    let _ = found.send(callback);
}

/// Read one request head and match it to this sign-in.
async fn match_request(guard: &CallbackGuard, conn: &mut TcpStream) -> Option<Callback> {
    let message = request_head(conn).await?;
    let mut lines = message.split("\r\n");
    let target = lines
        .next()?
        .strip_prefix("GET ")?
        .strip_suffix(" HTTP/1.1")?;
    let host = format!("127.0.0.1:{}", guard.port);
    let mut hosts = lines
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| key.eq_ignore_ascii_case("host"));

    if hosts.next()?.1.trim() != host || hosts.next().is_some() {
        return None;
    }

    guard.parse(&format!("http://{host}{target}"))
}

/// Read a request head up to its blank line, bounded by `MAX_CALLBACK`.
async fn request_head(conn: &mut TcpStream) -> Option<String> {
    let mut bytes = Vec::with_capacity(1024);
    let mut buf = [0; 1024];

    while !bytes.ends_with(b"\r\n\r\n") {
        let count = conn.read(&mut buf).await.ok()?;

        if count == 0 || bytes.len() + count > MAX_CALLBACK {
            return None;
        }

        bytes.extend_from_slice(&buf[..count]);
    }

    String::from_utf8(bytes).ok()
}

struct Service {
    client: Client,
    token: String,
    jwks: String,
}

impl Service {
    fn official(proxy: &ProxyPolicy) -> Result<Self, Error> {
        Ok(Self {
            // The OAuth endpoints are OpenAI's own, so this request is pinned to
            // its origin: no redirects and no implicit resend of a form that
            // carries a grant code.
            client: build_client_with_proxy(ClientPolicy::FIXED_ORIGIN, proxy).map_err(
                |error| Error::service(format!("the credential client is unavailable: {error}")),
            )?,
            token: TOKEN.into(),
            jwks: JWKS.into(),
        })
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Secret,
    refresh_token: Secret,
    id_token: Option<Secret>,
    token_type: String,
    expires_in: u64,
    scope: String,
}

impl TokenResponse {
    fn tokens(self) -> Result<ChatGptTokens, Error> {
        let scopes: Vec<_> = self
            .scope
            .split_ascii_whitespace()
            .map(str::to_owned)
            .collect();
        if !REQUIRED
            .iter()
            .all(|scope| scopes.iter().any(|s| s == scope))
            || !self.token_type.eq_ignore_ascii_case("bearer")
            || self.access_token.expose().is_empty()
            || self.refresh_token.expose().is_empty()
            || self.expires_in == 0
        {
            return Err(Error::Identity);
        }
        Ok(ChatGptTokens {
            access_token: self.access_token,
            refresh_token: self.refresh_token,
            scopes,
            expires_at: now()?.checked_add(self.expires_in).ok_or(Error::Identity)?,
        })
    }
}

fn now() -> Result<u64, Error> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .map_err(|error| Error::service(format!("the system clock is unusable: {error}")))
}

async fn exchange(service: &Service, form: &[(&str, &str)]) -> Result<TokenResponse, Error> {
    let response = service
        .client
        .post(&service.token)
        .timeout(Duration::from_secs(20))
        .form(form)
        .send()
        .await
        .map_err(|error| Error::service(format!("the token request failed: {error}")))?;
    let status = response.status();

    if status == reqwest::StatusCode::OK {
        return read_json(response, "token response").await;
    }

    if status.is_client_error() {
        #[derive(Deserialize)]
        struct Rejection {
            error: String,
        }

        if let Ok(rejection) = read_json::<Rejection>(response, "token rejection").await
            && matches!(
                rejection.error.as_str(),
                "invalid_grant"
                    | "invalid_refresh_token"
                    | "token_expired"
                    | "refresh_token_expired"
                    | "refresh_token_invalidated"
                    | "refresh_token_reused"
            )
        {
            return Err(Error::Reconnect);
        }
    }

    Err(Error::service(format!(
        "the token endpoint returned HTTP {status}"
    )))
}

async fn read_json<T: DeserializeOwned>(
    mut response: reqwest::Response,
    what: &str,
) -> Result<T, Error> {
    let mut body = zeroize::Zeroizing::new(Vec::new());

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| Error::service(format!("the {what} could not be read: {error}")))?
    {
        if body.len() + chunk.len() > 256 * 1024 {
            return Err(Error::service(format!("the {what} exceeded 256 KiB")));
        }

        body.extend_from_slice(&chunk);
    }

    serde_json::from_slice(&body)
        .map_err(|error| Error::service(format!("unexpected {what}: {error}")))
}

async fn verify(
    service: &Service,
    jwt: &str,
    audience: &str,
    nonce: Option<&str>,
) -> Result<String, Error> {
    use jsonwebtoken::{Algorithm, DecodingKey, Validation, decode, decode_header, jwk::JwkSet};
    #[derive(Deserialize)]
    struct Claims {
        sub: String,
        nonce: Option<String>,
    }
    let header = decode_header(jwt).map_err(|_| Error::Identity)?;
    if header.alg != Algorithm::RS256 {
        return Err(Error::Identity);
    }
    let kid = header.kid.ok_or(Error::Identity)?;
    let response = service
        .client
        .get(&service.jwks)
        .timeout(Duration::from_secs(15))
        .send()
        .await
        .map_err(|error| Error::service(format!("the signing keys failed to load: {error}")))?;

    if !response.status().is_success() {
        return Err(Error::service(format!(
            "the signing-key endpoint returned HTTP {}",
            response.status()
        )));
    }

    let set: JwkSet = read_json(response, "signing keys").await?;
    let key = DecodingKey::from_jwk(set.find(&kid).ok_or(Error::Identity)?)
        .map_err(|_| Error::Identity)?;
    let mut validation = Validation::new(Algorithm::RS256);
    validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
    validation.set_issuer(&[ISSUER]);
    validation.set_audience(&[audience]);
    validation.leeway = 0;
    let claims = decode::<Claims>(jwt, &key, &validation)
        .map_err(|_| Error::Identity)?
        .claims;
    if claims.sub.trim().is_empty()
        || nonce.is_some_and(|expected| claims.nonce.as_deref() != Some(expected))
    {
        return Err(Error::Identity);
    }
    Ok(claims.sub)
}

/// Token refreshes that were dispatched before their caller stopped waiting.
///
/// A refresh that has begun exchanging the stored refresh token must finish
/// rotating the file, so the CLI waits for these instead of letting the runtime
/// drop them.
#[derive(Default)]
struct Refreshes {
    tasks: std::sync::Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

impl Refreshes {
    /// Remember a dispatched refresh, dropping the handles already finished.
    fn dispatch(&self, task: tokio::task::JoinHandle<()>) {
        let mut tasks = self
            .tasks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        tasks.retain(|task| !task.is_finished());
        tasks.push(task);
    }

    /// Await the outstanding refreshes, giving up after `limit`.
    ///
    /// A refresh that outlasts the limit is left running, and the caller is told
    /// it did not finish rather than being told nothing happened.
    async fn wait(&self, limit: Duration) -> bool {
        let pending: Vec<_> = {
            let mut tasks = self
                .tasks
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            std::mem::take(&mut *tasks)
        };

        if pending.is_empty() {
            return true;
        }

        let finished = async {
            for task in pending {
                let _ = task.await;
            }
        };

        timeout(limit, finished).await.is_ok()
    }
}

/// How long the CLI waits for dispatched refreshes before it exits.
const REFRESH_LIMIT: Duration = Duration::from_secs(5);

fn refreshes() -> &'static Refreshes {
    static REFRESHES: std::sync::OnceLock<Refreshes> = std::sync::OnceLock::new();

    REFRESHES.get_or_init(Refreshes::default)
}

/// Finish token rotations that outlived the caller that dispatched them.
pub(crate) async fn finish_refreshes() -> bool {
    refreshes().wait(REFRESH_LIMIT).await
}

pub(crate) async fn credentials(
    path: PathBuf,
    revision: String,
    proxy: ProxyPolicy,
) -> Result<Secret, Error> {
    credentials_for_grant(
        path,
        Some(revision),
        move || Service::official(&proxy),
        refreshes(),
    )
    .await
}

#[cfg(test)]
async fn credentials_with(
    path: PathBuf,
    service: impl FnOnce() -> Result<Service, Error> + Send + 'static,
) -> Result<Secret, Error> {
    credentials_for_grant(path, None, service, refreshes()).await
}

async fn credentials_for_grant(
    path: PathBuf,
    revision: Option<String>,
    service: impl FnOnce() -> Result<Service, Error> + Send + 'static,
    refreshes: &Refreshes,
) -> Result<Secret, Error> {
    let matches_grant = |registration: &ChatGptRegistration| {
        revision.as_ref().is_none_or(|revision| {
            registration
                .grant
                .as_ref()
                .is_some_and(|grant| &grant.revision == revision)
        })
    };
    let Some(registration) = auth::read_chatgpt(&path)? else {
        return Err(Error::Reconnect);
    };
    if !matches_grant(&registration) {
        return Err(Error::Reconnect);
    }
    if let Some(token) = fresh(&registration)? {
        return Ok(token);
    }
    let lock = auth::lock_document_async(&path).await?;
    let Some(registration) = auth::read_chatgpt(&path)? else {
        return Err(Error::Reconnect);
    };
    if !matches_grant(&registration) {
        return Err(Error::Reconnect);
    }
    if let Some(token) = fresh(&registration)? {
        return Ok(token);
    }
    // Complete the exchange and the atomic rotation even if the caller stops
    // waiting, and keep the task so shutdown can wait for that rotation.
    let (rotated, token) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        let _ = rotated.send(rotate(path, registration, lock, service).await);
    });
    refreshes.dispatch(task);

    token
        .await
        .map_err(|error| Error::service(format!("the token refresh task failed: {error}")))?
}

/// Exchange the stored refresh token and rotate the credential file atomically.
async fn rotate(
    path: PathBuf,
    mut registration: ChatGptRegistration,
    lock: auth::DocumentLock,
    service: impl FnOnce() -> Result<Service, Error> + Send + 'static,
) -> Result<Secret, Error> {
    let grant = registration.grant.as_mut().ok_or(Error::Reconnect)?;
    let tokens = grant.tokens.as_ref().ok_or(Error::Reconnect)?;
    let service = service()?;
    let result = exchange(
        &service,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", &grant.client_id),
            ("refresh_token", tokens.refresh_token.expose()),
            ("resource", RESOURCE),
        ],
    )
    .await;

    match result {
        Ok(response) => {
            if let Some(id) = &response.id_token
                && verify(&service, id.expose(), &grant.client_id, None).await? != grant.subject
            {
                return Err(Error::Identity);
            }

            let tokens = response.tokens()?;
            let access = tokens.access_token.clone();
            grant.tokens = Some(tokens);
            auth::write_chatgpt_locked(&path, registration, &lock)?;

            Ok(access)
        }
        Err(Error::Reconnect) => {
            grant.tokens = None;
            auth::write_chatgpt_locked(&path, registration, &lock)?;

            Err(Error::Reconnect)
        }
        Err(error) => Err(error),
    }
}

fn fresh(registration: &ChatGptRegistration) -> Result<Option<Secret>, Error> {
    let grant = registration.grant.as_ref().ok_or(Error::Reconnect)?;
    let tokens = grant.tokens.as_ref().ok_or(Error::Reconnect)?;
    if !REQUIRED
        .iter()
        .all(|scope| tokens.scopes.iter().any(|s| s == scope))
        || grant.client_id == INITIAL
        || grant.client_id.is_empty()
    {
        return Err(Error::Reconnect);
    }
    Ok((tokens.expires_at > now()?.saturating_add(180)).then(|| tokens.access_token.clone()))
}

pub(crate) async fn open_browser(url: &str) -> std::io::Result<()> {
    let mut command = tokio::process::Command::new("xdg-open");
    command
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for variable in dx_core::CREDENTIAL_VARIABLES {
        command.env_remove(variable);
    }
    let mut child = command.spawn()?;
    match timeout(Duration::from_secs(1), child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(result) => result.and(Err(std::io::Error::other("browser helper failed"))),
        Err(_) => {
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
            Ok(())
        }
    }
}

pub(crate) async fn terminal_login(path: PathBuf, proxy: &ProxyPolicy) -> Result<(), Error> {
    use crossterm::{
        event::{DisableBracketedPaste, EnableBracketedPaste, Event, EventStream, KeyEventKind},
        execute,
        terminal::{disable_raw_mode, enable_raw_mode},
    };
    use futures_util::StreamExt;
    use std::io::{IsTerminal, stdout};

    if !std::io::stdin().is_terminal() || !stdout().is_terminal() {
        return Err(Error::Terminal);
    }
    struct Terminal;
    impl Drop for Terminal {
        fn drop(&mut self) {
            let _ = execute!(stdout(), DisableBracketedPaste);
            let _ = disable_raw_mode();
        }
    }
    enable_raw_mode().map_err(|_| Error::Terminal)?;
    let _terminal = Terminal;
    execute!(stdout(), EnableBracketedPaste).map_err(|_| Error::Terminal)?;
    let attempt = begin(path.clone()).await?;
    let url = attempt.url.to_string();
    print!(
        "Continue with ChatGPT\r\n{url}\r\nCtrl+O: open browser · Paste the full callback URL (hidden) then press Enter · Esc: cancel\r\n"
    );
    std::io::Write::flush(&mut stdout()).map_err(|_| Error::Terminal)?;
    let (paste, receive) = mpsc::channel(1);
    let finish = attempt.finish(path, receive, proxy);
    tokio::pin!(finish);
    let mut input = Secret::default();
    let mut events = EventStream::new();

    loop {
        tokio::select! {
            result = &mut finish => return result,
            event = events.next() => match event {
                Some(Ok(Event::Key(key))) if key.kind == KeyEventKind::Press => {
                    match press(&key, &mut input) {
                        KeyAction::Cancel => return Err(Error::Cancelled),
                        KeyAction::Browser => launch_browser(&url).await,
                        KeyAction::Paste => {
                            let _ = paste.try_send(std::mem::take(&mut input));
                        }
                        KeyAction::Ignore => {}
                    }
                }
                Some(Ok(Event::Paste(value))) => push_bounded(&mut input, &value),
                Some(Ok(_)) => {}
                _ => return Err(Error::Terminal),
            }
        }
    }
}

/// What one key press asks the terminal sign-in to do.
enum KeyAction {
    Cancel,
    Browser,
    Paste,
    Ignore,
}

/// Apply one key press to the hidden callback buffer.
fn press(key: &crossterm::event::KeyEvent, input: &mut Secret) -> KeyAction {
    use crossterm::event::{KeyCode, KeyModifiers};

    let control = key.modifiers.contains(KeyModifiers::CONTROL);

    match key.code {
        KeyCode::Esc => KeyAction::Cancel,
        KeyCode::Char('c') if control => KeyAction::Cancel,
        KeyCode::Char('o') if control => KeyAction::Browser,
        KeyCode::Enter if !input.expose().is_empty() => KeyAction::Paste,
        KeyCode::Backspace => {
            input.pop();

            KeyAction::Ignore
        }
        KeyCode::Char(ch) if !control => {
            let mut buffer = [0; 4];
            push_bounded(input, ch.encode_utf8(&mut buffer));

            KeyAction::Ignore
        }
        _ => KeyAction::Ignore,
    }
}

/// Append text while the callback buffer still has room for it.
fn push_bounded(input: &mut Secret, text: &str) {
    if input.expose().len() + text.len() <= MAX_CALLBACK {
        input.push_str(text);
    }
}

/// Open the sign-in link, telling the terminal when no helper is available.
async fn launch_browser(url: &str) {
    if open_browser(url).await.is_err() {
        println!("could not launch the browser; open the sign-in link manually.\r");
    }
}

pub(crate) async fn logout(path: &Path) -> Result<(), Error> {
    let lock = auth::lock_document_async(path).await?;
    auth::logout_chatgpt_locked(path, &lock)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use dx_openai::test_support::{FakeServer, Reply};
    use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
    use serde_json::{Value, json};

    const JWKS_FIXTURE: &str = include_str!("../tests/fixtures/chatgpt/jwks.json");

    fn id_token(client: &str, subject: &str, nonce: &str, issuer: &str, exp: u64) -> String {
        // Generated solely for this fixture. It is not a key for any real issuer.
        let key = EncodingKey::from_rsa_der(include_bytes!(
            "../tests/fixtures/chatgpt/test-only-rsa.der"
        ));
        let header = Header {
            kid: Some("test-fixture".into()),
            ..Header::new(Algorithm::RS256)
        };
        encode(
            &header,
            &json!({"iss":issuer,"aud":client,"sub":subject,"nonce":nonce,"exp":exp}),
            &key,
        )
        .unwrap()
    }

    fn response(id: Option<&str>, expires: u64, scope: &str, suffix: &str) -> Reply {
        Reply::json(json!({
        "access_token": format!("access-{suffix}"), "refresh_token": format!("refresh-{suffix}"),
        "id_token": id, "token_type": "Bearer", "expires_in": expires, "scope": scope,
    }).to_string())
    }

    fn service(server: &FakeServer) -> Service {
        let origin = server.base_url();
        Service {
            token: format!("{origin}/token"),
            jwks: format!("{origin}/jwks"),
            ..Service::official(&ProxyPolicy::default()).unwrap()
        }
    }

    fn form(raw: &str) -> std::collections::BTreeMap<String, String> {
        Url::parse(&format!("http://127.0.0.1/?{raw}"))
            .unwrap()
            .query_pairs()
            .into_owned()
            .collect()
    }

    fn callback(attempt: &Attempt, extra: &str) -> String {
        format!("{}?state={}{}", attempt.redirect, attempt.state, extra)
    }

    /// One loopback request head for `query`, as a browser would send it.
    fn get(port: u16, query: &str) -> String {
        format!("GET {CALLBACK}?{query} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n")
    }

    async fn paste(
        attempt: Attempt,
        path: PathBuf,
        service: Service,
        extra: &str,
    ) -> Result<(), Error> {
        let (tx, rx) = mpsc::channel(2);
        for _ in 0..2 {
            tx.try_send(Secret::new(callback(&attempt, extra))).unwrap();
        }
        attempt.finish_with(path, rx, service).await
    }

    #[tokio::test]
    async fn proxy_routes_token_and_jwks_without_following_redirects() {
        let dir = tempfile::tempdir().unwrap();
        let target = FakeServer::start(vec![Reply::status(500, "{}"); 3]).await;
        let origin = target.base_url();
        let path = dir.path().join("auth.json");
        let attempt = begin(path.clone()).await.unwrap();
        let id = id_token(
            "issued-test",
            "subject",
            &attempt.nonce,
            ISSUER,
            now().unwrap() + 900,
        );
        let proxy = FakeServer::start(vec![
            response(Some(&id), 3600, SCOPES, "proxied"),
            Reply::json(JWKS_FIXTURE),
            Reply::status(307, "{}").with_header("Location", &format!("{origin}/redirected")),
            Reply::status(500, "{}"), // Recorded if the client follows the redirect.
        ])
        .await;
        let policy = ProxyPolicy::parse(&proxy.base_url()).unwrap();
        let service = || Service {
            token: format!("{origin}/token"),
            jwks: format!("{origin}/jwks"),
            ..Service::official(&policy).unwrap()
        };
        paste(
            attempt,
            path.clone(),
            service(),
            "&code=test&client_id=issued-test",
        )
        .await
        .unwrap();
        let attempt = begin(path.clone()).await.unwrap();
        assert!(
            paste(attempt, path, service(), "&code=reconnect")
                .await
                .is_err()
        );
        let requests = proxy.requests();
        let paths = requests
            .iter()
            .map(|request| request.path.clone())
            .collect::<Vec<_>>();
        assert_eq!(
            paths,
            [
                format!("{origin}/token"),
                format!("{origin}/jwks"),
                format!("{origin}/token")
            ]
        );
        assert!(target.requests().is_empty());
    }

    #[tokio::test]
    async fn initial_registration_and_reconnect_exchange_only_the_issued_client_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let attempt = begin(path.clone()).await.unwrap();
        let values: std::collections::BTreeMap<_, _> =
            attempt.url.query_pairs().into_owned().collect();
        assert_eq!(values["client_id"], "dynamic_agent_client");
        assert_eq!(values["agent_name_hint"], "dx");
        assert_eq!(values["code_challenge_method"], "S256");
        assert_eq!(
            values["code_challenge"],
            URL_SAFE_NO_PAD.encode(Sha256::digest(attempt.verifier.as_bytes()))
        );
        assert_ne!(values["state"], values["nonce"]);
        let redirect = attempt.redirect.clone();
        let id = id_token(
            "issued-test",
            "subject",
            &attempt.nonce,
            ISSUER,
            now().unwrap() + 900,
        );
        let server = FakeServer::start(vec![
            response(Some(&id), 3600, SCOPES, "one"),
            Reply::json(JWKS_FIXTURE),
        ])
        .await;
        paste(
            attempt,
            path.clone(),
            service(&server),
            "&code=test-code&client_id=issued-test",
        )
        .await
        .unwrap();
        let recorded = server.requests();
        assert_eq!(recorded.len(), 2);
        assert_eq!(
            (recorded[0].method.as_str(), recorded[0].path.as_str()),
            ("POST", "/token")
        );
        assert_eq!(
            (recorded[1].method.as_str(), recorded[1].path.as_str()),
            ("GET", "/jwks")
        );
        let fields = form(&recorded[0].raw_body);
        assert_eq!(fields["grant_type"], "authorization_code");
        assert_eq!(fields["code"], "test-code");
        assert_eq!(fields["client_id"], "issued-test");
        assert_eq!(fields["resource"], "https://api.openai.com/v1");
        assert_eq!(fields["redirect_uri"], redirect);
        assert!(!fields.contains_key("client_secret"));
        let stored: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(stored["chatgpt"]["grant"]["subject"], "subject");
        assert!(!stored.to_string().contains(&id));

        let attempt = begin(path.clone()).await.unwrap();
        let reconnect: std::collections::BTreeMap<_, _> =
            attempt.url.query_pairs().into_owned().collect();
        assert_eq!(reconnect["client_id"], "issued-test");
        assert_eq!(reconnect["ext_agent_host_id"], values["ext_agent_host_id"]);
        assert!(!reconnect.contains_key("agent_name_hint"));
        assert!(!reconnect.contains_key("id_token_hint"));
        assert!(
            attempt
                .callback(&callback(&attempt, "&code=unused&client_id=different"))
                .is_none()
        );
        let id = id_token(
            "issued-test",
            "subject",
            &attempt.nonce,
            ISSUER,
            now().unwrap() + 900,
        );
        let server = FakeServer::start(vec![
            response(Some(&id), 3600, SCOPES, "two"),
            Reply::json(JWKS_FIXTURE),
        ])
        .await;
        paste(attempt, path.clone(), service(&server), "&code=reconnect")
            .await
            .unwrap();
        assert_eq!(
            form(&server.requests()[0].raw_body)["client_id"],
            "issued-test"
        );
        assert_eq!(
            credentials_with(path, || Service::official(&ProxyPolicy::default()))
                .await
                .unwrap()
                .expose(),
            "access-two"
        );
    }

    #[tokio::test]
    async fn rejects_untrusted_identity_missing_scopes_and_stale_callbacks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        for failure in [
            "issuer",
            "audience",
            "nonce",
            "expired",
            "scope",
            "subject",
            "signature",
        ] {
            let attempt = begin(path.clone()).await.unwrap();
            let id = id_token(
                if failure == "audience" {
                    "other-client"
                } else {
                    "issued-test"
                },
                if failure == "subject" { " " } else { "subject" },
                if failure == "nonce" {
                    "other-nonce"
                } else {
                    &attempt.nonce
                },
                if failure == "issuer" {
                    "https://example.invalid"
                } else {
                    ISSUER
                },
                if failure == "expired" {
                    now().unwrap() - 1
                } else {
                    now().unwrap() + 900
                },
            );
            let id = if failure == "signature" {
                let (signed, signature) = id.rsplit_once('.').unwrap();
                let mut invalid = URL_SAFE_NO_PAD.decode(signature).unwrap();
                invalid[0] ^= 1;
                format!("{signed}.{}", URL_SAFE_NO_PAD.encode(invalid))
            } else {
                id
            };
            let scope = if failure == "scope" {
                "openid offline_access"
            } else {
                SCOPES
            };
            let server = FakeServer::start(vec![
                response(Some(&id), 3600, scope, "hidden"),
                Reply::json(JWKS_FIXTURE),
            ])
            .await;
            let error = paste(
                attempt,
                path.clone(),
                service(&server),
                "&code=private-code&client_id=issued-test",
            )
            .await
            .unwrap_err();
            assert!(matches!(error, Error::Identity), "{failure}: {error}");
            assert!(!format!("{error:?}: {error}").contains("private-code"));
            assert!(auth::read_chatgpt(&path).unwrap().unwrap().grant.is_none());
        }
        let attempt = begin(path.clone()).await.unwrap();
        let valid = callback(&attempt, "&code=test&client_id=issued-test");
        for invalid in [
            valid.replace("127.0.0.1", "localhost"),
            valid.replace("http:", "https:"),
            valid.replace("127.0.0.1", "user@127.0.0.1"),
            valid.replace(CALLBACK, "/other"),
            valid.replace(&attempt.state, "wrong"),
            format!("{valid}#fragment"),
            format!("{valid}&%73tate={}", attempt.state),
            format!("{valid}&code=second"),
        ] {
            assert!(attempt.callback(&invalid).is_none());
        }
        assert!(attempt.callback(&valid).is_some());
    }

    #[tokio::test]
    async fn loopback_rejects_wrong_host_and_denial_consumes_no_code() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let _occupied = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let preferred = _occupied.local_addr().unwrap().port();
        let attempt = begin_with_port(path.clone(), preferred).await.unwrap();
        assert_ne!(attempt.port, preferred);
        let (port, state) = (attempt.port, attempt.state.clone());
        let server = FakeServer::start(vec![]).await;
        let (_tx, rx) = mpsc::channel(1);
        let task = tokio::spawn(attempt.finish_with(path, rx, service(&server)));
        for host in ["localhost".into(), format!("127.0.0.1:{port}")] {
            let mut conn = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
                .await
                .unwrap();
            conn.write_all(
            format!(
                "GET {CALLBACK}?state={state}&error=access_denied HTTP/1.1\r\nHost: {host}\r\n\r\n"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
            let mut response = String::new();
            conn.read_to_string(&mut response).await.unwrap();
            if host == "localhost" {
                assert!(response.is_empty());
            } else {
                assert!(response.contains("You may close this tab"));
            }
            assert!(!response.contains(&state));
        }
        assert!(matches!(task.await.unwrap(), Err(Error::Denied)));
        assert!(server.requests().is_empty());
        // The attempt drops its listener before a denial returns. Another test can
        // be handed the freed ephemeral port by the kernel, so this asserts that
        // nothing serves the callback any more instead of asserting that the
        // connect itself fails, which is a race between parallel tests.
        if let Ok(mut conn) =
            tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port)).await
        {
            let request = get(port, &format!("state={state}&error=access_denied"));
            let _ = conn.write_all(request.as_bytes()).await;
            let mut response = Vec::new();
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(1),
                conn.read_to_end(&mut response),
            )
            .await;
            let response = String::from_utf8_lossy(&response);
            assert!(!response.contains("You may close this tab"), "{response}");
            assert!(!response.contains(&state), "{response}");
        }
    }

    #[tokio::test]
    async fn independent_readers_rotate_once_and_revocation_does_not_fall_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let attempt = begin(path.clone()).await.unwrap();
        let id = id_token(
            "issued-test",
            "subject",
            &attempt.nonce,
            ISSUER,
            now().unwrap() + 900,
        );
        let login = FakeServer::start(vec![
            response(Some(&id), 120, SCOPES, "old"),
            Reply::json(JWKS_FIXTURE),
        ])
        .await;
        paste(
            attempt,
            path.clone(),
            service(&login),
            "&code=code&client_id=issued-test",
        )
        .await
        .unwrap();
        let temporary = FakeServer::start(vec![Reply::status(503, "private-response")]).await;
        let s = service(&temporary);
        let error = credentials_with(path.clone(), move || Ok(s))
            .await
            .unwrap_err();
        assert!(!error.to_string().contains("private-response"));
        assert_eq!(temporary.requests().len(), 1);

        let refresh = FakeServer::start(vec![response(None, 3600, SCOPES, "new")]).await;
        let (one, two) = (service(&refresh), service(&refresh));
        let (one, two) = tokio::join!(
            credentials_with(path.clone(), move || Ok(one)),
            credentials_with(path.clone(), move || Ok(two))
        );
        assert_eq!(one.unwrap().expose(), "access-new");
        assert_eq!(two.unwrap().expose(), "access-new");
        let records = refresh.requests();
        assert_eq!(records.len(), 1);
        let form = form(&records[0].raw_body);
        assert_eq!(form["grant_type"], "refresh_token");
        assert_eq!(form["client_id"], "issued-test");
        assert_eq!(form["refresh_token"], "refresh-old");
        assert!(!form.contains_key("scope"));

        let lock = auth::lock_document_async(&path).await.unwrap();
        let mut stored = auth::read_chatgpt(&path).unwrap().unwrap();
        stored
            .grant
            .as_mut()
            .unwrap()
            .tokens
            .as_mut()
            .unwrap()
            .expires_at = 1;
        auth::write_chatgpt_locked(&path, stored, &lock).unwrap();
        drop(lock);
        let revoked =
            FakeServer::start(vec![Reply::status(400, r#"{"error":"invalid_grant"}"#)]).await;
        let s = service(&revoked);
        assert!(matches!(
            credentials_with(path.clone(), move || Ok(s)).await,
            Err(Error::Reconnect)
        ));
        assert!(matches!(
            credentials_with(path.clone(), || Service::official(&ProxyPolicy::default())).await,
            Err(Error::Reconnect)
        ));
        let grant = auth::read_chatgpt(&path).unwrap().unwrap().grant.unwrap();
        assert_eq!(grant.client_id, "issued-test");
        assert!(grant.tokens.is_none());
    }

    #[tokio::test]
    async fn deadline_and_closed_paste_cancel_without_network() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let mut attempt = begin(path.clone()).await.unwrap();
        attempt.deadline = Instant::now();
        let server = FakeServer::start(vec![]).await;
        let (_tx, rx) = mpsc::channel(1);
        assert!(matches!(
            attempt
                .finish_with(path.clone(), rx, service(&server))
                .await,
            Err(Error::Deadline)
        ));
        let attempt = begin(path.clone()).await.unwrap();
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        assert!(matches!(
            attempt.finish_with(path, rx, service(&server)).await,
            Err(Error::Cancelled)
        ));
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn an_idle_loopback_connection_does_not_delay_the_real_callback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let attempt = begin(path.clone()).await.unwrap();
        let (port, state) = (attempt.port, attempt.state.clone());
        let id = id_token(
            "issued-test",
            "subject",
            &attempt.nonce,
            ISSUER,
            now().unwrap() + 900,
        );
        let server = FakeServer::start(vec![
            response(Some(&id), 3600, SCOPES, "idle"),
            Reply::json(JWKS_FIXTURE),
        ])
        .await;
        let (paste, rx) = mpsc::channel(1);
        let finish = tokio::spawn(attempt.finish_with(path.clone(), rx, service(&server)));

        // A local process can hold a silent connection open for the whole idle
        // limit. The real callback must still be answered long before it ends.
        let _idle = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let started = Instant::now();
        let mut browser = tokio::net::TcpStream::connect((std::net::Ipv4Addr::LOCALHOST, port))
            .await
            .unwrap();
        let query = format!("state={state}&code=idle-code&client_id=issued-test");
        browser
            .write_all(get(port, &query).as_bytes())
            .await
            .unwrap();
        let mut answer = String::new();
        browser.read_to_string(&mut answer).await.unwrap();
        assert!(answer.contains("You may close this tab"), "{answer}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the callback waited {:?}",
            started.elapsed()
        );

        finish.await.unwrap().unwrap();
        let stored = auth::read_chatgpt(&path).unwrap().unwrap();
        assert_eq!(stored.grant.unwrap().subject, "subject");
        drop(paste);
    }

    #[tokio::test]
    async fn service_failures_carry_a_diagnosis_without_quoting_the_response() {
        const SECRET: &str = "secret-value-in-response";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        let failure = format!("{{\"error\":\"{SECRET}\"}}");
        let cases = [
            ("server error", Reply::status(503, failure.clone()), "503"),
            (
                "unknown rejection",
                Reply::status(400, failure.clone()),
                "400",
            ),
            (
                "malformed success",
                Reply::json(format!("{{\"access_token\":\"{SECRET}\"}}")),
                "token response",
            ),
        ];

        for (case, reply, expected) in cases {
            let attempt = begin(path.clone()).await.unwrap();
            let server = FakeServer::start(vec![reply]).await;
            let error = paste(
                attempt,
                path.clone(),
                service(&server),
                "&code=spent-code&client_id=issued-test",
            )
            .await
            .unwrap_err();
            assert!(matches!(error, Error::Service(_)), "{case}: {error}");
            let rendered = format!("{error} {error:?}");
            assert!(rendered.contains(expected), "{case}: {rendered}");
            assert!(!rendered.contains(SECRET), "{case}: {rendered}");
            assert!(!rendered.contains("spent-code"), "{case}: {rendered}");
        }
    }

    /// Sign in and leave the stored access token inside the refresh window.
    async fn signing_in(path: &Path) {
        let attempt = begin(path.to_owned()).await.unwrap();
        let id = id_token(
            "issued-test",
            "subject",
            &attempt.nonce,
            ISSUER,
            now().unwrap() + 900,
        );
        let server = FakeServer::start(vec![
            response(Some(&id), 120, SCOPES, "old"),
            Reply::json(JWKS_FIXTURE),
        ])
        .await;
        paste(
            attempt,
            path.to_owned(),
            service(&server),
            "&code=code&client_id=issued-test",
        )
        .await
        .unwrap();
    }

    /// Wait until the refresh reached the server, so it is certainly running.
    async fn dispatched(server: &FakeServer) {
        let started = Instant::now();

        while server.requests().is_empty() && started.elapsed() < Duration::from_secs(5) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(server.requests().len(), 1, "the refresh must be dispatched");
    }

    #[tokio::test]
    async fn a_refresh_dispatched_past_the_catalog_deadline_still_rotates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        signing_in(&path).await;

        let slow = FakeServer::start(vec![
            response(None, 3600, SCOPES, "rotated").with_delay(Duration::from_millis(400)),
        ])
        .await;
        let refreshes = Refreshes::default();
        let s = service(&slow);

        // The catalog wait gives up long before the exchange answers.
        let catalog = tokio::time::timeout(
            Duration::from_millis(50),
            credentials_for_grant(path.clone(), None, move || Ok(s), &refreshes),
        )
        .await;
        assert!(catalog.is_err(), "the catalog wait must expire first");
        dispatched(&slow).await;

        assert!(refreshes.wait(Duration::from_secs(10)).await);
        let grant = auth::read_chatgpt(&path).unwrap().unwrap().grant.unwrap();
        let tokens = grant.tokens.expect("the rotated token is stored");
        assert_eq!(tokens.refresh_token.expose(), "refresh-rotated");
    }

    #[tokio::test]
    async fn shutdown_gives_up_on_a_refresh_that_outlasts_the_bound() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        signing_in(&path).await;

        let slow = FakeServer::start(vec![
            response(None, 3600, SCOPES, "late").with_delay(Duration::from_secs(2)),
        ])
        .await;
        let refreshes = Refreshes::default();
        let s = service(&slow);
        let catalog = tokio::time::timeout(
            Duration::from_millis(50),
            credentials_for_grant(path.clone(), None, move || Ok(s), &refreshes),
        )
        .await;
        assert!(catalog.is_err());
        dispatched(&slow).await;

        let bound = Duration::from_millis(100);
        let started = Instant::now();
        assert!(!refreshes.wait(bound).await);
        let gave_up = started.elapsed();
        assert!(gave_up >= bound, "{gave_up:?}");
        assert!(gave_up < Duration::from_secs(1), "{gave_up:?}");

        // Giving up does not claim the rotation happened, and nothing retries it.
        let grant = auth::read_chatgpt(&path).unwrap().unwrap().grant.unwrap();
        let tokens = grant.tokens.expect("the old token stays until it rotates");
        assert_eq!(tokens.refresh_token.expose(), "refresh-old");
    }

    #[tokio::test]
    async fn the_process_wide_registry_holds_the_refresh_the_cli_must_finish() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let rotated = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&rotated);
        refreshes().dispatch(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            flag.store(true, Ordering::SeqCst);
        }));

        assert!(finish_refreshes().await);
        assert!(
            rotated.load(Ordering::SeqCst),
            "exit must wait for the dispatched rotation"
        );
    }
}
