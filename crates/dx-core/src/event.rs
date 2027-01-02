use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::TurnFinishReason;
use crate::content::ImageInput;
use crate::subagent::ChildStatus;
use crate::swarm::SwarmPhase;
use crate::task::TaskState;
use crate::tool::{ToolDisplayFacts, ToolStatus};

/// Where a user message came from. Derived from the driver's intake path, not
/// from the model: a submitted prompt, an in-turn steer, or a queued follow-up.
/// Child reports are injected directly into the conversation and announce
/// themselves with [`AgentEvent::AgentNoticeDelivered`], not as user input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserMessageSource {
    Submitted,
    Steered,
    Queued,
    /// A message another agent or the user addressed to a member, delivered
    /// into its conversation. A frontend draws it as a received block, not as a
    /// turn the member's own user typed.
    Delivered,
    /// Instructions dx wrote for the conversation, not text the user typed: the
    /// message a `/swarm` starts a coordinator with. A frontend draws it as a
    /// card of its own instead of echoing it as the user's own line.
    Swarm,
}

/// A skill the user explicitly invoked from the composer.
///
/// It travels beside the formatted prompt so the transcript can keep the
/// compact user invocation and its expandable instructions without parsing
/// model-facing text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillInvocation {
    pub name: String,
    pub value: Option<String>,
}

impl SkillInvocation {
    pub fn new(name: impl Into<String>, value: Option<String>) -> Self {
        let value = value
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty());

        Self {
            name: name.into(),
            value,
        }
    }

    /// The compact user-visible command, e.g. `/skill:review src/ui.rs`.
    pub fn label(&self) -> String {
        match &self.value {
            Some(value) => format!("/skill:{} {value}", self.name),
            None => format!("/skill:{}", self.name),
        }
    }
}

/// One explicitly invoked skill prepared at admission and carried beside its
/// formatted prompt until delivery.
///
/// The version binds the queued invocation to the document and source that
/// were authorized when it was admitted, so later delivery can refuse changed
/// content instead of silently running it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillActivation {
    pub invocation: SkillInvocation,
    /// The formatted prompt was truncated to the output limit.
    #[serde(default, skip_serializing_if = "is_false")]
    pub truncated: bool,
    /// Authorized target id; `None` is the root session.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// Discovery source label authorized at admission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Digest of the authorized document, source label and directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

impl SkillActivation {
    pub fn new(
        invocation: SkillInvocation,
        truncated: bool,
        target: Option<String>,
        source: Option<String>,
        version: Option<String>,
    ) -> Self {
        Self {
            invocation,
            truncated,
            target,
            source,
            version,
        }
    }

    /// The compact user-visible command.
    pub fn label(&self) -> String {
        self.invocation.label()
    }
}

/// One steering input extracted at a turn boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingSteer {
    pub text: String,
    pub skill: Option<SkillActivation>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Role of one restored transcript entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum HistoryRole {
    User,
    Assistant,
    /// Display-only provider reasoning restored from the journal ahead of the
    /// message or turn it preceded.
    Reasoning,
    Tool,
    #[default]
    Info,
    /// A message another agent or the user delivered to a member, which a
    /// frontend draws as a received block rather than a user prompt.
    Message,
    /// The instructions dx wrote when `/swarm` opened a coordinator. The model
    /// conversation keeps the full prompt; the transcript draws a safe label
    /// without the generated swarm name.
    Swarm,
    /// A user skill invocation, journaled beside a formatted skill prompt.
    Skill,
    /// A display-only terminal failure of the member view, rebuilt from the
    /// member's failure record outside the model conversation.
    Error,
}

impl HistoryRole {
    /// The safe human label for [`Self::Swarm`], shared by the history
    /// projection and the transcript renderer.
    pub const SWARM_STARTED: &'static str = "swarm started";
}

/// Stable identity of one transcript occurrence within a view turn.
///
/// The turn and ordinal for the entry's role scope it to the view that
/// produced it. Repeated identical text keeps distinct occurrences because the
/// ordinal differs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct OccurrenceId {
    pub turn: u64,
    pub role: HistoryRole,
    pub ordinal: u64,
}

impl OccurrenceId {
    pub fn new(turn: u64, role: HistoryRole, ordinal: u64) -> Self {
        Self {
            turn,
            role,
            ordinal,
        }
    }
}

/// Identity of one tool call scoped to its turn, parent and dispatch ordinal.
///
/// Equality and hashing use the turn and dispatch occurrence, not the display
/// call id: a journal replay may rename a reused provider call id while the
/// live stream still carries the raw id, and both must resolve to this slot.
#[derive(Debug, Clone, Default)]
pub struct ScopedCallId {
    pub turn: u64,
    pub call_id: String,
    /// Dispatch occurrence within the turn and parent scope.
    pub occurrence: u64,
    pub parent_call_id: Option<String>,
    pub parent_occurrence: Option<u64>,
}

impl PartialEq for ScopedCallId {
    fn eq(&self, other: &Self) -> bool {
        self.turn == other.turn
            && self.occurrence == other.occurrence
            && self.parent_occurrence == other.parent_occurrence
    }
}

impl Eq for ScopedCallId {}

impl std::hash::Hash for ScopedCallId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.turn.hash(state);
        self.occurrence.hash(state);
        self.parent_occurrence.hash(state);
    }
}

impl PartialOrd for ScopedCallId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ScopedCallId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.turn, self.parent_occurrence, self.occurrence).cmp(&(
            other.turn,
            other.parent_occurrence,
            other.occurrence,
        ))
    }
}

impl ScopedCallId {
    pub fn top_level(turn: u64, call_id: impl Into<String>, occurrence: u64) -> Self {
        Self {
            turn,
            call_id: call_id.into(),
            occurrence,
            parent_call_id: None,
            parent_occurrence: None,
        }
    }

    pub fn nested(
        turn: u64,
        parent_call_id: impl Into<String>,
        parent_occurrence: u64,
        call_id: impl Into<String>,
        occurrence: u64,
    ) -> Self {
        Self {
            turn,
            call_id: call_id.into(),
            occurrence,
            parent_call_id: Some(parent_call_id.into()),
            parent_occurrence: Some(parent_occurrence),
        }
    }
}

/// Identity attached to one display row rebuilt from history.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HistoryIdentity {
    pub occurrence: OccurrenceId,
    pub call: Option<ScopedCallId>,
}

/// Identity attached by the event producer to one live event.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct EventIdentity {
    pub occurrence: Option<OccurrenceId>,
    /// Inclusive start and exclusive end byte offsets of a streamed fragment.
    pub byte_span: Option<(u64, u64)>,
    pub call: Option<ScopedCallId>,
}

/// Bytes of one reasoning occurrence covered by a snapshot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningCoverage {
    pub occurrence: OccurrenceId,
    pub bytes: u64,
}

/// The committed journal records one snapshot actually covered.
///
/// It is built from the records parsed for the snapshot, never from a counter
/// sampled after I/O. Live events compare their own identities against this
/// boundary: covered fragments are skipped or replayed only as their
/// uncovered suffix.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SnapshotBoundary {
    /// Journal records the snapshot read and committed.
    pub records: u64,
    /// Occurrence identities of every committed row in the snapshot.
    pub entries: Vec<OccurrenceId>,
    /// Reasoning occurrences and the byte length the snapshot covered.
    pub reasoning: Vec<ReasoningCoverage>,
    /// Scoped calls whose dispatch the snapshot covers.
    pub calls: Vec<ScopedCallId>,
}

impl SnapshotBoundary {
    /// Whether the snapshot already covers this committed occurrence.
    pub fn covers_entry(&self, occurrence: OccurrenceId) -> bool {
        self.entries.binary_search(&occurrence).is_ok()
    }

    /// Bytes of a reasoning occurrence the snapshot already covers.
    pub fn reasoning_bytes(&self, occurrence: OccurrenceId) -> Option<u64> {
        self.reasoning
            .binary_search_by_key(&occurrence, |coverage| coverage.occurrence)
            .ok()
            .map(|index| self.reasoning[index].bytes)
    }

    /// Whether the snapshot already covers this scoped call.
    pub fn covers_call(&self, call: &ScopedCallId) -> bool {
        self.calls.binary_search(call).is_ok()
    }

    /// Build a boundary from entries a journal reader actually produced.
    pub fn from_entries(records: u64, entries: &[HistoryEntry]) -> Self {
        let mut boundary = Self {
            records,
            entries: Vec::with_capacity(entries.len()),
            reasoning: Vec::new(),
            calls: Vec::with_capacity(entries.len()),
        };

        for entry in entries {
            let occurrence = entry.identity.occurrence;
            boundary.entries.push(occurrence);
            if entry.role == HistoryRole::Reasoning {
                boundary.reasoning.push(ReasoningCoverage {
                    occurrence,
                    bytes: entry.text.len() as u64,
                });
            }
            if let Some(call) = &entry.identity.call {
                boundary.calls.push(call.clone());
            }
        }

        boundary.entries.sort_unstable();
        boundary.entries.dedup();
        boundary.calls.sort_unstable();
        boundary.calls.dedup();
        boundary
            .reasoning
            .sort_unstable_by_key(|item| item.occurrence);
        let mut write = 0;
        for read in 0..boundary.reasoning.len() {
            if write > 0
                && boundary.reasoning[write - 1].occurrence == boundary.reasoning[read].occurrence
            {
                let bytes = boundary.reasoning[read].bytes;
                if bytes > boundary.reasoning[write - 1].bytes {
                    boundary.reasoning[write - 1].bytes = bytes;
                }
            } else {
                if write != read {
                    boundary.reasoning.swap(write, read);
                }
                write += 1;
            }
        }
        boundary.reasoning.truncate(write);

        boundary
    }
}

/// Lifecycle of a managed background process, as published on
/// [`AgentEvent::ProcessStatus`].
///
/// The process manager in `dx-tools` owns the transitions; the enum lives
/// here so a frontend can match a state instead of a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
    Running,
    Exited,
    Signalled,
    Failed,
}

impl ProcessState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Signalled => "signalled",
            Self::Failed => "failed",
        }
    }
}

/// One entry from an existing session, rendered by a frontend on resume.
///
/// This travels on a frontend's own bus and is never serialized: the journal
/// stores messages, tool results, and display-only reasoning, not this
/// rendering of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub compaction: Option<Box<crate::context::Projection>>,
    pub nested_audit: Vec<crate::codemode::AuditCall>,
    pub role: HistoryRole,
    pub text: String,
    /// Images that belonged to this message, in their original order.
    pub images: Vec<ImageInput>,
    pub tool: Option<String>,
    pub arguments: Option<serde_json::Value>,
    pub status: Option<ToolStatus>,
    pub truncated: bool,
    /// The call this row answers, when it answers one. A member view carries it
    /// so the result that arrives later completes the restored row instead of
    /// adding a second card for the same call.
    pub call_id: Option<String>,
    /// A call the journal dispatched and never answered. The member view draws
    /// it as running rather than as an unknown outcome.
    pub running: bool,
    /// Identity of the delivery that produced a received message, when the
    /// journal recorded one. It lets the view merge the live event for the
    /// same delivery without matching on its text.
    pub delivery_id: Option<String>,
    /// Display-only file facts attached to a tool result; absent for rows that
    /// have none or predate the field.
    pub facts: Option<ToolDisplayFacts>,
    /// Typed skill invocation metadata for a user skill row, kept outside the
    /// prompt text so journal replay never infers it from XML.
    pub skill: Option<SkillInvocation>,
    /// Stable occurrence and scoped call identity for ordered display merge.
    pub identity: HistoryIdentity,
}

impl HistoryEntry {
    /// One display-only member failure row, projected outside model messages.
    pub fn member_failure(message: impl Into<String>) -> Self {
        Self::display_row(HistoryRole::Error, message.into())
    }

    pub fn checkpoint(projection: crate::context::Projection) -> Self {
        let mut row = Self::display_row(HistoryRole::Info, String::new());
        row.compaction = Some(Box::new(projection));
        row
    }

    fn display_row(role: HistoryRole, text: String) -> Self {
        Self {
            compaction: None,
            nested_audit: Vec::new(),
            role,
            text,
            images: Vec::new(),
            tool: None,
            arguments: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
            facts: None,
            skill: None,
            identity: HistoryIdentity {
                occurrence: OccurrenceId::new(0, role, 1),
                call: None,
            },
        }
    }
}

/// One display-only terminal failure of a member, kept outside the model
/// conversation and keyed by agent and turn.
///
/// The child journal stores it when one exists, and the session also keeps one
/// bounded per-agent fallback. Its message is already sanitized and bounded so
/// a raw provider body is never journaled or copied into the transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberFailureRecord {
    pub agent: String,
    pub turn: u64,
    pub message: String,
    /// Nested-event ordinal in the member stream when the failure occurred.
    #[serde(default)]
    pub position: u64,
    /// Whether the member failed before its first turn could run (admission or
    /// bootstrap refusal), as opposed to a launched member that later failed.
    #[serde(default)]
    pub launch: bool,
}

impl MemberFailureRecord {
    /// The live event carrying this terminal failure to frontends.
    pub fn event(&self) -> AgentEvent {
        AgentEvent::MemberFailure {
            agent: self.agent.clone(),
            turn: self.turn,
            message: self.message.clone(),
            position: self.position,
            launch: self.launch,
        }
    }
}

/// One display-only reasoning block restored from a journal, placed before the
/// conversation message at `before_message`.
///
/// It is display state only: the stored reasoning never becomes a conversation
/// message and is never sent back to a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryReasoning {
    /// Number of conversation messages that precede this reasoning block.
    pub before_message: usize,
    pub text: String,
    /// Turn and block occurrence of this reasoning block.
    pub occurrence: OccurrenceId,
}

/// Why a usage record was written.
///
/// The journal keeps the kind as an open-ended word, so a replay converts
/// instead of reinterpreting: [`UsageKind::parse`] never fails, and a word this
/// build does not name survives a serialize/deserialize round trip unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum UsageKind {
    /// The session's own turn.
    Turn,
    /// A side question asked with `/btw`.
    Btw,
    /// The summarizer's own request.
    Compaction,
    /// A transient session-warming keep-alive request.
    Warming,
    /// A purpose this build does not name.
    Other(UnnamedKind),
}

/// A kind word this build does not name.
///
/// Its field is private and there is no constructor, so [`UsageKind::parse`] and
/// [`InputKind::parse`] are the only way to obtain one. That is what keeps every
/// kind round-tripping through its word: a word this build names can never be
/// wrapped in an unnamed kind, so decoding a serialized kind always returns the
/// value it was encoded from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnnamedKind(String);

impl UnnamedKind {
    /// The word, as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl UsageKind {
    /// Read a kind word, keeping one this build does not name.
    pub fn parse(value: &str) -> Self {
        match value {
            "turn" => Self::Turn,
            "btw" => Self::Btw,
            "compaction" => Self::Compaction,
            "warming" => Self::Warming,
            other => Self::Other(UnnamedKind(other.to_owned())),
        }
    }

    /// The word written for this kind.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Turn => "turn",
            Self::Btw => "btw",
            Self::Compaction => "compaction",
            Self::Warming => "warming",
            Self::Other(value) => value.as_str(),
        }
    }
}

impl From<String> for UsageKind {
    fn from(value: String) -> Self {
        Self::parse(&value)
    }
}

impl From<UsageKind> for String {
    fn from(kind: UsageKind) -> Self {
        kind.as_str().to_owned()
    }
}

/// An absent kind decodes to the empty word, exactly as the untyped field did.
impl Default for UsageKind {
    fn default() -> Self {
        Self::parse("")
    }
}

/// What a frontend has to answer before a turn can continue.
///
/// Like [`UsageKind`], a word this build does not name is kept rather than
/// dropped, so the public schema stays additive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum InputKind {
    /// A structured question from `ask_user_question`.
    Question,
    /// A kind this build does not name.
    Other(UnnamedKind),
}

impl InputKind {
    /// Read a kind word, keeping one this build does not name.
    pub fn parse(value: &str) -> Self {
        match value {
            "question" => Self::Question,
            other => Self::Other(UnnamedKind(other.to_owned())),
        }
    }

    /// The word written for this kind.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Question => "question",
            Self::Other(value) => value.as_str(),
        }
    }
}

impl From<String> for InputKind {
    fn from(value: String) -> Self {
        Self::parse(&value)
    }
}

impl From<InputKind> for String {
    fn from(kind: InputKind) -> Self {
        kind.as_str().to_owned()
    }
}

/// Everything the agent loop and the tools publish about a turn.
///
/// These variants are the public, versioned JSONL schema the headless renderers
/// write, so keep tag and field names stable and additive. Frontend-only state —
/// queue, pending images, restored transcript, and display progress — travels on the
/// frontend's own bus type instead, so adding a screen feature never changes
/// this schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    TurnStarted {
        turn: u64,
    },
    ModelStarted {
        model: String,
        step: u32,
    },
    /// Display-only reasoning text from the provider. It is journaled as its
    /// own display-only record for transcript replay, but never inserted into
    /// the conversation or sent back to a provider.
    ReasoningDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    TextCompleted {
        text: String,
    },
    ToolCallStarted {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<String>,
        tool: String,
        arguments: serde_json::Value,
    },
    /// Display-only output captured while a tool is still running. It is never
    /// journaled; the final `ToolResult` remains authoritative.
    ToolProgress {
        call_id: String,
        chunk: String,
        truncated: bool,
    },
    ToolResult {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<String>,
        /// Bounded nested arguments, so a member view can recover a missed start.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nested_arguments: Option<serde_json::Value>,
        tool: String,
        status: ToolStatus,
        content: String,
        truncated: bool,
        /// The managed process this result started, when the tool launched one.
        /// A frontend can bind later display-only progress to the same card.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        process_id: Option<String>,
        /// Images the tool returned, stored in session-owned storage. A frontend
        /// renders them under the card; the model sees them through the request
        /// the transport builds.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageInput>,
        /// Display-only file facts (paths, line ranges, counts) for the
        /// transcript. Never part of model-facing text or provider bodies.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        facts: Option<ToolDisplayFacts>,
    },
    /// A user-authored message that entered the conversation. Emitted after the
    /// journal append so every frontend can echo it exactly once.
    UserMessage {
        text: String,
        source: UserMessageSource,
        /// Identity of the delivery that produced this message, when another
        /// agent or the user delivered it. A view uses it to recognize the
        /// journal record it already has instead of matching the text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery_id: Option<String>,
        /// Images submitted with this message. A frontend uses them to render
        /// the transcript block.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageInput>,
        /// The typed skill invocation this message carries, when the user
        /// explicitly activated a skill for it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skill: Option<SkillInvocation>,
        /// The formatted skill prompt was truncated to the output limit.
        #[serde(default, skip_serializing_if = "is_false")]
        skill_truncated: bool,
    },
    /// A child agent started. The dashboard counts it from here.
    AgentSpawned {
        agent: String,
        role: String,
        isolation: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<String>,
    },
    /// One event produced by a child agent, wrapped so a frontend can attribute
    /// it without the root transcript absorbing the child's output.
    AgentEvent {
        agent: String,
        event: Box<AgentEvent>,
    },
    /// A child agent stopped, with the report its parent received.
    AgentFinished {
        agent: String,
        role: String,
        status: ChildStatus,
        summary: String,
        steps: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        elapsed_ms: u64,
    },
    /// A member's lifecycle state changed.
    ///
    /// Display only: the report of the turn that caused the change travels as
    /// [`AgentEvent::AgentFinished`], and this only says what the member is
    /// doing now.
    MemberState {
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        status: ChildStatus,
        /// Waiting for a concurrency slot.
        #[serde(default)]
        queued: bool,
    },
    /// A member was removed. Its journal, worktree, and branch stay on disk.
    MemberRemoved {
        agent: String,
    },
    /// A member's model changed for its next turn.
    MemberModel {
        agent: String,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
    },
    /// A completion notice entered the parent's conversation.
    AgentNoticeDelivered {
        agent: String,
    },
    /// A background-process notice entered the conversation.
    ProcessNoticeDelivered {
        process_id: String,
    },
    /// The task graph changed. Emitted after the journal append.
    TaskChanged {
        id: String,
        title: String,
        state: TaskState,
        blocked: bool,
    },
    ProcessStarted {
        process_id: String,
        command: String,
    },
    ProcessStatus {
        process_id: String,
        state: ProcessState,
        exit_code: Option<i32>,
    },
    UsageRecorded {
        #[serde(default)]
        request_id: String,
        model: String,
        #[serde(default)]
        agent: String,
        #[serde(default)]
        kind: UsageKind,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cost_usd: Option<String>,
        generation_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_write_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_tokens: Option<u64>,
    },
    Warning {
        message: String,
    },
    CompactionStarted {
        estimated_tokens: u64,
        context_limit: u64,
    },
    CompactionFinished {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checkpoint: Option<crate::context::Checkpoint>,
        covered_messages: usize,
        summary_chars: usize,
        summary: String,
        estimated_tokens: u64,
    },
    /// A compaction pass ended without replacing the existing projection.
    CompactionFailed {
        message: String,
    },
    PlanPresented {
        plan: String,
    },
    TurnFinished {
        turn: u64,
        reason: TurnFinishReason,
    },
    Error {
        message: String,
    },
    /// A member's terminal failure, displayed outside the model conversation.
    /// The message is already sanitized and bounded at the session boundary.
    MemberFailure {
        agent: String,
        #[serde(default)]
        turn: u64,
        message: String,
        /// Nested-event ordinal in the member stream at failure time.
        #[serde(default)]
        position: u64,
        /// True for a failed admission or bootstrap launch.
        #[serde(default)]
        launch: bool,
    },
    InputRequired {
        kind: InputKind,
        detail: String,
    },
    /// A swarm board post. Emitted after the journal append, so a resumed
    /// session and a live one see the same posts in the same order.
    BoardPosted {
        swarm: String,
        id: u64,
        /// When the board numbered the post, in unix milliseconds.
        at_ms: u64,
        from: String,
        to: Vec<String>,
        text: String,
        done: bool,
    },
    SwarmStarted {
        name: String,
        budget_usd: String,
    },
    /// The coordinator marked the swarm done; members may still be working.
    SwarmDone {
        name: String,
    },
    SwarmFinished {
        name: String,
        spent_usd: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        integration_branch: Option<String>,
    },
    SwarmBudget {
        name: String,
        budget_usd: String,
        spent_usd: String,
        exhausted: bool,
    },
    /// Swarm completion in the JSONL v1 schema. Current `dx run` rejects
    /// swarm commands and does not emit this record.
    RunFinished {
        /// `done`, `quiescent`, `budget_exhausted`, `input_required`,
        /// `interrupted`, or `failed`.
        stop_reason: String,
        swarm: SwarmSummary,
    },
}

/// A snapshot of the swarm at run completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmSummary {
    pub name: String,
    pub phase: SwarmPhase,
    pub budget_usd: String,
    pub spent_usd: String,
}

/// Where a producer publishes one event.
///
/// Publication is awaitable so a bounded transport can make producers wait for
/// capacity instead of dropping or blocking a runtime worker. `failure` is the
/// provider failure paired with an error event; it travels beside the event and
/// is never serialized into [`AgentEvent`]. Returning `false` means cancellation
/// interrupted the wait or the receiver went away.
#[async_trait]
pub trait EventSink: Send + Sync {
    async fn publish(
        &self,
        event: AgentEvent,
        failure: Option<(&'static str, crate::error::ProviderFailure)>,
        cancel: &CancellationToken,
    ) -> bool;

    /// Publish a session-wide notification without member event nesting.
    ///
    /// Accounting notifications such as swarm budget changes and exhaustion
    /// board posts belong at the top of the session stream even when they are
    /// raised by a member. A nested sink overrides this to bypass its wrapper.
    async fn publish_notification(&self, event: AgentEvent, cancel: &CancellationToken) -> bool {
        self.publish(event, None, cancel).await
    }
}

/// One record delivered by [`BoundedEventSink`].
///
/// Failure metadata is kept beside its event for direct engine tests and is
/// never part of the serialized [`AgentEvent`].
#[derive(Debug, Clone, PartialEq)]
pub struct BoundedEvent {
    pub seq: u64,
    pub event: AgentEvent,
    pub failure: Option<(&'static str, crate::error::ProviderFailure)>,
}

/// A bounded sink for direct engine tests.
///
/// Production sessions use the application publisher; this is the core-only
/// equivalent that keeps capacity and sequence assignment together so tests can
/// exercise real backpressure and cancellation without a frontend.
#[derive(Debug)]
pub struct BoundedEventSink {
    sender: mpsc::Sender<BoundedEvent>,
    next_seq: Mutex<u64>,
}

impl BoundedEventSink {
    /// Create a bounded sink and its receiver.
    ///
    /// # Panics
    ///
    /// Panics when `capacity` is zero, like [`mpsc::channel`].
    pub fn new(capacity: usize) -> (Arc<Self>, mpsc::Receiver<BoundedEvent>) {
        let (sender, receiver) = mpsc::channel(capacity);

        (
            Arc::new(Self {
                sender,
                next_seq: Mutex::new(1),
            }),
            receiver,
        )
    }

    /// Build an emitter scoped to `cancel` over this sink.
    pub fn emitter(self: &Arc<Self>, cancel: CancellationToken) -> EventEmitter {
        EventEmitter::from_sink(Arc::clone(self) as Arc<dyn EventSink>, cancel)
    }
}

#[async_trait]
impl EventSink for BoundedEventSink {
    async fn publish(
        &self,
        event: AgentEvent,
        failure: Option<(&'static str, crate::error::ProviderFailure)>,
        cancel: &CancellationToken,
    ) -> bool {
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return false,
            permit = self.sender.reserve() => match permit {
                Ok(permit) => permit,
                Err(_) => return false,
            },
        };

        let mut next = self
            .next_seq
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let seq = *next;
        *next += 1;

        permit.send(BoundedEvent {
            seq,
            event,
            failure,
        });
        true
    }
}

/// Producer side of the event stream.
///
/// Clones share a sink, but can carry distinct cancellation scopes and failure routes.
#[derive(Clone)]
pub struct EventEmitter {
    sink: Arc<dyn EventSink>,
    cancel: CancellationToken,
    failure_route: Option<&'static str>,
}

impl std::fmt::Debug for EventEmitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventEmitter")
            .field("cancelled", &self.cancel.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl EventEmitter {
    /// Build an emitter over a bounded or application sink, scoped to `cancel`.
    pub fn from_sink(sink: Arc<dyn EventSink>, cancel: CancellationToken) -> Self {
        Self {
            sink,
            cancel,
            failure_route: None,
        }
    }

    /// A copy of this emitter with its own cancellation scope.
    ///
    /// The sink and failure route stay shared; cancellation interrupts a wait
    /// for capacity in this scope without affecting another producer.
    pub fn scoped(&self, cancel: CancellationToken) -> Self {
        let mut emitter = self.clone();
        emitter.cancel = cancel;
        emitter
    }

    /// Attach the route named in provider-failure metadata for this scope.
    pub fn with_failure_route(&self, route: &'static str) -> Self {
        let mut emitter = self.clone();
        emitter.failure_route = Some(route);
        emitter
    }

    pub async fn send(&self, event: AgentEvent) -> bool {
        self.sink.publish(event, None, &self.cancel).await
    }

    /// Session-wide notifications bypass member nesting.
    pub async fn send_notification(&self, event: AgentEvent) -> bool {
        self.sink.publish_notification(event, &self.cancel).await
    }

    pub(crate) async fn send_turn_error(&self, error: &crate::AgentError) {
        let category = match error {
            crate::AgentError::Provider(error) => error.category(),
            _ => None,
        };

        let event = AgentEvent::Error {
            message: error.to_string(),
        };
        self.sink
            .publish(event, self.failure_route.zip(category), &self.cancel)
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::task::Poll;

    use futures_util::poll;

    use crate::AgentError;
    use crate::error::{ProviderError, ProviderFailure};

    const PRODUCERS: usize = 8;
    const PER_PRODUCER: usize = 250;
    const ROUNDS: usize = 20;

    fn event(index: usize) -> AgentEvent {
        AgentEvent::Warning {
            message: format!("event-{index}"),
        }
    }

    #[test]
    fn concurrent_producers_deliver_events_in_sequence_order() {
        for round in 0..ROUNDS {
            let (sink, mut receiver) = BoundedEventSink::new(PRODUCERS * PER_PRODUCER);
            let emitter = sink.emitter(CancellationToken::new());
            let barrier = Arc::new(Barrier::new(PRODUCERS));

            let producers: Vec<_> = (0..PRODUCERS)
                .map(|producer| {
                    let emitter = emitter.clone();
                    let barrier = Arc::clone(&barrier);

                    std::thread::spawn(move || {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .build()
                            .expect("test runtime");

                        barrier.wait();

                        for index in 0..PER_PRODUCER {
                            runtime.block_on(emitter.send(AgentEvent::Warning {
                                message: format!("{producer}:{index}"),
                            }));
                        }
                    })
                })
                .collect();

            for producer in producers {
                producer.join().expect("producer thread");
            }

            let mut expected = 1;

            while let Ok(event) = receiver.try_recv() {
                assert_eq!(
                    event.seq, expected,
                    "round {round}: producer delivered {} after {expected}",
                    event.seq
                );
                expected += 1;
            }

            assert_eq!(
                expected,
                (PRODUCERS * PER_PRODUCER + 1) as u64,
                "round {round}: every event reached the consumer"
            );
        }
    }

    #[tokio::test]
    async fn bounded_publication_stalled_producer_resumes_in_order() {
        let (sink, mut receiver) = BoundedEventSink::new(1);
        let emitter = sink.emitter(CancellationToken::new());

        assert!(emitter.send(event(1)).await, "first event takes the slot");

        let mut second = Box::pin(emitter.send(event(2)));
        assert!(matches!(poll!(second.as_mut()), Poll::Pending));

        let first = receiver.recv().await.expect("first record");
        assert_eq!(first.seq, 1);
        assert_eq!(first.event, event(1));

        assert!(matches!(poll!(second.as_mut()), Poll::Ready(true)));

        let second = receiver.recv().await.expect("second record");
        assert_eq!(second.seq, 2);
        assert_eq!(second.event, event(2));

        assert!(emitter.send(event(3)).await);
        let third = receiver.recv().await.expect("third record");
        assert_eq!(third.seq, 3);
        assert_eq!(third.event, event(3));
    }

    #[tokio::test]
    async fn bounded_publication_cancellation_interrupts_blocked_reserve_without_gap() {
        let (sink, mut receiver) = BoundedEventSink::new(1);
        let emitter = sink.emitter(CancellationToken::new());

        assert!(emitter.send(event(1)).await);

        let cancel = CancellationToken::new();
        let mut blocked = Box::pin(sink.publish(
            event(2),
            Some(("route", ProviderFailure::QuotaExhausted)),
            &cancel,
        ));
        assert!(matches!(poll!(blocked.as_mut()), Poll::Pending));

        cancel.cancel();
        assert!(matches!(poll!(blocked.as_mut()), Poll::Ready(false)));

        let first = receiver.recv().await.expect("first record");
        assert_eq!(first.seq, 1);

        assert!(emitter.send(event(3)).await);
        let second = receiver.recv().await.expect("second record");
        assert_eq!(
            second.seq, 2,
            "cancelled reserve must not consume a sequence number"
        );
        assert_eq!(second.event, event(3));
    }

    #[tokio::test]
    async fn bounded_publication_dropped_receiver_releases_all_senders() {
        let (sink, receiver) = BoundedEventSink::new(1);
        let first = sink.emitter(CancellationToken::new());
        let second = sink.emitter(CancellationToken::new());

        assert!(first.send(event(1)).await);

        let cancel = CancellationToken::new();
        let mut blocked = Box::pin(second.send(event(2)));
        assert!(matches!(poll!(blocked.as_mut()), Poll::Pending));

        drop(receiver);

        assert!(matches!(poll!(blocked.as_mut()), Poll::Ready(false)));
        assert!(!first.send(event(3)).await);
        assert!(!second.send(event(4)).await);
        assert!(!sink.publish(event(5), None, &cancel).await);
    }

    #[tokio::test]
    async fn bounded_publication_concurrent_failure_and_tool_progress_retain_identities() {
        let (sink, mut receiver) = BoundedEventSink::new(1);
        let failures = sink
            .emitter(CancellationToken::new())
            .with_failure_route("test-route");
        let progress = sink.emitter(CancellationToken::new());
        let categories = [
            ProviderFailure::QuotaExhausted,
            ProviderFailure::CreditsExhausted,
            ProviderFailure::PolicyBlocked,
            ProviderFailure::ContextOverflow,
        ];

        let error_task = tokio::spawn(async move {
            for index in 0..8_usize {
                let error = AgentError::Provider(
                    ProviderError::Other(format!("failure-{index}"))
                        .classified(Some(categories[index % categories.len()])),
                );

                failures.send_turn_error(&error).await;
            }
        });
        let progress_task = tokio::spawn(async move {
            for index in 0..8_usize {
                assert!(
                    progress
                        .send(AgentEvent::ToolProgress {
                            call_id: "call-1".to_owned(),
                            chunk: format!("chunk-{index}"),
                            truncated: false,
                        })
                        .await
                );
            }
        });

        let mut seen_errors = 0;
        let mut seen_progress = 0;
        let mut expected_seq = 1;

        for _ in 0..16 {
            let record = receiver.recv().await.expect("record");
            assert_eq!(record.seq, expected_seq);
            expected_seq += 1;

            match record.event {
                AgentEvent::Error { message } => {
                    let failure = record.failure.expect("failure metadata beside its error");
                    assert_eq!(failure.0, "test-route");
                    let index = message
                        .strip_prefix("failure-")
                        .and_then(|value| value.parse::<usize>().ok())
                        .expect("failure identity");
                    assert_eq!(failure.1, categories[index % categories.len()]);
                    seen_errors += 1;
                }
                AgentEvent::ToolProgress { chunk, .. } => {
                    assert!(
                        record.failure.is_none(),
                        "progress carries no failure metadata"
                    );
                    assert!(chunk.starts_with("chunk-"), "{chunk}");
                    seen_progress += 1;
                }
                other => panic!("unexpected event {other:?}"),
            }
        }

        error_task.await.expect("failure producer");
        progress_task.await.expect("progress producer");
        assert_eq!(seen_errors, 8);
        assert_eq!(seen_progress, 8);
        assert_eq!(expected_seq, 17);
    }

    fn boundary_entry(
        role: HistoryRole,
        occurrence: OccurrenceId,
        text: &str,
        call: Option<ScopedCallId>,
    ) -> HistoryEntry {
        HistoryEntry {
            compaction: None,
            nested_audit: Vec::new(),
            role,
            text: text.to_owned(),
            images: Vec::new(),
            tool: None,
            arguments: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
            facts: None,
            skill: None,
            identity: HistoryIdentity { occurrence, call },
        }
    }

    #[test]
    fn snapshot_boundary_dedups_and_keeps_max_reasoning_bytes() {
        let assistant = OccurrenceId::new(1, HistoryRole::Assistant, 1);
        let reasoning = OccurrenceId::new(1, HistoryRole::Reasoning, 1);
        let call_scope = ScopedCallId::top_level(1, "call-a", 1);
        let renamed_scope = ScopedCallId::top_level(1, "renamed-a", 1);
        let other_scope = ScopedCallId::nested(1, "call-a", 1, "call-b", 2);
        let entries = vec![
            boundary_entry(HistoryRole::Assistant, assistant, "answer", None),
            boundary_entry(
                HistoryRole::Reasoning,
                reasoning,
                "longer thought",
                Some(call_scope.clone()),
            ),
            boundary_entry(HistoryRole::Reasoning, reasoning, "short", None),
            boundary_entry(HistoryRole::Reasoning, reasoning, "mid", None),
            boundary_entry(HistoryRole::Assistant, assistant, "answer", None),
            boundary_entry(
                HistoryRole::Tool,
                OccurrenceId::new(1, HistoryRole::Tool, 2),
                "result",
                Some(renamed_scope),
            ),
            boundary_entry(
                HistoryRole::Tool,
                OccurrenceId::new(1, HistoryRole::Tool, 3),
                "nested",
                Some(other_scope.clone()),
            ),
        ];

        let boundary = SnapshotBoundary::from_entries(9, &entries);

        assert_eq!(boundary.records, 9);
        assert_eq!(boundary.entries.len(), 4);
        assert!(boundary.covers_entry(assistant));
        assert!(boundary.covers_entry(reasoning));
        assert!(!boundary.covers_entry(OccurrenceId::new(1, HistoryRole::Assistant, 4)));
        assert_eq!(
            boundary.reasoning,
            vec![ReasoningCoverage {
                occurrence: reasoning,
                bytes: "longer thought".len() as u64,
            }]
        );
        assert_eq!(
            boundary.reasoning_bytes(reasoning),
            Some("longer thought".len() as u64)
        );
        assert_eq!(
            boundary.reasoning_bytes(OccurrenceId::new(1, HistoryRole::Reasoning, 2)),
            None
        );
        assert_eq!(boundary.calls.len(), 2);
        assert!(boundary.covers_call(&ScopedCallId::top_level(1, "any-name", 1)));
        assert!(boundary.covers_call(&other_scope));
        assert!(!boundary.covers_call(&ScopedCallId::top_level(2, "call-a", 1)));
        assert!(!boundary.covers_call(&ScopedCallId::top_level(1, "call-a", 3)));
    }

    #[test]
    fn snapshot_boundary_large_history_matches_sorted_expectation() {
        const COUNT: u64 = 4096;

        let entries: Vec<_> = (1..=COUNT)
            .map(|ordinal| {
                let role = if ordinal % 4 == 0 {
                    HistoryRole::Reasoning
                } else {
                    HistoryRole::Tool
                };
                let occurrence = OccurrenceId::new(2, role, ordinal);
                let call = (ordinal % 2 == 0)
                    .then(|| ScopedCallId::top_level(2, format!("call-{ordinal}"), ordinal));
                boundary_entry(role, occurrence, "payload", call)
            })
            .collect();

        let boundary = SnapshotBoundary::from_entries(COUNT, &entries);

        assert_eq!(boundary.entries.len(), COUNT as usize);
        assert!(boundary.entries.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(boundary.reasoning.len(), (COUNT / 4) as usize);
        assert!(
            boundary
                .reasoning
                .windows(2)
                .all(|pair| pair[0].occurrence < pair[1].occurrence)
        );
        assert_eq!(boundary.calls.len(), (COUNT / 2) as usize);
        assert!(boundary.calls.windows(2).all(|pair| pair[0] < pair[1]));
        for ordinal in 1..=COUNT {
            let role = if ordinal % 4 == 0 {
                HistoryRole::Reasoning
            } else {
                HistoryRole::Tool
            };
            assert!(boundary.covers_entry(OccurrenceId::new(2, role, ordinal)));
            if ordinal % 4 == 0 {
                assert_eq!(
                    boundary.reasoning_bytes(OccurrenceId::new(2, role, ordinal)),
                    Some("payload".len() as u64)
                );
            }
            if ordinal % 2 == 0 {
                assert!(boundary.covers_call(&ScopedCallId::top_level(2, "alias", ordinal)));
            }
        }
        assert!(!boundary.covers_entry(OccurrenceId::new(2, HistoryRole::Tool, COUNT + 1)));
        assert!(!boundary.covers_call(&ScopedCallId::top_level(2, "call", COUNT + 2)));
    }
}
