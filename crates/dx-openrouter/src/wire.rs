//! What OpenRouter adds to the shared chat-completions wire.

use dx_core::error::{ProviderError, ProviderFailure};
use dx_core::provider::{CachePolicy, ProviderRequest, ReasoningEffort};
use dx_openai::error::structured_failure;
use dx_openai::messages::request_body;
use dx_openai::wire::WireHooks;
use serde_json::{Value, json};

/// OpenRouter's limit source that is exhausted until the user adds credits.
const CREDITS_EXHAUSTED: &str = "openrouter_credits";

/// The limit source that clears on its own.
///
/// An in-flight budget is a concurrency allowance, so waiting out the header's
/// delay can succeed. Credits and key limits are only fixed by the user.
const IN_FLIGHT_BUDGET: &str = "openrouter_in_flight_budget";

/// OpenRouter's maximum length for `session_id` (in bytes).
const MAX_SESSION_ID_BYTES: usize = 256;

/// Alibaba-hosted models on OpenRouter that require explicit per-block
/// `cache_control` breakpoints (snapshot endpoints are excluded).
const ALIBABA_EXPLICIT_CACHE_MODELS: &[&str] = &[
    "deepseek/deepseek-v3.2",
    "qwen/qwen3-max",
    "qwen/qwen-plus",
    "qwen/qwen3.6-plus",
    "qwen/qwen3-coder-plus",
    "qwen/qwen3-coder-flash",
];

/// The OpenRouter body: the shared chat-completions fields plus the usage,
/// reasoning, sticky-routing, and prompt-caching spellings OpenRouter asks for.
pub fn chat_body(request: &ProviderRequest) -> Result<Value, ProviderError> {
    let mut body = request_body(request)?;

    // OpenRouter reports token counts and its own cost fields in the `usage`
    // object of the last frame, but only when the request asks for it.
    body["usage"] = json!({ "include": true });

    if let Some(id) = request
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        body["session_id"] = json!(truncate_utf8(id, MAX_SESSION_ID_BYTES));
    }

    if request.cache_policy == CachePolicy::Default {
        apply_prompt_caching(&request.model, &mut body);
    }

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

fn apply_prompt_caching(model: &str, body: &mut Value) {
    let normalized = model.trim().strip_prefix('~').unwrap_or(model.trim());

    if normalized.starts_with("anthropic/") {
        body["cache_control"] = json!({ "type": "ephemeral" });

        return;
    }

    let base_slug = normalized.split(':').next().unwrap_or(normalized);

    if ALIBABA_EXPLICIT_CACHE_MODELS.contains(&base_slug) {
        attach_trailing_cache_breakpoint(body);
    }
}

/// Mark the last text block of the last `user` or `system` message with
/// `cache_control: { "type": "ephemeral" }`, leaving all other messages intact.
fn attach_trailing_cache_breakpoint(body: &mut Value) {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return;
    };

    for message in messages.iter_mut().rev() {
        let Some(role) = message.get("role").and_then(Value::as_str) else {
            continue;
        };

        if role != "user" && role != "system" {
            continue;
        }

        let Some(content) = message.get_mut("content") else {
            continue;
        };

        match content {
            Value::String(text) if !text.is_empty() => {
                let owned = std::mem::take(text);

                *content = json!([{
                    "type": "text",
                    "text": owned,
                    "cache_control": { "type": "ephemeral" },
                }]);

                return;
            }
            Value::Array(parts) => {
                for part in parts.iter_mut().rev() {
                    if part.get("type").and_then(Value::as_str) == Some("text")
                        && let Some(object) = part.as_object_mut()
                    {
                        object.insert("cache_control".to_owned(), json!({ "type": "ephemeral" }));

                        return;
                    }
                }
            }
            _ => {}
        }
    }
}

fn truncate_utf8(input: &str, max_bytes: usize) -> &str {
    if input.len() <= max_bytes {
        return input;
    }

    let mut end = max_bytes;
    while !input.is_char_boundary(end) {
        end -= 1;
    }

    &input[..end]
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

/// Classify a payment or moderation refusal OpenRouter names.
///
/// A limit that waiting cannot clear reads as the fix the user has to make; an
/// in-flight budget keeps the provider's own wording because a retry follows.
/// A moderation refusal carries a fixed diagnostic so the flagged prompt never
/// reaches a user-facing message.
fn refusal(
    status: u16,
    payload: &Value,
    summary: &str,
    retry_after_ms: Option<u64>,
) -> Option<ProviderError> {
    if is_moderation(payload) {
        return Some(
            ProviderError::Auth(
                "the provider refused the request because the input was flagged by moderation \
                 policy"
                    .to_owned(),
            )
            .classified(Some(ProviderFailure::PolicyBlocked)),
        );
    }

    if status != 402 {
        return None;
    }

    // Only a named limit is OpenRouter's to explain; a payment refusal without
    // one is what the shared mapping already reports.
    let source = limit_source(payload)?;
    let (limit_source, message) = if source == CREDITS_EXHAUSTED {
        (
            Some(source),
            format!(
                "{summary} (the `{CREDITS_EXHAUSTED}` limit is exhausted; waiting cannot clear \
                 it, so add credits or raise the limit and retry)"
            ),
        )
    } else if source == IN_FLIGHT_BUDGET {
        (Some(source), summary.to_owned())
    } else {
        (
            None,
            "the provider reported a spending limit; add credits or raise the limit and retry"
                .to_owned(),
        )
    };
    let category = envelope_failure(payload).or_else(|| structured_failure(payload));

    Some(
        ProviderError::PaymentRequired {
            message,
            retry_after_ms,
            limit_source,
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
        Some(CREDITS_EXHAUSTED) => return Some(ProviderFailure::CreditsExhausted),
        Some(IN_FLIGHT_BUDGET) => return Some(ProviderFailure::QuotaExhausted),
        _ => {}
    }

    // OpenRouter's ModerationError envelope includes both fields. Only test
    // their shape; the flagged input itself must never reach the TUI bridge.
    if is_moderation(payload) {
        return Some(ProviderFailure::PolicyBlocked);
    }

    None
}

/// Whether the payload is OpenRouter's moderation refusal envelope.
///
/// Only the presence and shape of the metadata are tested; the flagged input
/// value itself is never copied into a diagnostic.
fn is_moderation(payload: &Value) -> bool {
    let moderation = &payload["metadata"];

    moderation["flagged_input"].is_string()
        && moderation["reasons"]
            .as_array()
            .is_some_and(|reasons| !reasons.is_empty() && reasons.iter().all(Value::is_string))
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
    use dx_core::metrics::{ContextBucketCounts, context};
    use dx_core::provider::{ProviderRequest, ReasoningEffort};
    use serde_json::json;

    use super::{chat_body, refusal, retry_wait};

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "vendor/model".to_owned(),
            system: String::new(),
            messages: vec![Message::user_text("go")].into(),
            tools: Vec::new(),
            supports_parallel_tool_calls: None,
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: None,
            cache_policy: dx_core::CachePolicy::Default,
            measurement: None,
            automatic_retries: true,
        }
    }

    #[test]
    fn session_id_is_sent_and_capped_to_256_bytes() {
        let mut prompt = request();

        assert!(chat_body(&prompt).unwrap().get("session_id").is_none());

        prompt.session_id = Some("  ses_abc  ".to_owned());
        assert_eq!(chat_body(&prompt).unwrap()["session_id"], json!("ses_abc"));

        let long = "x".repeat(300);
        prompt.session_id = Some(long);
        let sent = chat_body(&prompt).unwrap()["session_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(sent.len(), 256);
    }

    #[test]
    fn prompt_caching_targets_anthropic_and_alibaba_models_only() {
        let mut prompt = request();
        prompt.system = "system prompt".to_owned();

        // Anthropic uses top-level automatic caching.
        prompt.model = "anthropic/claude-sonnet-5.5".to_owned();
        let anthropic = chat_body(&prompt).unwrap();
        assert_eq!(anthropic["cache_control"], json!({ "type": "ephemeral" }));

        // Disabled policy omits cache_control.
        prompt.cache_policy = dx_core::CachePolicy::Disable;
        let disabled = chat_body(&prompt).unwrap();
        assert!(disabled.get("cache_control").is_none());

        // Alibaba explicit-cache models place a breakpoint on the trailing user/system text block.
        prompt.cache_policy = dx_core::CachePolicy::Default;
        prompt.model = "qwen/qwen3-coder-plus:nitro".to_owned();
        let alibaba = chat_body(&prompt).unwrap();
        assert!(alibaba.get("cache_control").is_none());
        let last_msg = alibaba["messages"].as_array().unwrap().last().unwrap();
        assert_eq!(
            last_msg["content"],
            json!([{
                "type": "text",
                "text": "go",
                "cache_control": { "type": "ephemeral" }
            }])
        );

        // A disabled policy leaves the Alibaba messages untouched as well.
        prompt.cache_policy = dx_core::CachePolicy::Disable;
        let disabled_alibaba = chat_body(&prompt).unwrap();
        assert_eq!(
            disabled_alibaba["messages"]
                .as_array()
                .unwrap()
                .last()
                .unwrap()["content"],
            json!("go"),
            "a disabled policy must not rewrite message content into blocks"
        );
        prompt.cache_policy = dx_core::CachePolicy::Default;

        // Implicit-caching models (OpenAI, Gemini, DeepSeek non-v3.2, etc.) stay untouched.
        prompt.model = "openai/gpt-5.6".to_owned();
        let implicit = chat_body(&prompt).unwrap();
        assert!(implicit.get("cache_control").is_none());
        assert_eq!(
            implicit["messages"].as_array().unwrap().last().unwrap()["content"],
            json!("go")
        );
    }

    #[test]
    fn metrics_context_counts_alibaba_cache_control_array_part() {
        let mut prompt = request();

        prompt.model = "qwen/qwen3-coder-plus:nitro".to_owned();
        prompt.system = "system prompt".to_owned();

        let body = chat_body(&prompt).unwrap();
        let last_message = body["messages"].as_array().unwrap().last().unwrap();

        assert_eq!(
            last_message["content"],
            json!([{
                "type": "text",
                "text": "go",
                "cache_control": { "type": "ephemeral" }
            }])
        );
        assert_eq!(
            context::openai(&body),
            ContextBucketCounts {
                instructions: "system prompt".len() as u64,
                conversation: "go".len() as u64,
                ..ContextBucketCounts::default()
            }
        );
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
    fn an_unknown_limit_source_is_not_stored_or_echoed() {
        let sentinel = "PRIVATE-PAYMENT-SENTINEL";
        let error = refusal(
            402,
            &json!({ "message": "payment required", "metadata": { "limit_source": sentinel } }),
            "payment required",
            None,
        )
        .expect("a payment refusal");

        match error.unclassified() {
            ProviderError::PaymentRequired {
                limit_source,
                message,
                ..
            } => {
                assert_eq!(*limit_source, None);
                assert!(!message.contains(sentinel), "{message}");
            }
            other => panic!("expected a payment refusal: {other:?}"),
        }
        assert!(!format!("{error:?}").contains(sentinel));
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
