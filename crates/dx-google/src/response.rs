//! The streamed `streamGenerateContent` response.
//!
//! Gemini streams SSE frames whose data is one JSON object, not an OpenAI-style
//! delta envelope: `candidates[].content.parts` carries text, thought summaries,
//! generated media, and native `functionCall` parts, and `usageMetadata` is
//! cumulative within the request. The OpenAI assembler cannot read this, so the
//! state machine lives here.
//!
//! Visible text and display-only thought summaries reach the consumer as they
//! arrive. Tool calls do not: they are buffered until the terminal finish reason
//! is known and the connection ended cleanly, so a blocked, truncated, or
//! malformed response can never dispatch one.

use std::collections::HashSet;

use dx_core::error::ProviderFailure;
use dx_core::tool::ToolCall;
use dx_core::usage::Usage;
use dx_core::{FinishReason, ProviderError, ProviderEvent};
use dx_openai::error::status_error;
use dx_openai::summarize;

use crate::state::StateBuilder;

/// Most tool calls one response may buffer.
const MAX_CALLS: usize = 128;

/// Finish reasons that mean the model withheld its output on policy grounds.
const POLICY_REASONS: &[&str] = &[
    "IMAGE_SAFETY",
    "RECITATION",
    "SAFETY",
    "BLOCKLIST",
    "PROHIBITED_CONTENT",
    "SPII",
    "MODEL_ARMOR",
    "IMAGE_PROHIBITED_CONTENT",
    "IMAGE_RECITATION",
    "LANGUAGE",
];

/// Finish reasons that mean the native response itself is unusable.
const MALFORMED_REASONS: &[&str] = &[
    "MALFORMED_FUNCTION_CALL",
    "UNEXPECTED_TOOL_CALL",
    "NO_IMAGE",
    "TOO_MANY_TOOL_CALLS",
    "MISSING_THOUGHT_SIGNATURE",
    "MALFORMED_RESPONSE",
];

/// State of one streamed response while its frames arrive.
pub(crate) struct Assembler {
    model: String,
    seed: u64,
    next_local: u64,
    state: StateBuilder,
    calls: Vec<ToolCall>,
    seen_ids: HashSet<String>,
    usage: Option<Usage>,
    finish: Option<String>,
    terminal: bool,
    /// Whether any visible text reached the consumer.
    saw_text: bool,
}

impl Assembler {
    /// `seed` namespaces a request's locally allocated call ids.
    pub(crate) fn new(model: &str, seed: u64) -> Self {
        Self {
            model: model.to_owned(),
            seed,
            next_local: 0,
            state: StateBuilder::default(),
            calls: Vec::new(),
            seen_ids: HashSet::new(),
            usage: None,
            finish: None,
            terminal: false,
            saw_text: false,
        }
    }

    /// Read one decoded SSE frame's data.
    pub(crate) fn frame(&mut self, data: &str) -> Result<Vec<ProviderEvent>, ProviderError> {
        let chunk: Chunk = serde_json::from_str(data)
            .map_err(|_| malformed("a stream frame is not valid JSON"))?;

        if let Some(error) = chunk.error {
            return Err(api_error(&error));
        }

        if let Some(feedback) = chunk.prompt_feedback
            && let Some(reason) = feedback.block_reason.filter(|reason| !reason.is_empty())
        {
            return Err(blocked(&reason, feedback.block_reason_message.as_deref()));
        }

        if let Some(metadata) = chunk.usage_metadata {
            let next = usage_from(&metadata);
            let mut merged = next;

            if let Some(previous) = &self.usage {
                merged.fill_from(previous);
            }

            self.usage = Some(merged);
        }

        let candidates = chunk.candidates.unwrap_or_default();

        if candidates.len() > 1 {
            return Err(malformed("the response carried more than one candidate"));
        }

        let Some(candidate) = candidates.into_iter().next() else {
            return Ok(Vec::new());
        };

        if candidate.index.is_some_and(|index| index != 0) {
            return Err(malformed("the response addressed a candidate other than 0"));
        }

        let finish = candidate
            .finish_reason
            .filter(|reason| !reason.is_empty() && reason != "FINISH_REASON_UNSPECIFIED");

        if let Some(reason) = &finish {
            self.finish.get_or_insert_with(|| reason.clone());
        }

        let Some(content) = candidate.content else {
            self.terminal |= finish.is_some();

            return Ok(Vec::new());
        };

        let parts = content.parts.unwrap_or_default();

        if !parts.is_empty() && self.terminal {
            return Err(malformed(
                "the response continued after its terminal finish reason",
            ));
        }

        let mut events = Vec::new();

        for part in parts {
            self.part(&part, &mut events)?;
        }

        self.terminal |= finish.is_some();

        Ok(events)
    }

    fn part(
        &mut self,
        part: &serde_json::Value,
        events: &mut Vec<ProviderEvent>,
    ) -> Result<(), ProviderError> {
        let Some(object) = part.as_object() else {
            return Err(malformed("a response part is not an object"));
        };

        let signature = match object.get("thoughtSignature") {
            Some(value) => Some(
                value
                    .as_str()
                    .filter(|signature| !signature.is_empty())
                    .ok_or_else(|| malformed("a thought signature is not a string"))?,
            ),
            None => None,
        };

        if let Some(value) = object.get("text") {
            let text = value
                .as_str()
                .ok_or_else(|| malformed("a text part is not a string"))?;
            let thought = match object.get("thought") {
                Some(value) => value
                    .as_bool()
                    .ok_or_else(|| malformed("a thought marker is not a boolean"))?,
                None => false,
            };

            if thought {
                if let Some(signature) = signature {
                    self.state.push_thought(signature);
                }

                if !text.is_empty() {
                    events.push(ProviderEvent::ReasoningDelta(text.to_owned()));
                }

                return Ok(());
            }

            self.state.push_text(text, signature);

            if !text.is_empty() {
                self.saw_text = true;
                events.push(ProviderEvent::TextDelta(text.to_owned()));
            }

            return Ok(());
        }

        if let Some(value) = object.get("functionCall") {
            return self.function_call(value, signature);
        }

        // Generated media has no place in the normalized transcript this
        // adapter replays, so it is not kept. A function response has no
        // business in a model turn.
        if object.contains_key("functionResponse") {
            return Err(malformed("the model turn carried a function response"));
        }

        Ok(())
    }

    fn function_call(
        &mut self,
        value: &serde_json::Value,
        signature: Option<&str>,
    ) -> Result<(), ProviderError> {
        let call = value
            .as_object()
            .ok_or_else(|| malformed("a function call is not an object"))?;
        let name = call
            .get("name")
            .and_then(serde_json::Value::as_str)
            .filter(|name| !name.is_empty())
            .ok_or_else(|| malformed("a function call has no name"))?
            .to_owned();
        let arguments = match call.get("args") {
            None | Some(serde_json::Value::Null) => serde_json::json!({}),
            Some(value) if value.is_object() => value.clone(),
            Some(_) => {
                return Err(ProviderError::MalformedToolCall {
                    index: self.calls.len() as u32,
                    message: "the function arguments are not a JSON object".to_owned(),
                });
            }
        };

        if self.calls.len() >= MAX_CALLS {
            return Err(malformed("the response carried too many tool calls"));
        }

        let supplied = call
            .get("id")
            .and_then(serde_json::Value::as_str)
            .filter(|id| !id.is_empty());

        // A supplied id is kept unless the same response already used it: two
        // identical ids would replay as two indistinguishable calls.
        let (id, wire) = match supplied {
            Some(id) if !self.seen_ids.contains(id) => (id.to_owned(), true),
            _ => (self.local_id(), false),
        };

        self.seen_ids.insert(id.clone());
        self.state.push_call(&id, wire, signature);
        self.calls.push(ToolCall::new(id, name, arguments));

        Ok(())
    }

    fn local_id(&mut self) -> String {
        loop {
            let id = format!("gcall_{}_{}", self.seed, self.next_local);

            self.next_local += 1;

            if !self.seen_ids.contains(&id) {
                return id;
            }
        }
    }

    /// Validate the finished response and emit what it earned.
    pub(crate) fn close(&mut self) -> Result<Vec<ProviderEvent>, ProviderError> {
        let Some(reason) = self.finish.clone() else {
            return Err(ProviderError::IncompleteStream(
                "the Gemini stream ended before a finish reason; the response is incomplete"
                    .to_owned(),
            ));
        };

        let calls = std::mem::take(&mut self.calls);
        let has_calls = !calls.is_empty();
        let finish = match reason.as_str() {
            "STOP" => {
                if has_calls {
                    FinishReason::ToolCalls
                } else {
                    FinishReason::Stop
                }
            }
            "MAX_TOKENS" | "CONTINUATION" if has_calls => {
                return Err(ProviderError::IncompleteStream(format!(
                    "the model stopped at its output limit ({reason}) while emitting tool calls; \
                     nothing was dispatched"
                )));
            }
            // Continuing the response needs another request, which this adapter
            // never sends: the output is simply shorter than the model wanted.
            "MAX_TOKENS" | "CONTINUATION" => FinishReason::Length,
            other if MALFORMED_REASONS.contains(&other) => {
                return Err(ProviderError::IncompleteStream(format!(
                    "the model stopped with {other}, so its output is unusable; nothing was \
                     dispatched"
                )));
            }
            other if POLICY_REASONS.contains(&other) && !self.saw_text => {
                return Err(blocked(other, None));
            }
            other if has_calls => {
                return Err(ProviderError::IncompleteStream(format!(
                    "the model finished with `{other}` while emitting tool calls; nothing was \
                     dispatched"
                )));
            }
            other => FinishReason::Other(other.to_owned()),
        };

        Ok(self.completed(calls, finish))
    }

    fn completed(&mut self, calls: Vec<ToolCall>, reason: FinishReason) -> Vec<ProviderEvent> {
        let mut events = calls
            .into_iter()
            .map(ProviderEvent::ToolCallComplete)
            .collect::<Vec<_>>();

        if let Some(payload) = self.state.finish() {
            events.push(ProviderEvent::Continuation(dx_core::Continuation::new(
                crate::PROVIDER_ID,
                self.model.as_str(),
                payload,
            )));
        }

        if let Some(usage) = self.usage.clone().filter(|usage| !usage.is_empty()) {
            events.push(ProviderEvent::Usage(usage));
        }

        events.push(ProviderEvent::Finished(reason));
        events
    }
}

fn malformed(message: &str) -> ProviderError {
    ProviderError::MalformedStream(format!("Gemini: {message}"))
}

fn blocked(reason: &str, detail: Option<&str>) -> ProviderError {
    let mut message = format!("Gemini blocked the request ({reason})");

    if let Some(detail) = detail.map(str::trim).filter(|detail| !detail.is_empty()) {
        message.push_str(&format!(": {}", summarize(detail)));
    }

    ProviderError::Other(message).classified(Some(ProviderFailure::PolicyBlocked))
}

fn api_error(error: &ApiError) -> ProviderError {
    let message = error
        .message
        .as_deref()
        .map(str::trim)
        .filter(|message| !message.is_empty())
        .map(summarize)
        .unwrap_or_else(|| "the Gemini API reported an error".to_owned());
    let message = format!("Gemini: {message}");

    match error.code.and_then(|code| u16::try_from(code).ok()) {
        Some(status) if (400..600).contains(&status) => status_error(status, message, None),
        _ => ProviderError::Other(message),
    }
}

fn usage_from(metadata: &UsageMetadata) -> Usage {
    let prompt = metadata.prompt_token_count;
    let tool_use = metadata.tool_use_prompt_token_count;
    let thoughts = metadata.thoughts_token_count;

    Usage {
        // `toolUsePromptTokenCount` is additional billed input, and the cached
        // count is a subset of the prompt, matching dx's usage convention. A
        // frame without the prompt count leaves the input unknown: a partial
        // count is not reported as a total, because it becomes a compaction
        // baseline.
        input_tokens: prompt.map(|prompt| prompt.saturating_add(tool_use.unwrap_or(0))),
        // `candidatesTokenCount` counts visible output only; thoughts are
        // reported separately but billed as output, so the inclusive count is
        // the sum of the two.
        output_tokens: metadata
            .candidates_token_count
            .map(|visible| visible.saturating_add(thoughts.unwrap_or(0))),
        cache_read_tokens: metadata.cached_content_token_count,
        cache_write_tokens: None,
        reasoning_tokens: thoughts,
        cost_usd: None,
        generation_id: None,
    }
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Chunk {
    candidates: Option<Vec<Candidate>>,
    prompt_feedback: Option<PromptFeedback>,
    usage_metadata: Option<UsageMetadata>,
    error: Option<ApiError>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Candidate {
    content: Option<Content>,
    finish_reason: Option<String>,
    index: Option<u64>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Content {
    parts: Option<Vec<serde_json::Value>>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct PromptFeedback {
    block_reason: Option<String>,
    block_reason_message: Option<String>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct UsageMetadata {
    prompt_token_count: Option<u64>,
    tool_use_prompt_token_count: Option<u64>,
    cached_content_token_count: Option<u64>,
    candidates_token_count: Option<u64>,
    thoughts_token_count: Option<u64>,
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct ApiError {
    code: Option<i64>,
    message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::Assembler;

    #[test]
    fn a_response_without_a_finish_reason_is_never_closed() {
        let mut assembler = Assembler::new("gemini-3.5-flash", 0);
        let events = assembler
            .frame(r#"{"candidates":[{"content":{"parts":[{"text":"hi"}]}}]}"#)
            .expect("a text frame");

        assert_eq!(events.len(), 1);

        let error = assembler.close().expect_err("no finish reason");

        assert!(
            error.to_string().contains("before a finish reason"),
            "{error}"
        );
    }

    #[test]
    fn locally_allocated_call_ids_do_not_repeat_inside_one_response() {
        let mut assembler = Assembler::new("gemini-3.5-flash", 7);
        let frame = r#"{"candidates":[{"content":{"parts":[
            {"functionCall":{"name":"read_file","args":{}}},
            {"functionCall":{"name":"read_file","args":{}}},
            {"functionCall":{"name":"read_file","args":{},"id":"gcall_7_0"}}
        ]},"finishReason":"STOP"}]}"#;

        assembler.frame(frame).expect("one call frame");

        let ids = assembler
            .calls
            .iter()
            .map(|call| call.id.as_str().to_owned())
            .collect::<Vec<_>>();

        assert_eq!(ids[0], "gcall_7_0");
        assert_ne!(ids[1], ids[0]);
        // A supplier id that repeats a local allocation would collide, so the
        // local id moves out of the way.
        assert_eq!(ids[2], "gcall_7_2");
    }
}
