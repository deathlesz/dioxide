//! What LiteLLM adds to the shared chat-completions wire.
//!
//! The request is the shared OpenAI chat body plus token usage reporting and a
//! flat reasoning effort. LiteLLM's own refusals (`budget_exceeded`, key/team
//! model-access denial) are classified before the shared status mapping and
//! context-overflow detection run, so a spent budget or a denied model is never
//! mistaken for an overflow or retried.
//!
//! The refusal messages are fixed text instead of the gateway's error summary:
//! a gateway may echo request headers or the API key in its error body, and
//! provider diagnostics must never relay a credential or raw response text.

use dx_core::error::{ProviderError, ProviderFailure};
use dx_core::provider::{ProviderRequest, ReasoningEffort};
use dx_openai::messages::request_body;
use dx_openai::wire::WireHooks;
use serde_json::{Value, json};

/// LiteLLM error types that mean the key or team cannot use the model.
const MODEL_ACCESS_DENIED: &[&str] = &["key_model_access_denied", "team_model_access_denied"];

/// LiteLLM error type for a spent key or team budget.
const BUDGET_EXCEEDED: &str = "budget_exceeded";

/// The LiteLLM body: the shared chat-completions fields plus usage reporting
/// and the flat reasoning effort.
pub fn chat_body(request: &ProviderRequest) -> Result<Value, ProviderError> {
    let mut body = request_body(request)?;

    // LiteLLM includes `usage.cost` in the last frame only when asked through
    // `stream_options`, which is also the standard OpenAI usage request.
    body["stream_options"] = json!({ "include_usage": true });

    match request.reasoning {
        // Sending no effort field leaves the gateway's own default in place.
        ReasoningEffort::Default => {}
        ReasoningEffort::Off => body["reasoning_effort"] = json!("none"),
        effort => {
            let value = request.reasoning_value.as_deref().unwrap_or(effort.label());

            body["reasoning_effort"] = json!(value);
        }
    }

    Ok(body)
}

/// The hooks LiteLLM chat requests need from the shared transport.
pub fn hooks() -> WireHooks {
    WireHooks {
        category: Some(category),
        refusal: Some(refusal),
        ..WireHooks::default()
    }
}

/// The hooks for a LiteLLM catalogue read.
///
/// A rejected or forbidden catalogue read carries the login hint the user can
/// act on; every other status uses the shared mapping and the chat hooks.
pub fn catalog_hooks() -> WireHooks {
    WireHooks {
        category: Some(category),
        refusal: Some(catalog_refusal),
        ..WireHooks::default()
    }
}

/// Whether the error payload names one of `kinds` in `type` or `code`.
fn carries_kind(payload: &Value, kinds: &[&str]) -> bool {
    ["type", "code"].into_iter().any(|key| {
        payload
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .is_some_and(|value| kinds.iter().any(|kind| value.eq_ignore_ascii_case(kind)))
    })
}

fn is_budget_exceeded(payload: &Value) -> bool {
    carries_kind(payload, &[BUDGET_EXCEEDED])
}

fn is_model_access_denied(payload: &Value) -> bool {
    carries_kind(payload, MODEL_ACCESS_DENIED)
}

/// The failure category LiteLLM names, read before the shared codes.
///
/// The generic 422 path would otherwise read a `budget_exceeded` rejection as
/// a context overflow when the wording mentions tokens, so the category is set
/// here for rejected requests and in-band error frames alike. An explicit
/// permanent category is authoritative over message text, so an in-band frame
/// classification also keeps its wording from being read as an overflow.
fn category(payload: &Value) -> Option<ProviderFailure> {
    if is_budget_exceeded(payload) {
        return Some(ProviderFailure::CreditsExhausted);
    }

    if is_model_access_denied(payload) {
        return Some(ProviderFailure::PolicyBlocked);
    }

    None
}

/// Classify a LiteLLM refusal the shared status mapping cannot explain.
///
/// The messages never include the gateway's summary: it may echo the bearer
/// key or request headers, and the fixed text already tells the user what to
/// do. The shared 422 path reads context-overflow wording from the message,
/// so a fixed message also keeps a spent budget from turning into an overflow
/// the agent tries to compact away.
fn refusal(
    status: u16,
    payload: &Value,
    _summary: &str,
    retry_after_ms: Option<u64>,
) -> Option<ProviderError> {
    if is_model_access_denied(payload) {
        return Some(
            ProviderError::Auth(
                "the LiteLLM key or team is not allowed to use this model; run `dx login \
                 litellm` or `/login litellm` with a key that has model access"
                    .to_owned(),
            )
            .classified(Some(ProviderFailure::PolicyBlocked)),
        );
    }

    if matches!(status, 422 | 429) && is_budget_exceeded(payload) {
        return Some(
            ProviderError::Upstream {
                status,
                message: "the LiteLLM key budget is exhausted; raise the budget or reset it \
                          and retry"
                    .to_owned(),
                retry_after_ms,
            }
            .classified(Some(ProviderFailure::CreditsExhausted)),
        );
    }

    None
}

fn catalog_refusal(
    status: u16,
    payload: &Value,
    summary: &str,
    retry_after_ms: Option<u64>,
) -> Option<ProviderError> {
    match status {
        401 => Some(ProviderError::Auth(
            "LiteLLM rejected the credential for the model catalog; run `dx login litellm` or \
             `/login litellm`"
                .to_owned(),
        )),
        403 => Some(ProviderError::Auth(
            "LiteLLM denied access to the model catalog; this key cannot list models or use \
             them (run `/login litellm` with a key that has model access)"
                .to_owned(),
        )),
        _ => refusal(status, payload, summary, retry_after_ms),
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dx_core::error::{ProviderError, ProviderFailure};
    use dx_core::message::Message;
    use dx_core::provider::{ProviderRequest, ReasoningEffort};
    use dx_openai::error::in_band_error;
    use dx_openai::retry::{RetryPolicy, RetryStage, retry_delay_with};
    use serde_json::json;

    use super::{catalog_refusal, category, chat_body, hooks, is_budget_exceeded, refusal};

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "gpt-4o".to_owned(),
            system: String::new(),
            messages: vec![Message::user_text("hello")].into(),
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

    fn delay(error: &ProviderError) -> Option<Duration> {
        retry_delay_with(
            error,
            1,
            hooks(),
            RetryStage::Rejected,
            RetryPolicy::default(),
            0.0,
        )
    }

    #[test]
    fn the_body_asks_for_usage_and_never_sends_session_or_cache_fields() {
        let mut prompt = request();

        prompt.session_id = Some("ses_conversation".to_owned());

        let body = chat_body(&prompt).unwrap();

        assert_eq!(body["stream_options"], json!({ "include_usage": true }));
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["model"], json!("gpt-4o"));
        assert!(body.get("session_id").is_none());
        assert!(body.get("cache_control").is_none());
        assert!(body.get("usage").is_none());
        assert!(body.get("reasoning").is_none());
        assert!(body.get("reasoning_effort").is_none());
        assert!(!body.to_string().contains("ses_conversation"));
    }

    #[test]
    fn the_body_omits_parallel_tool_calls_for_unknown_capability() {
        let mut prompt = request();

        prompt.tools = vec![dx_core::tool::ToolSpec {
            name: "read_file".to_owned(),
            description: "reads".to_owned(),
            parameters: json!({ "type": "object" }),
        }];

        let body = chat_body(&prompt).unwrap();

        assert!(body.get("tools").is_some());
        assert!(body.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn the_reasoning_effort_is_flat_with_none_for_off() {
        let mut prompt = request();

        prompt.reasoning = ReasoningEffort::Off;
        assert_eq!(
            chat_body(&prompt).unwrap()["reasoning_effort"],
            json!("none")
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
                chat_body(&prompt).unwrap()["reasoning_effort"],
                json!(expected)
            );
        }

        prompt.reasoning = ReasoningEffort::High;
        prompt.reasoning_value = Some("adaptive".to_owned());
        assert_eq!(
            chat_body(&prompt).unwrap()["reasoning_effort"],
            json!("adaptive")
        );

        // A configured value never overrides Off's "none".
        prompt.reasoning = ReasoningEffort::Off;
        assert_eq!(
            chat_body(&prompt).unwrap()["reasoning_effort"],
            json!("none")
        );
    }

    #[test]
    fn a_budget_refusal_is_non_retryable_on_422_and_429() {
        for status in [422, 429] {
            let payload = json!({
                "message": "Budget has been exceeded! Current cost: 1.0",
                "type": "budget_exceeded",
                "code": "422",
            });
            let error = refusal(status, &payload, "Budget has been exceeded!", Some(5_000))
                .expect("a budget refusal");

            assert_eq!(error.category(), Some(ProviderFailure::CreditsExhausted));

            let message = error.to_string();

            assert!(
                message.contains("the LiteLLM key budget is exhausted"),
                "{message}"
            );
            assert!(message.contains("raise the budget"), "{message}");
            assert!(
                !message.contains("Budget has been exceeded!"),
                "the gateway's own summary is not relayed: {message}"
            );
            assert!(!error.is_context_overflow(), "{error:?}");
            assert_eq!(delay(&error), None, "status {status} must not be retried");

            match error.unclassified() {
                ProviderError::Upstream {
                    status: reported,
                    retry_after_ms,
                    ..
                } => {
                    assert_eq!(*reported, status);
                    assert_eq!(*retry_after_ms, Some(5_000));
                }
                other => panic!("expected an upstream refusal: {other:?}"),
            }
        }
    }

    #[test]
    fn budget_exceeded_is_found_in_type_or_code_and_only_on_422_429_for_refusals() {
        assert!(is_budget_exceeded(&json!({ "type": "budget_exceeded" })));
        assert!(is_budget_exceeded(&json!({ "code": "budget_exceeded" })));
        assert!(is_budget_exceeded(&json!({ "type": " BUDGET_EXCEEDED " })));
        assert!(!is_budget_exceeded(&json!({ "code": "422" })));

        // A status outside the budget refusal path falls through to the shared
        // mapping, while the category hook still keeps it non-retryable.
        assert!(refusal(400, &json!({ "type": "budget_exceeded" }), "spent", None).is_none());
        assert_eq!(
            category(&json!({ "type": "budget_exceeded" })),
            Some(ProviderFailure::CreditsExhausted)
        );
    }

    #[test]
    fn a_budget_exceeded_422_is_not_reclassified_as_a_context_overflow() {
        // The generic 422 path reads "context length" wording as an overflow.
        // The permanent category must keep the refusal's own meaning for a
        // rejected request and an in-band error frame alike.
        let payload = json!({
            "type": "budget_exceeded",
            "message": "Budget exceeded before the context length was reached"
        });
        let summary = "Budget exceeded before the context length was reached";
        let error = refusal(422, &payload, summary, None).expect("a budget refusal");

        assert_eq!(error.category(), Some(ProviderFailure::CreditsExhausted));
        assert!(!error.is_context_overflow(), "{error:?}");
        assert_eq!(delay(&error), None);
        assert!(
            !error.to_string().contains("context length"),
            "the overflow wording is dropped: {error}"
        );
        assert!(error.to_string().contains("budget is exhausted"), "{error}");

        let in_band = in_band_error(Some(422), &payload, summary.to_owned(), hooks());

        assert_eq!(in_band.category(), Some(ProviderFailure::CreditsExhausted));
        assert!(
            !in_band.is_context_overflow(),
            "an in-band budget refusal is never a context overflow: {in_band:?}"
        );
        assert_eq!(delay(&in_band), None);

        let ordinary = in_band_error(
            Some(422),
            &json!({}),
            "Budget has been exceeded!".to_owned(),
            hooks(),
        );

        assert!(!ordinary.is_context_overflow(), "{ordinary:?}");
    }

    #[test]
    fn refusal_messages_never_relay_a_secret_from_the_gateway_body() {
        let secret = "sk-litellm-CANARY-SECRET-TOKEN";
        let summary = format!("Budget exceeded for key {secret}");

        for status in [422, 429] {
            let error = refusal(
                status,
                &json!({ "type": "budget_exceeded", "message": summary }),
                &summary,
                None,
            )
            .expect("a budget refusal");
            let message = error.to_string();

            assert!(!message.contains(secret), "{message}");
            assert!(message.contains("key budget is exhausted"), "{message}");
        }

        for kind in ["key_model_access_denied", "team_model_access_denied"] {
            let error = refusal(
                403,
                &json!({ "type": kind, "message": summary }),
                &summary,
                None,
            )
            .expect("a model access denial");
            let message = error.to_string();

            assert!(!message.contains(secret), "{message}");
            assert!(
                message.contains("not allowed to use this model"),
                "{message}"
            );
        }
    }

    #[test]
    fn a_model_access_denial_is_a_non_retryable_auth_refusal() {
        for kind in ["key_model_access_denied", "team_model_access_denied"] {
            for key in ["type", "code"] {
                let payload = json!({ key: kind, "message": "model denied" });
                let error = refusal(403, &payload, "model denied", None).expect("a denial");

                assert!(matches!(error.unclassified(), ProviderError::Auth(_)));
                assert_eq!(error.category(), Some(ProviderFailure::PolicyBlocked));

                let message = error.to_string();

                assert!(
                    message.contains("not allowed to use this model"),
                    "{message}"
                );
                assert!(message.contains("dx login litellm"), "{message}");
                assert!(
                    !message.contains("model denied"),
                    "the gateway's own summary is not relayed: {message}"
                );
                assert_eq!(delay(&error), None);
            }
        }

        // In-band frames skip the refusal hook, so the category alone keeps a
        // 429-wrapped denial from being retried.
        let in_band = in_band_error(
            Some(429),
            &json!({ "type": "team_model_access_denied" }),
            "denied".to_owned(),
            hooks(),
        );

        assert_eq!(in_band.category(), Some(ProviderFailure::PolicyBlocked));
        assert_eq!(delay(&in_band), None);
    }

    #[test]
    fn ordinary_refusals_fall_through_and_transient_upstreams_stay_retryable() {
        assert!(refusal(403, &json!({ "type": "forbidden" }), "forbidden", None).is_none());
        assert!(refusal(400, &json!({}), "bad request", None).is_none());
        assert_eq!(category(&json!({ "type": "invalid_request_error" })), None);

        let overflow = in_band_error(
            Some(400),
            &json!({}),
            "This model's maximum context length is 128000 tokens".to_owned(),
            hooks(),
        );

        assert!(overflow.is_context_overflow(), "{overflow:?}");
        assert_eq!(overflow.category(), Some(ProviderFailure::ContextOverflow));
        assert_eq!(delay(&overflow), None);

        let busy = in_band_error(
            Some(500),
            &json!({ "type": "server_error" }),
            "internal error".to_owned(),
            hooks(),
        );

        assert!(matches!(
            busy.unclassified(),
            ProviderError::Upstream { status: 500, .. }
        ));
        assert_eq!(delay(&busy), Some(Duration::from_millis(250)));
    }

    #[test]
    fn catalogue_reads_get_actionable_guidance_without_the_body() {
        for (status, expected) in [
            (401, "dx login litellm"),
            (401, "/login litellm"),
            (403, "LiteLLM denied access to the model catalog"),
        ] {
            let error = catalog_refusal(
                status,
                &json!({ "error": "RAW-CATALOG-CANARY" }),
                "RAW-CATALOG-CANARY",
                None,
            )
            .expect("catalogue guidance");
            let message = error.to_string();

            assert!(matches!(error.unclassified(), ProviderError::Auth(_)));
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains("RAW-CATALOG-CANARY"), "{message}");
        }

        assert!(
            catalog_refusal(
                403,
                &json!({ "type": "key_model_access_denied" }),
                "denied",
                None
            )
            .is_some_and(|error| matches!(error.unclassified(), ProviderError::Auth(_)))
        );

        // Every other status falls through to the shared LiteLLM refusal.
        let budget = catalog_refusal(
            429,
            &json!({ "type": "budget_exceeded" }),
            "budget spent",
            Some(1_000),
        )
        .expect("budget refusal");
        assert_eq!(budget.category(), Some(ProviderFailure::CreditsExhausted));
    }
}
