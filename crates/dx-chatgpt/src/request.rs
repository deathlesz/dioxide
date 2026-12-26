use std::collections::{HashMap, HashSet};

use dx_core::{CachePolicy, ProviderError, ProviderRequest, ReasoningEffort, Role};
use dx_openai::messages::image_data_url;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const NAMESPACE: &str = "dx";
pub const PROVIDER_ID: &str = "chatgpt";

pub fn valid_call_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
}

pub fn body(request: &ProviderRequest) -> Result<Value, ProviderError> {
    let mut input = Vec::new();
    if !request.system.trim().is_empty() {
        input.push(json!({"role":"developer","content":request.system}));
    }

    let mut seen = HashSet::new();
    let mut pending = HashMap::new();
    let mut ordinal = 0_u64;

    for message in request.messages.iter() {
        let text = message.text();
        match message.role {
            Role::System if !text.is_empty() => {
                input.push(json!({"role":"developer","content":text}))
            }
            Role::System => {}
            Role::User => {
                let mut parts = Vec::new();
                if !text.is_empty() {
                    parts.push(json!({"type":"input_text","text":text}));
                }
                for image in message.images() {
                    parts.push(json!({"type":"input_image","image_url":image_data_url(image)?,"detail":"auto"}));
                }
                if !parts.is_empty() {
                    input.push(json!({"role":"user","content":parts}));
                }
            }
            Role::Assistant => {
                let replayed = if let Some(continuation) = message.continuation()
                    && continuation.is_from(PROVIDER_ID, &request.model)
                    && let Some(plan) = continuation_plan(message, continuation)
                {
                    emit_continuation(plan, &mut input, &mut seen, &mut pending, &mut ordinal)?;
                    true
                } else {
                    false
                };
                if !replayed {
                    push_easy_assistant(
                        message,
                        &text,
                        &mut input,
                        &mut seen,
                        &mut pending,
                        &mut ordinal,
                    )?;
                }
            }
            Role::Tool => {
                for result in message.results() {
                    let id = pending.remove(result.call_id.as_str()).ok_or_else(|| {
                        ProviderError::Other("unmatched tool result in local history".into())
                    })?;
                    let output = if result.images.is_empty() {
                        json!(result.content)
                    } else {
                        let mut parts = vec![json!({"type":"input_text","text":result.content})];
                        for image in &result.images {
                            parts.push(json!({"type":"input_image","image_url":image_data_url(image)?,"detail":"auto"}));
                        }
                        json!(parts)
                    };
                    input.push(json!({"type":"function_call_output","call_id":id,"output":output}));
                }
            }
        }
    }
    if !pending.is_empty() {
        return Err(ProviderError::Other(
            "unmatched tool call in local history".into(),
        ));
    }

    let mut body = json!({"model":request.model,"input":input,"store":false,"stream":true});
    if request.cache_policy == CachePolicy::Default
        && let Some(id) = session_id(request)
    {
        body["prompt_cache_key"] = json!(clamp_prompt_cache_key(id));
    }
    if !request.tools.is_empty() {
        body["tools"] = json!([{"type":"namespace","name":NAMESPACE,"description":"Local dx tools","tools":
            request
                .tools
                .iter()
                .map(|tool| json!({
                    "type":"function","name":tool.name,"description":tool.description,
                    "parameters":tool.parameters,"strict":false,
                }))
                .collect::<Vec<_>>()
        }]);
        // The Responses API accepts this on every tools-bearing request and
        // defaults it to true; an explicitly unsupported model still opts out.
        if request.supports_parallel_tool_calls != Some(false) {
            body["parallel_tool_calls"] = json!(true);
        }
    }
    // The catalog decides which levels reach here, so the wire only ever carries
    // a level the model advertised. `default` requests an automatic summary
    // without an effort, and `off` is spelled `none` on this route because the
    // field has no other off value and asks for no summary.
    match request.reasoning {
        ReasoningEffort::Default => body["reasoning"] = json!({"summary": "auto"}),
        ReasoningEffort::Off => body["reasoning"] = json!({"effort": "none"}),
        level => {
            let effort = request
                .reasoning_value
                .as_deref()
                .unwrap_or_else(|| level.label());
            body["reasoning"] = json!({"effort": effort, "summary": "auto"});
        }
    }
    if request.reasoning != ReasoningEffort::Off {
        body["include"] = json!(["reasoning.encrypted_content"]);
    }

    Ok(body)
}

pub(crate) fn session_id(request: &ProviderRequest) -> Option<&str> {
    request
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

fn clamp_prompt_cache_key(key: &str) -> String {
    key.chars().take(64).collect()
}

fn push_easy_assistant(
    message: &dx_core::Message,
    text: &str,
    input: &mut Vec<Value>,
    seen: &mut HashSet<String>,
    pending: &mut HashMap<String, String>,
    ordinal: &mut u64,
) -> Result<(), ProviderError> {
    if !text.is_empty() {
        // A local transcript has no remote message ID, so use the
        // documented easy-input message with assistant role.
        input.push(json!({"role":"assistant","content":text}));
    }
    for call in message.tool_calls() {
        let original = call.id.as_str();
        let id = normalize_call_id(original, seen, ordinal);
        if pending.insert(original.to_owned(), id.clone()).is_some() {
            return Err(ProviderError::Other(
                "duplicate pending tool call in local history".into(),
            ));
        }
        input.push(json!({"type":"function_call","call_id":id,"namespace":NAMESPACE,"name":call.name,"arguments":call.arguments.to_string()}));
    }
    Ok(())
}

fn normalize_call_id(original: &str, seen: &mut HashSet<String>, ordinal: &mut u64) -> String {
    let mut id = original.to_owned();
    while !id.starts_with("call_") || !valid_call_id(&id) || !seen.insert(id.clone()) {
        let mut hasher = Sha256::new();
        hasher.update(ordinal.to_le_bytes());
        hasher.update(original.as_bytes());
        id = "call_".to_owned();
        for byte in &hasher.finalize()[..24] {
            use std::fmt::Write;
            let _ = write!(id, "{byte:02x}");
        }
        *ordinal += 1;
    }
    id
}

struct ContinuationPlan {
    items: Vec<Value>,
    function_indices: Vec<usize>,
}

fn continuation_plan(
    message: &dx_core::Message,
    continuation: &dx_core::Continuation,
) -> Option<ContinuationPlan> {
    let payload = continuation.payload.as_object()?;
    if let Some(version) = payload.get("v")
        && version.as_u64() != Some(1)
    {
        return None;
    }
    let items = payload.get("items")?.as_array()?;
    if items.is_empty() {
        return None;
    }

    let message_text = message.text();
    let tool_calls: Vec<_> = message.tool_calls().collect();
    let mut matched_tools = vec![false; tool_calls.len()];
    let mut seen_call_ids = HashSet::new();
    let mut parsed = Vec::with_capacity(items.len());
    let mut function_indices = Vec::new();
    let mut message_entries: Vec<(usize, Option<&str>)> = Vec::new();

    for item in items {
        let object = item.as_object()?;
        match object.get("type")?.as_str()? {
            "reasoning" => {
                let id = nonempty_str(object, "id")?;
                let encrypted_content = nonempty_str(object, "encrypted_content")?;
                let summary = sanitize_summary(object.get("summary"), false)?;
                if let Some(status) = object.get("status")
                    && status.as_str() != Some("completed")
                {
                    return None;
                }
                let mut wire = serde_json::Map::new();
                wire.insert("type".to_owned(), json!("reasoning"));
                wire.insert("id".to_owned(), Value::String(id.to_owned()));
                wire.insert(
                    "encrypted_content".to_owned(),
                    Value::String(encrypted_content.to_owned()),
                );
                wire.insert("summary".to_owned(), Value::Array(summary));
                wire.insert("status".to_owned(), json!("completed"));
                parsed.push(Value::Object(wire));
            }
            "message" => {
                let id = nonempty_str(object, "id")?;
                let phase = match object.get("phase") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(phase)) if !phase.is_empty() => Some(phase.as_str()),
                    Some(_) => return None,
                };
                if let Some(status) = object.get("status")
                    && status.as_str() != Some("completed")
                {
                    return None;
                }
                let text = match object.get("text") {
                    None | Some(Value::Null) => None,
                    Some(Value::String(text)) => Some(text.as_str()),
                    Some(_) => return None,
                };
                let mut wire = serde_json::Map::new();
                wire.insert("type".to_owned(), json!("message"));
                wire.insert("role".to_owned(), json!("assistant"));
                wire.insert(
                    "content".to_owned(),
                    json!([{"type":"output_text","text": text.unwrap_or_default(),"annotations":[]}]),
                );
                wire.insert("status".to_owned(), json!("completed"));
                wire.insert("id".to_owned(), Value::String(id.to_owned()));
                if let Some(phase) = phase {
                    wire.insert("phase".to_owned(), Value::String(phase.to_owned()));
                }
                message_entries.push((parsed.len(), text));
                parsed.push(Value::Object(wire));
            }
            "function_call" => {
                let id = nonempty_str(object, "id")?;
                let call_id = nonempty_str(object, "call_id")?;
                let name = nonempty_str(object, "name")?;
                let arguments = object.get("arguments")?.as_str()?;
                let parsed_arguments = parse_arguments(arguments, invalid_stored_arguments).ok()?;
                let namespace = match object.get("namespace") {
                    None | Some(Value::Null) => NAMESPACE,
                    Some(Value::String(namespace)) if namespace == NAMESPACE => namespace.as_str(),
                    Some(_) => return None,
                };
                if let Some(status) = object.get("status")
                    && status.as_str() != Some("completed")
                {
                    return None;
                }
                if !seen_call_ids.insert(call_id) {
                    return None;
                }
                let found = tool_calls.iter().enumerate().find(|(position, call)| {
                    !matched_tools[*position]
                        && call.id.as_str() == call_id
                        && call.name.as_str() == name
                        && call.arguments == parsed_arguments
                });
                let position = found?.0;
                matched_tools[position] = true;
                function_indices.push(parsed.len());
                let mut wire = serde_json::Map::new();
                wire.insert("type".to_owned(), json!("function_call"));
                wire.insert("id".to_owned(), Value::String(id.to_owned()));
                wire.insert("call_id".to_owned(), Value::String(call_id.to_owned()));
                wire.insert("status".to_owned(), json!("completed"));
                wire.insert("namespace".to_owned(), Value::String(namespace.to_owned()));
                wire.insert("name".to_owned(), Value::String(name.to_owned()));
                wire.insert("arguments".to_owned(), Value::String(arguments.to_owned()));
                parsed.push(Value::Object(wire));
            }
            _ => return None,
        }
    }

    if function_indices.len() != tool_calls.len() {
        return None;
    }
    if matched_tools.iter().any(|matched| !matched) {
        return None;
    }

    if message_entries.is_empty() {
        if !message_text.is_empty() {
            return None;
        }
    } else {
        let all_have_text = message_entries.iter().all(|(_, text)| text.is_some());
        if all_have_text {
            let mut remaining = message_text.as_str();
            for (_, text) in &message_entries {
                let text = (*text).expect("all message entries have text");
                if !remaining.starts_with(text) {
                    return None;
                }
                remaining = &remaining[text.len()..];
            }
            if !remaining.is_empty() {
                return None;
            }
        } else if message_entries.len() == 1 {
            let (index, text) = message_entries[0];
            if text.is_some() {
                return None;
            }
            if let Value::Object(object) = &mut parsed[index]
                && let Some(Value::Array(content)) = object.get_mut("content")
                && let Some(Value::Object(part)) = content.first_mut()
            {
                part.insert("text".to_owned(), Value::String(message_text.to_owned()));
            } else {
                return None;
            }
        } else {
            return None;
        }
    }

    Some(ContinuationPlan {
        items: parsed,
        function_indices,
    })
}

/// Keep only `summary_text` entries from a stored or wire reasoning summary.
///
/// `skip_non_objects` decides how a non-object entry is handled: `true` skips
/// it and keeps the remaining parts, while `false` invalidates the summary.
pub(crate) fn sanitize_summary(
    summary: Option<&Value>,
    skip_non_objects: bool,
) -> Option<Vec<Value>> {
    let Some(summary) = summary else {
        return Some(Vec::new());
    };
    if summary.is_null() {
        return Some(Vec::new());
    }
    let parts = summary.as_array()?;
    let mut sanitized = Vec::new();
    for part in parts {
        let Some(object) = part.as_object() else {
            if !skip_non_objects {
                return None;
            }
            continue;
        };
        if !object
            .get("type")
            .is_none_or(|kind| kind.is_null() || kind == "summary_text")
        {
            continue;
        }
        if let Some(text) = object.get("text").and_then(Value::as_str) {
            sanitized.push(json!({ "type": "summary_text", "text": text }));
        }
    }
    Some(sanitized)
}

fn nonempty_str<'a>(object: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a str> {
    object.get(key)?.as_str().filter(|value| !value.is_empty())
}

fn emit_continuation(
    plan: ContinuationPlan,
    input: &mut Vec<Value>,
    seen: &mut HashSet<String>,
    pending: &mut HashMap<String, String>,
    ordinal: &mut u64,
) -> Result<(), ProviderError> {
    let mut functions = plan.function_indices.into_iter().peekable();
    for (index, mut item) in plan.items.into_iter().enumerate() {
        if functions.peek().copied() == Some(index) {
            functions.next();
            let slot = match &mut item {
                Value::Object(object) => match object.get_mut("call_id") {
                    Some(Value::String(slot)) => slot,
                    _ => {
                        return Err(ProviderError::Other(
                            "stored continuation function call lost its call id".into(),
                        ));
                    }
                },
                _ => {
                    return Err(ProviderError::Other(
                        "stored continuation function call lost its call id".into(),
                    ));
                }
            };
            let original = std::mem::take(slot);
            let wire = normalize_call_id(&original, seen, ordinal);
            if pending.insert(original, wire.clone()).is_some() {
                return Err(ProviderError::Other(
                    "duplicate pending tool call in local history".into(),
                ));
            }
            *slot = wire;
        }
        input.push(item);
    }
    Ok(())
}

fn invalid_stored_arguments() -> ProviderError {
    ProviderError::MalformedStream("invalid stored function arguments".into())
}

/// Parse function-call arguments as a JSON object, mapping malformed or
/// non-object JSON through the caller's error constructor.
pub(crate) fn parse_arguments(
    input: &str,
    invalid: impl FnOnce() -> ProviderError,
) -> Result<Value, ProviderError> {
    serde_json::from_str::<Value>(input)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(invalid)
}

#[cfg(test)]
mod tests {
    use dx_core::content::ImageInput;
    use dx_core::message::Message;
    use dx_core::metrics::context;
    use dx_core::metrics::{
        ContextBucket, ContextEstimate, MeasuredUsage, MeasurementEnvelope, MeasurementV1, Outcome,
        Purpose, RequestMeasurement,
    };
    use dx_core::provider::{ProviderRequest, ReasoningEffort};
    use dx_core::tool::{ToolCall, ToolResult, ToolSpec, ToolStatus};
    use serde_json::json;

    use super::{PROVIDER_ID, body};

    const SYSTEM_BASE: &str = "You are dx, a coding agent.";
    const SUMMARY_MARKER: &str = "[earlier conversation summary]\n";
    const SUMMARY_TEXT: &str = "The earlier plan kept tests offline and documented every bucket.";
    const USER_TEXT: &str = "Look at the screenshot.";
    const ASSISTANT_TEXT: &str = "I will read the file first.";
    const TOOL_NAME: &str = "read_file";
    const TOOL_DESCRIPTION: &str = "Read a repository file.";
    const TOOL_PATH: &str = "src/lib.rs";
    const TOOL_RESULT: &str = r#"fn main() { println!("hello"); }"#;

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "gpt-5-mini".to_owned(),
            system: SYSTEM_BASE.to_owned(),
            messages: vec![Message::user_text(USER_TEXT)].into(),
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

    struct TempImage {
        path: std::path::PathBuf,
    }

    impl Drop for TempImage {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.path);
        }
    }

    fn stored_image_with_bytes(bytes: &[u8]) -> (TempImage, ImageInput, String) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        let path = std::env::temp_dir().join(format!(
            "dx-chatgpt-context-{}-{}.png",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));

        std::fs::write(&path, bytes).unwrap();

        let image = ImageInput::new("image/png", path.clone(), 1200, 800, bytes.len() as u64);
        let url = dx_openai::messages::image_data_url(&image).unwrap();

        (TempImage { path }, image, url)
    }

    fn parameters() -> serde_json::Value {
        json!({
            "type": "object",
            "properties": { "path": { "type": "string" } },
            "required": ["path"]
        })
    }

    fn tool_request(result: &str) -> ProviderRequest {
        let call = ToolCall::new("call-1", TOOL_NAME, json!({ "path": TOOL_PATH }));
        let mut prompt = request();

        prompt.messages = vec![
            Message::user_text(USER_TEXT),
            Message::assistant(vec![dx_core::Content::ToolCall(call.clone())]),
            Message::tool_results([ToolResult::new(&call, ToolStatus::Ok, result, false)]),
        ]
        .into();

        prompt
    }

    fn tool_results_percent(estimate: &ContextEstimate) -> f64 {
        estimate
            .shares
            .iter()
            .find(|share| share.bucket == ContextBucket::ToolResults)
            .and_then(|share| share.percent)
            .expect("tool result share")
    }

    #[test]
    fn chatgpt_reasoning_summary_matrix() {
        let cases = [
            (ReasoningEffort::Default, None, json!({"summary": "auto"})),
            (ReasoningEffort::Off, None, json!({"effort": "none"})),
            (
                ReasoningEffort::Minimal,
                None,
                json!({"effort": "minimal", "summary": "auto"}),
            ),
            (
                ReasoningEffort::Low,
                None,
                json!({"effort": "low", "summary": "auto"}),
            ),
            (
                ReasoningEffort::Medium,
                None,
                json!({"effort": "medium", "summary": "auto"}),
            ),
            (
                ReasoningEffort::High,
                None,
                json!({"effort": "high", "summary": "auto"}),
            ),
            (
                ReasoningEffort::XHigh,
                None,
                json!({"effort": "xhigh", "summary": "auto"}),
            ),
            (
                ReasoningEffort::Max,
                None,
                json!({"effort": "max", "summary": "auto"}),
            ),
            (
                ReasoningEffort::High,
                Some("catalog-spelling"),
                json!({"effort": "catalog-spelling", "summary": "auto"}),
            ),
        ];

        for (effort, value, expected) in cases {
            let mut prompt = request();
            prompt.reasoning = effort;
            prompt.reasoning_value = value.map(str::to_owned);

            let body = body(&prompt).unwrap();

            assert_eq!(
                body["reasoning"], expected,
                "{effort:?} with {value:?} sent the wrong reasoning field"
            );
            assert_eq!(body["store"], json!(false));
            assert_eq!(body["stream"], json!(true));
        }
    }

    #[test]
    fn parallel_tool_calls_follows_tools_presence_and_model_opt_out() {
        let cases = [
            ("tools with route default", true, None, true),
            ("tools with confirmed support", true, Some(true), true),
            ("tools with unsupported model", true, Some(false), false),
            ("without tools", false, Some(true), false),
        ];

        for (name, has_tools, support, expected) in cases {
            let mut prompt = request();

            prompt.supports_parallel_tool_calls = support;
            if has_tools {
                prompt.tools = vec![ToolSpec {
                    name: TOOL_NAME.to_owned(),
                    description: TOOL_DESCRIPTION.to_owned(),
                    parameters: parameters(),
                }];
            }

            let wire = body(&prompt).unwrap();

            assert_eq!(
                wire.get("parallel_tool_calls").is_some(),
                expected,
                "{name}: {wire}"
            );
            if expected {
                assert_eq!(wire["parallel_tool_calls"], json!(true), "{name}");
            }
        }
    }

    #[test]
    fn metrics_context_partition() {
        let image_bytes = vec![0xab; 48 * 1024];
        let (_file, image, image_url) = stored_image_with_bytes(&image_bytes);
        let parameters = parameters();
        let parameters_bytes = serde_json::to_string(&parameters).unwrap().len() as u64;
        let summary_section = format!("{SUMMARY_MARKER}{SUMMARY_TEXT}");
        let system = format!("{SYSTEM_BASE}\n\n{summary_section}");
        let call = ToolCall::new("call-1", TOOL_NAME, json!({ "path": TOOL_PATH }));
        let arguments_bytes = call.arguments.to_string().len() as u64;
        let mut prompt = request();

        prompt.system = system.clone();
        prompt.tools = vec![ToolSpec {
            name: TOOL_NAME.to_owned(),
            description: TOOL_DESCRIPTION.to_owned(),
            parameters,
        }];
        prompt.messages = vec![
            Message::user_with_images(Some(USER_TEXT.to_owned()), vec![image]),
            Message::assistant(vec![
                dx_core::Content::text(ASSISTANT_TEXT),
                dx_core::Content::ToolCall(call.clone()),
            ]),
            Message::tool_results([ToolResult::new(&call, ToolStatus::Ok, TOOL_RESULT, false)]),
        ]
        .into();

        let body = body(&prompt).unwrap();

        // Verify the test really exercised this dialect's wire fields.
        assert!(body.get("instructions").is_none());
        assert_eq!(
            body["input"][0],
            json!({"role": "developer", "content": system})
        );
        assert_eq!(body["tools"][0]["type"], json!("namespace"));
        assert_eq!(body["tools"][0]["tools"][0]["name"], json!(TOOL_NAME));
        assert_eq!(body["input"][1]["role"], json!("user"));
        assert_eq!(body["input"][1]["content"][1]["type"], json!("input_image"));
        assert_eq!(body["input"][2]["role"], json!("assistant"));
        assert_eq!(body["input"][3]["type"], json!("function_call"));
        assert_eq!(body["input"][4]["type"], json!("function_call_output"));

        let before = serde_json::to_string(&body).unwrap();
        let counts = context::chatgpt(&body);
        let after = serde_json::to_string(&body).unwrap();

        assert_eq!(
            before, after,
            "classification must not change the wire body"
        );

        let instructions = (SYSTEM_BASE.len() + 2) as u64;
        let summary = summary_section.len() as u64;
        let tool_definitions =
            TOOL_NAME.len() as u64 + TOOL_DESCRIPTION.len() as u64 + parameters_bytes;
        let conversation = (USER_TEXT.len() + ASSISTANT_TEXT.len()) as u64;
        let tool_calls = TOOL_NAME.len() as u64 + arguments_bytes;
        let tool_results = TOOL_RESULT.len() as u64;

        assert_eq!(counts.instructions, instructions);
        assert_eq!(counts.tool_definitions, tool_definitions);
        assert_eq!(counts.conversation, conversation);
        assert_eq!(counts.tool_calls, tool_calls);
        assert_eq!(counts.tool_results, tool_results);
        assert_eq!(counts.summary, summary);
        assert_eq!(counts.other, 0);
        assert_eq!(counts.excluded, image_url.len() as u64);
        assert_eq!(
            counts.covered_bytes(),
            instructions + tool_definitions + conversation + tool_calls + tool_results + summary
        );
        assert!(
            counts.excluded > counts.covered_bytes(),
            "image base64 must not dominate the covered shares: {counts:?}"
        );

        let estimate = counts.estimate(1, 1);

        assert_eq!(estimate.method, "serialized_utf8_bytes_v1");
        assert_eq!(estimate.version, 1);
        assert_eq!(estimate.covered_requests, 1);
        assert_eq!(estimate.eligible_requests, 1);
        assert_eq!(estimate.shares.len(), ContextBucket::ALL.len());

        let known_percent: f64 = estimate
            .shares
            .iter()
            .filter(|share| share.bucket != ContextBucket::Excluded)
            .map(|share| share.percent.expect("covered share percent"))
            .sum();
        assert!((known_percent - 100.0).abs() < 1e-6, "{known_percent}");

        let excluded = estimate
            .shares
            .iter()
            .find(|share| share.bucket == ContextBucket::Excluded)
            .expect("excluded share");
        assert_eq!(excluded.bytes, counts.excluded);
        assert_eq!(excluded.percent, None);

        let measurement = RequestMeasurement {
            envelope: MeasurementEnvelope::new("session-a", "root", Outcome::Ok),
            request_id: "run-0-1".to_owned(),
            attempts: 1,
            generation_id: None,
            route: Some("chatgpt".to_owned()),
            model: prompt.model.clone(),
            purpose: Purpose::Turn,
            usage: MeasuredUsage {
                input_tokens: Some(120),
                ..MeasuredUsage::default()
            },
            first_delta_ms: None,
            generation_ms: None,
            context: Some(counts),
        };
        let encoded = serde_json::to_value(MeasurementV1::Request(Box::new(measurement))).unwrap();

        assert_eq!(encoded["input_tokens"], json!(120));
        assert_eq!(encoded["context"]["tool_results"], json!(tool_results));
    }

    #[test]
    fn metrics_context_summary_message_is_separate_from_instructions() {
        let summary = "Previous conversation summary:\nEarlier choices stay local.";
        let mut prompt = request();

        prompt.messages = vec![Message::system_text(summary), Message::user_text(USER_TEXT)].into();

        let body = body(&prompt).unwrap();

        assert_eq!(
            body["input"][0],
            json!({"role": "developer", "content": SYSTEM_BASE})
        );
        assert_eq!(
            body["input"][1],
            json!({"role": "developer", "content": summary})
        );

        let counts = context::chatgpt(&body);

        assert_eq!(counts.instructions, SYSTEM_BASE.len() as u64);
        assert_eq!(counts.summary, summary.len() as u64);
        assert_eq!(counts.conversation, USER_TEXT.len() as u64);
    }

    #[test]
    fn metrics_context_large_tool_result_grows_share_without_changing_wire_body() {
        let small = "short result";
        let large = "large tool result payload ".repeat(512);
        let small_body = body(&tool_request(small)).unwrap();
        let large_body = body(&tool_request(&large)).unwrap();
        let small_before = serde_json::to_string(&small_body).unwrap();
        let large_before = serde_json::to_string(&large_body).unwrap();
        let small_counts = context::chatgpt(&small_body);
        let large_counts = context::chatgpt(&large_body);

        assert_eq!(
            serde_json::to_string(&small_body).unwrap(),
            small_before,
            "classification must not change the wire body"
        );
        assert_eq!(
            serde_json::to_string(&large_body).unwrap(),
            large_before,
            "classification must not change the wire body"
        );
        assert_eq!(large_body["input"][3]["output"], json!(large));
        assert!(
            large_body.get("context").is_none(),
            "classification must not add fields to the wire body"
        );
        assert_eq!(
            large_counts.tool_results,
            small_counts.tool_results + (large.len() - small.len()) as u64
        );
        assert_eq!(large_counts.conversation, small_counts.conversation);
        assert_eq!(large_counts.instructions, small_counts.instructions);
        assert_eq!(large_counts.tool_calls, small_counts.tool_calls);
        assert!(
            tool_results_percent(&large_counts.estimate(1, 1))
                > tool_results_percent(&small_counts.estimate(1, 1)),
            "a larger tool result must raise its share"
        );
    }
    #[test]
    fn chatgpt_request_places_prompt_and_cache_fields() {
        let mut req = request();
        req.session_id = Some(
            "  stable-session-0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ  "
                .into(),
        );
        req.reasoning = ReasoningEffort::High;

        let wire = super::body(&req).unwrap();

        assert!(wire.get("instructions").is_none());
        assert_eq!(
            wire["input"][0],
            json!({"role": "developer", "content": SYSTEM_BASE})
        );
        assert_eq!(wire["include"], json!(["reasoning.encrypted_content"]));
        let key = wire["prompt_cache_key"].as_str().unwrap();
        assert_eq!(key.chars().count(), 64);
        assert!(!key.starts_with("dx:"), "{key:?}");
        assert_eq!(key, &req.session_id.as_deref().unwrap().trim()[..64]);

        // Empty or whitespace system prompts add no developer item.
        for empty in ["", "   \n\t "] {
            req.system = empty.into();
            req.messages = vec![Message::user_text(USER_TEXT)].into();
            let wire = super::body(&req).unwrap();
            assert_eq!(wire["input"][0]["role"], json!("user"));
            assert!(
                wire["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .all(|item| item["role"] != json!("developer"))
            );
        }

        // A system-role message remains its own developer item after the
        // stable leading prompt.
        req.system = SYSTEM_BASE.into();
        req.messages = vec![
            Message::system_text("summary update"),
            Message::user_text(USER_TEXT),
        ]
        .into();
        let wire = super::body(&req).unwrap();
        assert_eq!(wire["input"][0]["role"], json!("developer"));
        assert_eq!(wire["input"][0]["content"], json!(SYSTEM_BASE));
        assert_eq!(wire["input"][1]["role"], json!("developer"));
        assert_eq!(wire["input"][1]["content"], json!("summary update"));

        // `off` asks for no reasoning, so encrypted reasoning is not included.
        req.reasoning = ReasoningEffort::Off;
        assert!(super::body(&req).unwrap().get("include").is_none());
        for reasoning in [
            ReasoningEffort::Default,
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
        ] {
            req.reasoning = reasoning;
            assert_eq!(
                super::body(&req).unwrap()["include"],
                json!(["reasoning.encrypted_content"]),
                "{reasoning:?}"
            );
        }
    }

    #[test]
    fn prompt_cache_key_tracks_session_id_and_cache_policy() {
        let mut req = request();

        assert!(
            body(&req).unwrap().get("prompt_cache_key").is_none(),
            "missing session id omits prompt_cache_key"
        );

        req.session_id = Some("  sess-abc  ".into());
        assert_eq!(body(&req).unwrap()["prompt_cache_key"], json!("sess-abc"));

        req.session_id = Some("   ".into());
        assert!(
            body(&req).unwrap().get("prompt_cache_key").is_none(),
            "blank session id omits prompt_cache_key"
        );

        req.session_id = Some("  sess-abc  ".into());
        req.cache_policy = dx_core::CachePolicy::Disable;
        assert!(
            body(&req).unwrap().get("prompt_cache_key").is_none(),
            "disabled cache policy omits prompt_cache_key"
        );
    }

    #[test]
    fn prompt_cache_key_is_capped_to_64_chars_on_a_char_boundary() {
        let mut req = request();
        // A multi-byte tail proves the cap counts chars and cuts UTF-8 safely.
        req.session_id = Some(format!("{}{}", "a".repeat(60), "\u{00e9}".repeat(10)));
        req.cache_policy = dx_core::CachePolicy::Default;

        let body = super::body(&req).unwrap();
        let key = body["prompt_cache_key"].as_str().unwrap();

        assert_eq!(key.chars().count(), 64, "{key:?}");
        assert!(key.starts_with("aaaa"), "{key:?}");
        assert!(!key.starts_with("dx:"), "{key:?}");
        assert!(key.is_char_boundary(key.len()), "{key:?}");
    }

    #[test]
    fn continuation_replay_many_payloads_builds_wire_items_directly() {
        use dx_core::Continuation;
        use dx_core::content::Content;

        const ROUNDS: usize = 64;
        let mut messages = vec![Message::user_text(USER_TEXT)];
        for index in 0..ROUNDS {
            let call = ToolCall::new(
                format!("call_{index}"),
                TOOL_NAME,
                json!({ "path": format!("src/{index}.rs") }),
            );
            let encrypted = format!("encrypted-{index}-{}", "x".repeat(256));
            let payload = json!({
                "v": 1,
                "items": [
                    {
                        "type": "reasoning",
                        "id": format!("rs_{index}"),
                        "encrypted_content": encrypted,
                        "summary": [
                            {"type": "summary_text", "text": format!("thought {index}")},
                            {"type": "ignored", "text": "MUST-NOT-REPLAY"}
                        ],
                        "status": "completed",
                        "content": [{"type": "reasoning_text", "text": "RAW-NOT-REPLAY"}]
                    },
                    {
                        "type": "message",
                        "id": format!("msg_{index}"),
                        "status": "completed",
                        "text": format!("answer {index}"),
                        "phase": "final_answer"
                    },
                    {
                        "type": "function_call",
                        "id": format!("fc_{index}"),
                        "call_id": call.id.as_str(),
                        "name": TOOL_NAME,
                        "arguments": call.arguments.to_string(),
                        "status": "completed"
                    }
                ]
            });
            let continuation = Continuation::new(PROVIDER_ID, "gpt-5-mini", payload);
            let assistant = Message::assistant(vec![
                Content::text(format!("answer {index}")),
                Content::ToolCall(call.clone()),
                Content::continuation(continuation),
            ]);
            let plan = super::continuation_plan(
                &assistant,
                assistant.continuation().expect("stored continuation"),
            )
            .expect("continuation plan");
            assert_eq!(plan.items.len(), 3);
            assert_eq!(plan.function_indices, vec![2]);
            assert_eq!(
                plan.items[0]["summary"],
                json!([{"type": "summary_text", "text": format!("thought {index}")}])
            );
            assert_eq!(plan.items[0]["encrypted_content"], json!(encrypted));
            assert_eq!(plan.items[2]["namespace"], json!("dx"));

            messages.push(assistant);
            messages.push(Message::tool_results([ToolResult::new(
                &call,
                ToolStatus::Ok,
                format!("result {index}"),
                false,
            )]));
        }

        let mut req = request();
        req.messages = messages.into();
        let wire = body(&req).unwrap();
        let input = wire["input"].as_array().unwrap();
        assert_eq!(input.len(), 2 + ROUNDS * 4);

        for index in 0..ROUNDS {
            let base = 2 + index * 4;
            assert_eq!(input[base]["type"], json!("reasoning"));
            assert_eq!(input[base]["id"], json!(format!("rs_{index}")));
            assert_eq!(
                input[base]["encrypted_content"],
                json!(format!("encrypted-{index}-{}", "x".repeat(256)))
            );
            assert_eq!(
                input[base]["summary"],
                json!([{"type": "summary_text", "text": format!("thought {index}")}])
            );
            assert_eq!(input[base + 1]["type"], json!("message"));
            assert_eq!(input[base + 1]["id"], json!(format!("msg_{index}")));
            assert_eq!(
                input[base + 1]["content"],
                json!([{"type": "output_text", "text": format!("answer {index}"), "annotations": []}])
            );
            assert_eq!(input[base + 1]["phase"], json!("final_answer"));
            assert_eq!(input[base + 2]["type"], json!("function_call"));
            assert_eq!(input[base + 2]["id"], json!(format!("fc_{index}")));
            assert_eq!(input[base + 2]["call_id"], json!(format!("call_{index}")));
            assert_eq!(input[base + 2]["namespace"], json!("dx"));
            assert_eq!(input[base + 2]["status"], json!("completed"));
            assert_eq!(input[base + 3]["type"], json!("function_call_output"));
            assert_eq!(input[base + 3]["call_id"], json!(format!("call_{index}")));
            assert_eq!(input[base + 3]["output"], json!(format!("result {index}")));
        }
        let rendered = wire.to_string();
        assert!(!rendered.contains("MUST-NOT-REPLAY"));
        assert!(!rendered.contains("RAW-NOT-REPLAY"));
        assert_eq!(
            rendered.matches("encrypted-63-").count(),
            1,
            "stored reasoning payload must be emitted once"
        );
    }
}
