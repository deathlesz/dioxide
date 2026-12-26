//! LiteLLM gateway provider for dx.
//!
//! The crate owns the LiteLLM protocol details: gateway URL normalization and
//! route paths, the model-group catalogue with its OpenAI model-list fallback,
//! the streaming usage header and flat reasoning effort, key budget and
//! model-access refusals, and the `/key/info` budget read. HTTP/TLS, SSE
//! decoding, tool-call assembly, and the shared error mapping come from
//! `dx-http` and `dx-openai`.

mod client;
mod models;
pub mod url;
mod wire;

pub use client::{DEFAULT_BASE_URL, LiteLlmClient, PROVIDER_ID, USER_AGENT};
pub use models::KeyInfo;
pub use url::{LiteLlmUrl, UrlError};
