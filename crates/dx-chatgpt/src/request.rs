use std::collections::{HashMap, HashSet};

use dx_core::{CachePolicy, ProviderError, ProviderRequest, ReasoningEffort, Role};
use dx_openai::messages::image_data_url;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const NAMESPACE: &str = "dx";

pub fn valid_call_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
}

pub fn body(request: &ProviderRequest) -> Result<Value, ProviderError> {
    let mut input = Vec::new();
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
                if !text.is_empty() {
                    // A local transcript has no remote message ID, so use the
                    // documented easy-input message with assistant role.
                    input.push(json!({"role":"assistant","content":text}));
                }
                for call in message.tool_calls() {
                    let original = call.id.as_str();
                    let mut id = original.to_owned();
                    while !id.starts_with("call_")
                        || !valid_call_id(&id)
                        || !seen.insert(id.clone())
                    {
                        let mut hasher = Sha256::new();
                        hasher.update(ordinal.to_le_bytes());
                        hasher.update(original.as_bytes());
                        id = "call_".to_owned();
                        for byte in &hasher.finalize()[..24] {
                            use std::fmt::Write;
                            let _ = write!(id, "{byte:02x}");
                        }
                        ordinal += 1;
                    }
                    if pending.insert(original, id.clone()).is_some() {
                        return Err(ProviderError::Other(
                            "duplicate pending tool call in local history".into(),
                        ));
                    }
                    input.push(json!({"type":"function_call","call_id":id,"namespace":NAMESPACE,"name":call.name,"arguments":call.arguments.to_string()}));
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
        && let Some(id) = request
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
    {
        let key = format!("dx:{id}");
        body["prompt_cache_key"] = json!(truncate_utf8(&key, 256));
    }
    if !request.system.trim().is_empty() {
        body["instructions"] = json!(request.system);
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
    }
    // The catalog decides which levels reach here, so the wire only ever carries
    // a level the model advertised. `default` sends nothing at all, and `off`
    // is spelled `none` on this route because the field has no other off value.
    match request.reasoning {
        ReasoningEffort::Default => {}
        ReasoningEffort::Off => body["reasoning"] = json!({"effort": "none"}),
        level => {
            let effort = request
                .reasoning_value
                .as_deref()
                .unwrap_or_else(|| level.label());
            body["reasoning"] = json!({"effort": effort});
        }
    }

    Ok(body)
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

    use super::body;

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
        assert_eq!(body["instructions"], json!(system));
        assert_eq!(body["tools"][0]["type"], json!("namespace"));
        assert_eq!(body["tools"][0]["tools"][0]["name"], json!(TOOL_NAME));
        assert_eq!(body["input"][0]["role"], json!("user"));
        assert_eq!(body["input"][0]["content"][1]["type"], json!("input_image"));
        assert_eq!(body["input"][1]["role"], json!("assistant"));
        assert_eq!(body["input"][2]["type"], json!("function_call"));
        assert_eq!(body["input"][3]["type"], json!("function_call_output"));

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

        assert_eq!(body["input"][0]["role"], json!("developer"));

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
        assert_eq!(large_body["input"][2]["output"], json!(large));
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
}
