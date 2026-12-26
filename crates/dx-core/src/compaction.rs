//! Summary compaction behind a core-facing interface.
//!
//! The compactor uses the selected model with tools disabled. It either returns
//! a complete summary or fails; the agent only commits a projection after every
//! chunk succeeded.

use std::sync::Arc;

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::context::ContextBudget;
use crate::journal::{JournalError, ModelAttempt, UsageRecord};
use crate::message::Message;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOutput {
    pub summary: String,
    pub chunks: u32,
    /// True when a chunk or the final summary was shortened to fit the window.
    pub truncated: bool,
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

/// The note appended when a summary exceeds what the window can carry.
const SUMMARY_TRUNCATION_NOTE: &str = "\n[summary truncated to fit the context window]";

/// The most bytes a summary may occupy.
///
/// A summary replaces the summarized prefix inside the room the context budget
/// leaves beside the retained suffix, so it must fit in half that room and
/// never exceed the output budget the summarize request asked for. Four bytes
/// per token matches the conservative context estimate.
pub fn summary_byte_limit(limits: CompactionLimits) -> usize {
    let budget = ContextBudget::new(
        limits.context_limit,
        limits.max_output_tokens.map(u64::from),
    );
    let room = limits.context_limit.saturating_sub(budget.reserve_tokens) / 2;
    let tokens = match limits.max_output_tokens {
        Some(configured) => room.min(u64::from(configured)),
        None => room,
    }
    .max(1);

    usize::try_from(tokens.saturating_mul(4))
        .unwrap_or(usize::MAX)
        .max(1)
}

/// Bound a summary to what the context window can carry, on a character
/// boundary, marking a cut explicitly.
///
pub fn cap_summary(mut summary: String, limits: CompactionLimits) -> (String, bool) {
    let limit = summary_byte_limit(limits);

    if summary.len() <= limit {
        return (summary, false);
    }

    let note = if limit > SUMMARY_TRUNCATION_NOTE.len() {
        SUMMARY_TRUNCATION_NOTE
    } else {
        ""
    };
    let mut cut = limit - note.len();

    while cut > 0 && !summary.is_char_boundary(cut) {
        cut -= 1;
    }

    summary.truncate(cut);
    summary.push_str(note);

    (summary, true)
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum CompactionError {
    #[error("context summary failed: {0}")]
    Failed(String),

    #[error("context summary was cancelled")]
    Cancelled,

    #[error("context summary was truncated by the model output limit")]
    Truncated,

    #[error(transparent)]
    Journal(#[from] JournalError),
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
