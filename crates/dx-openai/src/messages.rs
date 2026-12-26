//! Prompt serialization for the OpenAI chat-completions dialect.

use std::io::Read;

use base64::Engine;
use dx_core::error::ProviderError;
use dx_core::message::{Message, Role};
use dx_core::provider::ProviderRequest;
use serde_json::{Value, json};

/// Render a request as the JSON body of an OpenAI chat-completions call.
///
/// Only the fields every compatible provider understands are set. A provider
/// that asks for usage, reasoning, or anything else in its own spelling adds
/// those fields to this body itself, so no provider's wire shape is decided
/// here. `parallel_tool_calls` is included only when the request confirms the
/// model accepts it and tools are present.
pub fn request_body(request: &ProviderRequest) -> Result<Value, ProviderError> {
    request_body_for(request, None)
}

/// Render a chat-completions body that also replays provider-required
/// reasoning on assistant tool-call messages from the same route and model.
pub fn request_body_with_reasoning(
    request: &ProviderRequest,
    provider: &str,
) -> Result<Value, ProviderError> {
    request_body_for(request, Some(provider))
}

fn request_body_for(
    request: &ProviderRequest,
    reasoning_provider: Option<&str>,
) -> Result<Value, ProviderError> {
    let mut messages = Vec::new();
    // Tool results arrive as one `role: "tool"` message each, and a strict
    // provider requires every one of them to follow the assistant message that
    // declared its call. Chat Completions also accepts an image only in a user
    // or assistant message, so an image a tool returned is held here and emitted
    // as a single user message once the whole batch is closed.
    let mut pending_images: Vec<dx_core::content::ImageInput> = Vec::new();

    if !request.system.trim().is_empty() {
        messages.push(json!({ "role": "system", "content": request.system }));
    }

    for message in request.messages.iter() {
        if message.role != Role::Tool && !pending_images.is_empty() {
            messages.push(image_message(std::mem::take(&mut pending_images))?);
        }

        for value in message_values_for(message, reasoning_provider, &request.model)? {
            messages.push(value);
        }

        pending_images.extend(
            message
                .results()
                .flat_map(|result| result.images.iter().cloned()),
        );
    }

    if !pending_images.is_empty() {
        messages.push(image_message(pending_images)?);
    }

    let mut body = json!({
        "model": request.model,
        "stream": true,
        "messages": messages,
    });

    if !request.tools.is_empty() {
        let tools = request
            .tools
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "parameters": tool.parameters,
                    }
                })
            })
            .collect::<Vec<_>>();

        body["tools"] = json!(tools);

        if request.supports_parallel_tool_calls == Some(true) {
            body["parallel_tool_calls"] = json!(true);
        }
    }

    if let Some(max_tokens) = request.max_output_tokens {
        body["max_tokens"] = json!(max_tokens);
    }

    Ok(body)
}

pub fn message_values(message: &Message) -> Result<Vec<Value>, ProviderError> {
    message_values_for(message, None, "")
}

fn message_values_for(
    message: &Message,
    reasoning_provider: Option<&str>,
    model: &str,
) -> Result<Vec<Value>, ProviderError> {
    Ok(match message.role {
        Role::System => vec![json!({ "role": "system", "content": message.text() })],
        Role::User => {
            if message.has_images() {
                let mut parts = Vec::new();
                let text = message.text();

                if !text.is_empty() {
                    parts.push(json!({ "type": "text", "text": text }));
                }

                for image in message.images() {
                    parts.push(image_part(image)?);
                }

                vec![json!({ "role": "user", "content": parts })]
            } else {
                vec![json!({ "role": "user", "content": message.text() })]
            }
        }
        Role::Assistant => {
            let text = message.text();
            let calls = message
                .tool_calls()
                .map(|call| {
                    json!({
                        "id": call.id.as_str(),
                        "type": "function",
                        "function": {
                            "name": call.name,
                            "arguments": call.arguments.to_string(),
                        }
                    })
                })
                .collect::<Vec<_>>();

            // A response can consist only of opaque provider state (a signature
            // riding an empty part). It contributes no item of its own, while an
            // unrelated empty assistant message keeps the shape it always had.
            if text.is_empty() && calls.is_empty() && message.continuation().is_some() {
                return Ok(Vec::new());
            }

            let content = if text.is_empty() {
                Value::Null
            } else {
                json!(text)
            };
            let has_calls = !calls.is_empty();
            let mut value = json!({ "role": "assistant", "content": content });

            if has_calls {
                value["tool_calls"] = json!(calls);
            }

            if has_calls
                && let Some(provider) = reasoning_provider
                && let Some(continuation) = message.continuation()
                && continuation.is_from(provider, model)
                && let Some(reasoning) = continuation
                    .payload
                    .get("reasoning_content")
                    .and_then(Value::as_str)
                    .filter(|reasoning| !reasoning.is_empty())
            {
                value["reasoning_content"] = json!(reasoning);
            }

            vec![value]
        }
        Role::Tool => message
            .results()
            .map(|result| {
                json!({
                    "role": "tool",
                    "tool_call_id": result.call_id.as_str(),
                    "content": result.content,
                })
            })
            .collect(),
    })
}

/// One user message carrying the images a tool batch returned.
///
/// The caption lives in the tool result's own text, so this message is only the
/// pixels: a blank text part would be noise, and providers accept a content list
/// of image parts alone.
fn image_message(images: Vec<dx_core::content::ImageInput>) -> Result<Value, ProviderError> {
    let parts = images
        .iter()
        .map(image_part)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(json!({ "role": "user", "content": parts }))
}

/// Read one stored attachment and render it as an `image_url` part.
fn image_part(image: &dx_core::content::ImageInput) -> Result<Value, ProviderError> {
    Ok(json!({ "type": "image_url", "image_url": { "url": image_data_url(image)? } }))
}

/// Encode a local image attachment for an OpenAI wire request.
///
/// The file is opened once and bounded by the byte length recorded when the
/// attachment was validated, so a replaced or expanded file is refused instead
/// of read and encoded in full.
pub fn image_data_url(image: &dx_core::content::ImageInput) -> Result<String, ProviderError> {
    let unreadable = |error: std::io::Error| {
        ProviderError::Other(format!(
            "the image attachment {} is missing or unreadable: {error}; resume the session with \
             its attachment directory intact or remove the attachment",
            image.path.display()
        ))
    };
    let not_regular = |metadata: std::fs::Metadata| {
        if metadata.is_file() {
            return None;
        }

        Some(ProviderError::Other(format!(
            "the image attachment {} is not a regular file; resume the session with its \
             attachment directory intact or remove the attachment",
            image.path.display()
        )))
    };
    // Check the path before opening so a FIFO is refused instead of blocking
    // the open; check the descriptor again below so a swap cannot bypass it.
    if let Some(error) = not_regular(std::fs::metadata(&image.path).map_err(unreadable)?) {
        return Err(error);
    }
    let file = std::fs::File::open(&image.path).map_err(unreadable)?;
    if let Some(error) = not_regular(file.metadata().map_err(unreadable)?) {
        return Err(error);
    }

    let expected = image.bytes;
    let limit = expected.saturating_add(1);
    let mut bytes = Vec::new();

    file.take(limit)
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;

    if bytes.len() as u64 != expected {
        return Err(ProviderError::Other(format!(
            "the image attachment {} changed size since it was attached: recorded {expected} \
             bytes, found {}; resume the session with its attachment directory intact or remove \
             the attachment",
            image.path.display(),
            bytes.len()
        )));
    }

    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);

    Ok(format!("data:{};base64,{encoded}", image.media_type))
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use dx_core::message::{Conversation, Message};
    use dx_core::metrics::context;
    use dx_core::metrics::{
        ContextBucket, ContextEstimate, MeasuredUsage, MeasurementEnvelope, MeasurementV1, Outcome,
        Purpose, RequestMeasurement,
    };
    use dx_core::provider::{ProviderRequest, ReasoningEffort};
    use dx_core::tool::{ToolCall, ToolResult, ToolSpec, ToolStatus};
    use serde_json::json;

    use super::{image_data_url, message_values, request_body, request_body_with_reasoning};

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "openrouter/test".to_owned(),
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
    fn assistant_tool_calls_serialize_as_function_calls() {
        let message = Message::assistant(vec![
            dx_core::Content::text("thinking"),
            dx_core::Content::ToolCall(ToolCall::new(
                "call-1",
                "read_file",
                json!({ "path": "a.txt" }),
            )),
        ]);

        let values = message_values(&message).unwrap();

        assert_eq!(values.len(), 1);
        assert_eq!(values[0]["role"], json!("assistant"));
        assert_eq!(values[0]["content"], json!("thinking"));
        assert_eq!(values[0]["tool_calls"][0]["id"], json!("call-1"));
        assert_eq!(
            values[0]["tool_calls"][0]["function"]["arguments"],
            json!("{\"path\":\"a.txt\"}")
        );
    }

    #[test]
    fn tool_results_become_one_message_each() {
        let call = ToolCall::new("call-1", "read_file", json!({}));
        let message = Message::tool_results([
            ToolResult::new(&call, ToolStatus::Ok, "first", false),
            ToolResult::new(&call, ToolStatus::Denied, "second", false),
        ]);

        let values = message_values(&message).unwrap();

        assert_eq!(values.len(), 2);
        assert_eq!(values[0]["tool_call_id"], json!("call-1"));
        assert_eq!(values[1]["content"], json!("second"));
    }

    #[test]
    fn request_body_includes_tools_only_when_present() {
        let mut conversation = Conversation::new();

        conversation.push_user_text("hello");

        let mut prompt = request();

        prompt.system = "be brief".to_owned();
        prompt.messages = conversation.messages().to_vec().into();

        let body = request_body(&prompt).unwrap();

        assert!(body.get("tools").is_none());
        assert!(body.get("reasoning").is_none());
        assert_eq!(body["stream"], json!(true));
        assert_eq!(body["model"], json!("openrouter/test"));
        assert_eq!(body["messages"][0]["role"], json!("system"));
        assert_eq!(body["messages"][0]["content"], json!("be brief"));
        assert_eq!(body["messages"][1]["role"], json!("user"));
    }

    #[test]
    fn request_body_serializes_tool_specs() {
        let mut prompt = request();

        prompt.tools = vec![ToolSpec {
            name: "read_file".to_owned(),
            description: "reads".to_owned(),
            parameters: json!({ "type": "object" }),
        }];
        prompt.max_output_tokens = Some(64);

        let body = request_body(&prompt).unwrap();

        assert_eq!(body["tools"][0]["function"]["name"], json!("read_file"));
        assert_eq!(body["max_tokens"], json!(64));
        assert!(body.get("parallel_tool_calls").is_none());
    }

    #[test]
    fn parallel_tool_calls_is_sent_only_with_tools_and_confirmed_support() {
        let cases = [
            ("supported with tools", true, Some(true), true),
            ("unsupported with tools", true, Some(false), false),
            ("unknown with tools", true, None, false),
            ("supported without tools", false, Some(true), false),
        ];

        for (name, has_tools, support, expected) in cases {
            let mut prompt = request();

            if has_tools {
                prompt.tools = vec![ToolSpec {
                    name: "read_file".to_owned(),
                    description: "reads".to_owned(),
                    parameters: json!({ "type": "object" }),
                }];
            }

            prompt.supports_parallel_tool_calls = support;

            let body = request_body(&prompt).unwrap();

            assert_eq!(
                body.get("parallel_tool_calls").is_some(),
                expected,
                "{name}: {body}"
            );
            if expected {
                assert_eq!(body["parallel_tool_calls"], json!(true), "{name}");
            }
        }
    }

    #[test]
    fn continuation_state_never_reaches_the_chat_completions_wire() {
        let plain = Message::assistant(vec![dx_core::Content::text("answer")]);
        let with_state = Message::assistant(vec![
            dx_core::Content::text("answer"),
            dx_core::Content::continuation(dx_core::Continuation::new(
                "signed-provider",
                "signed-model",
                json!({ "opaque": "CONTINUATION-SENTINEL" }),
            )),
        ]);

        let plain_values = message_values(&plain).unwrap();
        let state_values = message_values(&with_state).unwrap();

        assert_eq!(state_values, plain_values);
        assert!(
            !state_values[0]
                .to_string()
                .contains("CONTINUATION-SENTINEL"),
            "{}",
            state_values[0]
        );
    }

    #[test]
    fn provider_required_reasoning_replays_only_on_matching_tool_call_turns() {
        let call = ToolCall::new("call-1", "read_file", json!({}));
        let continuation = dx_core::Continuation::new(
            "opencode-go",
            "deepseek-v4.1-flash",
            json!({ "reasoning_content": "thought" }),
        );
        let assistant = Message::assistant(vec![
            dx_core::Content::ToolCall(call),
            dx_core::Content::continuation(continuation),
        ]);
        let mut prompt = request();
        prompt.model = "deepseek-v4.1-flash".to_owned();
        prompt.messages = vec![Message::user_text("read"), assistant].into();

        let generic = request_body(&prompt).unwrap();
        assert!(generic["messages"][1].get("reasoning_content").is_none());
        assert!(!generic.to_string().contains("thought"));

        let replay = request_body_with_reasoning(&prompt, "opencode-go").unwrap();
        assert_eq!(replay["messages"][1]["reasoning_content"], json!("thought"));

        let wrong_provider = request_body_with_reasoning(&prompt, "openrouter").unwrap();
        assert!(
            wrong_provider["messages"][1]
                .get("reasoning_content")
                .is_none()
        );

        let mut other_model = prompt.clone();
        other_model.model = "other-model".to_owned();
        let wrong_model = request_body_with_reasoning(&other_model, "opencode-go").unwrap();
        assert!(
            wrong_model["messages"][1]
                .get("reasoning_content")
                .is_none()
        );

        let mut text_only = prompt;
        text_only.messages = vec![
            Message::user_text("read"),
            Message::assistant(vec![
                dx_core::Content::text("answer"),
                dx_core::Content::continuation(dx_core::Continuation::new(
                    "opencode-go",
                    "deepseek-v4.1-flash",
                    json!({ "reasoning_content": "thought" }),
                )),
            ]),
        ]
        .into();
        let body = request_body_with_reasoning(&text_only, "opencode-go").unwrap();
        assert!(body["messages"][1].get("reasoning_content").is_none());
    }

    #[test]
    fn a_continuation_only_assistant_message_adds_no_wire_item() {
        let state_only = Message::assistant(vec![dx_core::Content::continuation(
            dx_core::Continuation::new(
                "signed-provider",
                "signed-model",
                json!({ "opaque": "CONTINUATION-SENTINEL" }),
            ),
        )]);

        assert!(
            message_values(&state_only).unwrap().is_empty(),
            "opaque state is not an assistant item of its own"
        );

        let mut prompt = request();

        prompt.messages = vec![
            Message::user_text("first"),
            state_only,
            Message::user_text("second"),
        ]
        .into();

        let body = request_body(&prompt).unwrap();
        let roles = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["role"].clone())
            .collect::<Vec<_>>();

        assert_eq!(roles, vec![json!("user"), json!("user")], "{body}");
    }

    #[test]
    fn an_unrelated_empty_assistant_message_keeps_its_wire_shape() {
        // Only opaque state is skipped. Emptiness on its own keeps the shape
        // this dialect already sent before continuation state existed.
        let empty = Message::assistant(vec![dx_core::Content::text("")]);

        assert_eq!(
            message_values(&empty).unwrap(),
            vec![json!({ "role": "assistant", "content": null })]
        );
    }

    const SYSTEM_BASE: &str = "You are dx, a coding agent.";
    const SUMMARY_MARKER: &str = "[earlier conversation summary]\n";
    const SUMMARY_TEXT: &str = "The earlier plan kept tests offline and documented every bucket.";
    const USER_TEXT: &str = "Look at the screenshot.";
    const ASSISTANT_TEXT: &str = "I will read the file first.";
    const TOOL_NAME: &str = "read_file";
    const TOOL_DESCRIPTION: &str = "Read a repository file.";
    const TOOL_PATH: &str = "src/lib.rs";
    const TOOL_RESULT: &str = r#"fn main() { println!("hello"); }"#;

    fn stored_image_with_bytes(
        dir: &tempfile::TempDir,
        name: &str,
        bytes: &[u8],
    ) -> (dx_core::content::ImageInput, String) {
        let path = dir.path().join(name);

        std::fs::write(&path, bytes).unwrap();

        let image =
            dx_core::content::ImageInput::new("image/png", path, 1200, 800, bytes.len() as u64);
        let url = image_data_url(&image).unwrap();

        (image, url)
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

        prompt.system = SYSTEM_BASE.to_owned();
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
        let dir = tempfile::TempDir::new().unwrap();
        let image_bytes = vec![0xab; 48 * 1024];
        let (image, image_url) = stored_image_with_bytes(&dir, "screen.png", &image_bytes);
        let parameters = parameters();
        let parameters_bytes = serde_json::to_string(&parameters).unwrap().len() as u64;
        let summary_section = format!("{SUMMARY_MARKER}{SUMMARY_TEXT}");
        let system = format!("{SYSTEM_BASE}\n\n{summary_section}");
        let call = ToolCall::new("call-1", TOOL_NAME, json!({ "path": TOOL_PATH }));
        let arguments_bytes = call.arguments.to_string().len() as u64;
        let mut prompt = request();

        prompt.model = "openrouter/test".to_owned();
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

        let body = request_body(&prompt).unwrap();

        // Verify the test really exercised this dialect's wire fields.
        assert_eq!(body["messages"][0]["role"], json!("system"));
        assert_eq!(body["messages"][0]["content"], json!(system));
        assert_eq!(body["messages"][1]["content"][0]["text"], json!(USER_TEXT));
        assert_eq!(
            body["messages"][1]["content"][1]["type"],
            json!("image_url")
        );
        assert_eq!(body["messages"][2]["tool_calls"][0]["id"], json!("call-1"));
        assert_eq!(body["messages"][3]["role"], json!("tool"));
        assert_eq!(body["tools"][0]["function"]["name"], json!(TOOL_NAME));

        let before = serde_json::to_string(&body).unwrap();
        let counts = context::openai(&body);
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
            route: Some("openrouter".to_owned()),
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

        prompt.system = SYSTEM_BASE.to_owned();
        prompt.messages = vec![Message::system_text(summary), Message::user_text(USER_TEXT)].into();

        let body = request_body(&prompt).unwrap();

        assert_eq!(body["messages"][1]["role"], json!("system"));

        let counts = context::openai(&body);

        assert_eq!(counts.instructions, SYSTEM_BASE.len() as u64);
        assert_eq!(counts.summary, summary.len() as u64);
        assert_eq!(counts.conversation, USER_TEXT.len() as u64);
    }

    #[test]
    fn metrics_context_large_tool_result_grows_share_without_changing_wire_body() {
        let small = "short result";
        let large = "large tool result payload ".repeat(512);
        let small_body = request_body(&tool_request(small)).unwrap();
        let large_body = request_body(&tool_request(&large)).unwrap();
        let small_before = serde_json::to_string(&small_body).unwrap();
        let large_before = serde_json::to_string(&large_body).unwrap();
        let small_counts = context::openai(&small_body);
        let large_counts = context::openai(&large_body);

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
        assert_eq!(large_body["messages"][3]["content"], json!(large));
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
    fn changed_attachment_sizes_are_rejected() {
        let dir = tempfile::TempDir::new().unwrap();
        let image = stored_image(&dir, "changed.png");
        for replacement in ["expanded", "short"] {
            std::fs::write(&image.path, replacement).unwrap();
            assert!(image_data_url(&image).is_err(), "{replacement}");
        }
    }

    #[test]
    fn a_missing_attachment_is_reported() {
        let message = Message::user_with_images(
            Some("attachment".to_owned()),
            vec![dx_core::content::ImageInput::new(
                "image/png",
                std::path::PathBuf::from("/definitely/not/a/real-dx-image.png"),
                1,
                1,
                8,
            )],
        );

        let error = message_values(&message).expect_err("missing attachment");

        assert!(
            error.to_string().contains("missing or unreadable"),
            "{error}"
        );
    }

    /// Write real bytes to a temporary file so the base64 path is exercised.
    fn stored_image(dir: &tempfile::TempDir, name: &str) -> dx_core::content::ImageInput {
        let path = dir.path().join(name);

        std::fs::write(&path, b"pixels").unwrap();

        dx_core::content::ImageInput::new("image/png", path, 1200, 800, 6)
    }

    #[test]
    fn a_tool_result_never_carries_an_image_url() {
        // Chat Completions accepts `image_url` only in a user or assistant
        // message. A tool message that carries one is text to the model, and a
        // strict provider rejects it outright. This assertion is the guard
        // against a later simplification that hoists inside the tool message.
        let dir = tempfile::TempDir::new().unwrap();
        let image = stored_image(&dir, "shot.png");
        let call = ToolCall::new("call-1", "read_file", json!({}));
        let mut prompt = request();

        prompt.messages = vec![
            Message::assistant(vec![dx_core::Content::ToolCall(call.clone())]),
            Message::tool_results([ToolResult::new(
                &call,
                ToolStatus::Ok,
                "shot.png · image/png · 1200x800",
                false,
            )
            .with_images(vec![image])]),
        ]
        .into();

        let body = request_body(&prompt).unwrap();
        let messages = body["messages"].as_array().unwrap();
        let roles = messages
            .iter()
            .map(|message| message["role"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            roles,
            ["assistant", "tool", "user"],
            "the batch is closed before the image message: {body}"
        );

        for message in messages {
            if message["role"] == json!("tool") {
                assert!(
                    !message.to_string().contains("image_url"),
                    "a tool message must stay textual: {message}"
                );
            }
        }

        let image_messages = messages
            .iter()
            .filter(|message| message.to_string().contains("image_url"))
            .count();

        assert_eq!(image_messages, 1, "one image message per batch: {body}");
        assert_eq!(
            messages[2]["content"][0]["image_url"]["url"],
            json!(format!(
                "data:image/png;base64,{}",
                base64::engine::general_purpose::STANDARD.encode(b"pixels")
            ))
        );
    }

    #[test]
    fn a_tool_batch_with_several_results_keeps_them_together() {
        // Two results in one batch must both directly follow the assistant
        // message, and the image message must come after both.
        let dir = tempfile::TempDir::new().unwrap();
        let first = ToolCall::new("call-1", "read_file", json!({}));
        let second = ToolCall::new("call-2", "read_file", json!({}));
        let mut prompt = request();

        prompt.messages = vec![
            Message::assistant(vec![
                dx_core::Content::ToolCall(first.clone()),
                dx_core::Content::ToolCall(second.clone()),
            ]),
            Message::tool_results([
                ToolResult::new(&first, ToolStatus::Ok, "a.txt", false),
                ToolResult::new(&second, ToolStatus::Ok, "shot.png", false)
                    .with_images(vec![stored_image(&dir, "shot.png")]),
            ]),
        ]
        .into();

        let body = request_body(&prompt).unwrap();
        let roles = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["role"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>();

        assert_eq!(roles, ["assistant", "tool", "tool", "user"], "{body}");
    }

    #[test]
    fn an_image_batch_is_flushed_before_a_later_user_message() {
        // The hoisted message must not swallow later history: a follow-up turn
        // still starts from its own user message.
        let dir = tempfile::TempDir::new().unwrap();
        let call = ToolCall::new("call-1", "read_file", json!({}));
        let mut prompt = request();

        prompt.messages = vec![
            Message::assistant(vec![dx_core::Content::ToolCall(call.clone())]),
            Message::tool_results([ToolResult::new(&call, ToolStatus::Ok, "shot.png", false)
                .with_images(vec![stored_image(&dir, "shot.png")])]),
            Message::user_text("what changed?"),
        ]
        .into();

        let body = request_body(&prompt).unwrap();
        let messages = body["messages"].as_array().unwrap();

        assert_eq!(messages.len(), 4, "{body}");
        assert_eq!(messages[2]["role"], json!("user"));
        assert!(messages[2].to_string().contains("image_url"));
        assert_eq!(messages[3]["role"], json!("user"));
        assert_eq!(messages[3]["content"], json!("what changed?"));
    }
}
