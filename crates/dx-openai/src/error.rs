//! Error classification shared by every OpenAI-compatible provider.

use std::time::Duration;

use dx_core::error::{ProviderError, ProviderFailure};
use futures_util::StreamExt;

use crate::wire::WireHooks;

/// Longest error summary kept, in characters.
const ERROR_BODY_LIMIT: usize = 512;
/// Most bytes read from an error response before summarizing it.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Deadline for reading an error response body.
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(10);

/// Requests one chat completion may send, including the first one.
pub const MAX_ATTEMPTS: u32 = 5;
/// Longest single wait a retry will sit out.
///
/// A provider asking for more than this is telling the caller to come back
/// later, so reporting the error is more useful than holding the turn open.
pub const MAX_RETRY_WAIT: Duration = Duration::from_secs(120);

/// Classify an HTTP status the same way for a response and for an in-band
/// stream error frame, so both reach the user with the same meaning.
pub fn status_error(status: u16, message: String, retry_after_ms: Option<u64>) -> ProviderError {
    match status {
        401 | 403 => ProviderError::Auth(message),
        404 => ProviderError::UnsupportedModel(message),
        429 => ProviderError::RateLimited {
            message,
            retry_after_ms,
        },
        // A provider that names its limit source reads it through its own hook
        // before this mapping runs, so the shared path leaves it unknown and
        // never retries on a guess.
        402 => ProviderError::PaymentRequired {
            message,
            retry_after_ms,
            limit_source: None,
        },
        other => ProviderError::Upstream {
            status: other,
            message,
        },
    }
}

/// Turn a request's status into an error, reading a bounded error body first.
///
/// A provider whose error envelope carries more than the status passes the hooks
/// that read it; every other provider gets the shared mapping.
pub async fn check_response_with(
    response: reqwest::Response,
    hooks: WireHooks,
) -> Result<reqwest::Response, ProviderError> {
    let status = response.status();

    if status.is_success() {
        return Ok(response);
    }

    let retry_after_ms = retry_after_ms(response.headers());

    let body = bounded_error_body(response).await;

    Err(classify(status.as_u16(), &body, retry_after_ms, hooks))
}

/// Turn a request's status into an error for a provider whose envelope adds
/// nothing to the shared mapping.
pub async fn check_response(
    response: reqwest::Response,
) -> Result<reqwest::Response, ProviderError> {
    check_response_with(response, WireHooks::default()).await
}

/// The `Retry-After` delay in milliseconds, when the header holds one.
///
/// Only the delta-seconds form is read. An HTTP-date carries no advantage over
/// reporting the error and would need a clock comparison to interpret.
fn retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers
        .get("retry-after")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(|seconds| seconds.saturating_mul(1000))
}

/// Classify a rejected request from its status and error body.
///
/// The status mapping and the generic codes are shared. A provider that ships
/// its own envelope supplies the hooks that read it, so a refusal it names keeps
/// its category, its wording, and its retry decision.
fn classify(
    status: u16,
    body: &str,
    retry_after_ms: Option<u64>,
    hooks: WireHooks,
) -> ProviderError {
    let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let payload = &parsed["error"];
    let summary = summarize(body);

    if let Some(refusal) = hooks.refusal
        && let Some(error) = refusal(status, payload, &summary, retry_after_ms)
    {
        return error;
    }

    status_error(status, summary, retry_after_ms).classified(payload_category(payload, hooks))
}

/// The category this payload names: the provider's own first, then the shared
/// codes.
fn payload_category(payload: &serde_json::Value, hooks: WireHooks) -> Option<ProviderFailure> {
    hooks
        .category
        .and_then(|provider| provider(payload))
        .or_else(|| structured_failure(payload))
}

/// Classify an error the provider reported inside the stream rather than in a
/// response status.
///
/// The frame carries the same payload a rejected request would, so it gets the
/// same classification. A frame without a usable status stays unclassified
/// rather than guessing one.
pub fn in_band_error(
    status: Option<u16>,
    payload: &serde_json::Value,
    message: String,
    hooks: WireHooks,
) -> ProviderError {
    let category = payload_category(payload, hooks);

    match status {
        Some(status) => status_error(status, message, None).classified(category),
        None => ProviderError::Other(format!("provider reported an error: {message}"))
            .classified(category),
    }
}

/// Recognize only structured, known codes.
///
/// A provider whose envelope names its own categories reads them through
/// [`WireHooks::category`] before this fallback runs.
pub fn structured_failure(payload: &serde_json::Value) -> Option<ProviderFailure> {
    [payload["code"].as_str(), payload["type"].as_str()]
        .into_iter()
        .flatten()
        .find_map(|code| match code {
            "insufficient_quota" | "subscription_sharing_usage_limit_exceeded" => {
                Some(ProviderFailure::QuotaExhausted)
            }
            "content_policy_violation"
            | "content_filter"
            | "subscription_sharing_user_not_eligible" => Some(ProviderFailure::PolicyBlocked),
            _ => None,
        })
}

/// How long to wait before re-sending a request the provider rejected.
///
/// `attempt` is the number of attempts already made, so the first rejection
/// arrives as `1`. A retry needs two things: an error class that was refused
/// before generation, and a header naming a wait short enough to sit out. Every
/// other case returns `None` and the error reaches the user unchanged.
///
/// A rate limit is retried on any compatible provider. A provider that refuses
/// in its own class supplies the hook that says which of those refusals a wait
/// can clear.
pub fn retry_delay(error: &ProviderError, attempt: u32, hooks: WireHooks) -> Option<Duration> {
    if attempt >= MAX_ATTEMPTS {
        return None;
    }

    let retry_after_ms = match error.unclassified() {
        ProviderError::RateLimited { retry_after_ms, .. } => (*retry_after_ms)?,
        _ => hooks.retry_wait?(error)?,
    };
    let delay = Duration::from_millis(retry_after_ms);

    (delay <= MAX_RETRY_WAIT).then_some(delay)
}

/// Read an error body through a byte cap and a short deadline.
///
/// The status and retry header are already known, so a huge or stalled error
/// body only costs a bounded wait and allocation before it is summarized.
pub async fn bounded_error_body(response: reqwest::Response) -> String {
    let mut stream = response.bytes_stream();
    let mut body = Vec::new();

    let read = async {
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else {
                break;
            };

            let room = MAX_ERROR_BODY_BYTES.saturating_sub(body.len());
            body.extend_from_slice(&chunk[..chunk.len().min(room)]);

            if body.len() >= MAX_ERROR_BODY_BYTES {
                break;
            }
        }
    };

    let _ = tokio::time::timeout(ERROR_BODY_TIMEOUT, read).await;

    String::from_utf8_lossy(&body).into_owned()
}

/// The error for a request that went quiet for longer than its idle deadline.
pub fn stalled(idle: Duration) -> ProviderError {
    ProviderError::Transport(format!(
        "the provider sent nothing for {} ms",
        idle.as_millis()
    ))
}

/// The transport error mapping lives with the HTTP client that produces it.
pub use dx_http::client::transport_error;

/// Collapse an error body into one bounded line so logs stay readable and do not
/// dump a whole HTML page.
pub fn summarize(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");

    if collapsed.is_empty() {
        return "the provider returned no error detail".to_owned();
    }

    if collapsed.chars().count() <= ERROR_BODY_LIMIT {
        return collapsed;
    }

    let truncated = collapsed.chars().take(ERROR_BODY_LIMIT).collect::<String>();

    format!("{truncated}…")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dx_core::error::ProviderError;

    use super::{MAX_ATTEMPTS, MAX_RETRY_WAIT, classify, retry_delay, summarize};
    use crate::wire::WireHooks;

    #[test]
    fn error_bodies_are_collapsed_and_bounded() {
        assert_eq!(summarize("a\n\nb   c"), "a b c");
        assert_eq!(summarize("   "), "the provider returned no error detail");

        let long = summarize(&"x".repeat(4096));

        assert!(long.chars().count() <= 513);
    }

    fn rate_limited(retry_after_ms: Option<u64>) -> ProviderError {
        ProviderError::RateLimited {
            message: "slow down".to_owned(),
            retry_after_ms,
        }
    }

    #[test]
    fn only_a_rejected_request_with_a_usable_header_is_retried() {
        type Case = (ProviderError, u32, Option<Duration>, &'static str);

        let cases: Vec<Case> = vec![
            (
                rate_limited(Some(1_000)),
                1,
                Some(Duration::from_secs(1)),
                "a 429 with a header waits",
            ),
            (
                rate_limited(None),
                1,
                None,
                "a 429 without a header is reported",
            ),
            (
                rate_limited(Some(1_000)),
                MAX_ATTEMPTS,
                None,
                "the attempt budget has run out",
            ),
            (
                rate_limited(Some(u64::MAX)),
                1,
                None,
                "an over-cap wait is reported instead of hanging",
            ),
            (
                ProviderError::Auth("bad key".to_owned()),
                1,
                None,
                "a rejected credential is not retried",
            ),
            (
                ProviderError::Upstream {
                    status: 500,
                    message: "boom".to_owned(),
                },
                1,
                None,
                "a 5xx has no retry arm",
            ),
            (
                ProviderError::PaymentRequired {
                    message: "no budget".to_owned(),
                    retry_after_ms: Some(1_000),
                    limit_source: Some("a_provider_limit".to_owned()),
                },
                1,
                None,
                "a payment refusal is only retried when the provider's hook says so",
            ),
        ];

        for (error, attempt, expected, label) in cases {
            assert_eq!(
                retry_delay(&error, attempt, WireHooks::default()),
                expected,
                "{label}: {error:?}"
            );
        }

        assert_eq!(MAX_RETRY_WAIT, Duration::from_secs(120));
    }

    #[test]
    fn a_bare_status_without_a_provider_envelope_keeps_the_generic_categories() {
        let hooks = WireHooks::default();

        // A body without metadata still classifies, without an actionable hint.
        let bare = classify(402, "no body detail", None, hooks);
        assert_eq!(bare.category(), None);
        assert_eq!(
            classify(403, "content policy violation", None, hooks).category(),
            None
        );
        assert_eq!(classify(429, "out of quota", None, hooks).category(), None);
        assert_eq!(
            classify(
                403,
                r#"{"error":{"code":"content_policy_violation"}}"#,
                None,
                hooks
            )
            .category(),
            Some(super::ProviderFailure::PolicyBlocked)
        );

        assert_eq!(
            bare.to_string(),
            "provider payment required: no body detail"
        );
    }
}
