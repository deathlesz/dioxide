//! Summary compaction behind a core-facing interface.
//!
//! The compactor uses the selected model with tools disabled. It either returns
//! a complete summary or fails; the agent only commits a projection after every
//! chunk succeeded.

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::journal::{JournalError, ModelAttempt, UsageRecord};
use crate::message::Message;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOutput {
    pub summary: String,
    pub chunks: u32,
}

/// The accounting hooks a compaction reports through as it runs.
///
/// Each summarize request is a billable attempt, so its attempt is reported
/// before the request is dispatched and the usage the provider reports is
/// reported as it arrives. The projection only commits after every chunk
/// succeeded, which is why accounting cannot wait for the summary: a later
/// chunk that fails still leaves the earlier attempts and their usage recorded.
#[async_trait]
pub trait CompactionAccounting: Send + Sync {
    async fn record_attempt(&self, attempt: &ModelAttempt) -> Result<(), JournalError>;

    async fn record_usage(&self, usage: &UsageRecord) -> Result<(), JournalError>;

    /// Start the optional local request measurement for one summarize chunk.
    ///
    /// This starts after the attempt is recorded and before the request is
    /// dispatched, so a chunk retry still stays one logical measurement.
    fn request_metrics(
        &self,
        _attempt: &ModelAttempt,
    ) -> Option<Arc<crate::metrics::RequestTracker>> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactionLimits {
    pub context_limit: u64,
    pub max_output_tokens: Option<u32>,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum CompactionError {
    #[error("context summary failed: {0}")]
    Failed(String),

    #[error("context summary was cancelled")]
    Cancelled,

    #[error("context summary was truncated by the model output limit")]
    Truncated,
}

#[async_trait]
pub trait ContextCompactor: Send + Sync {
    /// Summarize a complete, already validated conversation prefix.
    #[allow(clippy::too_many_arguments)]
    async fn summarize(
        &self,
        prefix: &[Message],
        model: &str,
        agent: &str,
        request_prefix: &str,
        limits: CompactionLimits,
        accounting: &dyn CompactionAccounting,
        cancel: &CancellationToken,
    ) -> Result<CompactionOutput, CompactionError>;
}
