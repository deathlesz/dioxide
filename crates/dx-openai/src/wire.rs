//! The narrow seams a provider fills in around the shared wire handling.

use dx_core::error::{ProviderError, ProviderFailure};
use dx_core::usage::Usage;
use serde_json::{Map, Value};

/// Reads the usage fields a provider reports outside the OpenAI `usage` object.
///
/// An error means the provider's block is malformed, which fails the response
/// the same way a malformed standard field does.
pub type UsageHook = fn(&Map<String, Value>) -> Result<Option<Usage>, ProviderError>;

/// Names the failure categories a provider's own error payload carries.
pub type CategoryHook = fn(&Value) -> Option<ProviderFailure>;

/// Classifies a refusal only the provider that sent it can explain.
///
/// The arguments are the response status, the error envelope, the safe error
/// detail (or the generic fallback), and the wait the response's header named.
pub type RefusalHook = fn(u16, &Value, &str, Option<u64>) -> Option<ProviderError>;

/// The wait a refusal of the provider's own class is worth, when waiting can
/// clear it. `None` means the provider names no such class.
pub type RetryWaitHook = fn(&ProviderError) -> Option<u64>;

/// The provider-specific parts of the shared chat-completions handling.
///
/// The transport owns the common body, the framing, the stream assembly, and the
/// retry schedule. A provider supplies only the places where its own envelopes
/// read differently, so nothing here names an endpoint, a path, or a field
/// another provider also sends. `Default` is a provider whose envelopes add
/// nothing to the shared handling.
#[derive(Debug, Clone, Copy, Default)]
pub struct WireHooks {
    /// Usage fields the provider reports outside the OpenAI `usage` object,
    /// filling what the standard spelling left unknown. A provider-reported
    /// charge may also replace an absent or zero standard cost; a non-zero
    /// standard cost wins.
    pub usage: Option<UsageHook>,

    /// The failure category the provider's own error payload names, read before
    /// the shared codes and the plain status mapping.
    pub category: Option<CategoryHook>,

    /// Classify a refusal the shared status and category mapping cannot place,
    /// with the provider's own wording and structured fields.
    pub refusal: Option<RefusalHook>,

    /// The wait a refusal of this provider's own class is worth.
    pub retry_wait: Option<RetryWaitHook>,

    /// Return streamed reasoning as continuation state on tool-call responses,
    /// so a model that requires its thinking echoed back receives it as
    /// `reasoning_content`.
    pub replay_reasoning: bool,
}
