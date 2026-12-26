//! Opaque provider state that rides with a response.
//!
//! Some providers attach state of their own to a response and require it back on
//! the next request in the same conversation. It is supplemental to the
//! normalized text and tool calls: display, recall, summaries, and tool dispatch
//! read only those, so this state is stored verbatim and never interpreted. Only
//! state the provider requires back belongs here, including reasoning text a
//! thinking model needs echoed on tool-call turns; credentials never do.

use serde::{Deserialize, Serialize};

/// Provider state stored verbatim with the assistant message it arrived with.
///
/// The origin is part of the state because a replay is only meaningful on the
/// route and model that produced it; a request built for anything else must
/// leave it out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Continuation {
    /// The route id that produced this state.
    pub provider: String,
    /// The bare catalog model ID, without a route prefix.
    pub model: String,
    /// The provider's own encoding, stored as it arrived.
    pub payload: serde_json::Value,
}

impl Continuation {
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        payload: serde_json::Value,
    ) -> Self {
        Self {
            provider: provider.into(),
            model: model.into(),
            payload,
        }
    }

    /// Whether this state belongs to exactly this route and model.
    pub fn is_from(&self, provider: &str, model: &str) -> bool {
        self.provider == provider && self.model == model
    }
}

/// The payload can hold provider-side material a log or panic message would
/// otherwise disclose, so it never prints.
impl std::fmt::Debug for Continuation {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Continuation")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("payload", &"<redacted>")
            .finish()
    }
}
