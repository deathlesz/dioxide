use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use dx_core::Secret;
use dx_core::error::ProviderError;
use dx_core::provider::{ModelInfo, Provider, ProviderRequest, ProviderStream};
use dx_http::ProxyPolicy;
use dx_http::client::ClientPolicy;
use dx_openai::adapter::{CatalogRoute, ChatClient, ChatRoute};
use dx_openai::retry::RetryPolicy;

use crate::models;
use crate::wire;

pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Path appended to the base URL for a chat completion.
const CHAT_PATH: &str = "chat/completions";

/// Path appended to the base URL for the model catalogue.
const CATALOG_PATH: &str = "models";

/// Sent on every request, so OpenRouter can attribute traffic and its rankings
/// credit dx by name. The referer and title are public in that ranking.
pub const USER_AGENT: &str = concat!("dx/", env!("CARGO_PKG_VERSION"));
pub const REFERER: &str = "https://github.com/deathlesz/dioxide";
pub const TITLE: &str = "dx";
pub const CATEGORIES: &str = "cli-agent";

/// Credential wrapper that never leaks its value through `Debug`.
pub use dx_core::Secret as Redacted;

/// OpenRouter HTTP client implementing the core provider contract.
pub struct OpenRouterClient {
    client: ChatClient,
}

impl fmt::Debug for OpenRouterClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenRouterClient")
            .field("client", &self.client)
            .finish()
    }
}

impl OpenRouterClient {
    pub fn new(api_key: impl Into<String>) -> Result<Self, ProviderError> {
        Self::with_base_url(DEFAULT_BASE_URL, api_key)
    }

    /// Build a client against a specific base URL, which tests point at a local
    /// fake server.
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
        Ok(Self {
            client: transport(base_url, Some(Secret::new(api_key)), proxy)?,
        })
    }

    /// Build a client without credentials.
    ///
    /// The terminal interface starts this way so it can show "not connected"
    /// and accept `/login`; the first request fails with
    /// [`ProviderError::MissingCredentials`].
    pub fn unauthenticated(base_url: impl Into<String>) -> Result<Self, ProviderError> {
        Ok(Self {
            client: transport(base_url, None, &ProxyPolicy::default())?,
        })
    }

    /// Read credentials from the environment. There is no fallback and no
    /// default model.
    pub fn from_env() -> Result<Self, ProviderError> {
        Self::from_api_key(std::env::var("OPENROUTER_API_KEY").ok(), DEFAULT_BASE_URL)
    }

    /// Resolve an optional credential, keeping "missing" distinct from "empty".
    pub fn from_api_key(
        api_key: Option<String>,
        base_url: impl Into<String>,
    ) -> Result<Self, ProviderError> {
        match api_key {
            Some(key) if !key.trim().is_empty() => Self::with_base_url(base_url, key),
            _ => Err(ProviderError::MissingCredentials),
        }
    }

    /// Resolve an optional credential into a usable client, keeping the client
    /// unauthenticated rather than failing to build.
    pub fn from_optional_api_key(
        api_key: Option<String>,
        base_url: impl Into<String>,
    ) -> Result<Self, ProviderError> {
        match api_key {
            Some(key) if !key.trim().is_empty() => Self::with_base_url(base_url, key),
            _ => Self::unauthenticated(base_url),
        }
    }

    pub fn with_base_url_from_env(base_url: impl Into<String>) -> Result<Self, ProviderError> {
        let api_key =
            std::env::var("OPENROUTER_API_KEY").map_err(|_| ProviderError::MissingCredentials)?;

        Self::with_base_url(base_url, api_key)
    }

    pub fn base_url(&self) -> &str {
        self.client.base_url()
    }

    /// Whether a credential is configured.
    pub fn has_credentials(&self) -> bool {
        self.client.has_credentials()
    }

    /// Replace the idle deadline, so a test can observe it without waiting.
    pub fn with_stream_idle_timeout(self, timeout: Duration) -> Self {
        Self {
            client: self.client.with_stream_idle_timeout(timeout),
        }
    }

    /// Replace the retry limits, so tests can shrink the backoff schedule.
    pub fn with_retry_policy(self, policy: RetryPolicy) -> Self {
        Self {
            client: self.client.with_retry_policy(policy),
        }
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        // The catalogue is not public: it needs the same credential as chat.
        let secret = self
            .client
            .credential()
            .ok_or(ProviderError::MissingCredentials)?;
        let headers = attribution_headers();
        let body = self
            .client
            .catalog(CatalogRoute {
                path: CATALOG_PATH,
                headers: &headers,
                secret: Some(secret),
                hooks: wire::hooks(),
            })
            .await?;

        models::parse(&body)
    }
}

/// The transport every OpenRouter client uses.
///
/// OpenRouter routes a request to the upstream that serves the model, and its
/// own front door may redirect a chat request there, so this route keeps the
/// HTTP stack's redirect handling instead of pinning the request to one origin.
fn transport(
    base_url: impl Into<String>,
    api_key: Option<Secret>,
    proxy: &ProxyPolicy,
) -> Result<ChatClient, ProviderError> {
    ChatClient::new_with_proxy(base_url, api_key, ClientPolicy::PROXIED, proxy)
}

/// The chat route: the shared body with OpenRouter's usage and reasoning fields,
/// and the attribution headers on every request.
fn chat_route() -> ChatRoute<'static> {
    ChatRoute {
        path: CHAT_PATH,
        route: dx_core::route::OPENROUTER,
        body: wire::chat_body,
        headers: |_request| attribution_headers(),
        hooks: wire::hooks(),
    }
}

/// Every attribution header, in one place so the catalogue and the chat request
/// cannot drift.
///
/// Nothing here is secret; `X-OpenRouter-Categories` is what puts dx in
/// OpenRouter's `cli-agent` ranking.
fn attribution_headers() -> Vec<(String, String)> {
    [
        ("User-Agent", USER_AGENT),
        ("HTTP-Referer", REFERER),
        ("X-OpenRouter-Title", TITLE),
        ("X-OpenRouter-Categories", CATEGORIES),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect()
}

#[async_trait]
impl Provider for OpenRouterClient {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        self.models().await
    }

    fn stream(&self, request: ProviderRequest) -> ProviderStream {
        self.client.open_stream(request, chat_route())
    }
}
