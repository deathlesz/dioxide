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
