//! Request body construction for `generateContent`.
//!
//! Gemini takes ordered `contents` of `parts` rather than role-tagged messages:
//! a user turn holds text and `inlineData`, a model turn holds text, thought
//! signatures, and `functionCall` parts, and a user turn holds the
//! `functionResponse` parts that answer one model turn. Tool declarations use
//! `parametersJsonSchema`, which accepts the JSON Schema dx already builds.

use base64::Engine;
use dx_core::ProviderError;
use dx_core::content::{Content, ImageInput};
use dx_core::message::{Message, Role};
use dx_core::provider::{ProviderRequest, ReasoningEffort};
use dx_core::tool::{ToolCall, ToolSpec, ToolStatus};
use serde_json::{Value, json};

use crate::capabilities::{Capabilities, Thinking};
use crate::state::{self, Slot};

/// Google's documented marker for replaying a function call whose original
/// signature is gone. Only a locally evidenced signature-bearing row uses it.
const REPLAY_MARKER: &str = "skip_thought_signature_validator";

/// Caption of the user turn that carries hoisted tool-result media, matching the
/// recorded OpenCode lowering for models that reject nested media.
const MEDIA_CAPTION: &str = "Attached media from tool result:";

pub(crate) fn body(request: &ProviderRequest) -> Result<Value, ProviderError> {
    let capabilities = Capabilities::lookup(&request.model);
    let mut system = vec![request.system.clone()];
    let mut contents = Vec::new();
    let mut pending_media: Vec<Value> = Vec::new();
    let mut pending_calls: Vec<PendingCall> = Vec::new();
    let mut result_turn_open = false;
    let mut seen_message = false;

    for message in request.messages.iter() {
        // Hoisted tool media belongs after the whole result group, never between
        // two answers of one parallel batch.
        if message.role != Role::Tool && !pending_media.is_empty() {
            contents.push(media_turn(std::mem::take(&mut pending_media)));
            result_turn_open = false;
        }

        match message.role {
            Role::System => {
                if seen_message {
                    push_system_update(&mut contents, &message.text(), &mut result_turn_open);
                } else {
                    system.push(message.text());
                }
            }
            Role::User => {
                if let Some(turn) = user_turn(message)? {
                    contents.push(turn);
                }

                result_turn_open = false;
            }
            Role::Assistant => {
                reject_unanswered(&pending_calls)?;

                let (turn, calls) = assistant_turn(message, &capabilities, &request.model)?;

                if let Some(turn) = turn {
                    contents.push(turn);
                }

                pending_calls = calls;
                result_turn_open = false;
            }
            Role::Tool => {
                tool_turn(
                    message,
                    &capabilities,
                    &mut pending_calls,
                    &mut contents,
                    &mut pending_media,
                    &mut result_turn_open,
                )?;
            }
        }

        seen_message = true;
    }

    reject_unanswered(&pending_calls)?;

    if !pending_media.is_empty() {
        contents.push(media_turn(pending_media));
    }

    if contents.is_empty() {
        return Err(ProviderError::Other(
            "the request holds no conversation content to send to Gemini".to_owned(),
        ));
    }

    let mut body = serde_json::Map::new();

    system.retain(|text| !text.trim().is_empty());

    if !system.is_empty() {
        body.insert(
            "systemInstruction".to_owned(),
            json!({"parts": [{"text": system.join("\n\n")}]}),
        );
    }

    body.insert("contents".to_owned(), json!(contents));

    if !request.tools.is_empty() {
        let declarations = request
            .tools
            .iter()
            .map(function_declaration)
            .collect::<Vec<_>>();

        body.insert(
            "tools".to_owned(),
            json!([{"functionDeclarations": declarations}]),
        );
    }

    if let Some(config) = generation_config(request, &capabilities)? {
        body.insert("generationConfig".to_owned(), config);
    }

    Ok(Value::Object(body))
}

/// A model turn's calls must all be answered before the conversation moves on.
///
/// A parallel batch may answer its calls in more than one result group, so this
/// only runs when another assistant turn starts or the request ends. The error
/// names the call rather than letting the API reject the body after a round trip.
fn reject_unanswered(pending: &[PendingCall]) -> Result<(), ProviderError> {
    let Some(call) = pending.first() else {
        return Ok(());
    };

    Err(ProviderError::Other(format!(
        "the tool call `{}` ({}) was never answered; every function call needs its result before \
         the conversation continues",
        call.id, call.name
    )))
}

fn function_declaration(tool: &ToolSpec) -> Value {
    json!({
        "name": tool.name,
        "description": tool.description,
        "parametersJsonSchema": tool.parameters,
    })
}

fn user_turn(message: &Message) -> Result<Option<Value>, ProviderError> {
    let mut parts = Vec::new();

    for content in &message.content {
        match content {
            Content::Text { text } if !text.is_empty() => parts.push(json!({"text": text})),
            Content::Text { .. } => {}
            Content::Image(image) => parts.push(inline_data(image)?),
            _ => {
                return Err(unsupported_content(
                    "a tool call, tool result, or provider state inside a user message",
                ));
            }
        }
    }

    Ok((!parts.is_empty()).then(|| json!({"role": "user", "parts": parts})))
}

/// One call from the model turn that is still waiting for its result.
struct PendingCall {
    id: String,
    name: String,
    /// The id to echo on the wire, when the model supplied one.
    wire_id: Option<String>,
}

/// One `functionCall` part, with the id and signature this row may carry.
fn model_call_part(call: &ToolCall, wire_id: Option<&str>, signature: Option<&str>) -> Value {
    let mut part = json!({
        "functionCall": {
            "name": call.name,
            "args": call.arguments,
        }
    });

    if let Some(wire_id) = wire_id {
        part["functionCall"]["id"] = json!(wire_id);
    }

    if let Some(signature) = signature {
        part["thoughtSignature"] = json!(signature);
    }

    part
}

fn assistant_turn(
    message: &Message,
    capabilities: &Capabilities,
    model: &str,
) -> Result<(Option<Value>, Vec<PendingCall>), ProviderError> {
    let text = message.text();
    let calls = message.tool_calls().collect::<Vec<&ToolCall>>();
    let mut parts = Vec::new();
    let mut pending = Vec::new();

    match state::plan(message, model)? {
        Some(slots) => {
            // Replayed exactly as it arrived, down to where the one signature of
            // a parallel batch sat. A call that had none is replayed the way the
            // recorded lowering replays any unsigned call.
            let mut signed_call_seen = false;

            for slot in slots {
                match slot {
                    Slot::Thought { signature } => parts.push(json!({
                        "text": "",
                        "thought": true,
                        "thoughtSignature": signature,
                    })),
                    Slot::Text {
                        start,
                        end,
                        signature,
                    } => {
                        let slice = text.get(start..end).ok_or_else(|| {
                            ProviderError::Other(
                                "the stored Gemini continuation state does not fit this message"
                                    .to_owned(),
                            )
                        })?;
                        let mut part = json!({ "text": slice });

                        if let Some(signature) = signature {
                            part["thoughtSignature"] = json!(signature);
                        }

                        parts.push(part);
                    }
                    Slot::Call {
                        index,
                        wire,
                        signature,
                    } => {
                        let call = calls[index];
                        let wire_id = (wire && capabilities.wire_call_ids)
                            .then(|| call.id.as_str().to_owned());

                        let mut part =
                            model_call_part(call, wire_id.as_deref(), signature.as_deref());

                        if signature.is_some() {
                            signed_call_seen = true;
                        } else if capabilities.replay_marker && !signed_call_seen {
                            part["thoughtSignature"] = json!(REPLAY_MARKER);
                        }

                        parts.push(part);
                        pending.push(PendingCall {
                            id: call.id.as_str().to_owned(),
                            name: call.name.clone(),
                            wire_id,
                        });
                    }
                }
            }
        }
        None => {
            if !text.is_empty() {
                parts.push(json!({ "text": text }));
            }

            for call in &calls {
                let wire_id = capabilities
                    .wire_call_ids
                    .then(|| call.id.as_str().to_owned());
                let mut part = model_call_part(call, wire_id.as_deref(), None);

                // No signature survived with this call (another route or model
                // produced it), and the evidenced rows accept an unsigned call
                // only behind the documented marker.
                if capabilities.replay_marker {
                    part["thoughtSignature"] = json!(REPLAY_MARKER);
                }

                parts.push(part);
                pending.push(PendingCall {
                    id: call.id.as_str().to_owned(),
                    name: call.name.clone(),
                    wire_id,
                });
            }
        }
    }

    for image in message.images() {
        parts.push(inline_data(image)?);
    }

    Ok((
        (!parts.is_empty()).then(|| json!({"role": "model", "parts": parts})),
        pending,
    ))
}

fn tool_turn(
    message: &Message,
    capabilities: &Capabilities,
    pending: &mut Vec<PendingCall>,
    contents: &mut Vec<Value>,
    pending_media: &mut Vec<Value>,
    result_turn_open: &mut bool,
) -> Result<(), ProviderError> {
    let mut parts = Vec::new();

    for result in message.results() {
        // Results answer the call whose id they carry; a function name is not an
        // identity, since a model may call the same tool more than once.
        if pending
            .iter()
            .filter(|call| call.id == result.call_id.as_str())
            .count()
            > 1
        {
            return Err(ProviderError::Other(format!(
                "the tool result for `{}` answers more than one unanswered function call; the \
                 transcript is ambiguous",
                result.call_id
            )));
        }

        let position = pending
            .iter()
            .position(|call| call.id == result.call_id.as_str())
            .ok_or_else(|| {
                ProviderError::Other(format!(
                    "the tool result for `{}` has no unanswered function call to answer",
                    result.call_id
                ))
            })?;
        let call = pending.remove(position);
        // The `response` object is free-form. `name`/`content` follow the
        // recorded OpenCode lowering; `status` is added because the model is told
        // how the call ended, not just what it printed.
        let mut part = json!({
            "functionResponse": {
                "name": call.name,
                "response": {
                    "name": call.name,
                    "status": status_label(result.status),
                    "content": result.content,
                },
            }
        });

        if let Some(wire_id) = &call.wire_id {
            part["functionResponse"]["id"] = json!(wire_id);
        }

        if !result.images.is_empty() {
            let media = result
                .images
                .iter()
                .map(inline_data)
                .collect::<Result<Vec<_>, _>>()?;

            if capabilities.nested_tool_media {
                part["functionResponse"]["parts"] = json!(media);
            } else {
                pending_media.extend(media);
            }
        }

        parts.push(part);
    }

    if parts.is_empty() {
        return Ok(());
    }

    if *result_turn_open
        && let Some(last) = contents.last_mut()
        && let Some(existing) = last["parts"].as_array_mut()
    {
        existing.extend(parts);

        return Ok(());
    }

    contents.push(json!({"role": "user", "parts": parts}));
    *result_turn_open = true;

    Ok(())
}

fn status_label(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Ok => "ok",
        ToolStatus::Error => "error",
        ToolStatus::Denied => "denied",
        ToolStatus::Indeterminate => "indeterminate",
        ToolStatus::NotExecuted => "not_executed",
        ToolStatus::InputRequired => "input_required",
    }
}

fn media_turn(media: Vec<Value>) -> Value {
    let mut parts = vec![json!({"text": MEDIA_CAPTION})];

    parts.extend(media);

    json!({"role": "user", "parts": parts})
}

/// Lower a privileged update that arrives after the conversation started.
fn push_system_update(contents: &mut Vec<Value>, text: &str, result_turn_open: &mut bool) {
    let wrapped = format!(
        "<system-update>\n{}\n</system-update>",
        escape_xml(text.trim())
    );

    if let Some(last) = contents.last_mut()
        && last["role"] == "user"
        && !last["parts"].as_array().is_some_and(|parts| {
            parts
                .iter()
                .any(|part| part.get("functionResponse").is_some())
        })
    {
        if let Some(parts) = last["parts"].as_array_mut() {
            parts.push(json!({"text": wrapped}));
        }

        return;
    }

    contents.push(json!({"role": "user", "parts": [{"text": wrapped}]}));
    *result_turn_open = false;
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn inline_data(image: &ImageInput) -> Result<Value, ProviderError> {
    let bytes = std::fs::read(&image.path).map_err(|error| {
        ProviderError::Other(format!(
            "the image attachment {} is missing or unreadable: {error}; resume the session with \
             its attachment directory intact or remove the attachment",
            image.path.display()
        ))
    })?;
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);

    Ok(json!({
        "inlineData": {
            "mimeType": image.media_type,
            "data": encoded,
        }
    }))
}

fn unsupported_content(found: &str) -> ProviderError {
    ProviderError::Other(format!(
        "the Gemini adapter cannot send {found}; only text, images, tool calls, and tool results \
         cross this route"
    ))
}

fn generation_config(
    request: &ProviderRequest,
    capabilities: &Capabilities,
) -> Result<Option<Value>, ProviderError> {
    let mut config = serde_json::Map::new();

    if let Some(max) = request.max_output_tokens {
        config.insert("maxOutputTokens".to_owned(), json!(max));
    }

    if let Some(thinking) = thinking_config(request, capabilities)? {
        config.insert("thinkingConfig".to_owned(), thinking);
    }

    Ok((!config.is_empty()).then_some(Value::Object(config)))
}

fn thinking_config(
    request: &ProviderRequest,
    capabilities: &Capabilities,
) -> Result<Option<Value>, ProviderError> {
    let profile = capabilities.profile();

    if let Some(override_value) = request.reasoning_value.as_deref() {
        return override_thinking(override_value, capabilities);
    }

    // `default` sends nothing at all; every other level is narrowed to what this
    // model offers, so a stale level from another model cannot be rejected.
    let level = profile.clamp(request.reasoning);

    if level == ReasoningEffort::Default {
        return Ok(None);
    }

    match capabilities.thinking {
        Thinking::None => Ok(None),
        Thinking::Levels(levels) => {
            let wire = wire_level(level, levels).ok_or_else(|| {
                ProviderError::Other(format!(
                    "the Gemini model does not support the reasoning level `{}`",
                    level.label()
                ))
            })?;

            Ok(Some(
                json!({"includeThoughts": true, "thinkingLevel": wire}),
            ))
        }
        Thinking::Budgets { off, budgets } => {
            if level == ReasoningEffort::Off {
                return Ok(off.then(|| json!({"thinkingBudget": 0})));
            }

            let budget = budget_for(level, budgets).ok_or_else(|| {
                ProviderError::Other(format!(
                    "the Gemini model does not support the reasoning level `{}`",
                    level.label()
                ))
            })?;

            Ok(Some(json!({
                "includeThoughts": true,
                "thinkingBudget": budget,
            })))
        }
    }
}

/// Use an explicit provider value only when this row really accepts it.
fn override_thinking(
    value: &str,
    capabilities: &Capabilities,
) -> Result<Option<Value>, ProviderError> {
    let accepted = match capabilities.thinking {
        Thinking::None => false,
        Thinking::Levels(levels) => levels.contains(&value),
        Thinking::Budgets { off, budgets } => {
            (off && value == "0")
                || value
                    .parse::<u32>()
                    .is_ok_and(|budget| budgets.iter().any(|(_, known)| *known == budget))
        }
    };

    if !accepted {
        return Err(ProviderError::Other(format!(
            "the reasoning override `{value}` is not one this Gemini model accepts; clear it or \
             choose one of the levels the model advertises"
        )));
    }

    match capabilities.thinking {
        Thinking::Levels(_) => Ok(Some(json!({
            "includeThoughts": true,
            "thinkingLevel": value,
        }))),
        Thinking::Budgets { .. } if value == "0" => Ok(Some(json!({"thinkingBudget": 0}))),
        Thinking::Budgets { .. } => {
            let budget = value.parse::<u32>().unwrap_or_default();

            Ok(Some(json!({
                "includeThoughts": true,
                "thinkingBudget": budget,
            })))
        }
        Thinking::None => Ok(None),
    }
}

fn wire_level(level: ReasoningEffort, levels: &[&str]) -> Option<String> {
    let label = level.label();

    levels
        .iter()
        .find(|candidate| **candidate == label)
        .map(|candidate| (*candidate).to_owned())
}

fn budget_for(level: ReasoningEffort, budgets: &[(ReasoningEffort, u32)]) -> Option<u32> {
    budgets
        .iter()
        .find(|(candidate, _)| *candidate == level)
        .map(|(_, budget)| *budget)
}
