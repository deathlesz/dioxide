//! OpenRouter provider for dx.
//!
//! The crate owns OpenRouter-specific protocol details: authentication, model
//! discovery, request attribution, its `usage` and `reasoning` request fields,
//! and its billing-error and retry rules. HTTP/TLS, server-sent-event framing,
//! the route's transport, and the reconstruction of fragmented tool calls are
//! shared with every other OpenAI-compatible provider through `dx-http` and
//! `dx-openai`, and are re-exported here so existing paths keep working.

mod client;
mod models;
mod wire;

pub use client::{OpenRouterClient, Redacted};
pub use dx_openai::{Assembler, sse, stream};
