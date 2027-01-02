//! Summary compaction behind a core-facing interface.
//!
//! The compactor uses the selected model with tools disabled. It either returns
//! a complete summary or fails; the agent only commits a projection after every
//! chunk succeeded.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use tokio::sync::Notify;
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

/// Whether a compaction pass is in flight.
///
/// A shared status lets every agent and notification path tell when a pass owns
/// the session, so new wakes and notices can wait until it finishes.
#[derive(Debug, Default)]
pub struct CompactionStatus {
    active: AtomicUsize,
    idle: Notify,
}

/// Keeps a [`CompactionStatus`] active until dropped.
#[derive(Debug)]
pub struct CompactionHold {
    status: Arc<CompactionStatus>,
}

impl CompactionStatus {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst) > 0
    }

    /// Mark a compaction pass active until the returned hold is dropped.
    pub fn hold(self: &Arc<Self>) -> CompactionHold {
        self.active.fetch_add(1, Ordering::SeqCst);

        CompactionHold {
            status: Arc::clone(self),
        }
    }

    /// Wait until every active compaction hold has been released.
    pub async fn wait_idle(&self) {
        loop {
            let notified = self.idle.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if !self.is_active() {
                return;
            }

            notified.await;
        }
    }
}

impl Drop for CompactionHold {
    fn drop(&mut self) {
        if self.status.active.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.status.idle.notify_waiters();
        }
    }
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
pub struct CompactionLimits<'a> {
    pub instructions: &'a str,
    pub context_limit: u64,
    pub max_output_tokens: Option<u32>,
}

/// Leave room for the checkpoint format, a running summary and new evidence.
pub fn validate_focus(focus: &str, window: u64) -> Result<(), String> {
    if !focus.is_empty() && crate::context::estimate_tokens(focus).saturating_add(256) > window / 2
    {
        return Err("compaction instructions leave too little room for a checkpoint".into());
    }
    Ok(())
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
    #[error("summary input exceeded the context window")]
    Overflow,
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
    fn fits(&self, messages: &[Message], limits: CompactionLimits<'_>) -> bool {
        crate::context::estimate_messages(messages)
            .saturating_add(crate::context::estimate_tokens(limits.instructions))
            .saturating_add(u64::from(limits.max_output_tokens.unwrap_or(1024)))
            <= limits.context_limit
    }

    /// A compactor bound to the immutable route client and generation in force
    /// now, when the implementation has mutable routing state.
    fn freeze(&self) -> Option<Arc<dyn ContextCompactor>> {
        None
    }

    /// Whether a frozen compactor still matches the live routing generation.
    fn is_current(&self) -> bool {
        true
    }

    /// Summarize a complete, already validated conversation prefix.
    #[allow(clippy::too_many_arguments)]
    async fn summarize(
        &self,
        prefix: &[Message],
        model: &str,
        agent: &str,
        request_prefix: &str,
        limits: CompactionLimits<'_>,
        accounting: &dyn CompactionAccounting,
        cancel: &CancellationToken,
    ) -> Result<CompactionOutput, CompactionError>;
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[tokio::test]
    async fn compaction_status_stays_active_until_every_hold_drops() {
        let status = Arc::new(CompactionStatus::new());

        assert!(!status.is_active());

        let first = status.hold();
        let second = status.hold();

        assert!(status.is_active());
        let waiting = tokio::spawn({
            let status = Arc::clone(&status);
            async move { status.wait_idle().await }
        });

        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        drop(first);
        assert!(status.is_active());
        tokio::task::yield_now().await;
        assert!(!waiting.is_finished());

        drop(second);
        tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("the release wakes idle waiters")
            .expect("waiter task joins");
        assert!(!status.is_active());
    }
}
