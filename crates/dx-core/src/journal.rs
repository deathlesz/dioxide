//! Durable journal hooks used by the agent loop.
//!
//! The agent calls these hooks at the dispatch boundary. An append failure is
//! fatal for the turn: there is no memory-only fallback, because that would let
//! a crash replay a side effect that was never recorded.
//!
//! Records are buffered writes. [`AgentJournal::sync`] is the barrier that puts
//! them on the disk, and the agent calls it at the two boundaries the no-replay
//! contract needs: after a dispatch intent and before the call runs, and before
//! the next model request or the end of the turn.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::message::Message;
use crate::tool::{ToolCall, ToolResult};
use crate::usage::Usage;

#[derive(Debug, thiserror::Error)]
#[error("session journal append failed: {0}")]
pub struct JournalError(pub String);

impl JournalError {
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelAttempt {
    pub request_id: String,
    pub model: String,
    pub agent: String,
    pub step: u32,
    pub max_output_tokens: Option<u32>,
    pub message_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageRecord {
    pub request_id: String,
    pub model: String,
    pub agent: String,
    /// `turn`, `compaction`, or another provider-call purpose.
    pub kind: String,
    pub usage: Usage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionRecord {
    pub summary: String,
    /// Number of conversation messages covered by the summary projection.
    pub covered_messages: usize,
    pub model: String,
    pub chunks: u32,
}

#[async_trait]
pub trait AgentJournal: Send + Sync {
    async fn record_message(&self, message: &Message) -> Result<(), JournalError>;

    async fn record_model_attempt(&self, attempt: &ModelAttempt) -> Result<(), JournalError>;

    async fn record_dispatch(&self, call: &ToolCall) -> Result<(), JournalError>;

    async fn record_tool_result(&self, result: &ToolResult) -> Result<(), JournalError>;

    async fn record_nested_dispatch(
        &self,
        _parent: &crate::CallId,
        _call: &ToolCall,
    ) -> Result<(), JournalError> {
        Err(JournalError(
            "journal does not support codemode audit".to_owned(),
        ))
    }

    async fn record_nested_result(
        &self,
        _audit: &crate::codemode::AuditCall,
    ) -> Result<(), JournalError> {
        Err(JournalError(
            "journal does not support codemode audit".to_owned(),
        ))
    }

    async fn record_usage(&self, usage: &UsageRecord) -> Result<(), JournalError>;

    async fn record_compaction(&self, projection: &CompactionRecord) -> Result<(), JournalError>;

    /// Durability barrier for all nested dispatches and results appended so far.
    /// A shared barrier does not make the records an atomic transaction.
    async fn sync_nested(&self) -> Result<(), JournalError> {
        self.sync().await
    }

    /// Make every record written so far durable.
    ///
    /// A journal that never wrote anything has nothing to flush.
    async fn sync(&self) -> Result<(), JournalError>;
}

/// No-op journal used in unit tests and by callers that do not keep a session.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullJournal;

#[async_trait]
impl AgentJournal for NullJournal {
    async fn record_message(&self, _message: &Message) -> Result<(), JournalError> {
        Ok(())
    }

    async fn record_model_attempt(&self, _attempt: &ModelAttempt) -> Result<(), JournalError> {
        Ok(())
    }

    async fn record_dispatch(&self, _call: &ToolCall) -> Result<(), JournalError> {
        Ok(())
    }

    async fn record_tool_result(&self, _result: &ToolResult) -> Result<(), JournalError> {
        Ok(())
    }

    async fn record_nested_dispatch(
        &self,
        _parent: &crate::CallId,
        _call: &ToolCall,
    ) -> Result<(), JournalError> {
        Ok(())
    }

    async fn record_nested_result(
        &self,
        _audit: &crate::codemode::AuditCall,
    ) -> Result<(), JournalError> {
        Ok(())
    }

    async fn record_usage(&self, _usage: &UsageRecord) -> Result<(), JournalError> {
        Ok(())
    }

    async fn record_compaction(&self, _projection: &CompactionRecord) -> Result<(), JournalError> {
        Ok(())
    }

    async fn sync(&self) -> Result<(), JournalError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ToolStatus;

    /// A session-less agent journals nothing, so no hook may fail: an error
    /// here would end every turn at the dispatch boundary.
    #[tokio::test]
    async fn the_null_journal_accepts_every_hook() {
        let journal: &dyn AgentJournal = &NullJournal;
        let call = ToolCall::new("call-1", "write_file", serde_json::json!({}));
        let attempt = ModelAttempt {
            request_id: "request-1".to_owned(),
            model: "test/model".to_owned(),
            agent: "main".to_owned(),
            step: 1,
            max_output_tokens: None,
            message_count: 1,
        };
        let usage = UsageRecord {
            request_id: "request-1".to_owned(),
            model: "test/model".to_owned(),
            agent: "main".to_owned(),
            kind: "turn".to_owned(),
            usage: Usage::default(),
        };
        let compaction = CompactionRecord {
            summary: "summary".to_owned(),
            covered_messages: 1,
            model: "test/model".to_owned(),
            chunks: 1,
        };

        let outcomes = [
            journal.record_message(&Message::user_text("hello")).await,
            journal.record_model_attempt(&attempt).await,
            journal.record_dispatch(&call).await,
            journal
                .record_tool_result(&ToolResult::new(&call, ToolStatus::Ok, "done", false))
                .await,
            journal.record_usage(&usage).await,
            journal.record_compaction(&compaction).await,
        ];

        for (hook, outcome) in outcomes.into_iter().enumerate() {
            assert!(outcome.is_ok(), "hook {hook}: {outcome:?}");
        }
    }
}
