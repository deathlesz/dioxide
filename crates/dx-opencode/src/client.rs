use std::fmt;
use std::time::Duration;

use async_trait::async_trait;
use dx_core::Secret;
use dx_core::error::ProviderError;
use dx_core::provider::{ModelInfo, Provider, ProviderRequest, ProviderStream};
use dx_http::ProxyPolicy;
use dx_http::client::ClientPolicy;
use dx_openai::adapter::{CatalogRoute, ChatClient, ChatRoute};

use crate::models;
use crate::wire;

/// The provider id dx uses for this catalog.
pub const PROVIDER_ID: &str = "opencode-go";

/// Go serves catalog and chat under one base.
pub const DEFAULT_BASE_URL: &str = "https://opencode.ai/inference/go";

/// Path appended to the base URL for a chat completion.
const CHAT_PATH: &str = "openai/v1/chat/completions";

/// Path appended to the base URL for the model catalogue.
const CATALOG_PATH: &str = "v1/models";

/// Attribution header. Go has no ranking program; the user agent only names the
/// client so a server-side problem can be traced back to a dx version.
pub const USER_AGENT: &str = concat!("dx/", env!("CARGO_PKG_VERSION"));

/// Header name Go requires on every chat request.
pub const SESSION_HEADER: &str = "x-opencode-session";

/// The `x-opencode-session` value for one conversation.
///
/// Go rejects a chat request without it with a 400 and also uses it to route
/// prompt caching, so it must stay stable for the life of a conversation. The
/// agent's session id is the natural source; a run without one gets a value
/// derived from the process, which is stable for as long as that process lives.
pub fn session_header(session_id: Option<&str>) -> String {
    match session_id.map(str::trim).filter(|id| !id.is_empty()) {
        Some(id) => {
            let id = id.strip_prefix("ses_").unwrap_or(id);

            format!("ses_{id}")
        }
        None => format!("ses_process-{}", std::process::id()),
    }
}

/// OpenCode Go HTTP client implementing the core provider contract.
pub struct OpenCodeGoClient {
    client: ChatClient,
}

impl fmt::Debug for OpenCodeGoClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OpenCodeGoClient")
            .field("client", &self.client)
            .finish()
    }
}

impl OpenCodeGoClient {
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
    /// and accept `/login opencode-go`; the first request fails with
    /// [`ProviderError::MissingCredentials`].
    pub fn unauthenticated(base_url: impl Into<String>) -> Result<Self, ProviderError> {
        Ok(Self {
            client: transport(base_url, None, &ProxyPolicy::default())?,
        })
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

    pub fn base_url(&self) -> &str {
        self.client.base_url()
    }

    pub fn has_credentials(&self) -> bool {
        self.client.has_credentials()
    }

    /// Replace the idle deadline, so a test can observe it without waiting.
    pub fn with_stream_idle_timeout(self, timeout: Duration) -> Self {
        Self {
            client: self.client.with_stream_idle_timeout(timeout),
        }
    }

    async fn models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        // The catalog tolerates an anonymous request, so a key is used when one
        // is configured and left out otherwise.
        let headers = catalog_headers();
        let body = self
            .client
            .catalog(CatalogRoute {
                path: CATALOG_PATH,
                headers: &headers,
                secret: self.client.credential(),
                hooks: wire::hooks(),
            })
            .await?;

        models::parse(&body)
    }
}

/// The transport every Go client uses.
///
/// Go sits behind its own front door and may redirect a chat request to the
/// host it routed the request to, so this route keeps the HTTP stack's redirect
/// handling instead of pinning the request to one origin.
fn transport(
    base_url: impl Into<String>,
    api_key: Option<Secret>,
    proxy: &ProxyPolicy,
) -> Result<ChatClient, ProviderError> {
    ChatClient::new_with_proxy(base_url, api_key, ClientPolicy::PROXIED, proxy)
}

/// The chat route: the shared body with the usage request and the flat reasoning
/// effort, plus the session identity Go requires.
fn chat_route() -> ChatRoute<'static> {
    ChatRoute {
        path: CHAT_PATH,
        body: wire::chat_body,
        headers: chat_headers,
        hooks: wire::hooks(),
    }
}

fn chat_headers(request: &ProviderRequest) -> Vec<(String, String)> {
    let session = session_header(request.session_id.as_deref());

    vec![
        ("User-Agent".to_owned(), USER_AGENT.to_owned()),
        (SESSION_HEADER.to_owned(), session),
    ]
}

fn catalog_headers() -> Vec<(String, String)> {
    vec![("User-Agent".to_owned(), USER_AGENT.to_owned())]
}

#[async_trait]
impl Provider for OpenCodeGoClient {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        self.models().await
    }

    fn stream(&self, request: ProviderRequest) -> ProviderStream {
        self.client.open_stream(request, chat_route())
    }
}

#[cfg(test)]
mod tests {
    use dx_core::{Provider, ProviderRequest};
    use dx_openai::test_support::{FakeServer, Reply, sse_frame};
    use futures_util::StreamExt;

    use super::{OpenCodeGoClient, SESSION_HEADER, session_header};

    fn text_stream() -> Reply {
        let payload = format!(
            "{}data: [DONE]\n\n",
            sse_frame(
                r#"{"choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}]}"#
            )
        );

        Reply::sse(vec![payload.into_bytes()])
    }

    #[tokio::test]
    async fn each_child_conversation_keeps_its_own_session_header() {
        let server = FakeServer::start(vec![text_stream(), text_stream(), text_stream()]).await;
        let client = OpenCodeGoClient::with_base_url(server.base_url(), "test-key").unwrap();

        for session in ["ses_parent-a1", "ses_parent-a2", "ses_parent"] {
            let request = ProviderRequest {
                model: "vendor/model".into(),
                system: String::new(),
                messages: Vec::new().into(),
                tools: Vec::new(),
                max_output_tokens: None,
                reasoning: Default::default(),
                reasoning_value: None,
                session_id: Some(session.into()),
                cache_policy: dx_core::CachePolicy::Default,
            };

            let events: Vec<_> = client.stream(request).collect().await;

            assert!(events.iter().all(Result::is_ok), "{events:?}");
        }

        let headers = server
            .requests()
            .iter()
            .map(|record| record.header(SESSION_HEADER).unwrap_or_default().to_owned())
            .collect::<Vec<_>>();

        assert_eq!(headers, ["ses_parent-a1", "ses_parent-a2", "ses_parent"]);
        assert_eq!(SESSION_HEADER, "x-opencode-session");
    }

    #[test]
    fn a_session_header_is_stable_and_prefixed_once() {
        assert_eq!(session_header(Some("abc")), "ses_abc");
        assert_eq!(session_header(Some("ses_abc")), "ses_abc");
        assert_eq!(session_header(Some("abc")), session_header(Some("abc")));
        assert_eq!(SESSION_HEADER, "x-opencode-session");
    }

    #[test]
    fn a_missing_session_still_produces_a_value() {
        let value = session_header(None);

        assert!(value.starts_with("ses_"), "{value}");
        assert_eq!(value, session_header(Some("  ")));
    }
}
