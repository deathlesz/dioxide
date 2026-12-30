//! Reconstruction of complete provider events from OpenRouter stream chunks.

use std::collections::{BTreeMap, BTreeSet};

use dx_core::ids::{CallId, GenerationId};
use dx_core::metrics::ChargeSource;
use dx_core::provider::{FinishReason, ProviderEvent};
use dx_core::tool::ToolCall;
use dx_core::usage::{Decimal, Usage};
use serde::Deserialize;

use crate::sse::{MAX_SSE_FRAME_BYTES, SseEvent};
use crate::wire::WireHooks;

/// Marker OpenRouter sends as the final data frame.
const DONE_MARKER: &str = "[DONE]";

/// Most tool calls one response may open.
///
/// Individual frames are already bounded, but a stream can keep opening calls
/// for as long as the provider keeps sending. The Responses assembler uses the
/// same cap, so both dialects refuse a response that could not be a real batch.
pub const MAX_TOOL_CALLS: usize = 128;

/// Most bytes one response may accumulate across every call's id, name, and
/// arguments.
///
/// Parity with the per-frame bound: a fragment that is legal on its own can
/// still add up to an unbounded buffer when the stream never ends, and a batch
/// larger than one frame would be refused by the decoder anyway.
pub const MAX_TOOL_CALL_BYTES: usize = MAX_SSE_FRAME_BYTES;

/// Source of the fallback call id, unique for the whole process.
///
/// OpenRouter restarts the fragment `index` at zero for every response, so a
/// synthesized `call_{index}` named a fresh call `call_0` again on the next step
/// of the same turn. The agent loop keeps results per id and refuses a repeat,
/// so the second real call was reported as a replay of the first and never ran.
static NEXT_SYNTHESIZED_CALL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Accumulates streamed chunks into validated provider events.
///
/// Tool calls are reconstructed per `index` because OpenRouter fragments the
/// id, name, and JSON arguments across frames.
#[derive(Debug, Default)]
pub struct Assembler {
    /// What the provider's own envelopes add to the shared parsing.
    hooks: WireHooks,
    /// The request's bearer credential, scrubbed from any provider text that
    /// becomes a user-facing message.
    secret: Option<dx_core::Secret>,
    calls: BTreeMap<u32, PartialCall>,
    /// Indices whose call was opened by a fragment without an index. An
    /// indexed fragment that later names one contradicts the attribution that
    /// opened it, so the stream is refused instead of merging two calls.
    opened_without_index: BTreeSet<u32>,
    finish: Option<FinishReason>,
    finished: bool,
    done: bool,
    /// Bytes held in `calls`, so one response cannot assemble without bound.
    assembled_bytes: usize,
    /// The reason this assembler refused the stream, kept so no later frame can
    /// dispatch calls that were assembled before the violation.
    rejected: Option<String>,
    /// Route and model identity for provider-required reasoning replay.
    replay_provider: Option<String>,
    replay_model: Option<String>,
    /// Reasoning streamed by the current response, kept for replay.
    reasoning: String,
}

#[derive(Debug, Default)]
struct PartialCall {
    id: String,
    name: String,
    arguments: String,
}

impl Assembler {
    /// An assembler for a provider whose envelopes add nothing to the shared
    /// parsing.
    pub fn new() -> Self {
        Self::default()
    }

    /// An assembler that also reads the provider's own envelope fields.
    pub fn with_hooks(hooks: WireHooks) -> Self {
        Self {
            hooks,
            ..Self::default()
        }
    }

    /// An assembler that reads the provider's envelopes and scrubs the
    /// request's bearer credential from any in-band provider error text.
    pub fn with_hooks_and_secret(hooks: WireHooks, secret: &dx_core::Secret) -> Self {
        Self {
            hooks,
            secret: Some(secret.clone()),
            ..Self::default()
        }
    }

    /// Attach the route and model that produced a response so its streamed
    /// reasoning can be returned as continuation state for tool-call replay.
    pub fn with_reasoning_replay(mut self, provider: &str, model: &str) -> Self {
        self.replay_provider = Some(provider.to_owned());
        self.replay_model = Some(model.to_owned());

        self
    }

    pub fn is_done(&self) -> bool {
        self.done
    }

    pub fn is_finished(&self) -> bool {
        self.finished
    }

    /// Interpret one SSE frame.
    pub fn on_sse(&mut self, sse: &SseEvent) -> Result<Vec<ProviderEvent>, dx_core::ProviderError> {
        if let Some(reason) = &self.rejected {
            return Err(dx_core::ProviderError::MalformedStream(reason.clone()));
        }

        if sse.data.trim() == DONE_MARKER {
            self.done = true;

            return self.flush();
        }

        let chunk: Chunk = serde_json::from_str(&sse.data).map_err(|error| {
            dx_core::ProviderError::MalformedStream(format!(
                "invalid chunk JSON at line {} column {}",
                error.line(),
                error.column()
            ))
        })?;

        if let Some(error) = chunk.error {
            let payload = serde_json::json!({
                "code": error.code,
                "metadata": error.metadata,
                "type": error.kind,
            });
            let status = error.status();
            let message = error
                .message
                .unwrap_or_else(|| "provider reported an unspecified error".to_owned());

            return Err(crate::error::in_band_error_with_secret(
                status,
                &payload,
                message,
                self.hooks,
                self.secret.as_ref(),
            ));
        }

        let mut events = Vec::new();

        if chunk.choices.len() > 1 {
            return Err(self.reject(format!(
                "the response contained {} completion choices; only one is supported",
                chunk.choices.len()
            )));
        }

        if let Some(index) = chunk
            .choices
            .first()
            .and_then(|choice| choice.index)
            .filter(|index| *index != 0)
        {
            return Err(self.reject(format!(
                "the response used completion choice index {index}; only index 0 is supported"
            )));
        }

        for choice in chunk.choices {
            let Choice {
                delta:
                    Delta {
                        content,
                        reasoning,
                        reasoning_content,
                        tool_calls,
                    },
                finish_reason,
                ..
            } = choice;

            // Reasoning is display-only. Emit it before content so a frontend
            // can keep the association even when both arrive in one frame.
            for reasoning in [reasoning, reasoning_content].into_iter().flatten() {
                if !reasoning.is_empty() {
                    if self.replay_provider.is_some() && self.replay_model.is_some() {
                        self.reasoning.push_str(&reasoning);
                    }

                    events.push(ProviderEvent::ReasoningDelta(reasoning));
                }
            }

            let content = content.map(ContentPayload::into_text).unwrap_or_default();

            if !content.is_empty() {
                events.push(ProviderEvent::TextDelta(content));
            }

            for fragment in tool_calls {
                let indexed = fragment.index.is_some();
                let index = match self.attribute(&fragment) {
                    Ok(index) => index,
                    Err(reason) => return Err(self.reject(reason)),
                };

                if indexed && self.opened_without_index.contains(&index) {
                    return Err(self.reject(format!(
                        "an indexed tool-call fragment collided with a call opened without an index at {index}"
                    )));
                }

                let opens_call = !self.calls.contains_key(&index);

                if opens_call && self.calls.len() >= MAX_TOOL_CALLS {
                    return Err(self.reject(format!(
                        "the response opened more than {MAX_TOOL_CALLS} tool calls"
                    )));
                }

                // A provider that omits `index` often repeats the whole id on
                // every fragment, and that copy is dropped below. Only the
                // bytes actually kept are held, so only they are charged
                // against the cap.
                let repeats_stored_id = !indexed
                    && fragment
                        .id
                        .as_deref()
                        .is_some_and(|id| self.calls.get(&index).is_some_and(|call| call.id == id));

                let id_bytes = if repeats_stored_id {
                    0
                } else {
                    fragment.id.as_ref().map_or(0, String::len)
                };

                let added = id_bytes
                    + fragment.function.as_ref().map_or(0, |function| {
                        function.name.as_ref().map_or(0, String::len)
                            + function.arguments.as_ref().map_or(0, String::len)
                    });

                if self.assembled_bytes + added > MAX_TOOL_CALL_BYTES {
                    return Err(self.reject(format!(
                        "assembled tool-call data exceeded {MAX_TOOL_CALL_BYTES} bytes"
                    )));
                }
                self.assembled_bytes += added;

                if opens_call && !indexed {
                    self.opened_without_index.insert(index);
                }

                let call = self.calls.entry(index).or_default();

                if let Some(id) = fragment.id {
                    // Providers that omit `index` often repeat the full id on
                    // every fragment; appending it again would corrupt the id
                    // that already identifies this call.
                    if !repeats_stored_id {
                        call.id.push_str(&id);
                    }
                }

                if let Some(function) = fragment.function {
                    if let Some(name) = function.name {
                        call.name.push_str(&name);
                    }

                    if let Some(arguments) = function.arguments {
                        call.arguments.push_str(&arguments);
                    }
                }
            }

            if let Some(reason) = finish_reason {
                self.finish = Some(map_finish_reason(&reason));
                events.extend(self.flush()?);
            }
        }

        if let Some(usage) = chunk.usage {
            let usage = usage.into_usage(self.hooks)?;

            if !usage.is_empty() {
                events.push(ProviderEvent::Usage(usage));
            }
        }

        Ok(events)
    }

    /// The call index a fragment belongs to.
    ///
    /// Indexed fragments name their call directly. An unindexed fragment is
    /// attributed only when the response makes it unambiguous: a known id
    /// continues its call, an id seen for the first time opens the next free
    /// call, and a fragment with neither continues the only open call. One
    /// that could extend more than one open call is refused rather than merged
    /// into a guessed call that would then be dispatched.
    ///
    /// An id must arrive whole when the provider omits the index: a provider
    /// that streams one id in pieces is read as opening a call per piece, so
    /// the pieces cannot be matched back into one id and the response is
    /// refused for the call that ends up without a function name. Joining the
    /// pieces would decide which call they belong to, which is the guess this
    /// attribution exists to avoid.
    ///
    /// A provider that splits an id and still sends complete function data with
    /// every piece is read as separate calls whose ids are the pieces: each
    /// name and its arguments stay with the call that carried them. Such a
    /// provider must send whole ids, or an index.
    fn attribute(&self, fragment: &ToolCallDelta) -> Result<u32, String> {
        if let Some(index) = fragment.index {
            return Ok(index);
        }

        // A blank id is not an identity: `complete` synthesizes one for a call
        // that finishes without an id, so it is absent here as well.
        let id = fragment.id.as_deref().filter(|id| !id.trim().is_empty());

        if let Some(id) = id {
            if let Some((&index, _)) = self.calls.iter().find(|(_, call)| call.id == id) {
                return Ok(index);
            }

            return match self.calls.keys().next_back() {
                None => Ok(0),
                Some(&largest) => largest.checked_add(1).ok_or_else(|| {
                    format!(
                        "the response used tool-call index {largest}, leaving no index for another call"
                    )
                }),
            };
        }

        match self.calls.first_key_value() {
            None => Ok(0),
            Some((&index, _)) if self.calls.len() == 1 => Ok(index),
            _ => Err(format!(
                "a tool-call fragment without an index or id cannot be attributed to one of {} open calls",
                self.calls.len()
            )),
        }
    }

    /// Finish the stream. Errors when the provider stopped without completing.
    pub fn finish(&mut self) -> Result<Vec<ProviderEvent>, dx_core::ProviderError> {
        if let Some(reason) = &self.rejected {
            return Err(dx_core::ProviderError::MalformedStream(reason.clone()));
        }

        if !self.done && !self.finished && self.finish.is_none() {
            return Err(dx_core::ProviderError::IncompleteStream(
                "the response ended before a finish reason or [DONE]".to_owned(),
            ));
        }

        self.flush()
    }

    /// Refuse the rest of the stream and forget what was assembled.
    ///
    /// A rejected response must never reach dispatch, not even through a finish
    /// frame that arrives afterwards.
    fn reject(&mut self, reason: String) -> dx_core::ProviderError {
        self.calls.clear();
        self.opened_without_index.clear();
        self.assembled_bytes = 0;
        self.reasoning.clear();
        self.rejected = Some(reason.clone());

        dx_core::ProviderError::MalformedStream(reason)
    }

    /// Emit every accumulated tool call followed by the finish marker, once.
    ///
    /// A tool-call batch is delivered only when the provider explicitly says it
    /// finished to call tools. Anything else is an incomplete or contradictory
    /// response and must not reach dispatch.
    fn flush(&mut self) -> Result<Vec<ProviderEvent>, dx_core::ProviderError> {
        if self.finished {
            return Ok(Vec::new());
        }

        let calls = std::mem::take(&mut self.calls);
        self.opened_without_index.clear();
        self.assembled_bytes = 0;

        match (&self.finish, calls.is_empty()) {
            (Some(FinishReason::ToolCalls), false) => {}
            (Some(FinishReason::ToolCalls), true) => {
                return Err(dx_core::ProviderError::MalformedStream(
                    "the provider finished with tool_calls but sent no tool calls".to_owned(),
                ));
            }
            (Some(_), true) => {}
            (Some(_), false) => {
                return Err(dx_core::ProviderError::MalformedStream(
                    "the provider ended a tool-call batch with a non-tool finish reason".to_owned(),
                ));
            }
            (None, true) => {}
            (None, false) => {
                return Err(dx_core::ProviderError::MalformedStream(
                    "tool calls arrived without a tool_calls finish reason".to_owned(),
                ));
            }
        }

        let mut events = Vec::new();
        let had_calls = !calls.is_empty();

        for (index, partial) in calls {
            let call = match complete(index, partial) {
                Ok(call) => call,
                Err(error) => {
                    self.finished = true;

                    return Err(error);
                }
            };

            events.push(ProviderEvent::ToolCallComplete(call));
        }

        if had_calls
            && let (Some(provider), Some(model)) = (&self.replay_provider, &self.replay_model)
            && !self.reasoning.is_empty()
        {
            events.push(ProviderEvent::Continuation(dx_core::Continuation::new(
                provider.clone(),
                model.clone(),
                serde_json::json!({ "reasoning_content": std::mem::take(&mut self.reasoning) }),
            )));
        }

        if self.finish.is_some() || self.done {
            self.finished = true;

            events.push(ProviderEvent::Finished(
                self.finish.clone().unwrap_or(FinishReason::Stop),
            ));
        }

        Ok(events)
    }
}

fn complete(index: u32, partial: PartialCall) -> Result<ToolCall, dx_core::ProviderError> {
    if partial.name.trim().is_empty() {
        return Err(dx_core::ProviderError::MalformedToolCall {
            index,
            message: "the call has no function name".to_owned(),
        });
    }

    let raw_arguments = if partial.arguments.trim().is_empty() {
        "{}"
    } else {
        partial.arguments.as_str()
    };

    let arguments: serde_json::Value = serde_json::from_str(raw_arguments).map_err(|error| {
        dx_core::ProviderError::MalformedToolCall {
            index,
            message: format!("arguments are not valid JSON: {error}"),
        }
    })?;

    if !arguments.is_object() {
        return Err(dx_core::ProviderError::MalformedToolCall {
            index,
            message: "arguments must be a JSON object".to_owned(),
        });
    }

    let id = if partial.id.trim().is_empty() {
        format!(
            "call_{index}_{}",
            NEXT_SYNTHESIZED_CALL.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        )
    } else {
        partial.id
    };

    Ok(ToolCall {
        id: CallId::from(id),
        name: partial.name,
        arguments,
    })
}

fn map_finish_reason(reason: &str) -> FinishReason {
    match reason {
        "stop" => FinishReason::Stop,
        "length" => FinishReason::Length,
        "tool_calls" | "function_call" => FinishReason::ToolCalls,
        other => FinishReason::Other(other.to_owned()),
    }
}

#[derive(Debug, Deserialize)]
struct Chunk {
    #[serde(default, deserialize_with = "null_as_empty")]
    choices: Vec<Choice>,
    #[serde(default)]
    usage: Option<UsagePayload>,
    #[serde(default)]
    error: Option<ApiError>,
}

#[derive(Debug, Deserialize)]
struct ApiError {
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    code: Option<serde_json::Value>,
    #[serde(default)]
    metadata: serde_json::Value,
    #[serde(default, rename = "type")]
    kind: Option<String>,
}

impl ApiError {
    /// The HTTP status an in-band error frame reports, if it reports one.
    fn status(&self) -> Option<u16> {
        let status = match self.code.as_ref()? {
            serde_json::Value::Number(number) => number.as_u64()?,
            serde_json::Value::String(text) => text.trim().parse().ok()?,
            _ => return None,
        };

        u16::try_from(status)
            .ok()
            .filter(|status| (100..=599).contains(status))
    }
}

#[derive(Debug, Default, Deserialize)]
struct Choice {
    #[serde(default)]
    index: Option<u32>,
    #[serde(default)]
    delta: Delta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Delta {
    #[serde(default)]
    content: Option<ContentPayload>,
    #[serde(default)]
    reasoning: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default, deserialize_with = "null_as_empty")]
    tool_calls: Vec<ToolCallDelta>,
}

/// Read an array that a route may also send as `null`.
///
/// OpenAI-compatible routes spell "no items" both ways (OpenCode Go sends
/// `"tool_calls": null`), and `#[serde(default)]` only covers the missing key.
fn null_as_empty<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Option::<Vec<T>>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum ContentPayload {
    Text(String),
    Parts(Vec<ContentPart>),
}

impl ContentPayload {
    fn into_text(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Parts(parts) => {
                let mut text = String::new();

                for part in parts {
                    if let Some(part) = part.text {
                        text.push_str(&part);
                    }
                }

                text
            }
        }
    }
}

#[derive(Debug, Deserialize)]
struct ContentPart {
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ToolCallDelta {
    #[serde(default)]
    index: Option<u32>,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    function: Option<FunctionDelta>,
}

#[derive(Debug, Default, Deserialize)]
struct FunctionDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct UsagePayload {
    #[serde(default)]
    prompt_tokens: Option<u64>,
    #[serde(default)]
    completion_tokens: Option<u64>,
    #[serde(default)]
    cache_read_tokens: Option<u64>,
    #[serde(default)]
    cache_write_tokens: Option<u64>,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u64>,
    #[serde(default)]
    cached_tokens: Option<u64>,
    #[serde(default)]
    prompt_tokens_details: Option<PromptTokensDetails>,
    #[serde(default)]
    completion_tokens_details: Option<CompletionTokensDetails>,
    #[serde(default)]
    cost: Option<serde_json::Number>,
    #[serde(default)]
    total_cost: Option<serde_json::Number>,
    #[serde(default)]
    generation_id: Option<String>,
    /// Everything this provider reports outside the standard object, left for
    /// its own usage hook to read.
    #[serde(flatten)]
    extra: serde_json::Map<String, serde_json::Value>,
}

impl UsagePayload {
    /// Read the standard fields, then let the provider fill in what only its own
    /// block reports. A known token count is never overwritten, so a provider
    /// that sends both spellings cannot be double-counted; a provider charge
    /// replaces only an absent or zero standard cost, never a non-zero one.
    fn into_usage(self, hooks: WireHooks) -> Result<Usage, dx_core::ProviderError> {
        let standard_cost = self.cost.or(self.total_cost);
        let has_standard_cost = standard_cost.is_some();
        let mut usage = Usage {
            input_tokens: self.prompt_tokens,
            output_tokens: self.completion_tokens,
            cache_read_tokens: self
                .cache_read_tokens
                .or_else(|| {
                    self.prompt_tokens_details
                        .as_ref()
                        .and_then(|details| details.cached_tokens)
                })
                .or(self.prompt_cache_hit_tokens)
                .or(self.cached_tokens),
            cache_write_tokens: self.cache_write_tokens.or_else(|| {
                self.prompt_tokens_details
                    .as_ref()
                    .and_then(|details| details.cache_write_tokens)
            }),
            reasoning_tokens: self
                .completion_tokens_details
                .and_then(|details| details.reasoning_tokens),
            cost_usd: standard_cost.map(|cost| cost.to_string()),
            charge_source: has_standard_cost.then_some(ChargeSource::ReportedUsd),
            generation_id: self.generation_id.map(GenerationId::from),
        };

        if let Some(provider_usage) = hooks.usage
            && let Some(reported) = provider_usage(&self.extra)?
        {
            // A route that bills a subscription sends the standard `cost` field
            // spelled zero and reports the money that moved only in its own
            // block, so a zero here says "not this field" rather than "free".
            // A real pay-as-you-go charge still wins.
            if reported.cost_usd.is_some()
                && usage.cost_usd.as_deref().is_none_or(carries_no_charge)
            {
                usage.cost_usd.clone_from(&reported.cost_usd);
                usage.charge_source = Some(
                    reported
                        .charge_source
                        .unwrap_or(ChargeSource::LegacyUnknown),
                );
            }

            usage.fill_from(&reported);
        }

        Ok(usage)
    }
}

/// Whether a standard `cost` field carries no charge: an amount of zero, or a
/// spelling this build cannot read, which is no more a charge than zero is.
fn carries_no_charge(cost: &str) -> bool {
    Decimal::parse(cost).is_none_or(|cost| cost.is_zero())
}

#[derive(Debug, Deserialize)]
struct PromptTokensDetails {
    #[serde(default)]
    cached_tokens: Option<u64>,
    #[serde(default)]
    cache_write_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CompletionTokensDetails {
    #[serde(default)]
    reasoning_tokens: Option<u64>,
}

#[cfg(test)]
mod tests {
    use dx_core::error::ProviderError;
    use dx_core::provider::ProviderEvent;
    use dx_core::usage::{Decimal, Usage};

    use dx_core::metrics::ChargeSource;

    use super::{Assembler, UsagePayload};
    use crate::sse::SseEvent;
    use crate::wire::WireHooks;

    fn event(data: serde_json::Value) -> SseEvent {
        SseEvent {
            event: None,
            data: data.to_string(),
        }
    }

    fn call_frame(with_id: bool, name: &str) -> SseEvent {
        let mut call = serde_json::json!({
            "index": 0,
            "function": { "name": name, "arguments": "{}" }
        });

        if with_id {
            call["id"] = serde_json::json!("call_given");
        }

        event(serde_json::json!({
            "choices": [{ "index": 0, "delta": { "tool_calls": [call] } }]
        }))
    }

    #[test]
    fn alternative_choices_are_rejected_before_combining_text_or_dispatching_calls() {
        use serde_json::json;

        let alternatives = event(json!({"choices":[
            {"delta":{"content":"one"}}, {"delta":{"content":"two"}}
        ]}));
        assert!(Assembler::new().on_sse(&alternatives).is_err());

        let mut across_frames = Assembler::new();
        assert_eq!(
            across_frames
                .on_sse(&event(
                    json!({"choices":[{"index":0,"delta":{"content":"one"}}]})
                ))
                .unwrap(),
            vec![ProviderEvent::TextDelta("one".to_owned())]
        );
        assert!(
            across_frames
                .on_sse(&event(
                    json!({"choices":[{"index":1,"delta":{"content":"two"}}]})
                ))
                .is_err()
        );
        assert!(across_frames.on_sse(&finish_frame()).is_err());

        let mut assembler = Assembler::new();
        assembler.on_sse(&call_frame(true, "first")).unwrap();
        let alternative = event(json!({"choices":[{"index":1,"delta":{"tool_calls":[
            {"index":0,"function":{"arguments":"{}"}}
        ]}}]}));
        assert!(assembler.on_sse(&alternative).is_err());
        assert!(assembler.on_sse(&finish_frame()).is_err());
    }

    #[test]
    fn missing_choice_index_and_usage_only_frames_stay_accepted() {
        use serde_json::json;

        let missing_index = event(json!({"choices":[{"delta":{"content":"ok"}}]}));
        assert_eq!(
            Assembler::new().on_sse(&missing_index).unwrap(),
            vec![ProviderEvent::TextDelta("ok".to_owned())]
        );

        let usage_only = event(json!({"choices":[],"usage":{"prompt_tokens":3}}));
        let events = Assembler::new().on_sse(&usage_only).unwrap();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProviderEvent::Usage(_))),
            "a usage-only frame stays accepted: {events:?}"
        );
    }

    #[test]
    fn openai_reasoning_trace_assembler_preserves_deltas() {
        let collect = |frames: Vec<serde_json::Value>| -> Vec<ProviderEvent> {
            let mut assembler = Assembler::new();
            let mut events = Vec::new();

            for frame in frames {
                events.extend(assembler.on_sse(&event(frame)).expect("a reasoning frame"));
            }

            events
        };

        assert_eq!(
            collect(vec![
                serde_json::json!({"choices":[{"index":0,"delta":{"reasoning_content":"\""}}]}),
                serde_json::json!({"choices":[{"index":0,"delta":{"reasoning_content":" "}}]}),
                serde_json::json!({"choices":[{"index":0,"delta":{"reasoning_content":"\""}}]}),
                serde_json::json!({"choices":[{"index":0,"delta":{"reasoning":"","reasoning_content":"","content":""}}]}),
                serde_json::json!({"choices":[{"index":0,"delta":{"content":"answer"}}]}),
            ]),
            vec![
                ProviderEvent::ReasoningDelta("\"".to_owned()),
                ProviderEvent::ReasoningDelta(" ".to_owned()),
                ProviderEvent::ReasoningDelta("\"".to_owned()),
                ProviderEvent::TextDelta("answer".to_owned()),
            ],
            "literal quotes and whitespace split across deltas must survive verbatim"
        );

        let repeated = collect(vec![
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning_content":"\" \"","content":"one"}}]}),
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning_content":"\" \"","content":"two"}}]}),
        ]);

        assert_eq!(
            repeated,
            vec![
                ProviderEvent::ReasoningDelta("\" \"".to_owned()),
                ProviderEvent::TextDelta("one".to_owned()),
                ProviderEvent::ReasoningDelta("\" \"".to_owned()),
                ProviderEvent::TextDelta("two".to_owned()),
            ],
            "equal thoughts on distinct messages must both reach the caller"
        );

        let meaningful = collect(vec![
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning":"first "}}]}),
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning_content":"h\u{00e9}llo\u{2192}"}}]}),
            serde_json::json!({"choices":[{"index":0,"delta":{"reasoning_content":" w\u{00f6}rld\nsecond"}}]}),
        ]);
        let text: String = meaningful
            .iter()
            .filter_map(|event| match event {
                ProviderEvent::ReasoningDelta(delta) => Some(delta.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(text, "first h\u{00e9}llo\u{2192} w\u{00f6}rld\nsecond");
        assert_eq!(
            collect(vec![
                serde_json::json!({"choices":[{"index":0,"delta":{"reasoning_content":" "}}]}),
                serde_json::json!({"choices":[{"index":0,"delta":{"reasoning_content":"\t\n"}}]}),
            ]),
            vec![
                ProviderEvent::ReasoningDelta(" ".to_owned()),
                ProviderEvent::ReasoningDelta("\t\n".to_owned()),
            ],
            "whitespace-only provider text is forwarded as received"
        );
    }

    /// OpenAI-compatible routes spell an absent array as `null` as well as by
    /// leaving it out: OpenCode Go sent `"tool_calls": null` mid-swarm. Both
    /// mean "nothing", so neither may end the turn as a malformed stream, and
    /// the calls and text around them still arrive.
    #[test]
    fn a_null_array_reads_as_an_empty_one() {
        let frames = [
            serde_json::json!({ "choices": null, "usage": { "prompt_tokens": 3 } }),
            serde_json::json!({
                "choices": [{ "index": 0, "delta": { "content": "hi", "tool_calls": null } }]
            }),
            serde_json::json!({
                "choices": [{
                    "index": 0,
                    "delta": { "tool_calls": [{
                        "index": 0,
                        "id": "call_a",
                        "function": { "name": "read_file", "arguments": "{}" }
                    }] }
                }]
            }),
            serde_json::json!({
                "choices": [{ "index": 0, "delta": { "tool_calls": null }, "finish_reason": "tool_calls" }]
            }),
        ];

        let mut assembler = Assembler::new();
        let mut text = String::new();
        let mut calls = Vec::new();

        for frame in frames {
            for provider_event in assembler
                .on_sse(&event(frame))
                .expect("a null array is accepted")
            {
                match provider_event {
                    ProviderEvent::TextDelta(delta) => text.push_str(&delta),
                    ProviderEvent::ToolCallComplete(call) => calls.push(call.name),
                    _ => {}
                }
            }
        }

        assert_eq!(text, "hi");
        assert_eq!(calls, vec!["read_file".to_owned()]);
    }

    fn finish_frame() -> SseEvent {
        event(serde_json::json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
        }))
    }

    #[test]
    fn a_tool_calls_finish_without_any_calls_is_rejected() {
        let mut assembler = Assembler::new();

        let error = assembler
            .on_sse(&finish_frame())
            .expect_err("a tool_calls finish with no calls is contradictory");

        assert!(
            matches!(error, ProviderError::MalformedStream(_)),
            "{error:?}"
        );
        assert!(assembler.finish().is_err());
    }

    /// Collect the calls one response produced.
    fn calls_in_one_response(with_id: bool, name: &str) -> Vec<String> {
        let mut assembler = Assembler::new();
        let mut ids = Vec::new();

        for frame in [call_frame(with_id, name), finish_frame()] {
            for event in assembler.on_sse(&frame).expect("frame") {
                if let ProviderEvent::ToolCallComplete(call) = event {
                    ids.push(call.id.to_string());
                }
            }
        }

        ids
    }

    #[test]
    fn calls_without_a_provider_id_get_distinct_ids_per_response() {
        // Two steps of one turn: each response restarts the fragment index at
        // zero, and the agent loop refuses a repeated call id as a replay.
        let first = calls_in_one_response(false, "read_file");
        let second = calls_in_one_response(false, "read_file");

        assert_eq!(first.len(), 1, "{first:?}");
        assert_eq!(second.len(), 1, "{second:?}");
        assert_ne!(
            first[0], second[0],
            "a later step reused the synthesized call id"
        );
    }

    #[test]
    fn a_provider_supplied_id_is_kept() {
        assert_eq!(calls_in_one_response(true, "read_file"), ["call_given"]);
    }

    /// One frame that opens or extends the call at `index`.
    fn call_index_frame(index: u32, arguments: &str) -> SseEvent {
        event(serde_json::json!({
            "choices": [{ "index": 0, "delta": { "tool_calls": [{
                "index": index,
                "function": { "name": "read_file", "arguments": arguments }
            }] } }]
        }))
    }

    fn dispatched(events: Vec<ProviderEvent>) -> usize {
        events
            .into_iter()
            .filter(|event| matches!(event, ProviderEvent::ToolCallComplete(_)))
            .count()
    }

    /// One tool-call fragment with only the fields a case sets.
    fn fragment(
        index: Option<u32>,
        id: Option<&str>,
        name: Option<&str>,
        arguments: Option<&str>,
    ) -> serde_json::Value {
        let mut fragment = serde_json::json!({});

        if let Some(index) = index {
            fragment["index"] = serde_json::json!(index);
        }

        if let Some(id) = id {
            fragment["id"] = serde_json::json!(id);
        }

        if name.is_some() || arguments.is_some() {
            fragment["function"] = serde_json::json!({ "name": name, "arguments": arguments });
        }

        fragment
    }

    fn fragment_frame(fragment: serde_json::Value) -> SseEvent {
        event(serde_json::json!({
            "choices": [{ "index": 0, "delta": { "tool_calls": [fragment] } }]
        }))
    }

    /// Assemble one response and return the calls it dispatched, in index order.
    fn assemble(
        fragments: Vec<serde_json::Value>,
    ) -> Result<Vec<dx_core::tool::ToolCall>, dx_core::ProviderError> {
        let mut assembler = Assembler::new();
        let mut calls = Vec::new();

        for fragment in fragments {
            for event in assembler.on_sse(&fragment_frame(fragment))? {
                if let ProviderEvent::ToolCallComplete(call) = event {
                    calls.push(call);
                }
            }
        }

        for event in assembler.on_sse(&finish_frame())? {
            if let ProviderEvent::ToolCallComplete(call) = event {
                calls.push(call);
            }
        }

        Ok(calls)
    }

    #[test]
    fn unindexed_fragments_are_attributed_when_that_is_unambiguous() {
        // (label, fragments of one response, calls the response must dispatch)
        type Case = (
            &'static str,
            Vec<serde_json::Value>,
            Vec<(&'static str, &'static str, serde_json::Value)>,
        );

        let cases: Vec<Case> = vec![
            (
                "two calls that repeat their ids without an index",
                vec![
                    fragment(None, Some("call_a"), Some("read_file"), Some("{\"path\":")),
                    fragment(None, Some("call_b"), Some("write_file"), Some("{\"path\":")),
                    fragment(None, Some("call_a"), None, Some("\"a\"}")),
                    fragment(None, Some("call_b"), None, Some("\"b\"}")),
                ],
                vec![
                    ("call_a", "read_file", serde_json::json!({"path": "a"})),
                    ("call_b", "write_file", serde_json::json!({"path": "b"})),
                ],
            ),
            (
                "one call whose later fragments carry neither index nor id",
                vec![
                    fragment(Some(0), Some("call_a"), Some("read_file"), Some("{")),
                    fragment(None, None, None, Some("\"path\":")),
                    fragment(None, None, None, Some("\"a\"}")),
                ],
                vec![("call_a", "read_file", serde_json::json!({"path": "a"}))],
            ),
        ];

        for (label, fragments, expected) in cases {
            let calls = assemble(fragments).unwrap_or_else(|error| panic!("{label}: {error}"));
            let actual: Vec<(String, String, serde_json::Value)> = calls
                .iter()
                .map(|call| {
                    (
                        call.id.to_string(),
                        call.name.clone(),
                        call.arguments.clone(),
                    )
                })
                .collect();
            let expected: Vec<(String, String, serde_json::Value)> = expected
                .into_iter()
                .map(|(id, name, arguments)| (id.to_owned(), name.to_owned(), arguments))
                .collect();

            assert_eq!(actual, expected, "{label}");
        }
    }

    #[test]
    fn parallel_calls_dispatch_in_index_order_even_when_fragments_arrive_out_of_order() {
        let calls = assemble(vec![
            fragment(
                Some(1),
                Some("call_b"),
                Some("read_file"),
                Some("{\"path\":\"b\"}"),
            ),
            fragment(
                Some(0),
                Some("call_a"),
                Some("read_file"),
                Some("{\"path\":\"a\"}"),
            ),
        ])
        .expect("parallel calls assemble");
        let ids: Vec<_> = calls.iter().map(|call| call.id.as_str()).collect();

        assert_eq!(ids, ["call_a", "call_b"]);
    }

    #[test]
    fn a_lone_fragment_with_neither_index_nor_id_opens_call_zero() {
        let calls = assemble(vec![fragment(None, None, Some("read_file"), Some("{}"))])
            .expect("one call is unambiguous");

        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].name, "read_file");
        assert!(
            calls[0].id.as_str().starts_with("call_0_"),
            "a synthesized id must name index 0: {}",
            calls[0].id
        );
    }

    #[test]
    fn an_id_less_fragment_with_two_open_calls_rejects_the_stream() {
        use dx_core::ProviderError;

        // A blank id is not an identity, just as the finished call's blank id
        // is replaced by a synthesized one.
        for ambiguous in [
            fragment(None, None, None, Some("{}")),
            fragment(None, Some(""), None, Some("{}")),
        ] {
            let mut assembler = Assembler::new();

            for fragment in [
                fragment(Some(0), Some("call_a"), Some("read_file"), Some("{}")),
                fragment(Some(1), Some("call_b"), Some("write_file"), Some("{}")),
            ] {
                assert_eq!(
                    dispatched(
                        assembler
                            .on_sse(&fragment_frame(fragment))
                            .expect("open call")
                    ),
                    0,
                    "a call must not be dispatched before its finish reason"
                );
            }

            let error = assembler
                .on_sse(&fragment_frame(ambiguous.clone()))
                .expect_err("an ambiguous fragment must not be attributed");
            assert!(
                matches!(error, ProviderError::MalformedStream(_)),
                "{ambiguous}: {error:?}"
            );

            // Both calls were assembled before the violation; the rejection
            // must keep them away from dispatch even through a later finish
            // frame.
            assert!(assembler.on_sse(&finish_frame()).is_err());
            assert!(assembler.finish().is_err());
        }
    }

    #[test]
    fn a_later_indexed_fragment_cannot_claim_a_call_opened_without_an_index() {
        // (label, fragments of one response, whether the stream must fail)
        type Case = (&'static str, Vec<serde_json::Value>, bool);

        let cases: Vec<Case> = vec![
            (
                "an indexed fragment claims the call an unindexed id opened",
                vec![
                    fragment(Some(0), Some("call_a"), Some("read_file"), Some("{}")),
                    fragment(None, Some("call_b"), Some("write_file"), Some("{")),
                    fragment(Some(1), Some("call_b"), None, Some("}")),
                ],
                true,
            ),
            (
                "an indexed fragment claims the call an unindexed fragment opened at zero",
                vec![
                    fragment(None, None, Some("read_file"), Some("{}")),
                    fragment(Some(0), None, None, Some("{}")),
                ],
                true,
            ),
            (
                "an indexed fragment continues a call that an index opened",
                vec![
                    fragment(Some(0), Some("call_a"), Some("read_file"), Some("{")),
                    fragment(None, None, None, Some("\"path\":")),
                    fragment(Some(0), None, None, Some("\"a\"}")),
                ],
                false,
            ),
        ];

        for (label, fragments, must_fail) in cases {
            match assemble(fragments) {
                Ok(calls) => {
                    assert!(!must_fail, "{label}: the stream was accepted: {calls:?}");
                    assert_eq!(calls.len(), 1, "{label}: {calls:?}");
                }
                Err(error) => {
                    assert!(must_fail, "{label}: the stream was refused: {error}");
                    assert!(
                        error
                            .to_string()
                            .contains("collided with a call opened without an index"),
                        "{label}: {error}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_call_batch_at_the_index_limit_still_dispatches() {
        use super::MAX_TOOL_CALLS;

        let mut assembler = Assembler::new();
        let mut calls = 0;
        let mut finished = 0;

        for index in 0..MAX_TOOL_CALLS as u32 {
            calls += dispatched(
                assembler
                    .on_sse(&call_index_frame(index, "{}"))
                    .expect("within the limit"),
            );
        }

        for event in assembler.on_sse(&finish_frame()).expect("finish") {
            match event {
                ProviderEvent::ToolCallComplete(_) => calls += 1,
                ProviderEvent::Finished(_) => finished += 1,
                _ => {}
            }
        }

        assert_eq!(calls, MAX_TOOL_CALLS);
        assert_eq!(finished, 1);
    }

    #[test]
    fn a_call_past_the_index_limit_fails_before_dispatching() {
        use dx_core::ProviderError;

        use super::MAX_TOOL_CALLS;

        let mut assembler = Assembler::new();

        for index in 0..MAX_TOOL_CALLS as u32 {
            assert_eq!(
                dispatched(
                    assembler
                        .on_sse(&call_index_frame(index, "{}"))
                        .expect("within the limit")
                ),
                0,
                "a call must not be dispatched before its finish reason"
            );
        }

        let error = assembler
            .on_sse(&call_index_frame(MAX_TOOL_CALLS as u32, "{}"))
            .expect_err("a call past the limit must be rejected");
        assert!(
            matches!(error, ProviderError::MalformedStream(_)),
            "{error:?}"
        );

        // The rejected batch must stay rejected: a later finish frame cannot
        // dispatch the calls that were assembled before the violation.
        assert!(assembler.on_sse(&finish_frame()).is_err());
        assert!(assembler.finish().is_err());
    }

    #[test]
    fn a_repeated_unindexed_id_is_not_charged_against_the_assembled_byte_cap() {
        use dx_core::ProviderError;

        use super::MAX_TOOL_CALL_BYTES;

        // A provider that omits the index often repeats the whole id on every
        // fragment. The repeat is dropped, so those bytes are not held and
        // must not be charged either: only the copies that are kept count.
        let id = "c".repeat(64 * 1024);
        let repeats = MAX_TOOL_CALL_BYTES / id.len() + 1;

        let mut kept = vec![fragment(None, Some(&id), Some("read_file"), Some("{}"))];
        kept.extend((0..repeats).map(|_| fragment(None, Some(&id), None, None)));

        let calls = assemble(kept).expect("a dropped id copy must not trip the cap");

        assert_eq!(calls.len(), 1, "{calls:?}");
        assert_eq!(calls[0].id.as_str(), id);
        assert_eq!(calls[0].arguments, serde_json::json!({}));

        // The same total arriving as argument data is retained, so it still
        // trips the cap.
        let argument = "x".repeat(id.len());
        let mut held = vec![fragment(None, Some("call_a"), Some("read_file"), Some("{"))];
        held.extend((0..repeats).map(|_| fragment(None, Some("call_a"), None, Some(&argument))));

        assert!(
            matches!(assemble(held), Err(ProviderError::MalformedStream(_))),
            "argument data of the same size must exceed the {} byte cap",
            MAX_TOOL_CALL_BYTES
        );

        // A fresh id is stored, so the same number of distinct ids of that size
        // is charged in full and must still trip the cap.
        let mut fresh = Vec::new();

        for n in 0..repeats {
            let fresh_id = format!("call_{n}{id}");
            fresh.push(fragment(None, Some(&fresh_id), None, None));
        }

        assert!(
            matches!(assemble(fresh), Err(ProviderError::MalformedStream(_))),
            "distinct ids must be charged against the {} byte cap",
            MAX_TOOL_CALL_BYTES
        );
    }

    #[test]
    fn a_split_unindexed_id_is_refused_instead_of_being_attributed() {
        use dx_core::ProviderError;

        // One id streamed in pieces without an index cannot be told apart from
        // two ids, and joining the pieces would guess which call they belong
        // to. Each piece opens its own call, so at least one call ends up
        // without a function name and the whole response is refused: nothing
        // reaches dispatch with a truncated id.
        type Case = (&'static str, Vec<serde_json::Value>);

        let cases: Vec<Case> = vec![
            (
                "every piece is an id alone",
                vec![
                    fragment(None, Some("call_"), None, None),
                    fragment(None, Some("a"), None, None),
                ],
            ),
            (
                "the first piece opens a call and the second repeats",
                vec![
                    fragment(None, Some("call_"), Some("read_file"), Some("{}")),
                    fragment(None, Some("a"), None, None),
                ],
            ),
        ];

        for (label, fragments) in cases {
            let mut assembler = Assembler::new();
            let mut completed = 0;

            for fragment in fragments {
                completed += dispatched(
                    assembler
                        .on_sse(&fragment_frame(fragment))
                        .unwrap_or_else(|error| panic!("{label}: {error}")),
                );
            }

            assert_eq!(completed, 0, "{label}: a call was dispatched early");

            let error = assembler
                .on_sse(&finish_frame())
                .expect_err("the split call has no function name");

            assert!(
                matches!(error, ProviderError::MalformedToolCall { .. }),
                "{label}: {error:?}"
            );
            assert!(
                error.to_string().contains("no function name"),
                "{label}: {error}"
            );
            assert_eq!(
                dispatched(assembler.finish().expect("the calls are already dropped")),
                0,
                "{label}: a refused call reached dispatch"
            );
        }
    }

    #[test]
    fn assembled_argument_bytes_are_bounded_across_frames() {
        use dx_core::ProviderError;

        use super::MAX_TOOL_CALL_BYTES;

        // Every frame stays under the per-frame limit; only their sum crosses
        // the bound, which is what the assembler has to catch.
        let fragment = "x".repeat(64 * 1024);
        let frames = MAX_TOOL_CALL_BYTES / fragment.len() + 1;
        let mut assembler = Assembler::new();
        let mut error = None;

        for _ in 0..frames {
            if let Err(rejected) = assembler.on_sse(&call_index_frame(0, &fragment)) {
                error = Some(rejected);

                break;
            }
        }

        assert!(
            matches!(error, Some(ProviderError::MalformedStream(_))),
            "{error:?}"
        );
        assert!(assembler.on_sse(&finish_frame()).is_err());
    }

    #[test]
    fn a_structured_stream_failure_is_distinct_from_a_bare_status() {
        use dx_core::error::ProviderFailure;

        for (payload, expected) in [
            (
                serde_json::json!({"code": "insufficient_quota"}),
                Some(ProviderFailure::QuotaExhausted),
            ),
            (
                serde_json::json!({"code": "content_policy_violation"}),
                Some(ProviderFailure::PolicyBlocked),
            ),
            (
                serde_json::json!({"code": 403, "message": "policy blocked"}),
                None,
            ),
        ] {
            let frame = event(serde_json::json!({"error": payload, "choices": []}));
            let error = Assembler::new().on_sse(&frame).expect_err("error frame");
            assert_eq!(error.category(), expected, "{payload}");
        }
    }

    #[test]
    fn an_in_band_error_frame_keeps_its_status_classification() {
        use dx_core::ProviderError;

        let error_for = |code: serde_json::Value| {
            let frame = event(serde_json::json!({
                "error": { "code": code, "message": "the key was rejected" },
                "choices": []
            }));

            Assembler::new()
                .on_sse(&frame)
                .expect_err("an error frame must not be ignored")
        };

        type Case = (serde_json::Value, fn(&ProviderError) -> bool, &'static str);

        let cases: Vec<Case> = vec![
            (
                serde_json::json!(401),
                |error| matches!(error, ProviderError::Auth(_)),
                "auth",
            ),
            (
                serde_json::json!(403),
                |error| matches!(error, ProviderError::Auth(_)),
                "auth",
            ),
            (
                serde_json::json!(404),
                |error| matches!(error, ProviderError::UnsupportedModel(_)),
                "unsupported model",
            ),
            (
                serde_json::json!(429),
                |error| matches!(error, ProviderError::RateLimited { .. }),
                "rate limit",
            ),
            (
                serde_json::json!(500),
                |error| matches!(error, ProviderError::Upstream { status: 500, .. }),
                "upstream",
            ),
            (
                serde_json::json!(null),
                |error| matches!(error, ProviderError::Other(_)),
                "unclassified",
            ),
        ];

        for (code, expected, label) in cases {
            let error = error_for(code.clone());

            assert!(
                expected(&error),
                "an error frame with code {code} should classify as {label}: {error:?}"
            );
            assert!(
                error.to_string().contains("the key was rejected"),
                "the provider message must survive: {error}"
            );
        }
    }

    #[test]
    fn cache_read_aliases_are_fallbacks_not_additional_hits() {
        use serde_json::json;

        for (usage, expected) in [
            (json!({"prompt_cache_hit_tokens": 7}), 7),
            (json!({"cached_tokens": 9}), 9),
            (json!({"prompt_cache_hit_tokens": 7, "cached_tokens": 9}), 7),
            (
                json!({"prompt_tokens_details": {"cached_tokens": 0}, "prompt_cache_hit_tokens": 7}),
                0,
            ),
            (
                json!({"cache_read_tokens": 3, "prompt_tokens_details": {"cached_tokens": 4}, "cached_tokens": 9}),
                3,
            ),
        ] {
            let frame = event(json!({"choices": [], "usage": usage}));
            let events = Assembler::new().on_sse(&frame).unwrap();
            assert!(
                events.iter().any(|e| matches!(e, ProviderEvent::Usage(u)
                if u.cache_read_tokens == Some(expected))),
                "{usage}"
            );
        }
    }

    #[test]
    fn prompt_tokens_details_cache_write_tokens_is_parsed() {
        let mut assembler = Assembler::new();
        let frame = event(serde_json::json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 1200,
                "completion_tokens": 40,
                "prompt_tokens_details": {
                    "cached_tokens": 800,
                    "cache_write_tokens": 400
                }
            }
        }));
        let events = assembler.on_sse(&frame).expect("usage frame parses");

        let usage = events
            .iter()
            .find_map(|event| match event {
                ProviderEvent::Usage(usage) => Some(usage),
                _ => None,
            })
            .expect("usage event emitted");

        assert_eq!(usage.input_tokens, Some(1200));
        assert_eq!(usage.output_tokens, Some(40));
        assert_eq!(usage.cache_read_tokens, Some(800));
        assert_eq!(usage.cache_write_tokens, Some(400));
    }

    /// A route that bills a subscription spells "billed elsewhere" as `cost: 0`
    /// and puts the charge in its own block. That block's charge is the spend,
    /// while a real pay-as-you-go cost in the standard field still wins.
    #[test]
    fn a_provider_charge_replaces_an_absent_or_zero_standard_cost() {
        fn block_charge(
            extra: &serde_json::Map<String, serde_json::Value>,
        ) -> Result<Option<Usage>, ProviderError> {
            Ok(extra
                .get("block")
                .and_then(|value| value.as_str())
                .map(|cost| Usage {
                    cost_usd: Some(cost.to_owned()),
                    charge_source: Some(ChargeSource::GoAllowance),
                    ..Usage::default()
                }))
        }

        let hooks = WireHooks {
            usage: Some(block_charge),
            ..WireHooks::default()
        };

        type Case = (
            serde_json::Value,
            Option<&'static str>,
            ChargeSource,
            &'static str,
        );

        let cases: [Case; 5] = [
            (
                serde_json::json!({ "cost": 0, "block": "0.00002" }),
                Some("0.00002"),
                ChargeSource::GoAllowance,
                "a zero standard cost hides the charge the provider's block reports",
            ),
            (
                serde_json::json!({ "block": "0.00002" }),
                Some("0.00002"),
                ChargeSource::GoAllowance,
                "an absent standard cost is filled from the provider's block",
            ),
            (
                serde_json::json!({ "cost": 0.5, "block": "0.00002" }),
                Some("0.5"),
                ChargeSource::ReportedUsd,
                "a pay-as-you-go charge in the standard field wins",
            ),
            (
                serde_json::json!({ "cost": 0 }),
                Some("0"),
                ChargeSource::ReportedUsd,
                "a reported zero with no other charge stays a reported zero",
            ),
            (
                serde_json::json!({ "prompt_tokens": 3 }),
                None,
                ChargeSource::Unavailable,
                "no cost at all stays unknown",
            ),
        ];

        for (payload, expected, expected_source, label) in cases {
            let parsed: UsagePayload = serde_json::from_value(payload.clone()).expect("a payload");
            let usage = parsed.into_usage(hooks).expect("usage");

            let reported = usage
                .cost_usd
                .as_deref()
                .map(|cost| Decimal::parse(cost).expect("a decimal cost"));
            let expected = expected.map(|cost| Decimal::parse(cost).expect("a decimal cost"));

            assert_eq!(reported, expected, "{label}: {payload}");
            assert_eq!(
                usage.effective_charge_source(),
                expected_source,
                "{label}: {payload}"
            );
        }
    }
}
