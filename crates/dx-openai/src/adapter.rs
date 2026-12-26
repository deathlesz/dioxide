//! One OpenAI-compatible route: transport, credential, catalogue, and stream.
//!
//! OpenRouter and OpenCode Go differ in their endpoint paths, their headers,
//! their catalogue shapes, and the hooks that read their own envelopes.
//! Everything they share — the HTTP client, the bearer credential, the idle
//! deadline, the capped catalogue read, and the spawned pump — lives here once,
//! so an adapter states its differences instead of repeating the plumbing.

use std::fmt;
use std::time::Duration;

use dx_core::Secret;
use dx_core::error::ProviderError;
use dx_core::provider::{ProviderRequest, ProviderStream};
use dx_http::ProxyPolicy;
use dx_http::client::{
    ClientPolicy, HttpStream, build_client_with_proxy, read_capped_body, transport_error,
};
use tokio::sync::mpsc;

use crate::error::check_response_with_secret;
use crate::pump::{MAX_MODEL_CATALOG_BYTES, STREAM_IDLE_TIMEOUT, StreamRequest, pump_stream};
use crate::retry::RetryPolicy;
use crate::wire::WireHooks;

const STREAM_CHANNEL_CAPACITY: usize = 64;

/// What one route adds to a catalogue request: its path, its headers, and the
/// credential the route accepts there.
pub struct CatalogRoute<'a> {
    /// Path appended to the base URL.
    pub path: &'a str,

    /// Headers the route sends with every request, credentials excluded.
    pub headers: &'a [(String, String)],

    /// Bearer credential, or `None` for a route that also answers an anonymous
    /// listing.
    pub secret: Option<&'a Secret>,

    /// The hooks that read this route's error envelope.
    pub hooks: WireHooks,
}

/// What one route adds to a chat request: its path, its finished body, the
/// headers it needs, and the hooks that read its own envelopes.
pub struct ChatRoute<'a> {
    /// Path appended to the base URL.
    pub path: &'a str,

    /// Billing route id recorded on request measurements.
    pub route: &'static str,

    /// Builds the route's finished request body.
    pub body: fn(&ProviderRequest) -> Result<serde_json::Value, ProviderError>,

    /// Headers the route needs on the request, credentials excluded. Called once
    /// per stream, before the pump is spawned.
    pub headers: fn(&ProviderRequest) -> Vec<(String, String)>,

    /// The hooks that read this route's envelopes and retry classes.
    pub hooks: WireHooks,
}

/// One route's transport, endpoint base, credential, and idle deadline.
pub struct ChatClient {
    http: reqwest::Client,
    single_send: reqwest::Client,
    base_url: String,

    /// `None` when the client was built without a credential: every request
    /// then fails with [`ProviderError::MissingCredentials`] instead of sending
    /// an unauthenticated call.
    api_key: Option<Secret>,

    stream_idle_timeout: Duration,
    retry_policy: RetryPolicy,
}

impl fmt::Debug for ChatClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ChatClient")
            .field("base_url", &self.base_url)
            .field("api_key", &self.api_key)
            .field("stream_idle_timeout", &self.stream_idle_timeout)
            .field("retry_policy", &self.retry_policy)
            .finish()
    }
}

impl ChatClient {
    /// Build the transport for one route against `base_url`.
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<Secret>,
        policy: ClientPolicy,
    ) -> Result<Self, ProviderError> {
        Self::new_with_proxy(base_url, api_key, policy, &ProxyPolicy::default())
    }

    pub fn new_with_proxy(
        base_url: impl Into<String>,
        api_key: Option<Secret>,
        policy: ClientPolicy,
        proxy: &ProxyPolicy,
    ) -> Result<Self, ProviderError> {
        Ok(Self {
            http: build_client_with_proxy(policy, proxy)?,
            single_send: build_client_with_proxy(ClientPolicy::FIXED_ORIGIN, proxy)?,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            api_key,
            stream_idle_timeout: STREAM_IDLE_TIMEOUT,
            retry_policy: RetryPolicy::default(),
        })
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Whether a credential is configured.
    pub fn has_credentials(&self) -> bool {
        self.api_key.is_some()
    }

    /// The configured credential, for a request only this route may send.
    pub fn credential(&self) -> Option<&Secret> {
        self.api_key.as_ref()
    }

    /// Replace the idle deadline, so a test can observe it without waiting.
    pub fn with_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.stream_idle_timeout = timeout;
        self
    }

    /// Replace the retry limits, so tests can shrink the backoff schedule.
    pub fn with_retry_policy(mut self, retry_policy: RetryPolicy) -> Self {
        self.retry_policy = retry_policy;
        self
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}/{path}", self.base_url)
    }

    /// Read one route's model catalogue through the shared cap and error
    /// mapping.
    ///
    /// The body is bounded; the wait is not, because a catalogue refresh runs
    /// once per session start and the routes' listings differ in size by orders
    /// of magnitude.
    pub async fn catalog(&self, route: CatalogRoute<'_>) -> Result<Vec<u8>, ProviderError> {
        let mut request = self.http.get(self.endpoint(route.path));

        for (name, value) in route.headers {
            request = request.header(name.as_str(), value.as_str());
        }

        if let Some(secret) = route.secret {
            request = request.bearer_auth(secret.expose());
        }

        let response = request.send().await.map_err(transport_error)?;
        let response = check_response_with_secret(response, route.hooks, route.secret).await?;

        read_capped_body(response, MAX_MODEL_CATALOG_BYTES).await
    }

    /// Stream one chat completion from this route.
    ///
    /// A client built without a credential fails here instead of sending an
    /// unauthenticated call.
    pub fn open_stream(&self, request: ProviderRequest, route: ChatRoute<'_>) -> ProviderStream {
        // The pump controls application retries, not redirects or protocol resends.
        let http = if request.automatic_retries {
            self.http.clone()
        } else {
            self.single_send.clone()
        };
        let url = self.endpoint(route.path);
        let api_key = self.api_key.clone();
        let idle = self.stream_idle_timeout;
        let retry = self.retry_policy;
        let route_id = route.route;
        let headers = (route.headers)(&request);
        let body = route.body;
        let hooks = route.hooks;
        request.set_route(route_id);
        let (sender, receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);

        let task = tokio::spawn(async move {
            let result = match api_key {
                Some(api_key) => {
                    pump_stream(
                        StreamRequest {
                            http: &http,
                            url: &url,
                            headers: &headers,
                            secret: &api_key,
                            request: &request,
                            body,
                            hooks,
                            idle,
                            retry,
                            route: Some(route_id),
                        },
                        &sender,
                    )
                    .await
                }
                None => Err(ProviderError::MissingCredentials),
            };

            if let Err(error) = result {
                let _ = sender.send(Err(error)).await;
            }
        });

        Box::pin(HttpStream::new(receiver, task))
    }
}
