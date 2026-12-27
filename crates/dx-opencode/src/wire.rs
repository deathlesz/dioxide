//! What OpenCode Go adds to the shared chat-completions wire.

use dx_core::error::{ProviderError, ProviderFailure};
use dx_core::metrics::ChargeSource;
use dx_core::provider::{ProviderRequest, ReasoningEffort};
use dx_core::usage::Usage;
use dx_openai::messages::request_body_with_reasoning;
use dx_openai::wire::WireHooks;
use serde::Deserialize;
use serde_json::{Map, Value, json};

/// The Go body: the shared chat-completions fields plus the usage request and
/// the flat reasoning effort Go expects.
pub fn chat_body(request: &ProviderRequest) -> Result<Value, ProviderError> {
    let mut body = request_body_with_reasoning(request, dx_core::route::OPENCODE_GO)?;

    // Go reports token counts on the last frame, but only when asked this way.
    body["stream_options"] = json!({ "include_usage": true });

    match request.reasoning {
        // The flat spelling has no "off": leaving the field out is the only way
        // to ask those endpoints for no reasoning.
        ReasoningEffort::Default | ReasoningEffort::Off => {}
        effort => {
            let value = request.reasoning_value.as_deref().unwrap_or(effort.label());

            body["reasoning_effort"] = json!(value);
        }
    }

    Ok(body)
}

/// The hooks OpenCode Go needs from the shared transport.
pub fn hooks() -> WireHooks {
    WireHooks {
        usage: Some(opencode_usage),
        category: Some(category),
        replay_reasoning: true,
        ..WireHooks::default()
    }
}

/// OpenCode Go's public error envelope names quota failures in `error.type`.
fn category(payload: &Value) -> Option<ProviderFailure> {
    match payload.get("type").and_then(Value::as_str)? {
        "GoUsageLimitError" => Some(ProviderFailure::QuotaExhausted),
        _ => None,
    }
}

/// The token counts and the charge Go reports in its own `opencode` block.
///
/// The counts are read only where the OpenAI fields are absent, so a response
/// that sends both cannot be double-counted. The charge is what Go actually
/// billed: a subscription request carries `cost: 0` in the standard field and
/// the amount charged against the allowance here.
fn opencode_usage(extra: &Map<String, Value>) -> Result<Option<Usage>, ProviderError> {
    let Some(block) = extra.get("opencode") else {
        return Ok(None);
    };
    let block: OpencodeUsage = serde_json::from_value(block.clone()).map_err(|error| {
        ProviderError::MalformedStream(format!("invalid opencode usage: {error}"))
    })?;

    let tokens = block.tokens;
    let (cost_usd, charge_source) = if let Some(allowance) = block.allowance {
        (Some(allowance.to_string()), Some(ChargeSource::GoAllowance))
    } else if let Some(list_cost) = block.list_cost {
        (
            Some(list_cost.to_string()),
            Some(ChargeSource::GoListCostFallback),
        )
    } else {
        (None, None)
    };

    if tokens.is_none() && cost_usd.is_none() {
        return Ok(None);
    }

    Ok(Some(Usage {
        input_tokens: tokens.as_ref().and_then(|tokens| tokens.input),
        output_tokens: tokens.as_ref().and_then(|tokens| tokens.output),
        cache_read_tokens: tokens.as_ref().and_then(|tokens| tokens.cache_read),
        cache_write_tokens: tokens
            .as_ref()
            .and_then(|tokens| tokens.cache_write_5m.or(tokens.cache_write_1h)),
        reasoning_tokens: tokens.as_ref().and_then(|tokens| tokens.reasoning),
        cost_usd,
        charge_source,
        ..Usage::default()
    }))
}

#[derive(Deserialize)]
struct OpencodeUsage {
    /// What this request charged against the Go subscription's allowance. This
    /// is the money that actually moved.
    #[serde(default)]
    allowance: Option<serde_json::Number>,
    /// What the same request would have cost pay-as-you-go. Reported so a run
    /// still shows a spend when Go sends no allowance.
    #[serde(default)]
    list_cost: Option<serde_json::Number>,
    #[serde(default)]
    tokens: Option<OpencodeTokens>,
}

#[derive(Deserialize)]
struct OpencodeTokens {
    #[serde(default)]
    input: Option<u64>,
    #[serde(default)]
    output: Option<u64>,
    #[serde(default)]
    reasoning: Option<u64>,
    #[serde(default)]
    cache_read: Option<u64>,
    /// Five-minute prompt-cache writes. dx reports one cache-write count, so
    /// this is the value the longer-lived tier falls back from.
    #[serde(default)]
    cache_write_5m: Option<u64>,
    /// One-hour prompt-cache writes, used only when no five-minute count exists.
    #[serde(default)]
    cache_write_1h: Option<u64>,
}

#[cfg(test)]
mod tests {
    use dx_core::message::Message;
    use dx_core::provider::{ProviderRequest, ReasoningEffort};
    use serde_json::json;

    use super::chat_body;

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
    fn the_body_asks_for_usage_through_stream_options() {
        let body = chat_body(&request()).unwrap();

        assert_eq!(body["stream_options"], json!({ "include_usage": true }));
        assert!(body.get("usage").is_none());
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
    fn metrics_charge_provenance() {
        use dx_core::metrics::ChargeSource;

        let allowance: serde_json::Map<String, serde_json::Value> = serde_json::json!({
            "opencode": { "allowance": 0.00002016, "list_cost": 0.0000336 }
        })
        .as_object()
        .expect("object")
        .clone();
        let usage = super::opencode_usage(&allowance)
            .expect("allowance")
            .expect("usage");

        assert_eq!(usage.cost_usd.as_deref(), Some("0.00002016"));
        assert_eq!(usage.charge_source, Some(ChargeSource::GoAllowance));

        let fallback: serde_json::Map<String, serde_json::Value> = serde_json::json!({
            "opencode": { "billing_source": "go", "list_cost": 0.0000336 }
        })
        .as_object()
        .expect("object")
        .clone();
        let usage = super::opencode_usage(&fallback)
            .expect("fallback")
            .expect("usage");

        assert_eq!(usage.cost_usd.as_deref(), Some("0.0000336"));
        assert_eq!(usage.charge_source, Some(ChargeSource::GoListCostFallback));

        let absent: serde_json::Map<String, serde_json::Value> =
            serde_json::json!({ "opencode": { "billing_source": "go" } })
                .as_object()
                .expect("object")
                .clone();

        assert!(super::opencode_usage(&absent).expect("absent").is_none());
    }

    #[test]
    fn the_reasoning_effort_is_flat_and_has_no_off_spelling() {
        let mut prompt = request();

        let body = chat_body(&prompt).unwrap();

        assert!(body.get("reasoning").is_none());
        assert!(body.get("reasoning_effort").is_none());

        prompt.reasoning = ReasoningEffort::Off;
        assert!(
            chat_body(&prompt)
                .unwrap()
                .get("reasoning_effort")
                .is_none()
        );

        prompt.reasoning = ReasoningEffort::High;
        assert_eq!(
            chat_body(&prompt).unwrap()["reasoning_effort"],
            json!("high")
        );

        prompt.reasoning_value = Some("max".to_owned());
        assert_eq!(
            chat_body(&prompt).unwrap()["reasoning_effort"],
            json!("max")
        );
    }
}
