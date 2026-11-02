//! HTTP/TLS plumbing, streaming bodies, and server-sent-event framing.
//!
//! Every provider route reaches the network through this crate, so the
//! transport policy — trust roots, redirects, implicit retries, byte caps, and
//! the SSE decoder — is stated once instead of being inherited from whatever the
//! HTTP stack defaults to underneath each adapter.

pub mod client;
pub mod sse;

#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
