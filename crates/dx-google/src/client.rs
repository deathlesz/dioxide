//! The Gemini Developer API client: catalog, single-model reads, and streaming.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use dx_core::Secret;
use dx_core::error::ProviderError;
use dx_core::provider::{ModelInfo, Provider, ProviderEvent, ProviderRequest, ProviderStream};
use dx_http::client::{ClientPolicy, HttpStream, build_client, read_capped_body};
use dx_http::sse::SseDecoder;
use dx_openai::error::{check_response, stalled, transport_error};
use dx_openai::pump::{MAX_MODEL_CATALOG_BYTES, STREAM_IDLE_TIMEOUT};
use futures_util::StreamExt;
use tokio::sync::mpsc;

use crate::catalog::ModelPage;
use crate::request;
use crate::response::Assembler;

/// The provider id dx uses for this route.
pub const PROVIDER_ID: &str = "google";

/// The one production endpoint. There is no configuration surface for it.
pub const API_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";

/// The model listing of that endpoint.
pub const CATALOG_ENDPOINT: &str = "https://generativelanguage.googleapis.com/v1beta/models";

const KEY_HEADER: &str = "x-goog-api-key";
/// Pages one catalog refresh may read before it is treated as broken.
const MAX_CATALOG_PAGES: usize = 32;
/// Models one page may request. The API caps this at a thousand.
const CATALOG_PAGE_SIZE: usize = 1000;
const STREAM_CHANNEL_CAPACITY: usize = 32;
/// Longest model ID accepted as a URL path segment.
const MAX_MODEL_ID_BYTES: usize = 128;
/// Deadline for one catalog or single-model read. Startup never waits on a
/// stalled listing for the longer stream deadline.
const CATALOG_TIMEOUT: Duration = Duration::from_secs(30);

/// Google Gemini client implementing the core provider contract.
pub struct GoogleClient {
    http: reqwest::Client,
    api_base: String,
    api_key: Secret,
    stream_idle_timeout: Duration,
    /// Namespaces locally allocated tool call ids, so two responses of one
    /// conversation cannot invent the same id.
    request_seed: AtomicU64,
}

impl fmt::Debug for GoogleClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GoogleClient")
            .field("api_base", &self.api_base)
            .field("api_key", &self.api_key)
            .field("stream_idle_timeout", &self.stream_idle_timeout)
            .finish()
    }
}

impl GoogleClient {
    /// Build a client for the fixed Gemini endpoint.
    pub fn new(api_key: &str) -> Result<Self, ProviderError> {
        Self::at(API_BASE, api_key)
    }

    /// Point the client at a loopback fake server.
    ///
    /// The production endpoint is fixed and this seam exists only so the
    /// application's hermetic tests can exercise the real adapter. It refuses
    /// anything that is not a plain-HTTP loopback origin.
    #[doc(hidden)]
    pub fn with_loopback_api_base(api_base: &str, api_key: &str) -> Result<Self, ProviderError> {
        if !is_loopback(api_base) {
            return Err(ProviderError::Other(format!(
                "the Google adapter's endpoint is fixed; the loopback seam accepts only \
                 `http://127.0.0.1:<port>` or `http://[::1]:<port>`, not `{api_base}`"
            )));
        }

        Self::at(api_base.trim_end_matches('/'), api_key)
    }

    fn at(api_base: &str, api_key: &str) -> Result<Self, ProviderError> {
        let api_key = api_key.trim();

        if api_key.is_empty() {
            return Err(ProviderError::MissingCredentials);
        }

        Ok(Self {
            // Fixed origin, no redirects, and no implicit retries: the key is
            // only valid for this host, and an idempotent resend of a generation
            // request is never assumed.
            http: build_client(ClientPolicy::FIXED_ORIGIN)?,
            api_base: api_base.trim_end_matches('/').to_owned(),
            api_key: Secret::new(api_key),
            stream_idle_timeout: STREAM_IDLE_TIMEOUT,
            request_seed: AtomicU64::new(0),
        })
    }

    /// Replace the idle deadline, so a test can observe it without waiting.
    pub fn with_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.stream_idle_timeout = timeout;
        self
    }

    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    /// Read every page of the model listing.
    async fn fetch_catalog(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let mut models: BTreeMap<String, ModelInfo> = BTreeMap::new();
        let mut token: Option<String> = None;
        let mut seen_tokens: HashSet<String> = HashSet::new();
        let mut bytes = 0;
        let mut pages = 0;

        loop {
            let page = self.fetch_catalog_page(token.as_deref()).await?;

            pages += 1;
            bytes += page.bytes;

            if bytes > MAX_MODEL_CATALOG_BYTES {
                return Err(ProviderError::MalformedStream(format!(
                    "the Gemini model catalog is larger than the cumulative \
                     {MAX_MODEL_CATALOG_BYTES}-byte limit"
                )));
            }

            for model in page.models {
                if !model.advertises_generate_content() {
                    continue;
                }

                if let Some(info) = model.into_info() {
                    models.entry(info.id.clone()).or_insert(info);
                }
            }

            match page.next_page_token.filter(|token| !token.is_empty()) {
                Some(next) => {
                    if !seen_tokens.insert(next.clone()) {
                        return Err(ProviderError::MalformedStream(
                            "the Gemini model catalog repeated a page token".to_owned(),
                        ));
                    }

                    token = Some(next);
                }
                None => return Ok(models.into_values().collect()),
            }

            if pages >= MAX_CATALOG_PAGES {
                return Err(ProviderError::MalformedStream(format!(
                    "the Gemini model catalog did not finish within {MAX_CATALOG_PAGES} pages"
                )));
            }
        }
    }

    async fn fetch_catalog_page(&self, token: Option<&str>) -> Result<CatalogPage, ProviderError> {
        let mut url = format!("{}/models?pageSize={CATALOG_PAGE_SIZE}", self.api_base);

        if let Some(token) = token {
            url.push_str("&pageToken=");
            url.push_str(&encode_query_value(token));
        }

        let idle = CATALOG_TIMEOUT;
        let response = tokio::time::timeout(idle, self.authorized(self.http.get(&url)).send())
            .await
            .map_err(|_| stalled(idle))?
            .map_err(transport_error)?;
        let response = check_response(response).await?;
        let body = read_capped_body(response, MAX_MODEL_CATALOG_BYTES).await?;
        let page: ModelPage = serde_json::from_slice(&body)
            .map_err(|_| malformed("the model catalog is not valid JSON"))?;

        Ok(CatalogPage {
            models: page.models,
            next_page_token: page.next_page_token,
            bytes: body.len(),
        })
    }

    async fn fetch_model(&self, model: &str) -> Result<ModelInfo, ProviderError> {
        let url = model_url(&self.api_base, model)?;
        let idle = CATALOG_TIMEOUT;
        let response = tokio::time::timeout(idle, self.authorized(self.http.get(&url)).send())
            .await
            .map_err(|_| stalled(idle))?
            .map_err(transport_error)?;
        // A 404 arrives as `UnsupportedModel`: a pin never silently falls back
        // to another route or model.
        let response = check_response(response).await?;
        let body = read_capped_body(response, MAX_MODEL_CATALOG_BYTES).await?;
        let parsed: crate::catalog::Model = serde_json::from_slice(&body)
            .map_err(|_| malformed("the model metadata is not valid JSON"))?;

        if parsed.rejects_generate_content() {
            return Err(ProviderError::UnsupportedModel(format!(
                "the Gemini model `{model}` does not serve generateContent"
            )));
        }

        parsed.into_info().ok_or_else(|| {
            ProviderError::UnsupportedModel(format!(
                "the Gemini API returned no usable id for the model `{model}`"
            ))
        })
    }

    fn authorized(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        // The key travels in its own header, never in a query string.
        request.header(KEY_HEADER, self.api_key.expose())
    }

    fn open_stream(&self, request: ProviderRequest) -> ProviderStream {
        let http = self.http.clone();
        let api_base = self.api_base.clone();
        let api_key = self.api_key.clone();
        let idle = self.stream_idle_timeout;
        let seed = self.request_seed.fetch_add(1, Ordering::Relaxed);
        let (sender, receiver) = mpsc::channel(STREAM_CHANNEL_CAPACITY);

        let task = tokio::spawn(async move {
            let result = pump(&http, &api_base, &api_key, &request, idle, seed, &sender).await;

            if let Err(error) = result {
                let _ = sender.send(Err(error)).await;
            }
        });

        Box::pin(HttpStream::new(receiver, task))
    }
}

/// One page of the listing with the number of bytes it cost.
struct CatalogPage {
    models: Vec<crate::catalog::Model>,
    next_page_token: Option<String>,
    bytes: usize,
}

async fn pump(
    http: &reqwest::Client,
    api_base: &str,
    api_key: &Secret,
    request: &ProviderRequest,
    idle: Duration,
    seed: u64,
    sender: &mpsc::Sender<Result<ProviderEvent, ProviderError>>,
) -> Result<(), ProviderError> {
    let url = stream_url(api_base, &request.model)?;
    let body = request::body(request)?;

    if sender.is_closed() {
        return Err(ProviderError::Cancelled);
    }

    let response = tokio::time::timeout(
        idle,
        http.post(&url)
            .header(KEY_HEADER, api_key.expose())
            .json(&body)
            .send(),
    )
    .await
    .map_err(|_| stalled(idle))?
    .map_err(transport_error)?;
    let response = check_response(response).await?;
    let mut bytes = response.bytes_stream();
    let mut decoder = SseDecoder::new();
    let mut assembler = Assembler::new(&request.model, seed);

    loop {
        let next = tokio::time::timeout(idle, bytes.next())
            .await
            .map_err(|_| stalled(idle))?;
        let (frames, ended) = match next {
            Some(chunk) => {
                let chunk = chunk.map_err(transport_error)?;

                (decoder.push(&chunk), false)
            }
            None => (decoder.finish(), true),
        };
        let frames =
            frames.map_err(|error| ProviderError::MalformedStream(format!("Gemini: {error}")))?;

        for frame in frames {
            // Gemini frames one JSON object per event and sends no terminator.
            // A blank frame and a stray `[DONE]` marker carry nothing; every
            // other frame must parse or the response fails closed.
            let data = frame.data.trim();

            if data.is_empty() || data == "[DONE]" {
                continue;
            }

            for event in assembler.frame(data)? {
                send_event(sender, event).await?;
            }
        }

        if ended {
            break;
        }
    }

    for event in assembler.close()? {
        send_event(sender, event).await?;
    }

    Ok(())
}

async fn send_event(
    sender: &mpsc::Sender<Result<ProviderEvent, ProviderError>>,
    event: ProviderEvent,
) -> Result<(), ProviderError> {
    sender
        .send(Ok(event))
        .await
        .map_err(|_| ProviderError::Cancelled)
}

/// The streamed-generation URL for one model.
pub(crate) fn stream_url(api_base: &str, model: &str) -> Result<String, ProviderError> {
    let id = safe_model_id(model)?;

    Ok(format!(
        "{api_base}/models/{id}:streamGenerateContent?alt=sse"
    ))
}

/// The single-model metadata URL.
pub(crate) fn model_url(api_base: &str, model: &str) -> Result<String, ProviderError> {
    let id = safe_model_id(model)?;

    Ok(format!("{api_base}/models/{id}"))
}

/// Accept only an ID that is one safe path segment.
pub(crate) fn safe_model_id(model: &str) -> Result<&str, ProviderError> {
    let safe = !model.is_empty()
        && model.len() <= MAX_MODEL_ID_BYTES
        && !model.contains("..")
        && model
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));

    if safe {
        return Ok(model);
    }

    Err(ProviderError::Other(format!(
        "the Gemini model id `{model}` is not one safe URL path segment; pin the bare catalog id"
    )))
}

/// Percent-encode one query value, keeping only the unreserved characters.
fn encode_query_value(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());

    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }

    encoded
}

fn is_loopback(api_base: &str) -> bool {
    let Some(rest) = api_base.strip_prefix("http://") else {
        return false;
    };
    let authority = rest.split('/').next().unwrap_or_default();
    let host = if let Some(rest) = authority.strip_prefix("[::1]") {
        rest
    } else if let Some(rest) = authority.strip_prefix("127.0.0.1") {
        rest
    } else {
        return false;
    };

    host.is_empty()
        || host
            .strip_prefix(':')
            .is_some_and(|port| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
}

fn malformed(message: &str) -> ProviderError {
    ProviderError::MalformedStream(format!("Gemini: {message}"))
}

#[async_trait]
impl Provider for GoogleClient {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        self.fetch_catalog().await
    }

    async fn model_info(&self, model: &str) -> Result<Option<ModelInfo>, ProviderError> {
        self.fetch_model(model).await.map(Some)
    }

    fn stream(&self, request: ProviderRequest) -> ProviderStream {
        self.open_stream(request)
    }
}
