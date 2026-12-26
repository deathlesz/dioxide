//! OpenAI-compatible wire protocol shared by every dx provider.
//!
//! OpenRouter and OpenCode Go both speak the OpenAI chat-completions dialect,
//! so the streaming decoder, the tool-call assembler, the catalogue envelope,
//! and the common prompt serialization live here once. A provider builds its own
//! URL and adds its own request fields, then hands the finished body to the
//! shared pump with the hooks that read its own envelopes.
//!
//! HTTP/TLS and server-sent-event framing live in `dx-http` and are
//! re-exported here, because every OpenAI-compatible adapter reaches them
//! through this crate.

pub mod adapter;
pub mod catalog;
pub mod error;
pub mod messages;
pub mod pump;
pub mod replay;
pub mod retry;
pub mod stream;
pub mod time;
pub mod wire;

/// The credential type a route hands its pump. Re-exported because the
/// application names it through this crate.
pub use dx_core::Secret;
pub use dx_http::{client, sse};

#[cfg(any(test, feature = "test-support"))]
pub use dx_http::test_support;

pub use error::{
    bounded_error_body, check_response, check_response_with, check_response_with_secret,
    in_band_error, in_band_error_with_secret, parse_retry_after, redact, redact_error, stalled,
    summarize, transport_error,
};
pub use messages::{message_values, request_body};
pub use pump::{MAX_MODEL_CATALOG_BYTES, STREAM_IDLE_TIMEOUT, pump_stream};
pub use replay::ReplayGuard;
pub use retry::{
    MAX_ATTEMPTS, MAX_RETRY_WAIT, RetryPolicy, RetryStage, retry_delay_for, retry_warning,
    wait_for_retry,
};
pub use stream::Assembler;
pub use wire::WireHooks;
