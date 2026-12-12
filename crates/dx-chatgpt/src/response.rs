use std::collections::{BTreeMap, HashMap, HashSet};

use dx_core::tool::ToolCall;
use dx_core::usage::Usage;
use dx_core::{FinishReason, ProviderError, ProviderEvent};
use serde_json::Value;

#[derive(Default)]
pub struct Assembler {
    calls: HashMap<String, Pending>,
    call_ids: HashSet<String>,
    completed: BTreeMap<u64, (String, ToolCall)>,
}

struct Pending {
    index: u64,
    call_id: String,
    name: String,
    arguments: String,
}

pub fn malformed(message: &str) -> ProviderError {
    ProviderError::MalformedStream(format!("OpenAI Responses: {message}"))
}

fn field<'a>(value: &'a Value, key: &str) -> Result<&'a str, ProviderError> {
    if key == "name" && value["namespace"] != crate::request::NAMESPACE {
        return Err(malformed("unknown function namespace"));
    }
    value[key]
        .as_str()
        .ok_or_else(|| malformed("missing event field"))
}

fn index(value: &Value) -> Result<u64, ProviderError> {
    value["output_index"]
        .as_u64()
        .ok_or_else(|| malformed("missing output index"))
}

impl Assembler {
    pub fn event(&mut self, data: &str) -> Result<(Vec<ProviderEvent>, bool), ProviderError> {
        let value: Value =
            serde_json::from_str(data).map_err(|_| malformed("invalid event JSON"))?;
        let event = match field(&value, "type")? {
            "response.output_text.delta" | "response.refusal.delta" => {
                Some(ProviderEvent::TextDelta(field(&value, "delta")?.to_owned()))
            }
            "response.reasoning_summary_text.delta" => Some(ProviderEvent::ReasoningDelta(
                field(&value, "delta")?.to_owned(),
            )),
            "response.output_item.added" if value["item"]["type"] == "function_call" => {
                let item = &value["item"];
                let id = field(item, "id")?;
                let call_id = field(item, "call_id")?;
                let name = field(item, "name")?;
                if id.is_empty()
                    || name.is_empty()
                    || !crate::request::valid_call_id(call_id)
                    || self.calls.contains_key(id)
                    || !self.call_ids.insert(call_id.to_owned())
                    || self.call_ids.len() > 128
                {
                    return Err(malformed("invalid or duplicate function call"));
                }
                self.calls.insert(
                    id.to_owned(),
                    Pending {
                        index: index(&value)?,
                        call_id: call_id.to_owned(),
                        name: name.to_owned(),
                        arguments: field(item, "arguments")?.to_owned(),
                    },
                );
                None
            }
            "response.function_call_arguments.delta" => {
                let call = self
                    .calls
                    .get_mut(field(&value, "item_id")?)
                    .ok_or_else(|| malformed("arguments for an unknown function call"))?;
                let delta = field(&value, "delta")?;
                if call.arguments.len().saturating_add(delta.len())
                    > dx_http::sse::MAX_SSE_LINE_BYTES
                {
                    return Err(malformed("function arguments exceed the size limit"));
                }
                call.arguments.push_str(delta);
                None
            }
            "response.output_item.done" if value["item"]["type"] == "function_call" => {
                let item = &value["item"];
                let id = field(item, "id")?;
                let call = self
                    .calls
                    .remove(id)
                    .ok_or_else(|| malformed("completion for an unknown function call"))?;
                let final_arguments = field(item, "arguments")?;
                // Incomplete items are not dispatchable. A terminal length
                // event may legitimately follow one with partial arguments.
                if !completed_item(item) {
                    return Ok((Vec::new(), false));
                }

                if call.index != index(&value)?
                    || call.call_id != field(item, "call_id")?
                    || call.name != field(item, "name")?
                    || call.arguments != final_arguments
                {
                    return Err(malformed("inconsistent function call"));
                }
                let arguments = parse_arguments(final_arguments)?;
                let tool = ToolCall::new(call.call_id, call.name, arguments);
                if self
                    .completed
                    .insert(call.index, (id.to_owned(), tool))
                    .is_some()
                {
                    return Err(malformed("duplicate function output index"));
                }
                None
            }
            "response.completed" if value["response"]["status"] == "completed" => {
                return self.complete(&value["response"]);
            }
            "response.incomplete" if value["response"]["status"] == "incomplete" => {
                let response = &value["response"];
                let reason = response["incomplete_details"]["reason"].as_str();
                if let Some((kind, message)) = crate::subscription_error(reason)
                    && kind == "content_filter"
                {
                    return Err(ProviderError::StreamFailure { kind, message });
                }
                if reason != Some("max_output_tokens") {
                    return Err(malformed("response was incomplete"));
                }
                return Ok((finish(response, FinishReason::Length), true));
            }
            kind @ ("error" | "response.failed" | "response.cancelled") => {
                let code = value["response"]["error"]["code"]
                    .as_str()
                    .or_else(|| value["error"]["code"].as_str())
                    .or_else(|| value["code"].as_str());
                let category =
                    dx_openai::error::structured_failure(&serde_json::json!({"code": code}));
                let (kind, message) = crate::subscription_error(code).unwrap_or(match kind {
                    "response.cancelled" => (
                        "provider_cancelled",
                        "ChatGPT cancelled the response (response.cancelled)",
                    ),
                    "response.failed" => (
                        "generation_failed",
                        "ChatGPT generation failed (response.failed)",
                    ),
                    _ => ("stream_error", "ChatGPT stream error"),
                });

                return Err(ProviderError::StreamFailure { kind, message }.classified(category));
            }
            "response.completed" | "response.incomplete" => {
                return Err(malformed("invalid terminal status"));
            }
            _ => None,
        };

        Ok((event.into_iter().collect(), false))
    }

    fn complete(&mut self, response: &Value) -> Result<(Vec<ProviderEvent>, bool), ProviderError> {
        if !self.calls.is_empty() || self.call_ids.len() != self.completed.len() {
            return Err(malformed("response ended with incomplete function calls"));
        }

        let output = response["output"]
            .as_array()
            .ok_or_else(|| malformed("missing terminal output"))?;
        let mut events = Vec::new();
        for (index, item) in output
            .iter()
            .enumerate()
            .filter(|(_, item)| item["type"] == "function_call")
        {
            let (id, call) = self.completed.remove(&(index as u64)).ok_or_else(|| {
                malformed("terminal output contains an unassembled function call")
            })?;
            if id != field(item, "id")?
                || call.id.as_str() != field(item, "call_id")?
                || call.name != field(item, "name")?
                || call.arguments != parse_arguments(field(item, "arguments")?)?
                || !completed_item(item)
            {
                return Err(malformed(
                    "terminal output does not match the assembled function call",
                ));
            }
            events.push(ProviderEvent::ToolCallComplete(call));
        }
        if !self.completed.is_empty() {
            return Err(malformed("terminal output omitted a function call"));
        }

        let reason = if events.is_empty() {
            FinishReason::Stop
        } else {
            FinishReason::ToolCalls
        };
        events.extend(finish(response, reason));
        Ok((events, true))
    }
}

// Status is optional on a function-call item. Accept its absence only in
// the done and terminal events; explicitly unfinished items never dispatch.
fn completed_item(item: &Value) -> bool {
    item["status"].is_null() || item["status"] == "completed"
}

fn parse_arguments(input: &str) -> Result<Value, ProviderError> {
    serde_json::from_str::<Value>(input)
        .ok()
        .filter(Value::is_object)
        .ok_or_else(|| malformed("function arguments must be a JSON object"))
}

fn finish(response: &Value, reason: FinishReason) -> Vec<ProviderEvent> {
    let data = &response["usage"];
    let usage = Usage {
        input_tokens: data["input_tokens"].as_u64(),
        output_tokens: data["output_tokens"].as_u64(),
        cache_read_tokens: data["input_tokens_details"]["cached_tokens"].as_u64(),
        cache_write_tokens: data["input_tokens_details"]["cache_write_tokens"].as_u64(),
        reasoning_tokens: data["output_tokens_details"]["reasoning_tokens"].as_u64(),
        ..Usage::default()
    };

    let mut events = Vec::new();
    if !usage.is_empty() {
        events.push(ProviderEvent::Usage(usage));
    }
    events.push(ProviderEvent::Finished(reason));
    events
}
