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

use crate::event::AgentEvent;
use crate::message::Message;
use crate::tool::{ToolCall, ToolResult};
use crate::usage::Usage;

#[derive(Debug, Clone, thiserror::Error)]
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

impl UsageRecord {
    /// The purpose this record served; an unknown legacy word stays unknown.
    pub fn purpose(&self) -> crate::metrics::Purpose {
        crate::metrics::Purpose::from_kind(&self.kind)
    }

    /// The effective charge provenance carried by this record.
    pub fn charge_source(&self) -> crate::metrics::ChargeSource {
        self.usage.effective_charge_source()
    }

    /// Provider generation identity used for billing deduplication.
    pub fn generation_id(&self) -> Option<&str> {
        self.usage.generation_id.as_ref().map(|id| id.as_str())
    }
}

impl From<&UsageRecord> for AgentEvent {
    fn from(record: &UsageRecord) -> Self {
        Self::UsageRecorded {
            request_id: record.request_id.clone(),
            model: record.model.clone(),
            agent: record.agent.clone(),
            kind: crate::event::UsageKind::parse(&record.kind),
            input_tokens: record.usage.input_tokens,
            output_tokens: record.usage.output_tokens,
            cost_usd: record.usage.cost_usd.clone(),
            generation_id: record.generation_id().map(str::to_owned),
            cache_read_tokens: record.usage.cache_read_tokens,
            cache_write_tokens: record.usage.cache_write_tokens,
            reasoning_tokens: record.usage.reasoning_tokens,
        }
    }
}

/// Display-only provider reasoning retained for transcript replay.
///
/// The agent emits it as [`crate::event::AgentEvent::ReasoningDelta`] and
/// journals it at content boundaries. It is never a conversation message and
/// never travels in a provider request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReasoningRecord {
    pub text: String,
    /// Reasoning block ordinal within its turn, including blocks whose text was
    /// whitespace and therefore dropped from replay.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub block: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionRecord {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint: Option<crate::context::Checkpoint>,
    pub summary: String,
    /// Number of conversation messages covered by the summary projection.
    pub covered_messages: usize,
    pub model: String,
    pub chunks: u32,
}

#[async_trait]
pub trait AgentJournal: Send + Sync {
    /// Mark the turn subsequent records belong to. Implementations that store
    /// turn identity stamp their records with it; others ignore it.
    fn begin_turn(&self, _turn: u64) {}

    /// Clear the active turn once its terminal event was published.
    fn end_turn(&self, _turn: u64) {}

    async fn record_message(&self, message: &Message) -> Result<(), JournalError>;

    /// Record display-only reasoning for transcript replay.
    ///
    /// Journals that keep only conversation state leave this as a no-op; the
    /// reasoning still reaches live frontends through its event.
    async fn record_reasoning(&self, _reasoning: &ReasoningRecord) -> Result<(), JournalError> {
        Ok(())
    }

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

    /// Record one billable request's usage.
    ///
    /// Accounting and budget enforcement finish before this returns; any
    /// display events they produced are returned for the caller to publish in
    /// its own cancellation scope rather than awaited inside the journal.
    async fn record_usage(&self, usage: &UsageRecord) -> Result<Vec<AgentEvent>, JournalError>;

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

    async fn record_usage(&self, _usage: &UsageRecord) -> Result<Vec<AgentEvent>, JournalError> {
        Ok(Vec::new())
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

    #[test]
    fn metrics_legacy_roundtrip() {
        use crate::metrics::{ChargeSource, ChargesBySource, Purpose};
        use crate::usage::Decimal;

        let old = serde_json::json!({
            "request_id": "legacy-1",
            "model": "vendor/old",
            "agent": "root",
            "kind": "turn",
            "usage": {
                "input_tokens": 10,
                "output_tokens": 4,
                "cost_usd": "0.25",
                "generation_id": "gen-legacy"
            }
        });
        let record: UsageRecord = serde_json::from_value(old).expect("legacy record");

        // A record written before provenance existed stays legacy/unknown and is
        // never presented as a reported cash charge.
        assert_eq!(record.charge_source(), ChargeSource::LegacyUnknown);
        assert_eq!(record.purpose(), Purpose::Turn);

        let mut charges = ChargesBySource::default();

        charges.record_usage(&record.usage);
        assert_eq!(charges.reported_usd.value(), None);
        assert_eq!(charges.reported_usd.eligible(), 0);
        assert_eq!(
            charges.legacy_unknown.value().map(Decimal::render),
            Some("0.25".to_owned())
        );

        let roundtrip = serde_json::to_value(&record).expect("serialize legacy");

        assert!(roundtrip["usage"].get("charge_source").is_none());
        let again: UsageRecord = serde_json::from_value(roundtrip).expect("decode legacy");

        assert_eq!(again.charge_source(), ChargeSource::LegacyUnknown);

        let no_cost: UsageRecord = serde_json::from_value(serde_json::json!({
            "request_id": "legacy-2",
            "model": "vendor/old",
            "agent": "root",
            "kind": "unknown_purpose",
            "usage": { "input_tokens": 7 }
        }))
        .expect("legacy record without cost");

        assert_eq!(no_cost.charge_source(), ChargeSource::Unavailable);
        assert_eq!(no_cost.purpose(), Purpose::LegacyUnknown);
    }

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
            checkpoint: None,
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
            journal.record_usage(&usage).await.map(|_| ()),
            journal.record_compaction(&compaction).await,
        ];

        for (hook, outcome) in outcomes.into_iter().enumerate() {
            assert!(outcome.is_ok(), "hook {hook}: {outcome:?}");
        }
    }
}
