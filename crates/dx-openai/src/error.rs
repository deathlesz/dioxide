//! Error classification shared by every OpenAI-compatible provider.

use std::time::Duration;

use dx_core::Secret;
use dx_core::error::{ProviderError, ProviderFailure};
use futures_util::StreamExt;

use crate::wire::WireHooks;

/// Longest error summary kept, in characters.
const ERROR_BODY_LIMIT: usize = 512;
/// Most bytes read from an error response before summarizing it.
const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
/// Deadline for reading an error response body.
const ERROR_BODY_TIMEOUT: Duration = Duration::from_secs(10);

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
            retry_after_ms,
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
    check_response_with_secret(response, hooks, None).await
}

/// As [`check_response_with`], scrubbing the request's bearer `secret` from any
/// provider text before it becomes a user-facing message.
pub async fn check_response_with_secret(
    response: reqwest::Response,
    hooks: WireHooks,
    secret: Option<&Secret>,
) -> Result<reqwest::Response, ProviderError> {
    let status = response.status();

    if status.is_success() {
        return Ok(response);
    }

    let retry_after_ms = parse_retry_after(response.headers());

    let body = bounded_error_body(response).await;

    Err(classify_with_secret(
        status.as_u16(),
        &body,
        retry_after_ms,
        hooks,
        secret.map(Secret::expose),
    ))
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
/// reporting the error and would need a clock comparison to interpret; a caller
/// that cannot parse a wait falls back to the bounded retry backoff.
pub fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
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
#[cfg(test)]
fn classify(
    status: u16,
    body: &str,
    retry_after_ms: Option<u64>,
    hooks: WireHooks,
) -> ProviderError {
    classify_with_secret(status, body, retry_after_ms, hooks, None)
}

/// As [`classify`], scrubbing the request's own bearer credential from any
/// provider text before it becomes a user-facing message.
///
/// Classification reads the raw body so a context-length or a provider code is
/// still recognized; only the message the user sees is redacted.
fn classify_with_secret(
    status: u16,
    body: &str,
    retry_after_ms: Option<u64>,
    hooks: WireHooks,
    secret: Option<&str>,
) -> ProviderError {
    let finish = |error: ProviderError| {
        tracing::warn!(status, category = ?error.category(), "provider error response");
        scrub(error, secret)
    };

    let parsed: serde_json::Value = serde_json::from_str(body).unwrap_or_default();
    let payload = &parsed["error"];
    let detail = error_detail(&parsed, secret);

    if let Some(refusal) = hooks.refusal
        && let Some(error) = refusal(status, payload, &detail, retry_after_ms)
    {
        return finish(error);
    }

    let mut category = payload_category(payload, hooks).or_else(|| structured_failure(&parsed));

    if category.is_none()
        && (status == 413 || matches!(status, 400 | 422))
        && (status == 413
            || dx_core::error::context_overflow_text(body)
            || payload["message"]
                .as_str()
                .is_some_and(dx_core::error::context_overflow_text))
    {
        category = Some(ProviderFailure::ContextOverflow);
    }

    finish(status_error(status, detail, retry_after_ms).classified(category))
}

/// The user-facing detail for a rejected response.
///
/// Only a message carried by the documented JSON error envelope is shown; a
/// body without a readable schema (HTML error pages, plain text) becomes a
/// generic message instead of being echoed.
fn error_detail(parsed: &serde_json::Value, secret: Option<&str>) -> String {
    if let Some(message) = parsed
        .get("error")
        .and_then(|error| match error {
            serde_json::Value::String(message) => Some(message.as_str()),
            error => error.get("message").and_then(serde_json::Value::as_str),
        })
        .map(str::trim)
        .filter(|message| !message.is_empty())
    {
        return summarize_redacted(message, secret);
    }

    "no error detail was provided".to_owned()
}

fn scrub(error: ProviderError, secret: Option<&str>) -> ProviderError {
    match secret {
        Some(secret) => redact_error(error, secret),
        None => error,
    }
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
    in_band_error_with_secret(status, payload, message, hooks, None)
}

/// As [`in_band_error`], scrubbing the request's bearer `secret` from any
/// provider text before it becomes a user-facing message.
pub fn in_band_error_with_secret(
    status: Option<u16>,
    payload: &serde_json::Value,
    message: String,
    hooks: WireHooks,
    secret: Option<&Secret>,
) -> ProviderError {
    let mut category = payload_category(payload, hooks);
    let overflow = status.is_none_or(|status| matches!(status, 400 | 413 | 422))
        && (status == Some(413) || dx_core::error::context_overflow_text(&message));

    if category.is_none() && overflow {
        category = Some(ProviderFailure::ContextOverflow);
    }

    tracing::warn!(?status, ?category, "provider in-band error");

    // An in-band error frame is bounded by the SSE frame limit, not by the
    // error-body limit an HTTP rejection goes through. Summarize it too, so a
    // huge provider message cannot grow an event or an error display.
    let secret = secret.map(Secret::expose);
    let message = summarize_redacted(&message, secret);
    let error = match status {
        Some(status) => status_error(status, message, None).classified(category),
        None => ProviderError::Other(format!("provider reported an error: {message}"))
            .classified(category),
    };

    scrub(error, secret)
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
            "context_length_exceeded"
            | "context_window_exceeded"
            | "context_overflow"
            | "max_context_length_exceeded"
            | "prompt_too_long"
            | "input_too_long" => Some(ProviderFailure::ContextOverflow),
            _ => None,
        })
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

/// Collapse an error body after scrubbing `secret`, so a token crossing the
/// summary limit cannot leave a visible prefix behind.
fn summarize_redacted(text: &str, secret: Option<&str>) -> String {
    match secret {
        Some(secret) => summarize(&redact(text, secret)),
        None => summarize(text),
    }
}

/// Collapse an error body into one bounded line for display.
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

/// Shortest needle [`redact`] replaces.
///
/// A bearer credential is a long token; a one- to three-character needle would
/// match ordinary words in a provider message and turn every mention of, say,
/// "key" into a placeholder. Values below this length are left alone because
/// they cannot be a realistic credential and scrubbing them would only corrupt
/// the message.
const MIN_REDACT_LEN: usize = 8;

/// Replace every occurrence of `needle` in `text` with a fixed placeholder.
///
/// A provider that echoes the request's bearer credential in an error body
/// would otherwise carry it into a user-facing message, a transcript, or a
/// diagnostic. The replacement is fixed text, so a scrub never reveals even the
/// length of what it removed. A needle shorter than [`MIN_REDACT_LEN`] is not
/// scrubbed: it is not a credential-shaped value and would match ordinary
/// words.
pub fn redact(text: &str, needle: &str) -> String {
    let needle = needle.trim();

    if needle.len() < MIN_REDACT_LEN || !text.contains(needle) {
        return text.to_owned();
    }

    text.replace(needle, "[redacted]")
}

/// Scrub `needle` from every textual payload of a classified error, leaving the
/// variant, its status, and its category intact.
///
/// Only the error's own user-facing text is rewritten; the classification a
/// caller reads is untouched, so redacting a message never changes a retry
/// decision or a failure category.
pub fn redact_error(error: ProviderError, needle: &str) -> ProviderError {
    let needle = needle.trim();

    if needle.len() < MIN_REDACT_LEN {
        return error;
    }

    match error {
        ProviderError::Classified(inner, category) => {
            redact_error(*inner, needle).classified(Some(category))
        }
        ProviderError::Auth(message) => ProviderError::Auth(redact(&message, needle)),
        ProviderError::UnsupportedModel(message) => {
            ProviderError::UnsupportedModel(redact(&message, needle))
        }
        ProviderError::RateLimited {
            message,
            retry_after_ms,
        } => ProviderError::RateLimited {
            message: redact(&message, needle),
            retry_after_ms,
        },
        ProviderError::PaymentRequired {
            message,
            retry_after_ms,
            limit_source,
        } => ProviderError::PaymentRequired {
            message: redact(&message, needle),
            retry_after_ms,
            limit_source: limit_source.map(|source| redact(&source, needle)),
        },
        ProviderError::Upstream {
            status,
            message,
            retry_after_ms,
        } => ProviderError::Upstream {
            status,
            message: redact(&message, needle),
            retry_after_ms,
        },
        ProviderError::MalformedStream(message) => {
            ProviderError::MalformedStream(redact(&message, needle))
        }
        ProviderError::MalformedToolCall { index, message } => ProviderError::MalformedToolCall {
            index,
            message: redact(&message, needle),
        },
        ProviderError::IncompleteStream(message) => {
            ProviderError::IncompleteStream(redact(&message, needle))
        }
        ProviderError::Other(message) => ProviderError::Other(redact(&message, needle)),
        ProviderError::Transport(message) => ProviderError::Transport(redact(&message, needle)),
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use dx_core::error::ProviderError;

    use super::{
        classify, classify_with_secret, parse_retry_after, redact, status_error, summarize,
    };
    use crate::wire::WireHooks;

    #[test]
    fn error_bodies_are_collapsed_and_bounded() {
        assert_eq!(summarize("a\n\nb   c"), "a b c");
        assert_eq!(summarize("   "), "the provider returned no error detail");

        let long = summarize(&"x".repeat(4096));

        assert!(long.chars().count() <= 513);
    }

    #[test]
    fn retry_after_parses_only_whole_delta_seconds() {
        use reqwest::header::HeaderMap;

        let header = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("retry-after", value.parse().expect("header value"));
            parse_retry_after(&headers)
        };

        let cases = [
            ("0", Some(0)),
            ("1", Some(1_000)),
            (" 1 ", Some(1_000)),
            ("120", Some(120_000)),
            ("121", Some(121_000)),
            ("300", Some(300_000)),
            ("18446744073709551615", Some(u64::MAX)),
            ("-1", None),
            ("0.5", None),
            ("Wed, 21 Oct 2015 07:28:00 GMT", None),
            ("abc", None),
            ("", None),
        ];

        for (value, expected) in cases {
            assert_eq!(header(value), expected, "Retry-After: {value:?}");
        }

        assert_eq!(parse_retry_after(&HeaderMap::new()), None);
    }

    #[test]
    fn an_upstream_status_keeps_the_retry_after_it_was_sent_with() {
        let error = status_error(503, "busy".to_owned(), Some(2_000));

        assert!(matches!(
            error,
            ProviderError::Upstream {
                status: 503,
                retry_after_ms: Some(2_000),
                ..
            }
        ));
    }

    #[test]
    fn a_huge_in_band_error_message_is_bounded_and_keeps_its_classification() {
        let payload = serde_json::json!({
            "code": "context_length_exceeded",
            "type": "invalid_request_error"
        });
        let message = format!("context length exceeded: {}", "x".repeat(100_000));
        let error = super::in_band_error(Some(400), &payload, message, WireHooks::default());

        assert!(error.is_context_overflow(), "{error:?}");
        assert!(
            error.to_string().chars().count() <= 600,
            "the error display kept {} characters",
            error.to_string().chars().count()
        );
        assert!(
            error.to_string().contains("context length exceeded"),
            "{error}"
        );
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
            "provider payment required: no error detail was provided"
        );
        assert!(!bare.to_string().contains("no body detail"), "{bare}");
    }

    #[test]
    fn only_schema_messages_are_shown_and_unstructured_bodies_stay_generic() {
        let schema = classify(
            500,
            r#"{"error":{"type":"server_error","message":"gateway is warming up"}}"#,
            None,
            WireHooks::default(),
        );
        assert!(
            schema.to_string().contains("gateway is warming up"),
            "{schema}"
        );
        assert!(!schema.to_string().contains("\"error\""), "{schema}");

        for body in [
            "<html><body><h1>500 Unable to connect</h1></body></html>",
            "plain text failure",
            r#"{"unexpected":"raw envelope"}"#,
        ] {
            let error = classify(500, body, None, WireHooks::default());
            let message = error.to_string();

            assert!(
                message.contains("provider returned HTTP 500"),
                "{body}: {message}"
            );
            assert!(
                message.contains("no error detail was provided"),
                "{body}: {message}"
            );
            assert!(!message.contains(body), "{body}: {message}");
        }
    }

    #[test]
    fn provider_warnings_exclude_response_content() {
        use crate::{RetryPolicy, RetryStage, Secret, retry_delay_for};
        use dx_core::error::ProviderFailure;

        let secret = Secret::new("sk-CANARY-BEARER");
        let message = format!("private-prompt {}", secret.expose());
        let payload = serde_json::json!({
            "code": "insufficient_quota", "message": message, "metadata": "other-secret"
        });
        let body = serde_json::json!({"error": payload}).to_string();
        let (reader, writer) = std::io::pipe().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(std::sync::Arc::new(writer))
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);
        let hooks = WireHooks::default();

        let http = classify_with_secret(429, &body, Some(1000), hooks, Some(secret.expose()));
        let stream =
            super::in_band_error_with_secret(Some(429), &payload, message, hooks, Some(&secret));
        drop(guard);

        for (error, stage) in [
            (http, RetryStage::Rejected),
            (stream, RetryStage::MidStream),
        ] {
            assert_eq!(error.category(), Some(ProviderFailure::QuotaExhausted));
            assert!(error.to_string().contains("private-prompt [redacted]"));
            assert_eq!(
                retry_delay_for(&error, 1, hooks, stage, RetryPolicy::default()),
                None
            );
        }

        let logged = std::io::read_to_string(reader).unwrap();
        assert!(logged.contains("provider error response"), "{logged}");
        assert!(logged.contains("provider in-band error"), "{logged}");
        assert!(
            logged.contains("429") && logged.contains("QuotaExhausted"),
            "{logged}"
        );
        for marker in [secret.expose(), "other-secret", "private-prompt"] {
            assert!(!logged.contains(marker), "{logged}");
        }
    }

    #[test]
    fn redact_removes_every_occurrence_and_never_reveals_the_secret() {
        let text = "bad key sk-CANARY-SECRET-1234 was rejected for sk-CANARY-SECRET-1234";

        let redacted = redact(text, "sk-CANARY-SECRET-1234");

        assert_eq!(redacted, "bad key [redacted] was rejected for [redacted]");
        assert!(!redacted.contains("CANARY-SECRET"));
        // A blank or too-short needle, or one the text never held, leaves the
        // text alone: a short value would match ordinary words.
        assert_eq!(redact(text, ""), text);
        assert_eq!(redact(text, "   "), text);
        assert_eq!(redact(text, "absent"), text);
        assert_eq!(redact("bad key rejected", "key"), "bad key rejected");
    }

    #[test]
    fn a_provider_body_echoing_the_request_secret_is_scrubbed_from_the_error() {
        let secret = "sk-CANARY-SECRET-TOKEN";
        let body = format!(
            r#"{{"error":{{"message":"the key {secret} is not allowed","type":"invalid_request_error"}}}}"#
        );

        let error = classify_with_secret(401, &body, None, WireHooks::default(), Some(secret));

        let message = error.to_string();
        assert!(
            message.contains("provider authentication failed"),
            "{message}"
        );
        assert!(!message.contains(secret), "the secret leaked: {message}");
        assert!(message.contains("[redacted]"), "{message}");
        assert!(matches!(error, ProviderError::Auth(_)), "{error:?}");
    }

    #[test]
    fn redaction_keeps_the_status_and_category_a_retry_decision_reads() {
        let secret = "sk-CANARY-SECRET-TOKEN";
        let body = format!(r#"{{"error":{{"message":"{secret}: context length exceeded"}}}}"#);

        let error = classify_with_secret(400, &body, None, WireHooks::default(), Some(secret));

        assert_eq!(
            error.category(),
            Some(super::ProviderFailure::ContextOverflow),
            "{error:?}"
        );
        assert!(error.is_context_overflow(), "{error:?}");
        assert!(!error.to_string().contains(secret), "{error}");
        assert!(matches!(
            error.unclassified(),
            ProviderError::Upstream { status: 400, .. }
        ));
    }
}
