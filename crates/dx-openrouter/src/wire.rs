//! What OpenRouter adds to the shared chat-completions wire.

use dx_core::error::{ProviderError, ProviderFailure};
use dx_core::provider::{ProviderRequest, ReasoningEffort};
use dx_openai::error::structured_failure;
use dx_openai::messages::request_body;
use dx_openai::wire::WireHooks;
use serde_json::{Value, json};

/// The limit source that clears on its own.
///
/// An in-flight budget is a concurrency allowance, so waiting out the header's
/// delay can succeed. Credits and key limits are only fixed by the user.
const IN_FLIGHT_BUDGET: &str = "openrouter_in_flight_budget";

/// The OpenRouter body: the shared chat-completions fields plus the usage and
/// reasoning spellings OpenRouter asks for.
pub fn chat_body(request: &ProviderRequest) -> Result<Value, ProviderError> {
    let mut body = request_body(request)?;

    // OpenRouter reports token counts and its own cost fields in the `usage`
    // object of the last frame, but only when the request asks for it.
    body["usage"] = json!({ "include": true });

    match request.reasoning {
        ReasoningEffort::Default => {}
        ReasoningEffort::Off => body["reasoning"] = json!({ "enabled": false }),
        effort => {
            let value = request.reasoning_value.as_deref().unwrap_or(effort.label());

            body["reasoning"] = json!({ "effort": value });
        }
    }

    Ok(body)
}

/// The hooks OpenRouter needs from the shared transport.
pub fn hooks() -> WireHooks {
    WireHooks {
        category: Some(envelope_failure),
        refusal: Some(refusal),
        retry_wait: Some(retry_wait),
        ..WireHooks::default()
    }
}

/// Classify a payment refusal OpenRouter names a limit source for.
///
/// A limit that waiting cannot clear reads as the fix the user has to make; an
/// in-flight budget keeps the provider's own wording because a retry follows.
fn refusal(
    status: u16,
    payload: &Value,
    summary: &str,
    retry_after_ms: Option<u64>,
) -> Option<ProviderError> {
    if status != 402 {
        return None;
    }

    // Only a named limit is OpenRouter's to explain; a payment refusal without
    // one is what the shared mapping already reports.
    let limit_source = limit_source(payload)?;
    let message = if limit_source == IN_FLIGHT_BUDGET {
        summary.to_owned()
    } else {
        format!(
            "{summary} (the `{limit_source}` limit is exhausted; waiting cannot clear it, so add \
             credits or raise the limit and retry)"
        )
    };
    let category = envelope_failure(payload).or_else(|| structured_failure(payload));

    Some(
        ProviderError::PaymentRequired {
            message,
            retry_after_ms,
            limit_source: Some(limit_source),
        }
        .classified(category),
    )
}

/// The wait an in-flight budget refusal named, when a retry can clear it.
fn retry_wait(error: &ProviderError) -> Option<u64> {
    match error.unclassified() {
        ProviderError::PaymentRequired {
            retry_after_ms,
            limit_source,
            ..
        } if limit_source.as_deref() == Some(IN_FLIGHT_BUDGET) => *retry_after_ms,
        _ => None,
    }
}

/// The failure categories OpenRouter names in its error metadata.
fn envelope_failure(payload: &Value) -> Option<ProviderFailure> {
    match limit_source(payload).as_deref() {
        Some("openrouter_credits") => return Some(ProviderFailure::CreditsExhausted),
        Some(IN_FLIGHT_BUDGET) => return Some(ProviderFailure::QuotaExhausted),
        _ => {}
    }

    // OpenRouter's ModerationError envelope includes both fields. Only test
    // their shape; the flagged input itself must never reach the TUI bridge.
    let moderation = &payload["metadata"];

    if moderation["flagged_input"].is_string()
        && moderation["reasons"]
            .as_array()
            .is_some_and(|reasons| !reasons.is_empty() && reasons.iter().all(Value::is_string))
    {
        return Some(ProviderFailure::PolicyBlocked);
    }

    None
}

/// OpenRouter's own name for the limit behind a payment refusal, if it names one.
fn limit_source(payload: &Value) -> Option<String> {
    let source = payload.get("metadata")?.get("limit_source")?;

    source
        .as_str()
        .map(str::trim)
        .filter(|source| !source.is_empty())
        .map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use dx_core::error::{ProviderError, ProviderFailure};
    use dx_core::message::Message;
    use dx_core::provider::{ProviderRequest, ReasoningEffort};
    use serde_json::json;

    use super::{chat_body, refusal, retry_wait};

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "vendor/model".to_owned(),
            system: String::new(),
            messages: vec![Message::user_text("go")].into(),
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: None,
        }
    }

    #[test]
    fn the_body_asks_for_usage_in_the_openrouter_spelling() {
        let body = chat_body(&request()).unwrap();

        assert_eq!(body["usage"], json!({ "include": true }));
        assert!(body.get("stream_options").is_none());
    }

    #[test]
    fn the_reasoning_object_sends_the_openrouter_spellings() {
        let mut prompt = request();

        assert!(chat_body(&prompt).unwrap().get("reasoning").is_none());

        prompt.reasoning = ReasoningEffort::Off;
        assert_eq!(
            chat_body(&prompt).unwrap()["reasoning"],
            json!({ "enabled": false })
        );

        for (effort, expected) in [
            (ReasoningEffort::Minimal, "minimal"),
            (ReasoningEffort::Low, "low"),
            (ReasoningEffort::Medium, "medium"),
            (ReasoningEffort::High, "high"),
            (ReasoningEffort::XHigh, "xhigh"),
            (ReasoningEffort::Max, "max"),
        ] {
            prompt.reasoning = effort;
            assert_eq!(
                chat_body(&prompt).unwrap()["reasoning"],
                json!({ "effort": expected })
            );
        }
    }

    #[test]
    fn a_mapped_level_sends_the_provider_value() {
        let mut prompt = request();

        prompt.reasoning = ReasoningEffort::High;
        prompt.reasoning_value = Some("adaptive".to_owned());

        assert_eq!(
            chat_body(&prompt).unwrap()["reasoning"],
            json!({ "effort": "adaptive" })
        );

        prompt.reasoning = ReasoningEffort::Off;

        assert_eq!(
            chat_body(&prompt).unwrap()["reasoning"],
            json!({ "enabled": false })
        );
    }

    #[test]
    fn a_payment_refusal_keeps_its_limit_source_and_reads_actionably() {
        let body = json!({
            "code": 402,
            "message": "Insufficient credits",
            "metadata": { "limit_source": "openrouter_credits" },
        });

        let credits = refusal(402, &body, "Insufficient credits", Some(0)).expect("a refusal");

        assert_eq!(credits.category(), Some(ProviderFailure::CreditsExhausted));
        assert_eq!(retry_wait(&credits), None);
        match credits.unclassified() {
            ProviderError::PaymentRequired {
                limit_source,
                message,
                ..
            } => {
                assert_eq!(limit_source.as_deref(), Some("openrouter_credits"));
                assert!(message.contains("Insufficient credits"), "{message}");
                assert!(message.contains("waiting cannot clear it"), "{message}");
            }
            other => panic!("expected a payment refusal: {other:?}"),
        }

        // An in-flight budget keeps the provider's wording: it is retried, so
        // the warning says what is happening instead of the message.
        let in_flight = refusal(
            402,
            &json!({
                "message": "in flight budget",
                "metadata": { "limit_source": "openrouter_in_flight_budget" },
            }),
            "in flight budget",
            Some(2_000),
        )
        .expect("a refusal");

        assert_eq!(in_flight.category(), Some(ProviderFailure::QuotaExhausted));
        assert_eq!(retry_wait(&in_flight), Some(2_000));
        match in_flight.unclassified() {
            ProviderError::PaymentRequired {
                limit_source,
                message,
                retry_after_ms,
            } => {
                assert_eq!(limit_source.as_deref(), Some("openrouter_in_flight_budget"));
                assert!(message.contains("in flight budget"), "{message}");
                assert!(
                    !message.contains("waiting cannot clear it"),
                    "a retryable limit must not claim waiting is useless: {message}"
                );
                assert_eq!(*retry_after_ms, Some(2_000));
            }
            other => panic!("expected a payment refusal: {other:?}"),
        }
    }

    #[test]
    fn a_refusal_without_metadata_falls_back_to_the_shared_mapping() {
        // No limit source and no moderation envelope: the shared status mapping
        // and its generic codes stay in charge.
        assert!(refusal(402, &json!({}), "no body detail", None).is_none());
        assert!(refusal(403, &json!({ "metadata": {} }), "denied", None).is_none());
        assert!(refusal(403, &json!({ "code": 403 }), "denied", None).is_none());
    }
}
