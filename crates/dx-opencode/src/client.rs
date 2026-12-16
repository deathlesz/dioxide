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
use serde::Deserialize;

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

/// Path appended to the base URL for the documented usage-limits read.
const USAGE_PATH: &str = "v1/usage";

/// Upper bound for the usage-limits response body.
const MAX_USAGE_LIMITS_BYTES: usize = 64 * 1024;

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

/// The status one Go usage window reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UsageWindowStatus {
    Ok,
    RateLimited,
    /// A status dx does not recognize, kept distinct from both known states.
    Unknown,
}

/// One limit meter from Go's `/v1/usage` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageWindow {
    /// `rolling` (5-hour), `weekly`, or `monthly`.
    pub name: &'static str,
    pub status: UsageWindowStatus,
    /// Whole-number percentage used, 0–100.
    pub percent_used: u8,
    /// Reset instant in Unix seconds, when Go reported a parseable value.
    pub resets_at: Option<u64>,
}

/// The current subscription usage limits reported by Go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsageLimits {
    pub windows: Vec<UsageWindow>,
}

/// OpenCode Go HTTP client implementing the core provider contract.
pub struct OpenCodeGoClient {
    client: ChatClient,
    proxy: ProxyPolicy,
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
            proxy: proxy.clone(),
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
            proxy: ProxyPolicy::default(),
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
            proxy: self.proxy,
        }
    }

    /// Replace the retry limits, so tests can shrink the backoff schedule.
    pub fn with_retry_policy(self, policy: RetryPolicy) -> Self {
        Self {
            client: self.client.with_retry_policy(policy),
            proxy: self.proxy,
        }
    }

    /// Read the current Go subscription usage limits.
    ///
    /// `GET /v1/usage` is documented at the fixed Go base URL and accepts the
    /// same bearer key as Go chat requests. The request uses a fixed-origin
    /// client: credentials are never replayed to a redirect target, and no
    /// implicit retry is attempted.
    pub async fn usage_limits(&self) -> Result<UsageLimits, ProviderError> {
        let Some(credential) = self.client.credential() else {
            return Err(ProviderError::MissingCredentials);
        };

        let http = build_client_with_proxy(ClientPolicy::FIXED_ORIGIN, &self.proxy)?;
        let url = format!(
            "{}/{USAGE_PATH}",
            self.client.base_url().trim_end_matches('/')
        );
        let response = http
            .get(url)
            .header("User-Agent", USER_AGENT)
            .bearer_auth(credential.expose())
            .send()
            .await
            .map_err(transport_error)?;
        let status = response.status();

        if !status.is_success() {
            let retry_after_ms = parse_retry_after(response.headers());

            return Err(match status.as_u16() {
                401 => ProviderError::Auth(
                    "OpenCode Go rejected the credential for usage limits; run `/login opencode-go`"
                        .into(),
                ),
                403 => ProviderError::Upstream {
                    status: 403,
                    message: "OpenCode Go usage limits require an active Go subscription".into(),
                    retry_after_ms,
                },
                429 => ProviderError::RateLimited {
                    message: "OpenCode Go rate limited the usage request".into(),
                    retry_after_ms,
                },
                status => ProviderError::Upstream {
                    status,
                    message: "OpenCode Go usage request failed".into(),
                    retry_after_ms,
                },
            });
        }

        let body = read_capped_body(response, MAX_USAGE_LIMITS_BYTES).await?;

        parse_usage_limits(&body)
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
        route: dx_core::route::OPENCODE_GO,
        body: wire::chat_body,
        headers: chat_headers,
        hooks: wire::hooks(),
    }
}

fn chat_headers(request: &ProviderRequest) -> Vec<(String, String)> {
    // Reports have no conversation. Go still requires a session header.
    let session = if !request.automatic_retries && request.session_id.is_none() {
        format!("ses_{}", uuid::Uuid::new_v4())
    } else {
        session_header(request.session_id.as_deref())
    };

    vec![
        ("User-Agent".to_owned(), USER_AGENT.to_owned()),
        (SESSION_HEADER.to_owned(), session),
    ]
}

fn catalog_headers() -> Vec<(String, String)> {
    vec![("User-Agent".to_owned(), USER_AGENT.to_owned())]
}

fn malformed_usage_limits() -> ProviderError {
    ProviderError::MalformedStream("invalid OpenCode Go usage limits response".into())
}

fn parse_usage_limits(body: &[u8]) -> Result<UsageLimits, ProviderError> {
    let envelope: UsageEnvelope =
        serde_json::from_slice(body).map_err(|_| malformed_usage_limits())?;
    let mut windows = Vec::new();

    for (name, meter) in [
        ("rolling", envelope.usage.rolling),
        ("weekly", envelope.usage.weekly),
        ("monthly", envelope.usage.monthly),
    ] {
        let Some(meter) = meter else {
            continue;
        };
        if meter.percent > 100 {
            return Err(malformed_usage_limits());
        }

        let status = match meter.status.as_deref() {
            Some("ok") => UsageWindowStatus::Ok,
            Some("rate-limited") => UsageWindowStatus::RateLimited,
            _ => UsageWindowStatus::Unknown,
        };
        let resets_at = meter.resets_at.as_deref().and_then(parse_utc_instant);

        windows.push(UsageWindow {
            name,
            status,
            percent_used: meter.percent,
            resets_at,
        });
    }

    if windows.is_empty() {
        return Err(malformed_usage_limits());
    }

    Ok(UsageLimits { windows })
}

#[derive(Deserialize)]
struct UsageEnvelope {
    usage: UsageMeters,
}

#[derive(Deserialize)]
struct UsageMeters {
    #[serde(default)]
    rolling: Option<UsageMeter>,
    #[serde(default)]
    weekly: Option<UsageMeter>,
    #[serde(default)]
    monthly: Option<UsageMeter>,
}

#[derive(Deserialize)]
struct UsageMeter {
    #[serde(default)]
    status: Option<String>,
    percent: u8,
    #[serde(default, rename = "resetsAt")]
    resets_at: Option<String>,
}

/// Parse the documented `YYYY-MM-DDTHH:MM:SS[.sss]Z` UTC instant to Unix seconds.
///
/// An absent or unparseable instant stays `None`: a missing reset is not the
/// Unix epoch.
fn parse_utc_instant(value: &str) -> Option<u64> {
    let value = value.trim();
    let body = value.strip_suffix('Z')?;
    let (date, time) = body.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;

    if date_parts.next().is_some()
        || !(1970..=9999).contains(&year)
        || !(1..=12).contains(&month)
        || !(1..=days_in_month(year, month)).contains(&day)
    {
        return None;
    }

    let (clock, fraction) = match time.split_once('.') {
        Some((clock, fraction)) => (clock, Some(fraction)),
        None => (time, None),
    };
    if let Some(fraction) = fraction
        && (fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }

    let mut time_parts = clock.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;

    if time_parts.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=59).contains(&second)
    {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60 + second)?;

    u64::try_from(seconds).ok()
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        2 => 28,
        _ => 0,
    }
}

/// Days since 1970-01-01 for a proleptic Gregorian date.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_index + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;

    era * 146_097 + day_of_era - 719_468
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
    async fn metrics_single_send_requests_refuse_redirects_and_do_not_share_session_headers() {
        let target = FakeServer::start(vec![text_stream(), text_stream()]).await;
        let origin = FakeServer::start(
            [307, 308]
                .into_iter()
                .map(|status| {
                    Reply::status(status, "")
                        .with_header("Location", &format!("{}/chat", target.base_url()))
                })
                .collect(),
        )
        .await;
        let client = OpenCodeGoClient::with_base_url(origin.base_url(), "test-key").unwrap();
        for _ in 0..2 {
            let request = ProviderRequest {
                model: "vendor/model".into(),
                system: String::new(),
                messages: Vec::new().into(),
                tools: Vec::new(),
                max_output_tokens: None,
                reasoning: Default::default(),
                reasoning_value: None,
                session_id: None,
                cache_policy: dx_core::CachePolicy::Disable,
                measurement: None,
                automatic_retries: false,
            };
            let events: Vec<_> = client.stream(request).collect().await;
            assert!(events.iter().any(Result::is_err));
        }
        assert!(target.requests().is_empty());
        let requests = origin.requests();
        assert_eq!(requests.len(), 2);
        let headers = requests
            .iter()
            .map(|r| r.header(SESSION_HEADER).unwrap())
            .collect::<Vec<_>>();
        assert_ne!(headers[0], headers[1]);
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
                measurement: None,
                automatic_retries: true,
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

    #[tokio::test]
    async fn metrics_limits_opencode_go_reads_documented_windows() {
        let body = r#"{"usage":{
            "rolling":{"status":"ok","percent":30,"resetsAt":"2026-11-21T15:00:00.000Z"},
            "weekly":{"status":"rate-limited","percent":100,"resetsAt":"2026-11-23T00:00:00.000Z"},
            "monthly":{"status":"ok","percent":50}
        }}"#;
        let server = FakeServer::start(vec![Reply::json(body)]).await;
        let client = OpenCodeGoClient::with_base_url(server.base_url(), "test-key").unwrap();

        let limits = client.usage_limits().await.expect("usage limits");

        assert_eq!(limits.windows.len(), 3);
        assert_eq!(
            limits
                .windows
                .iter()
                .map(|window| window.name)
                .collect::<Vec<_>>(),
            ["rolling", "weekly", "monthly"]
        );
        assert_eq!(limits.windows[0].status, super::UsageWindowStatus::Ok);
        assert_eq!(limits.windows[0].percent_used, 30);
        assert_eq!(limits.windows[0].resets_at, Some(1_795_273_200));
        assert_eq!(
            limits.windows[1].status,
            super::UsageWindowStatus::RateLimited
        );
        assert_eq!(limits.windows[1].percent_used, 100);
        assert_eq!(limits.windows[1].resets_at, Some(1_795_392_000));
        assert_eq!(limits.windows[2].percent_used, 50);
        assert_eq!(
            limits.windows[2].resets_at, None,
            "a missing resetsAt stays absent"
        );

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/v1/usage");
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some("Bearer test-key")
        );
        assert!(
            requests[0]
                .header("user-agent")
                .is_some_and(|value| value.starts_with("dx/"))
        );
    }

    #[tokio::test]
    async fn metrics_limits_opencode_go_failures_never_echo_the_body() {
        let canary = "RAW-SUBSCRIPTION-BODY-CANARY";
        let server = FakeServer::start(vec![
            Reply::status(401, format!(r#"{{"error":"{canary}"}}"#)),
            Reply::status(403, format!(r#"{{"error":"{canary}"}}"#)),
            Reply::status(429, format!(r#"{{"error":"{canary}"}}"#))
                .with_header("Retry-After", "3"),
            Reply::status(500, format!(r#"{{"error":"{canary}"}}"#)),
            Reply::json(format!(r#"{{"unexpected":"{canary}"}}"#)),
        ])
        .await;
        let client = OpenCodeGoClient::with_base_url(server.base_url(), "test-key").unwrap();

        for expected in [
            "credential",
            "subscription",
            "rate limited",
            "usage request failed",
            "invalid OpenCode Go usage limits response",
        ] {
            let error = client.usage_limits().await.expect_err(expected);
            let message = error.to_string();

            assert!(message.contains(expected), "{message}");
            assert!(!message.contains(canary), "{message}");
        }

        let requests = server.requests();
        assert_eq!(requests.len(), 5);
        assert_eq!(requests[2].path, "/v1/usage");
    }

    #[test]
    fn metrics_limits_opencode_go_validates_reset_calendar() {
        for (value, expected) in [
            ("2026-11-21T15:00:00.000Z", Some(1_795_273_200)),
            ("2028-02-29T00:00:00Z", Some(1_835_395_200)),
            ("2026-02-29T00:00:00Z", None),
            ("2026-02-30T00:00:00Z", None),
            ("2026-04-31T00:00:00Z", None),
            ("2026-13-01T00:00:00Z", None),
            ("2026-00-10T00:00:00Z", None),
            ("2026-01-00T00:00:00Z", None),
            ("2026-01-01T-1:00:00Z", None),
            ("2026-01-01T00:-1:00Z", None),
            ("2026-01-01T00:00:-1Z", None),
            ("2026-01-01T00:60:00Z", None),
            ("2026-01-01T24:00:00Z", None),
        ] {
            assert_eq!(super::parse_utc_instant(value), expected, "{value}");
        }
    }

    #[tokio::test]
    async fn metrics_limits_opencode_go_requests_never_follow_redirects() {
        let target = FakeServer::start(vec![Reply::json(r#"{"usage":{}}"#)]).await;
        let origin = FakeServer::start(vec![
            Reply::status(307, "")
                .with_header("Location", &format!("{}/v1/usage", target.base_url())),
        ])
        .await;
        let client = OpenCodeGoClient::with_base_url(origin.base_url(), "test-key").unwrap();

        let error = client.usage_limits().await.expect_err("redirect refused");

        assert!(error.to_string().contains("307"), "{error}");
        assert!(target.requests().is_empty());
    }
}
