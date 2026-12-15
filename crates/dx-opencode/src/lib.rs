//! OpenCode Go provider for dx.
//!
//! Go speaks the OpenAI chat-completions dialect, so HTTP/TLS comes from
//! `dx-http` and the route, SSE decoding, tool-call assembly, and error
//! mapping come from `dx-openai`.
//! This crate owns what makes Go different: its two endpoints, its bearer key,
//! the `x-opencode-session` identifier it requires on every chat request, its
//! catalog shape, and its billing block.

mod client;
mod models;
mod wire;

pub use client::{
    DEFAULT_BASE_URL, OpenCodeGoClient, PROVIDER_ID, USER_AGENT, UsageLimits, UsageWindow,
    UsageWindowStatus, session_header,
};
