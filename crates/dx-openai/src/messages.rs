//! Prompt serialization for the OpenAI chat-completions dialect.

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
/// here.
pub fn request_body(request: &ProviderRequest) -> Result<Value, ProviderError> {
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

        for value in message_values(message)? {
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
    }

    if let Some(max_tokens) = request.max_output_tokens {
        body["max_tokens"] = json!(max_tokens);
    }

    Ok(body)
}

pub fn message_values(message: &Message) -> Result<Vec<Value>, ProviderError> {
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
            let mut value = json!({ "role": "assistant", "content": content });

            if !calls.is_empty() {
                value["tool_calls"] = json!(calls);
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
pub fn image_data_url(image: &dx_core::content::ImageInput) -> Result<String, ProviderError> {
    let bytes = std::fs::read(&image.path).map_err(|error| {
        ProviderError::Other(format!(
            "the image attachment {} is missing or unreadable: {error}; resume the session with \
             its attachment directory intact or remove the attachment",
            image.path.display()
        ))
    })?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);

    Ok(format!("data:{};base64,{encoded}", image.media_type))
}

#[cfg(test)]
mod tests {
    use base64::Engine;
    use dx_core::message::{Conversation, Message};
    use dx_core::provider::{ProviderRequest, ReasoningEffort};
    use dx_core::tool::{ToolCall, ToolResult, ToolSpec, ToolStatus};
    use serde_json::json;

    use super::{message_values, request_body};

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "openrouter/test".to_owned(),
            system: String::new(),
            messages: vec![Message::user_text("go")].into(),
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: None,
            cache_policy: dx_core::CachePolicy::Default,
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
