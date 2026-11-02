//! Google Gemini provider for dx.
//!
//! The Gemini Developer API speaks its own dialect. Requests carry ordered
//! `contents` of `parts`; responses stream `candidates[].content.parts` as
//! SSE-framed JSON objects; tool calls are native `functionCall` parts answered
//! by `functionResponse` parts, not a tool-call delta envelope. Only the
//! transport plumbing is shared with the OpenAI-compatible providers through
//! `dx-openai`: SSE framing, the fixed-origin HTTP client, bounded bodies,
//! and the cancellation handle. Its Chat Completions assembler cannot read this
//! dialect, so the response state machine lives here.
//!
//! Per-model behaviour (images, thinking control, call ids, nested tool media,
//! and signature replay) comes from an exact-ID table built from local evidence
//! only: the vendored OpenCode Gemini protocol and the installed Pi runtime. It
//! is provisional. Nothing here claims official availability, retirement, or
//! account access, and an ID with no row advertises no capability it cannot
//! prove.

mod capabilities;
mod catalog;
mod client;
mod request;
mod response;
mod state;

pub use client::{API_BASE, CATALOG_ENDPOINT, GoogleClient, PROVIDER_ID};
