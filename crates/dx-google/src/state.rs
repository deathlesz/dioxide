//! The opaque state a Gemini response must carry into the next request.
//!
//! A Gemini `model` turn can only be replayed faithfully with the thought
//! signatures the response attached to its parts: a visible text part, a
//! function call, or an empty text part carrying nothing but a signature. The
//! normalized transcript keeps the visible text and the calls, so this module
//! stores the *positions* of those parts and the signatures that belong to them.
//! It never stores thought text: display-only reasoning has no place in
//! provider state, and only the signature is required back.
//!
//! Replay is validated before it is used. A payload that does not describe the
//! message it arrived with is corrupt native state, which is reported instead of
//! being papered over with the signature marker.

use dx_core::tool::ToolCall;
use dx_core::{Message, ProviderError};
use serde::{Deserialize, Serialize};

/// Format version of the payload. A payload of another version is never
/// reinterpreted.
const VERSION: u32 = 1;
/// Most parts one response may store.
const MAX_PARTS: usize = 256;
/// Longest signature accepted, in bytes. Signatures are opaque and are never
/// inspected beyond this bound.
const MAX_SIGNATURE_BYTES: usize = 64 * 1024;

/// One replayed part, in wire order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "part", rename_all = "snake_case")]
enum StoredPart {
    /// A thought part reduced to its signature.
    Thought { signature: String },
    /// Visible text, as a byte range into the message's concatenated text.
    Text {
        start: usize,
        end: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// A function call, by the id the transcript recorded for it.
    Call {
        call_id: String,
        /// Whether that id came from the model. A locally allocated id is never
        /// sent back as if the provider had produced it.
        #[serde(default)]
        wire: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredState {
    version: u32,
    text_len: usize,
    parts: Vec<StoredPart>,
}

/// Collects the replay structure while one response streams in.
#[derive(Debug, Default)]
pub(crate) struct StateBuilder {
    text_len: usize,
    parts: Vec<StoredPart>,
    call_recorded: bool,
}

impl StateBuilder {
    /// Record a visible text part that may carry a signature.
    pub(crate) fn push_text(&mut self, text: &str, signature: Option<&str>) {
        let start = self.text_len;
        let end = start + text.len();

        self.text_len = end;

        if text.is_empty() && signature.is_none() {
            return;
        }

        self.parts.push(StoredPart::Text {
            start,
            end,
            signature: signature.map(str::to_owned),
        });
    }

    /// Record a thought part's signature, without its text.
    pub(crate) fn push_thought(&mut self, signature: &str) {
        self.parts.push(StoredPart::Thought {
            signature: signature.to_owned(),
        });
    }

    /// Record a function call and the signature attached to it.
    pub(crate) fn push_call(&mut self, call_id: &str, wire: bool, signature: Option<&str>) {
        self.call_recorded = true;
        self.parts.push(StoredPart::Call {
            call_id: call_id.to_owned(),
            wire,
            signature: signature.map(str::to_owned),
        });
    }

    /// The payload, or `None` when the transcript can rebuild this turn itself.
    ///
    /// A response with no signature and no function call needs no state. A call
    /// always does: the wire shape also records which ids the model issued and
    /// which this adapter had to allocate, and an invented id must never be sent
    /// back as if the provider produced it.
    pub(crate) fn finish(&self) -> Option<serde_json::Value> {
        let signed = self.parts.iter().any(|part| match part {
            StoredPart::Thought { .. } => true,
            StoredPart::Text { signature, .. } => signature.is_some(),
            StoredPart::Call { signature, .. } => signature.is_some(),
        });

        if !signed && !self.call_recorded {
            return None;
        }

        serde_json::to_value(StoredState {
            version: VERSION,
            text_len: self.text_len,
            parts: self.parts.clone(),
        })
        .ok()
    }
}

/// One validated replay slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Slot {
    Thought {
        signature: String,
    },
    Text {
        start: usize,
        end: usize,
        signature: Option<String>,
    },
    /// `index` addresses the message's tool calls, in transcript order.
    Call {
        index: usize,
        wire: bool,
        signature: Option<String>,
    },
}

/// The validated replay plan for one assistant message, when it has native state
/// from exactly this model.
///
/// `None` means the message is replayed without native signatures: it never had
/// them, or they came from another route or model and are meaningless here.
pub(crate) fn plan(message: &Message, model: &str) -> Result<Option<Vec<Slot>>, ProviderError> {
    let Some(state) = message.continuation() else {
        return Ok(None);
    };

    if !state.is_from(crate::PROVIDER_ID, model) {
        return Ok(None);
    }

    let stored: StoredState = serde_json::from_value(state.payload.clone())
        .map_err(|_| corrupt("its structure is not a Gemini replay state"))?;

    validate(&stored, message).map_err(corrupt).map(Some)
}

fn validate(stored: &StoredState, message: &Message) -> Result<Vec<Slot>, &'static str> {
    if stored.version != VERSION {
        return Err("it was written by a different adapter version");
    }

    if stored.parts.len() > MAX_PARTS {
        return Err("it holds more parts than one response can");
    }

    let text = message.text();

    if stored.text_len != text.len() {
        return Err("its text length does not match the stored message");
    }

    let calls = message.tool_calls().collect::<Vec<&ToolCall>>();
    let mut slots = Vec::with_capacity(stored.parts.len());
    let mut next_text = 0;
    let mut next_call = 0;

    for part in &stored.parts {
        match part {
            StoredPart::Thought { signature } => {
                check_signature(Some(signature.as_str()))?;

                slots.push(Slot::Thought {
                    signature: signature.clone(),
                });
            }
            StoredPart::Text {
                start,
                end,
                signature,
            } => {
                check_signature(signature.as_deref())?;

                if start > end || *end > text.len() || *start < next_text {
                    return Err("its text ranges are out of order");
                }

                // Every text part of the response was recorded, so the ranges
                // must run on from the previous one: a gap would replay a model
                // turn the transcript never showed.
                if *start != next_text {
                    return Err("its text ranges do not cover the stored message");
                }

                if !text.is_char_boundary(*start) || !text.is_char_boundary(*end) {
                    return Err("its text ranges split a character");
                }

                next_text = *end;
                slots.push(Slot::Text {
                    start: *start,
                    end: *end,
                    signature: signature.clone(),
                });
            }
            StoredPart::Call {
                call_id,
                wire,
                signature,
            } => {
                check_signature(signature.as_deref())?;

                calls
                    .get(next_call)
                    .filter(|call| call.id.as_str() == call_id)
                    .ok_or("its function calls do not match the stored message")?;

                slots.push(Slot::Call {
                    index: next_call,
                    wire: *wire,
                    signature: signature.clone(),
                });
                next_call += 1;
            }
        }
    }

    if next_call != calls.len() {
        return Err("it leaves a stored function call unreplayed");
    }

    // A dropped tail range would silently shorten the replayed turn while
    // carrying a valid signature, which is corruption, not a choice.
    if next_text != text.len() {
        return Err("its text ranges do not cover the stored message");
    }

    Ok(slots)
}

fn check_signature(signature: Option<&str>) -> Result<(), &'static str> {
    match signature {
        Some(signature) if signature.is_empty() || signature.len() > MAX_SIGNATURE_BYTES => {
            Err("it holds an unusable signature")
        }
        _ => Ok(()),
    }
}

fn corrupt(reason: &'static str) -> ProviderError {
    ProviderError::Other(format!(
        "the stored Gemini continuation state is unusable ({reason}); the turn was not sent. \
         Start a new session rather than replaying it"
    ))
}
