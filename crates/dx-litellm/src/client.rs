//! The LiteLLM gateway client: catalogue, chat, and key budget.
//!
//! LiteLLM speaks the OpenAI chat-completions dialect, so HTTP/TLS comes from
//! `dx-http` and the route transport, SSE decoding, tool-call assembly, and
//! shared error mapping come from `dx-openai`. This crate owns what makes a
//! LiteLLM gateway different: its URL normalization, the model-group
//! catalogue with an OpenAI model-list fallback, the streaming usage header,
//! its budget/access refusals, and the `/key/info` budget read.
//!
//! The `ChatClient` base URL is the gateway root (`<root>`, never `<root>/v1`),
//! so routes are stated exactly as LiteLLM serves them: `v1/chat/completions`,
//! `v1/models`, and `model_group/info`. [`LiteLlmClient::base_url`] reports the
//! canonical `<root>/v1` endpoint string for catalog-cache scoping.

use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use dx_core::Secret;
use dx_core::error::ProviderError;
use dx_core::provider::{ModelInfo, Provider, ProviderRequest, ProviderStream};
use dx_http::ProxyPolicy;
use dx_http::client::{ClientPolicy, build_client_with_proxy, read_capped_body, transport_error};
use dx_openai::adapter::{CatalogRoute, ChatClient, ChatRoute};
use dx_openai::error::parse_retry_after;
use dx_openai::retry::RetryPolicy;

use crate::models::{self, KeyInfo};
use crate::url::LiteLlmUrl;
use crate::wire;

/// The provider id dx uses for the LiteLLM route.
pub const PROVIDER_ID: &str = "litellm";

/// The gateway dx uses when none is configured.
pub const DEFAULT_BASE_URL: &str = "http://localhost:4000/v1";

/// Attribution header sent on every request.
pub const USER_AGENT: &str = concat!("dx/", env!("CARGO_PKG_VERSION"));

/// Path appended to the gateway root for a chat completion.
const CHAT_PATH: &str = "v1/chat/completions";

/// Path appended to the gateway root for the model-group catalogue.
const MODEL_GROUP_PATH: &str = "model_group/info";

/// Path appended to the gateway root for the OpenAI model-list fallback.
const FALLBACK_MODELS_PATH: &str = "v1/models";

/// Header that asks LiteLLM to include request cost in streaming usage.
const INCLUDE_COST_HEADER: &str = "x-litellm-include-cost-in-streaming-usage";

/// Header LiteLLM forwards as `x-opencode-session` to an OpenCode Go upstream.
///
/// LiteLLM translates this gateway-level header into the session header each
/// provider needs, so the generic LiteLLM route never has to name a
/// provider-specific header itself.
const SESSION_ID_HEADER: &str = "x-litellm-session-id";

/// Upper bound for the `/key/info` response body.
const MAX_KEY_INFO_BYTES: usize = 64 * 1024;

/// LiteLLM gateway client implementing the core provider contract.
pub struct LiteLlmClient {
    client: ChatClient,
    url: LiteLlmUrl,
    base_url: String,
    proxy: ProxyPolicy,
}

impl fmt::Debug for LiteLlmClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiteLlmClient")
            .field("client", &self.client)
            .field("url", &self.url)
            .finish()
    }
}

impl LiteLlmClient {
    pub fn new(api_key: impl Into<String>) -> Result<Self, ProviderError> {
        Self::with_base_url(DEFAULT_BASE_URL, api_key)
    }

    /// Build a client against a specific gateway URL.
    ///
    /// The URL may be any form [`LiteLlmUrl::parse`] accepts: the canonical
    /// `<root>/v1`, a bare gateway root, a path-prefixed gateway, or `host:port`
    /// shorthand.
    pub fn with_base_url(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
    ) -> Result<Self, ProviderError> {
        Self::with_base_url_and_proxy(base_url, api_key, &ProxyPolicy::default())
    }

    pub fn with_base_url_and_proxy(
        base_url: impl Into<String>,
        api_key: impl Into<String>,
        proxy: &ProxyPolicy,
    ) -> Result<Self, ProviderError> {
        Self::build(&base_url.into(), Some(Secret::new(api_key)), proxy)
    }

    /// Build a client without credentials.
    ///
    /// Every request then fails with [`ProviderError::MissingCredentials`]
    /// instead of sending an unauthenticated call: the model-group catalogue
    /// and the key-info read both require the bearer key.
    pub fn unauthenticated(base_url: impl Into<String>) -> Result<Self, ProviderError> {
        Self::build(&base_url.into(), None, &ProxyPolicy::default())
    }

    fn build(
        base_url: &str,
        api_key: Option<Secret>,
        proxy: &ProxyPolicy,
    ) -> Result<Self, ProviderError> {
        let parsed =
            LiteLlmUrl::parse(base_url).map_err(|error| ProviderError::Other(error.to_string()))?;
        let client = transport(parsed.root(), api_key, proxy)?;

        Ok(Self {
            client,
            base_url: parsed.canonical(),
            url: parsed,
            proxy: proxy.clone(),
        })
    }

    /// The canonical gateway base, `<root>/v1`.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn has_credentials(&self) -> bool {
        self.client.has_credentials()
    }

    /// Replace the idle deadline, so a test can observe it without waiting.
    pub fn with_stream_idle_timeout(self, timeout: Duration) -> Self {
        Self {
            client: self.client.with_stream_idle_timeout(timeout),
            ..self
        }
    }

    /// Replace the retry limits, so tests can shrink the backoff schedule.
    pub fn with_retry_policy(self, policy: RetryPolicy) -> Self {
        Self {
            client: self.client.with_retry_policy(policy),
            ..self
        }
    }

    /// Read this key's spend and budget from LiteLLM's `/key/info`.
    ///
    /// The read uses the same bearer key as chat, never a `?key=` query
    /// parameter. It uses a fixed-origin client with no implicit retry, so a
    /// credential is never replayed to a redirect target and a rejected read is
    /// reported once.
    pub async fn key_info(&self) -> Result<KeyInfo, ProviderError> {
        let Some(credential) = self.client.credential() else {
            return Err(ProviderError::MissingCredentials);
        };

        let http = build_client_with_proxy(ClientPolicy::FIXED_ORIGIN, &self.proxy)?;
        let response = http
            .get(self.url.key_info())
            .header("User-Agent", USER_AGENT)
            .bearer_auth(credential.expose())
            .send()
            .await
            .map_err(transport_error)?;
        let status = response.status();

        if !status.is_success() {
            let retry_after_ms = parse_retry_after(response.headers());

            return Err(match status.as_u16() {
                401 | 403 => ProviderError::Auth(
                    "LiteLLM rejected the credential for key info; run `dx login litellm` or \
                     `/login litellm`"
                        .into(),
                ),
                429 => ProviderError::RateLimited {
                    message: "LiteLLM rate limited the key info request".into(),
                    retry_after_ms,
                },
                status => ProviderError::Upstream {
                    status,
                    message: "LiteLLM key info request failed".into(),
                    retry_after_ms,
                },
            });
        }

        let body = read_capped_body(response, MAX_KEY_INFO_BYTES).await?;

        models::parse_key_info(&body)
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let secret = self
            .client
            .credential()
            .ok_or(ProviderError::MissingCredentials)?;

        match self
            .client
            .catalog(CatalogRoute {
                path: MODEL_GROUP_PATH,
                headers: &catalog_headers(),
                secret: Some(secret),
                hooks: wire::catalog_hooks(),
            })
            .await
        {
            Ok(body) => models::parse_model_groups(&body),
            // A gateway without `/model_group/info` still lists models at the
            // OpenAI-compatible `/v1/models` endpoint; every other failure is
            // reported as-is and never falls back.
            Err(error) if matches!(error.unclassified(), ProviderError::UnsupportedModel(_)) => {
                let body = self
                    .client
                    .catalog(CatalogRoute {
                        path: FALLBACK_MODELS_PATH,
                        headers: &catalog_headers(),
                        secret: Some(secret),
                        hooks: wire::catalog_hooks(),
                    })
                    .await?;

                models::parse_fallback_models(&body)
            }
            Err(error) => Err(error),
        }
    }
}

/// The transport every LiteLLM client uses.
///
/// A gateway can front many upstreams and may redirect a chat request to the
/// host it routed the request to, so this route keeps the HTTP stack's redirect
/// handling instead of pinning the request to one origin.
fn transport(
    base_url: impl Into<String>,
    api_key: Option<Secret>,
    proxy: &ProxyPolicy,
) -> Result<ChatClient, ProviderError> {
    ChatClient::new_with_proxy(base_url, api_key, ClientPolicy::PROXIED, proxy)
}

/// The chat route: the shared body with LiteLLM's usage request and flat
/// reasoning effort, plus the header that puts cost into streaming usage.
fn chat_route() -> ChatRoute<'static> {
    ChatRoute {
        path: CHAT_PATH,
        route: PROVIDER_ID,
        body: wire::chat_body,
        headers: chat_headers,
        hooks: wire::hooks(),
    }
}

fn chat_headers(request: &ProviderRequest) -> Vec<(String, String)> {
    vec![
        ("User-Agent".to_owned(), USER_AGENT.to_owned()),
        (INCLUDE_COST_HEADER.to_owned(), "true".to_owned()),
        (
            SESSION_ID_HEADER.to_owned(),
            session_id(request.session_id.as_deref()),
        ),
    ]
}

/// The `x-litellm-session-id` value for one conversation.
///
/// Mirrors the native OpenCode Go route: a conversation keeps one stable id
/// for its whole life, and a run without one gets a process-derived id that
/// stays stable for as long as the process lives. LiteLLM forwards it upstream
/// as whatever session header a provider requires.
fn session_id(session_id: Option<&str>) -> String {
    match session_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => id.to_owned(),
        None => format!("dx-process-{}", std::process::id()),
    }
}

fn catalog_headers() -> Vec<(String, String)> {
    vec![("User-Agent".to_owned(), USER_AGENT.to_owned())]
}

#[async_trait]
impl Provider for LiteLlmClient {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        self.models().await
    }

    fn stream(&self, request: ProviderRequest) -> ProviderStream {
        self.client.open_stream(request, chat_route())
    }
}
