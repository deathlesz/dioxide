use std::collections::{BTreeMap, HashMap, HashSet};

use dx_core::tool::ToolCall;
use dx_core::usage::Usage;
use dx_core::{Continuation, FinishReason, ProviderError, ProviderEvent};
use serde_json::{Map, Value, json};

use crate::request::{parse_arguments, sanitize_summary};

const MAX_CAPTURE_BYTES: usize = dx_http::sse::MAX_SSE_FRAME_BYTES;
const MAX_CAPTURED_ITEMS: usize = 256;
const MAX_SUMMARY_ENTRIES: usize = MAX_CAPTURED_ITEMS * 2;

pub struct Assembler {
    model: String,
    calls: HashMap<String, Pending>,
    call_ids: HashSet<String>,
    completed: BTreeMap<u64, (String, ToolCall)>,
    summaries: HashMap<(String, u64), String>,
    summary_bytes: usize,
    captured: HashMap<(ItemKind, String), CapturedItem>,
    captured_bytes: usize,
    delivered_text: String,
    next_seq: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ItemKind {
    Reasoning,
    Message,
    FunctionCall,
}

struct CapturedItem {
    kind: ItemKind,
    id: String,
    output_index: Option<u64>,
    seq: u64,
    status: Option<String>,
    encrypted_content: Option<String>,
    summary: Option<Vec<Value>>,
    phase: Option<String>,
    text: Option<String>,
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
    namespace: Option<String>,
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
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
            calls: HashMap::new(),
            call_ids: HashSet::new(),
            completed: BTreeMap::new(),
            summaries: HashMap::new(),
            summary_bytes: 0,
            captured: HashMap::new(),
            captured_bytes: 0,
            delivered_text: String::new(),
            next_seq: 0,
        }
    }

    pub fn event(&mut self, data: &str) -> Result<(Vec<ProviderEvent>, bool), ProviderError> {
        let value: Value =
            serde_json::from_str(data).map_err(|_| malformed("invalid event JSON"))?;
        let mut events = Vec::new();
        match field(&value, "type")? {
            "response.output_text.delta" | "response.refusal.delta" => {
                let delta = field(&value, "delta")?;
                self.delivered_text.push_str(delta);
                events.push(ProviderEvent::TextDelta(delta.to_owned()));
            }
            "response.reasoning_summary_text.delta" => {
                let delta = field(&value, "delta")?;
                if !delta.is_empty() {
                    let summary_index = value["summary_index"].as_u64().unwrap_or(0);
                    self.record_summary_delta(
                        value["item_id"].as_str(),
                        value["output_index"].as_u64(),
                        summary_index,
                        delta,
                    )?;
                    events.push(ProviderEvent::ReasoningDelta(delta.to_owned()));
                }
            }
            "response.reasoning_summary_text.done" => {
                let text = field(&value, "text")?;
                let summary_index = value["summary_index"].as_u64().unwrap_or(0);
                self.completed_summary(
                    value["item_id"].as_str(),
                    value["output_index"].as_u64(),
                    summary_index,
                    text,
                    &mut events,
                )?;
            }
            "response.reasoning_summary_part.done" => {
                let part = &value["part"];
                let is_summary = part["type"].is_null() || part["type"] == "summary_text";
                if is_summary
                    && let Some(text) = part["text"].as_str().or_else(|| value["text"].as_str())
                {
                    let summary_index = value["summary_index"].as_u64().unwrap_or(0);
                    self.completed_summary(
                        value["item_id"].as_str(),
                        value["output_index"].as_u64(),
                        summary_index,
                        text,
                        &mut events,
                    )?;
                }
            }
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
                    return Ok((events, false));
                }

                if call.index != index(&value)?
                    || call.call_id != field(item, "call_id")?
                    || call.name != field(item, "name")?
                    || call.arguments != final_arguments
                {
                    return Err(malformed("inconsistent function call"));
                }
                let arguments = parse_arguments(final_arguments, malformed_arguments)?;
                let tool = ToolCall::new(call.call_id, call.name, arguments);
                if self
                    .completed
                    .insert(call.index, (id.to_owned(), tool))
                    .is_some()
                {
                    return Err(malformed("duplicate function output index"));
                }
                self.capture_item(item, Some(call.index))?;
            }
            "response.output_item.done" if value["item"]["type"] == "reasoning" => {
                let item = &value["item"];
                self.completed_summary_item(
                    item["id"].as_str(),
                    value["output_index"].as_u64(),
                    item,
                    &mut events,
                )?;
                self.capture_item(item, value["output_index"].as_u64())?;
            }
            "response.output_item.done" if value["item"]["type"] == "message" => {
                self.capture_item(&value["item"], value["output_index"].as_u64())?;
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
            _ => {}
        }

        Ok((events, false))
    }

    fn record_summary_delta(
        &mut self,
        item_id: Option<&str>,
        output_index: Option<u64>,
        summary_index: u64,
        delta: &str,
    ) -> Result<(), ProviderError> {
        for key in summary_keys(item_id, output_index) {
            self.update_summary((key, summary_index), |text| text.push_str(delta))?;
        }
        Ok(())
    }

    fn update_summary(
        &mut self,
        key: (String, u64),
        update: impl FnOnce(&mut String),
    ) -> Result<(), ProviderError> {
        let before = match self.summaries.get(&key) {
            Some(text) => text.len(),
            None => {
                if self.summaries.len() >= MAX_SUMMARY_ENTRIES {
                    return Err(malformed("reasoning summary exceeded the entry limit"));
                }
                0
            }
        };
        let after = {
            let entry = self.summaries.entry(key).or_default();
            update(entry);
            entry.len()
        };

        self.summary_bytes = self
            .summary_bytes
            .saturating_sub(before)
            .saturating_add(after);
        if self.summary_bytes > MAX_CAPTURE_BYTES {
            return Err(malformed("reasoning summary exceeded the size limit"));
        }
        Ok(())
    }

    fn completed_summary(
        &mut self,
        item_id: Option<&str>,
        output_index: Option<u64>,
        summary_index: u64,
        text: &str,
        events: &mut Vec<ProviderEvent>,
    ) -> Result<(), ProviderError> {
        if text.is_empty() {
            return Ok(());
        }

        let keys = summary_keys(item_id, output_index);
        let existing: Vec<String> = keys
            .iter()
            .filter_map(|key| self.summaries.get(&(key.clone(), summary_index)).cloned())
            .collect();
        let mut emitted = if existing.is_empty() {
            String::new()
        } else {
            let Some(emitted) = existing
                .iter()
                .filter(|emitted| text.starts_with(emitted.as_str()))
                .max_by_key(|emitted| emitted.len())
                .cloned()
            else {
                return Ok(());
            };

            emitted
        };

        let remaining = &text[emitted.len()..];
        if !remaining.is_empty() {
            events.push(ProviderEvent::ReasoningDelta(remaining.to_owned()));
            emitted.push_str(remaining);
        }

        for key in keys {
            self.update_summary((key, summary_index), |stored| *stored = emitted.clone())?;
        }
        Ok(())
    }

    fn completed_summary_item(
        &mut self,
        item_id: Option<&str>,
        output_index: Option<u64>,
        item: &Value,
        events: &mut Vec<ProviderEvent>,
    ) -> Result<(), ProviderError> {
        let Some(parts) = item["summary"].as_array() else {
            return Ok(());
        };

        for (summary_index, part) in parts.iter().enumerate() {
            if !part["type"].is_null() && part["type"] != "summary_text" {
                continue;
            }
            if let Some(text) = part["text"].as_str() {
                self.completed_summary(item_id, output_index, summary_index as u64, text, events)?;
            }
        }
        Ok(())
    }

    fn complete(&mut self, response: &Value) -> Result<(Vec<ProviderEvent>, bool), ProviderError> {
        if !self.calls.is_empty() || self.call_ids.len() != self.completed.len() {
            return Err(malformed("response ended with incomplete function calls"));
        }

        let output = response["output"]
            .as_array()
            .ok_or_else(|| malformed("missing terminal output"))?;
        let mut events = Vec::new();
        let mut had_call = false;
        for (index, item) in output.iter().enumerate() {
            match item["type"].as_str() {
                Some("function_call") => {
                    let (id, call) = self.completed.remove(&(index as u64)).ok_or_else(|| {
                        malformed("terminal output contains an unassembled function call")
                    })?;
                    if id != field(item, "id")?
                        || call.id.as_str() != field(item, "call_id")?
                        || call.name != field(item, "name")?
                        || call.arguments
                            != parse_arguments(field(item, "arguments")?, malformed_arguments)?
                        || !completed_item(item)
                    {
                        return Err(malformed(
                            "terminal output does not match the assembled function call",
                        ));
                    }
                    self.capture_item(item, Some(index as u64))?;
                    events.push(ProviderEvent::ToolCallComplete(call));
                    had_call = true;
                }
                Some("reasoning") => {
                    self.completed_summary_item(
                        item["id"].as_str(),
                        Some(index as u64),
                        item,
                        &mut events,
                    )?;
                    self.capture_item(item, Some(index as u64))?;
                }
                Some("message") => {
                    self.capture_item(item, Some(index as u64))?;
                }
                _ => {}
            }
        }
        if !self.completed.is_empty() {
            return Err(malformed("terminal output omitted a function call"));
        }

        self.reconcile_messages(&mut events)?;

        if let Some(continuation) = self.continuation() {
            events.push(ProviderEvent::Continuation(continuation));
        }
        let reason = if had_call {
            FinishReason::ToolCalls
        } else {
            FinishReason::Stop
        };
        events.extend(finish(response, reason));
        Ok((events, true))
    }

    fn reconcile_messages(&mut self, events: &mut Vec<ProviderEvent>) -> Result<(), ProviderError> {
        let mut messages: Vec<&CapturedItem> = self
            .captured
            .values()
            .filter(|item| item.kind == ItemKind::Message)
            .collect();
        if messages.is_empty() || !messages.iter().any(|item| item.text.is_some()) {
            return Ok(());
        }
        messages.sort_by_key(|item| (item.output_index.unwrap_or(u64::MAX), item.seq));
        let completed: String = messages
            .iter()
            .filter_map(|item| item.text.as_deref())
            .collect();
        if completed == self.delivered_text {
            return Ok(());
        }
        if !completed.starts_with(&self.delivered_text) {
            return Err(malformed(
                "completed message text does not match the streamed text",
            ));
        }
        let missing = &completed[self.delivered_text.len()..];
        events.push(ProviderEvent::TextDelta(missing.to_owned()));
        self.delivered_text = completed;
        Ok(())
    }

    fn capture_item(
        &mut self,
        item: &Value,
        output_index: Option<u64>,
    ) -> Result<(), ProviderError> {
        if !completed_item(item) {
            return Ok(());
        }
        let Some(id) = item["id"]
            .as_str()
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
        else {
            return Ok(());
        };
        match item["type"].as_str() {
            Some("reasoning") => {
                let Some(summary) = sanitize_summary(item.get("summary"), true) else {
                    return Ok(());
                };
                let encrypted_content = item["encrypted_content"]
                    .as_str()
                    .filter(|value| !value.is_empty())
                    .map(str::to_owned);
                self.update_capture(ItemKind::Reasoning, &id, output_index, move |entry| {
                    entry.status = Some("completed".to_owned());
                    if let Some(encrypted_content) = encrypted_content {
                        entry.encrypted_content = Some(encrypted_content);
                    }
                    if !summary.is_empty() || entry.summary.is_none() {
                        entry.summary = Some(summary);
                    }
                })?;
            }
            Some("message") => {
                let phase = item["phase"]
                    .as_str()
                    .filter(|phase| !phase.is_empty())
                    .map(str::to_owned);
                let text = message_content_text(item);
                self.update_capture(ItemKind::Message, &id, output_index, move |entry| {
                    entry.status = Some("completed".to_owned());
                    if let Some(phase) = phase {
                        entry.phase = Some(phase);
                    }
                    if let Some(text) = text {
                        entry.text = Some(text);
                    }
                })?;
            }
            Some("function_call") => {
                let Some(call_id) = item["call_id"]
                    .as_str()
                    .filter(|call_id| !call_id.is_empty())
                    .map(str::to_owned)
                else {
                    return Ok(());
                };
                let Some(name) = item["name"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned)
                else {
                    return Ok(());
                };
                let Some(arguments) = item["arguments"].as_str().map(str::to_owned) else {
                    return Ok(());
                };
                if parse_arguments(&arguments, malformed_arguments).is_err() {
                    return Ok(());
                }
                let namespace = item["namespace"]
                    .as_str()
                    .filter(|namespace| !namespace.is_empty())
                    .map(str::to_owned);
                self.update_capture(ItemKind::FunctionCall, &id, output_index, move |entry| {
                    entry.status = Some("completed".to_owned());
                    entry.call_id = Some(call_id);
                    entry.name = Some(name);
                    entry.arguments = Some(arguments);
                    if let Some(namespace) = namespace {
                        entry.namespace = Some(namespace);
                    }
                })?;
            }
            _ => {}
        }
        Ok(())
    }

    fn update_capture(
        &mut self,
        kind: ItemKind,
        id: &str,
        output_index: Option<u64>,
        update: impl FnOnce(&mut CapturedItem),
    ) -> Result<(), ProviderError> {
        let key = (kind, id.to_owned());
        let before = self.captured.get(&key).map_or(0, captured_item_bytes);
        let is_new = !self.captured.contains_key(&key);
        if is_new && self.captured.len() >= MAX_CAPTURED_ITEMS {
            return Err(malformed("captured response items exceeded the limit"));
        }
        let seq = self.next_seq;
        if is_new {
            self.next_seq += 1;
        }
        let after = {
            let entry = self.captured.entry(key).or_insert_with(|| CapturedItem {
                kind,
                id: id.to_owned(),
                output_index,
                seq,
                status: None,
                encrypted_content: None,
                summary: None,
                phase: None,
                text: None,
                call_id: None,
                name: None,
                arguments: None,
                namespace: None,
            });
            if output_index.is_some() {
                entry.output_index = output_index;
            }
            update(entry);
            captured_item_bytes(entry)
        };

        self.captured_bytes = self
            .captured_bytes
            .saturating_sub(before)
            .saturating_add(after);
        if self.captured_bytes > MAX_CAPTURE_BYTES {
            return Err(malformed("captured response items exceeded the size limit"));
        }
        Ok(())
    }

    fn continuation(&self) -> Option<Continuation> {
        let mut ordered: Vec<&CapturedItem> = self.captured.values().collect();
        ordered.sort_by_key(|item| (item.output_index.unwrap_or(u64::MAX), item.seq));

        let mut items = Vec::new();
        for item in ordered {
            if item.status.as_deref() != Some("completed") {
                continue;
            }
            match item.kind {
                ItemKind::Reasoning => {
                    let Some(encrypted_content) = item.encrypted_content.as_deref() else {
                        continue;
                    };
                    let summary = item.summary.clone().unwrap_or_default();
                    let mut object = Map::new();
                    object.insert("type".to_owned(), json!("reasoning"));
                    object.insert("id".to_owned(), Value::String(item.id.clone()));
                    object.insert(
                        "encrypted_content".to_owned(),
                        Value::String(encrypted_content.to_owned()),
                    );
                    object.insert("summary".to_owned(), Value::Array(summary));
                    object.insert("status".to_owned(), json!("completed"));
                    items.push(Value::Object(object));
                }
                ItemKind::Message => {
                    let mut object = Map::new();
                    object.insert("type".to_owned(), json!("message"));
                    object.insert("id".to_owned(), Value::String(item.id.clone()));
                    object.insert("status".to_owned(), json!("completed"));
                    if let Some(phase) = &item.phase {
                        object.insert("phase".to_owned(), Value::String(phase.clone()));
                    }
                    if let Some(text) = &item.text {
                        object.insert("text".to_owned(), Value::String(text.clone()));
                    }
                    items.push(Value::Object(object));
                }
                ItemKind::FunctionCall => {
                    let Some(call_id) = &item.call_id else {
                        continue;
                    };
                    let Some(name) = &item.name else {
                        continue;
                    };
                    let Some(arguments) = &item.arguments else {
                        continue;
                    };
                    let mut object = Map::new();
                    object.insert("type".to_owned(), json!("function_call"));
                    object.insert("id".to_owned(), Value::String(item.id.clone()));
                    object.insert("call_id".to_owned(), Value::String(call_id.clone()));
                    object.insert("name".to_owned(), Value::String(name.clone()));
                    object.insert("arguments".to_owned(), Value::String(arguments.clone()));
                    object.insert("status".to_owned(), json!("completed"));
                    if let Some(namespace) = &item.namespace {
                        object.insert("namespace".to_owned(), Value::String(namespace.clone()));
                    }
                    items.push(Value::Object(object));
                }
            }
        }
        if items.is_empty() {
            return None;
        }
        let mut payload = Map::new();
        payload.insert("v".to_owned(), json!(1));
        payload.insert("items".to_owned(), Value::Array(items));
        Some(Continuation::new(
            crate::PROVIDER_ID,
            self.model.clone(),
            Value::Object(payload),
        ))
    }
}

fn captured_item_bytes(item: &CapturedItem) -> usize {
    let summary_bytes: usize = item
        .summary
        .iter()
        .flatten()
        .map(|part| part.to_string().len())
        .sum();

    item.id.len()
        + item.status.as_ref().map_or(0, String::len)
        + item.encrypted_content.as_ref().map_or(0, String::len)
        + summary_bytes
        + item.phase.as_ref().map_or(0, String::len)
        + item.text.as_ref().map_or(0, String::len)
        + item.call_id.as_ref().map_or(0, String::len)
        + item.name.as_ref().map_or(0, String::len)
        + item.arguments.as_ref().map_or(0, String::len)
        + item.namespace.as_ref().map_or(0, String::len)
}

fn message_content_text(item: &Value) -> Option<String> {
    let parts = item.get("content")?.as_array()?;
    let mut text = String::new();
    let mut saw = false;
    for part in parts {
        let value = match part["type"].as_str() {
            Some("output_text" | "text") => part["text"].as_str(),
            Some("refusal") => part["refusal"].as_str().or_else(|| part["text"].as_str()),
            _ => None,
        };
        if let Some(value) = value {
            saw = true;
            text.push_str(value);
        }
    }
    saw.then_some(text)
}

// Status is optional on a function-call item. Accept its absence only in
// the done and terminal events; explicitly unfinished items never dispatch.
fn completed_item(item: &Value) -> bool {
    item["status"].is_null() || item["status"] == "completed"
}

fn summary_keys(item_id: Option<&str>, output_index: Option<u64>) -> Vec<String> {
    let mut keys = Vec::new();

    if let Some(item_id) = item_id.filter(|id| !id.is_empty()) {
        keys.push(item_id.to_owned());
    }

    if let Some(index) = output_index {
        let fallback = format!("#{index}");

        if !keys.contains(&fallback) {
            keys.push(fallback);
        }
    }

    if keys.is_empty() {
        keys.push("reasoning".to_owned());
    }

    keys
}

fn malformed_arguments() -> ProviderError {
    malformed("function arguments must be a JSON object")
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

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::Assembler;
    use crate::ProviderEvent;

    fn send(assembler: &mut Assembler, event: &Value) -> (Vec<ProviderEvent>, bool) {
        assembler
            .event(&event.to_string())
            .expect("valid response event")
    }

    fn continuation(events: &[ProviderEvent]) -> dx_core::Continuation {
        events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Continuation(continuation) => Some(continuation.clone()),
                _ => None,
            })
            .expect("continuation event")
    }

    #[test]
    fn chatgpt_continuation_done_items_keep_output_order() {
        let mut assembler = Assembler::new("gpt-5-mini");
        let reasoning = json!({
            "type":"reasoning","id":"rs_order","status":"completed",
            "summary":[{"type":"summary_text","text":"plan"}],
            "encrypted_content":"ENC-ORDER"
        });
        let message = json!({
            "type":"message","id":"msg_order","phase":"final_answer","status":"completed",
            "content":[{"type":"output_text","text":"answer","annotations":[]}]
        });
        let call = json!({
            "type":"function_call","id":"fc_order","call_id":"call_order",
            "namespace":"dx","name":"read_file","arguments":"{\"path\":\"a\"}","status":"completed"
        });
        let mut events = Vec::new();

        for event in [
            json!({"type":"response.output_item.done","output_index":0,"item":reasoning}),
            json!({"type":"response.output_item.done","output_index":1,"item":message}),
            json!({"type":"response.output_item.added","output_index":2,"item":call.clone()}),
            json!({"type":"response.output_item.done","output_index":2,"item":call.clone()}),
        ] {
            let (mut batch, done) = send(&mut assembler, &event);

            assert!(!done);
            events.append(&mut batch);
        }

        // The terminal response lists only the function call at index 2, while
        // reasoning and message metadata arrived only from output_item.done.
        let (mut batch, done) = send(
            &mut assembler,
            &json!({"type":"response.completed","response":{"status":"completed","output":[null, null, call]}}),
        );

        assert!(done);
        events.append(&mut batch);

        let continuation = continuation(&events);
        let items = continuation.payload["items"].as_array().unwrap();
        let kinds: Vec<_> = items
            .iter()
            .map(|item| item["type"].as_str().unwrap())
            .collect();

        assert_eq!(kinds, ["reasoning", "message", "function_call"]);
        assert_eq!(items[0]["id"], json!("rs_order"));
        assert_eq!(items[1]["id"], json!("msg_order"));
        assert_eq!(items[2]["id"], json!("fc_order"));
    }

    #[test]
    fn parallel_function_calls_complete_in_output_order_and_stay_in_continuation() {
        let mut assembler = Assembler::new("gpt-5-mini");
        let call = |id: &str, call_id: &str, path: &str| {
            json!({
                "type":"function_call","id":id,"call_id":call_id,
                "namespace":"dx","name":"read_file",
                "arguments":format!("{{\"path\":\"{path}\"}}"),
                "status":"completed"
            })
        };
        let added = |item: &Value| {
            let mut value = item.clone();
            value["arguments"] = json!("");
            value
        };
        let first = call("fc_a", "call_a", "a");
        let second = call("fc_b", "call_b", "b");
        let mut events = Vec::new();

        for event in [
            json!({"type":"response.output_item.added","output_index":0,"item":added(&first)}),
            json!({"type":"response.output_item.added","output_index":1,"item":added(&second)}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_b","delta":"{\"path\":\"b\"}"}),
            json!({"type":"response.function_call_arguments.delta","item_id":"fc_a","delta":"{\"path\":\"a\"}"}),
            // Finish index 1 before index 0: the terminal output order still
            // decides the dispatch order of the parallel calls.
            json!({"type":"response.output_item.done","output_index":1,"item":second}),
            json!({"type":"response.output_item.done","output_index":0,"item":first}),
        ] {
            let (mut batch, done) = send(&mut assembler, &event);

            assert!(!done);
            events.append(&mut batch);
        }

        let (mut batch, done) = send(
            &mut assembler,
            &json!({"type":"response.completed","response":{"status":"completed","output":[first, second]}}),
        );

        assert!(done);
        events.append(&mut batch);

        let calls: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ToolCallComplete(call) => Some(call.id.as_str().to_owned()),
                _ => None,
            })
            .collect();

        assert_eq!(calls, ["call_a".to_owned(), "call_b".to_owned()]);

        let continuation = continuation(&events);
        let ids: Vec<_> = continuation.payload["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["call_id"].as_str().unwrap())
            .collect();

        assert_eq!(ids, ["call_a", "call_b"]);
    }

    #[test]
    fn chatgpt_continuation_terminal_preserves_done_summary() {
        let mut assembler = Assembler::new("gpt-5-mini");
        let done = json!({
            "type":"reasoning","id":"rs_keep","status":"completed",
            "summary":[{"type":"summary_text","text":"plan"}],
            "encrypted_content":"ENC-KEEP"
        });
        let terminal = json!({
            "type":"reasoning","id":"rs_keep","status":"completed",
            "encrypted_content":"ENC-KEEP"
        });
        let mut events = Vec::new();

        let (mut batch, done_flag) = send(
            &mut assembler,
            &json!({"type":"response.output_item.done","output_index":0,"item":done}),
        );

        assert!(!done_flag);
        events.append(&mut batch);

        let (mut batch, done_flag) = send(
            &mut assembler,
            &json!({"type":"response.completed","response":{"status":"completed","output":[terminal]}}),
        );

        assert!(done_flag);
        events.append(&mut batch);

        let continuation = continuation(&events);
        let items = continuation.payload["items"].as_array().unwrap();

        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["id"], json!("rs_keep"));
        assert_eq!(
            items[0]["summary"],
            json!([{"type":"summary_text","text":"plan"}])
        );
    }
    #[test]
    fn completed_message_text_reconciles_with_the_delivered_prefix() {
        let done_message = |text: &str| {
            json!({
                "type":"message","id":"msg_answer","status":"completed",
                "content":[{"type":"output_text","text":text}]
            })
        };
        type Case<'a> = (&'a str, Vec<Value>, Result<Vec<&'a str>, &'a str>);
        let cases: Vec<Case> = vec![
            (
                "completed only in output item done",
                vec![
                    json!({"type":"response.output_item.done","output_index":0,"item":done_message("done answer")}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
                ],
                Ok(vec!["done answer"]),
            ),
            (
                "completed only in terminal output",
                vec![
                    json!({"type":"response.completed","response":{"status":"completed","output":[done_message("terminal answer")]}}),
                ],
                Ok(vec!["terminal answer"]),
            ),
            (
                "partial delta followed by completed text",
                vec![
                    json!({"type":"response.output_text.delta","delta":"Com"}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[done_message("Completed")]}}),
                ],
                Ok(vec!["Com", "pleted"]),
            ),
            (
                "completed item repeated in output item done and terminal",
                vec![
                    json!({"type":"response.output_item.done","output_index":0,"item":done_message("answer")}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[done_message("answer")]}}),
                ],
                Ok(vec!["answer"]),
            ),
            (
                "contradictory completed text is rejected",
                vec![
                    json!({"type":"response.output_text.delta","delta":"Hello"}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[done_message("Held")]}}),
                ],
                Err("completed message text does not match"),
            ),
        ];

        for (name, events, expected) in cases {
            let mut assembler = Assembler::new("gpt-5-mini");
            let mut texts = Vec::new();
            let mut error = None;
            let mut done = false;

            for event in &events {
                match assembler.event(&event.to_string()) {
                    Ok((batch, finished)) => {
                        done = finished;
                        texts.extend(batch.into_iter().filter_map(|event| match event {
                            ProviderEvent::TextDelta(text) => Some(text),
                            _ => None,
                        }));
                    }
                    Err(failure) => {
                        error = Some(failure);
                        break;
                    }
                }
            }

            match expected {
                Ok(expected) => {
                    assert!(error.is_none(), "{name}: unexpected error {error:?}");
                    assert_eq!(texts, expected, "{name}");
                    assert!(done, "{name} did not finish");
                }
                Err(fragment) => {
                    let failure = error.unwrap_or_else(|| panic!("{name}: expected an error"));
                    assert!(failure.to_string().contains(fragment), "{name}: {failure}");
                }
            }
        }
    }

    #[test]
    fn many_small_summary_and_item_events_are_bounded() {
        let mut assembler = Assembler::new("gpt-5-mini");
        let delta = json!({
            "type":"response.reasoning_summary_text.delta",
            "item_id":"rs_big","summary_index":0,"delta":"x".repeat(4096)
        })
        .to_string();
        let mut summary_error = None;

        for _ in 0..1025 {
            if let Err(error) = assembler.event(&delta) {
                summary_error = Some(error);
                break;
            }
        }

        assert!(
            summary_error
                .expect("summary budget")
                .to_string()
                .contains("reasoning summary"),
            "many small summary frames must hit the response budget"
        );

        let mut assembler = Assembler::new("gpt-5-mini");
        let mut item_error = None;

        for index in 0..300 {
            let event = json!({
                "type":"response.output_item.done",
                "output_index":index,
                "item":{"id":format!("rs_{index}"),"type":"reasoning","summary":[]}
            });
            if let Err(error) = assembler.event(&event.to_string()) {
                item_error = Some(error);
                break;
            }
        }

        assert!(
            item_error
                .expect("item budget")
                .to_string()
                .contains("captured response items"),
            "many small captured items must hit the response budget"
        );
    }
}
