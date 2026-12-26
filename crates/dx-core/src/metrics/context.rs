//! Classification of finished request wire bodies into context buckets.
//!
//! The estimators read the model-visible fields of a finished wire body without
//! changing it, retaining its content, or allocating a second serialized body.
//! Text fields contribute their raw (unescaped) UTF-8 byte length rather than
//! their JSON-escaped wire byte length, while JSON schema fields contribute
//! their compact serialized JSON byte length. Structural framing (message
//! roles, part types, call ids, tool wrapper flags, provider control fields
//! such as model, stream, reasoning, and caching keys, and ChatGPT namespace
//! metadata) is omitted from every bucket and is not added to `excluded`.
//! `excluded` counts unsupported media or non-text parts and unrecognized
//! structures, and stays outside the share denominator.

use std::io;

use serde_json::Value;

use super::{ContextBucket, ContextBucketCounts};

/// Marker the agent appends to instructions with the post-compaction summary.
const EARLIER_SUMMARY_MARKER: &str = "[earlier conversation summary]\n";

/// Prefix of a post-compaction summary carried as its own system message.
const PREVIOUS_SUMMARY_PREFIX: &str = "Previous conversation summary:\n";

/// Estimate context buckets for a finished OpenAI chat-completions body.
pub fn openai(body: &Value) -> ContextBucketCounts {
    let mut counts = ContextBucketCounts::default();

    if let Some(messages) = body.get("messages").and_then(Value::as_array) {
        for message in messages {
            add_openai_message(&mut counts, message);
        }
    }

    if let Some(tools) = body.get("tools") {
        add_tools(&mut counts, tools);
    }

    counts
}

/// Estimate context buckets for a finished ChatGPT Responses body.
///
/// The stable system prompt is the leading `developer` input item; a summary
/// marker inside it stays in the separate summary bucket, while top-level
/// `instructions` remains recognized for older bodies.
pub fn chatgpt(body: &Value) -> ContextBucketCounts {
    let mut counts = ContextBucketCounts::default();

    if let Some(instructions) = body.get("instructions").and_then(Value::as_str) {
        add_instruction_text(&mut counts, instructions);
    }

    if let Some(input) = body.get("input").and_then(Value::as_array) {
        for item in input {
            add_chatgpt_item(&mut counts, item);
        }
    }

    if let Some(tools) = body.get("tools") {
        add_tools(&mut counts, tools);
    }

    counts
}

/// A writer that counts serialized bytes without retaining them.
#[derive(Default)]
struct ByteCounter {
    bytes: u64,
}

impl io::Write for ByteCounter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.bytes = self.bytes.saturating_add(buf.len() as u64);

        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Compact JSON byte length of a schema or fallback field.
fn serialized_json_bytes(value: &Value) -> u64 {
    let mut counter = ByteCounter::default();

    // Writing a `Value` into an infallible counter cannot fail.
    let _ = serde_json::to_writer(&mut counter, value);

    counter.bytes
}

fn add_bytes(counts: &mut ContextBucketCounts, bucket: ContextBucket, bytes: usize) {
    counts.add(bucket, bytes as u64);
}

fn add_instruction_text(counts: &mut ContextBucketCounts, text: &str) {
    if text.starts_with(PREVIOUS_SUMMARY_PREFIX) {
        add_bytes(counts, ContextBucket::Summary, text.len());

        return;
    }

    if let Some(index) = text.find(EARLIER_SUMMARY_MARKER) {
        add_bytes(counts, ContextBucket::Instructions, index);
        add_bytes(counts, ContextBucket::Summary, text.len() - index);

        return;
    }

    add_bytes(counts, ContextBucket::Instructions, text.len());
}

fn add_instruction_content(counts: &mut ContextBucketCounts, content: &Value) {
    match content {
        Value::String(text) => add_instruction_text(counts, text),
        Value::Array(parts) => {
            for part in parts {
                if let Some(text) = plain_text_part(part) {
                    add_instruction_text(counts, text);
                } else {
                    add_part(counts, part, ContextBucket::Instructions);
                }
            }
        }
        Value::Null => {}
        other => counts.add(ContextBucket::Other, serialized_json_bytes(other)),
    }
}

fn add_openai_message(counts: &mut ContextBucketCounts, message: &Value) {
    let Some(object) = message.as_object() else {
        counts.add(ContextBucket::Other, serialized_json_bytes(message));

        return;
    };
    let role = object
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match role {
        "system" | "developer" => {
            if let Some(content) = object.get("content") {
                add_instruction_content(counts, content);
            }
        }
        "user" => {
            if let Some(content) = object.get("content") {
                add_content(counts, content, ContextBucket::Conversation);
            }
        }
        "assistant" => {
            if let Some(content) = object.get("content") {
                add_content(counts, content, ContextBucket::Conversation);
            }

            if let Some(calls) = object.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    add_tool_call(counts, call);
                }
            }

            if let Some(call) = object
                .get("function_call")
                .filter(|value| value.is_object())
            {
                add_tool_call(counts, call);
            }
        }
        "tool" => {
            if let Some(content) = object.get("content") {
                add_content(counts, content, ContextBucket::ToolResults);
            }
        }
        _ => {
            if let Some(content) = object.get("content") {
                add_content(counts, content, ContextBucket::Other);
            }
        }
    }
}

fn add_chatgpt_item(counts: &mut ContextBucketCounts, item: &Value) {
    let Some(object) = item.as_object() else {
        counts.add(ContextBucket::Other, serialized_json_bytes(item));

        return;
    };

    if let Some(kind) = object.get("type").and_then(Value::as_str) {
        match kind {
            "function_call" => {
                add_tool_call(counts, item);

                return;
            }
            "function_call_output" => {
                if let Some(output) = object.get("output") {
                    add_content(counts, output, ContextBucket::ToolResults);
                }

                return;
            }
            _ => {}
        }
    }

    if let Some(role) = object.get("role").and_then(Value::as_str) {
        match role {
            "system" | "developer" => {
                if let Some(content) = object.get("content") {
                    add_instruction_content(counts, content);
                }
            }
            "user" | "assistant" => {
                if let Some(content) = object.get("content") {
                    add_content(counts, content, ContextBucket::Conversation);
                }
            }
            _ => {
                if let Some(content) = object.get("content") {
                    add_content(counts, content, ContextBucket::Other);
                }
            }
        }

        return;
    }

    if let Some(text) = object.get("text").and_then(Value::as_str) {
        add_bytes(counts, ContextBucket::Other, text.len());
    } else {
        counts.add(ContextBucket::Excluded, serialized_json_bytes(item));
    }
}

fn plain_text_part(part: &Value) -> Option<&str> {
    let object = part.as_object()?;
    let kind = object.get("type").and_then(Value::as_str)?;

    match kind {
        "text" | "input_text" | "output_text" => object.get("text").and_then(Value::as_str),
        _ => None,
    }
}

fn add_content(counts: &mut ContextBucketCounts, content: &Value, bucket: ContextBucket) {
    match content {
        Value::String(text) => add_bytes(counts, bucket, text.len()),
        Value::Array(parts) => {
            for part in parts {
                add_part(counts, part, bucket);
            }
        }
        Value::Null => {}
        other => counts.add(ContextBucket::Other, serialized_json_bytes(other)),
    }
}

fn add_part(counts: &mut ContextBucketCounts, part: &Value, bucket: ContextBucket) {
    if let Some(text) = plain_text_part(part) {
        add_bytes(counts, bucket, text.len());

        return;
    }

    let Some(object) = part.as_object() else {
        if let Some(text) = part.as_str() {
            add_bytes(counts, bucket, text.len());
        } else {
            counts.add(ContextBucket::Excluded, serialized_json_bytes(part));
        }

        return;
    };

    match object
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
    {
        "image_url" | "input_image" => {
            let url = object.get("image_url").and_then(|image| {
                image
                    .as_str()
                    .or_else(|| image.get("url").and_then(Value::as_str))
            });

            match url {
                Some(url) => add_bytes(counts, ContextBucket::Excluded, url.len()),
                None => counts.add(ContextBucket::Excluded, serialized_json_bytes(part)),
            }
        }
        _ => {
            if let Some(text) = object.get("text").and_then(Value::as_str) {
                add_bytes(counts, ContextBucket::Other, text.len());
            } else {
                counts.add(ContextBucket::Excluded, serialized_json_bytes(part));
            }
        }
    }
}

fn add_tools(counts: &mut ContextBucketCounts, tools: &Value) {
    let Some(items) = tools.as_array() else {
        return;
    };

    for tool in items {
        add_tool(counts, tool);
    }
}

fn add_tool(counts: &mut ContextBucketCounts, tool: &Value) {
    let Some(object) = tool.as_object() else {
        counts.add(ContextBucket::Excluded, serialized_json_bytes(tool));

        return;
    };

    if let Some(nested) = object.get("tools").and_then(Value::as_array) {
        for tool in nested {
            add_tool(counts, tool);
        }

        return;
    }

    let definition = object
        .get("function")
        .and_then(Value::as_object)
        .unwrap_or(object);
    let mut counted = false;

    if let Some(name) = definition.get("name").and_then(Value::as_str) {
        add_bytes(counts, ContextBucket::ToolDefinitions, name.len());
        counted = true;
    }

    if let Some(description) = definition.get("description").and_then(Value::as_str) {
        add_bytes(counts, ContextBucket::ToolDefinitions, description.len());
        counted = true;
    }

    if let Some(parameters) = definition.get("parameters") {
        counts.add(
            ContextBucket::ToolDefinitions,
            serialized_json_bytes(parameters),
        );
        counted = true;
    }

    if !counted {
        counts.add(ContextBucket::Excluded, serialized_json_bytes(tool));
    }
}

fn add_tool_call(counts: &mut ContextBucketCounts, call: &Value) {
    let Some(object) = call.as_object() else {
        counts.add(ContextBucket::Excluded, serialized_json_bytes(call));

        return;
    };

    let function = object
        .get("function")
        .and_then(Value::as_object)
        .unwrap_or(object);
    let mut counted = false;

    if let Some(name) = function.get("name").and_then(Value::as_str) {
        add_bytes(counts, ContextBucket::ToolCalls, name.len());
        counted = true;
    }

    if let Some(arguments) = function.get("arguments") {
        match arguments {
            Value::String(arguments) => {
                add_bytes(counts, ContextBucket::ToolCalls, arguments.len());
            }
            other => counts.add(ContextBucket::ToolCalls, serialized_json_bytes(other)),
        }
        counted = true;
    }

    if !counted {
        counts.add(ContextBucket::Excluded, serialized_json_bytes(call));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{chatgpt, openai, serialized_json_bytes};
    use crate::metrics::{ContextBucket, ContextBucketCounts};

    #[test]
    fn metrics_context_empty_bodies_have_no_known_shares() {
        for counts in [openai(&json!({})), chatgpt(&json!({}))] {
            assert_eq!(counts, ContextBucketCounts::default());

            let estimate = counts.estimate(0, 0);

            assert_eq!(estimate.covered_requests, 0);
            assert_eq!(estimate.eligible_requests, 0);
            assert!(
                estimate.shares.iter().all(|share| share.percent.is_none()),
                "{estimate:?}"
            );
        }
    }

    #[test]
    fn metrics_context_unknown_roles_and_media_stay_separate() {
        let audio = json!({ "type": "audio", "data": "AAAA" });
        let openai_counts = openai(&json!({
            "messages": [
                { "role": "audit", "content": "unknown text" },
                { "role": "user", "content": [audio.clone(), { "type": "text", "text": "hello" }] }
            ]
        }));

        assert_eq!(openai_counts.other, "unknown text".len() as u64);
        assert_eq!(openai_counts.conversation, "hello".len() as u64);
        assert_eq!(openai_counts.excluded, serialized_json_bytes(&audio));

        let image_url = "data:image/png;base64,AAAA";
        let chatgpt_counts = chatgpt(&json!({
            "input": [
                { "type": "mystery", "text": "unexpected" },
                { "role": "user", "content": [{ "type": "input_image", "image_url": image_url }] }
            ]
        }));

        assert_eq!(chatgpt_counts.other, "unexpected".len() as u64);
        assert_eq!(chatgpt_counts.excluded, image_url.len() as u64);
        assert_eq!(chatgpt_counts.conversation, 0);
    }

    #[test]
    fn metrics_context_json_bytes_match_compact_serialization() {
        for value in [
            json!(null),
            json!(true),
            json!(42),
            json!(-1.5),
            json!("plain"),
            json!("quote \" slash \\ newline \n tab \t control \u{0001}"),
            json!("héllo 世界"),
            json!([1, "two", { "three": [true, null] }]),
            json!({ "type": "object", "properties": { "path": { "type": "string" } } }),
        ] {
            assert_eq!(
                serialized_json_bytes(&value),
                serde_json::to_string(&value).unwrap().len() as u64,
                "{value}"
            );
        }
    }

    #[test]
    fn metrics_context_summary_suffix_and_message_are_summary() {
        let body = json!({
            "instructions": "base\n\n[earlier conversation summary]\nremembered",
            "input": [
                { "role": "developer", "content": "Previous conversation summary:\nolder" },
                { "role": "user", "content": [{ "type": "input_text", "text": "next" }] }
            ]
        });
        let counts = chatgpt(&body);

        assert_eq!(counts.instructions, "base\n\n".len() as u64);
        assert_eq!(
            counts.summary,
            "[earlier conversation summary]\nremembered".len() as u64
                + "Previous conversation summary:\nolder".len() as u64
        );
        assert_eq!(counts.conversation, "next".len() as u64);
        assert_eq!(counts.get(ContextBucket::Other), 0);
    }
    #[test]
    fn metrics_context_leading_developer_prompt_counts_as_instructions() {
        let system = "base prompt\n\n[earlier conversation summary]\nremembered";
        let counts = chatgpt(&json!({
            "input": [
                {"role": "developer", "content": system},
                {"role": "user", "content": [{"type": "input_text", "text": "next"}]},
                {"type": "function_call", "name": "read_file", "arguments": "{\"path\":\"a\"}"},
                {"type": "function_call_output", "output": "file body"},
                {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "answer"}]}
            ]
        }));

        assert_eq!(counts.instructions, "base prompt\n\n".len() as u64);
        assert_eq!(
            counts.summary,
            "[earlier conversation summary]\nremembered".len() as u64
        );
        assert_eq!(counts.conversation, ("next".len() + "answer".len()) as u64);
        assert_eq!(
            counts.tool_calls,
            ("read_file".len() + "{\"path\":\"a\"}".len()) as u64
        );
        assert_eq!(counts.tool_results, "file body".len() as u64);
        assert_eq!(counts.get(ContextBucket::Other), 0);
    }
}
