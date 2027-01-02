//! Versioned, append-only JSONL session journals.
//!
//! One journal is authoritative for a session. A single process holds an
//! exclusive lock for its lifetime. Records are buffered appends; the barrier
//! that puts a step's records on the disk is [`SessionJournal::sync`], called
//! after a dispatch intent and before the next model request or turn end, and
//! by the records that are a user-visible state change of their own. Resume
//! repairs only an incomplete trailing record; malformed earlier records are
//! reported instead of discarded.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use dx_core::board::Post;
use dx_core::content::ImageInput;
use dx_core::context::Projection;
use dx_core::event::AgentEvent;
use dx_core::journal::{
    AgentJournal, CompactionRecord, JournalError, ModelAttempt, ReasoningRecord, UsageRecord,
};
use dx_core::message::{Conversation, Message, Role};
use dx_core::metrics::MetricsSink;
use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use dx_core::subagent::{ChildProfile, ChildStatus, RestoredMember, SpawnRequest};
use dx_core::swarm::Swarm;
use dx_core::task::TaskRecord;
use dx_core::tool::{ToolCall, ToolResult};
use dx_core::usage::Decimal;
use serde::{Deserialize, Serialize};

use crate::private_state;
use crate::state::{StatePaths, ensure_private_dir, open_private_append};
use crate::usage::UsageLedger;

pub(crate) mod journal_read;
pub(crate) mod load;

pub const JOURNAL_VERSION: u64 = 1;

/// Largest journal loaded into memory for resume or listing.
pub const MAX_JOURNAL_BYTES: u64 = 128 * 1024 * 1024;

const MAX_ID_LEN: usize = 128;
static NEXT_ID: AtomicU64 = AtomicU64::new(0);

/// A validated session identifier. It never contains path separators.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SessionId(String);

impl SessionId {
    pub fn parse(value: &str) -> Result<Self, SessionError> {
        if value.is_empty() || value.len() > MAX_ID_LEN {
            return Err(SessionError::InvalidId(value.to_owned()));
        }

        if !value.chars().all(|character| {
            character.is_ascii_alphanumeric() || character == '-' || character == '_'
        }) {
            return Err(SessionError::InvalidId(value.to_owned()));
        }

        Ok(Self(value.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// A session id that came from this process rather than from user input.
    ///
    /// Still validated: the ledger keys records by this string, and a path
    /// separator reaching it would write outside the usage directory.
    pub fn from_generated(value: &str) -> Result<Self, SessionError> {
        Self::parse(value)
    }
}

impl std::fmt::Display for SessionId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedInput {
    pub id: String,
    /// The authoritative prepared message this entry will run.
    pub text: String,
    /// The typed skill invocation this entry will run, when it carries one.
    /// Kept beside the prepared text so pending UI and dequeue show the
    /// compact invocation without rewriting what the model receives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skill: Option<dx_core::event::SkillActivation>,
}

impl QueuedInput {
    /// The compact label pending UI and dequeue expose for this entry.
    pub fn label(&self) -> String {
        self.skill
            .as_ref()
            .map(dx_core::event::SkillActivation::label)
            .unwrap_or_else(|| self.text.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionHeader {
    pub id: SessionId,
    pub project_root: PathBuf,
    pub created_at: u64,
    pub model: Option<String>,
    pub mode: Mode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoadedSession {
    pub nested_audit: Vec<dx_core::codemode::AuditCall>,
    /// Display-only reasoning blocks replayed ahead of the messages they
    /// preceded; never part of `conversation`.
    pub reasoning_history: Vec<dx_core::event::HistoryReasoning>,
    pub header: SessionHeader,
    pub conversation: Conversation,
    /// The last committed summary projection, if any.
    pub projection: Option<Projection>,
    pub model: Option<String>,
    pub mode: Mode,
    pub reasoning_effort: ReasoningEffort,
    /// The provider the selected model belongs to, when the journal recorded it.
    pub provider: Option<String>,
    pub queued: Vec<QueuedInput>,
    pub queue_paused: bool,
    pub attachments: Vec<ImageInput>,
    pub usage: Vec<UsageRecord>,
    /// Task-graph changes in append order, ready for `TaskGraph::restore`.
    pub tasks: Vec<TaskRecord>,
    /// The roster the session left behind, in id order. Nothing is running: a
    /// restored member has no loop until it is woken.
    pub members: Vec<RestoredMember>,
    /// The latest swarm this session ran, rebuilt from its journal records. A
    /// finished swarm stays here so its board and spend remain readable.
    pub swarm: Option<Swarm>,
    /// Unix seconds of the newest journaled message, or zero when the journal
    /// predates per-record timestamps.
    pub last_message_at: u64,
    pub records: u64,
    /// Highest agent turn recorded in the journal, or zero.
    pub last_turn: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum JournalRecord {
    Header {
        session_id: String,
        project_root: String,
        created_at: u64,
        model: Option<String>,
        mode: Mode,
    },
    Message {
        message: Message,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        queue_id: Option<String>,
    },
    /// Display-only provider reasoning for transcript replay. It is never part
    /// of the conversation the model sees.
    Reasoning(ReasoningRecord),
    Settings {
        model: Option<String>,
        mode: Mode,
        #[serde(default)]
        reasoning_effort: ReasoningEffort,
        /// The provider the model belongs to, so a resume re-selects the same
        /// copy when both catalogs offer the id. Journals written before the
        /// field existed read as `None`; the saved model then needs a route prefix.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<String>,
    },
    QueueAdded {
        id: String,
        text: String,
        /// Typed skill metadata for a queued skill invocation. Older journals
        /// carry none and replay as ordinary prompts.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        skill: Option<dx_core::event::SkillActivation>,
    },
    /// Written by builds that marked a queue consumption separately from the
    /// user message that followed it. Nothing writes it now; reading it keeps
    /// those journals resumable.
    QueueDelivered {
        id: String,
    },
    QueueCleared,
    QueueRetracted,
    QueuePaused {
        paused: bool,
    },
    ModelAttempt(ModelAttempt),
    Dispatch {
        call: ToolCall,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<dx_core::CallId>,
    },
    ToolResult {
        result: ToolResult,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<dx_core::CallId>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        arguments: Option<serde_json::Value>,
    },
    Compaction(CompactionRecord),
    /// The user rewound the conversation to an earlier ordinary prompt,
    /// dropping that prompt and everything after it. The journal stays
    /// append-only: replay truncates its active conversation at this record,
    /// while usage, audit, and earlier records remain for history.
    Rewind {
        /// 0-based ordinal among ordinary user prompts at rewind time.
        user_index: usize,
        /// Active journaled `Message` records kept before the selected prompt.
        keep_messages: usize,
        /// Active conversation messages kept (the selected prompt's index).
        keep_conversation: usize,
        /// The selected prompt's text, returned to the composer and kept for
        /// audit.
        prompt: String,
    },
    Usage {
        record: UsageRecord,
    },
    Attachment {
        attachment: ImageInput,
    },
    /// A pending image was removed from the draft before submission. It stays
    /// on disk, but a resume must not present it as pending again.
    AttachmentRemoved {
        path: String,
    },
    /// A task was added to the session graph.
    Task(TaskRecord),
    /// A member was added to the roster, exactly as it was asked to work.
    ///
    /// The whole request is recorded because a resume has to rebuild a member
    /// that can run again: its role, prompt, model profile, isolation, and
    /// worktree are not recoverable from anything else. It is boxed because it
    /// is several times the size of any other record, and the journal never
    /// holds many of them at once.
    MemberAdded {
        request: Box<SpawnRequest>,
    },
    /// A member's lifecycle state changed.
    MemberState {
        agent: String,
        status: ChildStatus,
    },
    /// A member's model profile changed for its next turn.
    MemberModel {
        agent: String,
        profile: ChildProfile,
    },
    /// A member was removed. Terminal: its journal, worktree, and branch stay.
    MemberRemoved {
        agent: String,
    },
    /// A member's turn ended.
    AgentFinished {
        agent: String,
        status: String,
        steps: u32,
        elapsed_ms: u64,
        worktree: Option<String>,
        /// What the member reported, so a resume restores its latest report.
        summary: String,
    },
    /// A swarm opened. A later record replaces the swarm a session replays.
    SwarmStarted {
        name: String,
        task: String,
        budget_usd: String,
        at_ms: u64,
    },
    /// One board post, journaled before it is delivered.
    BoardPost {
        swarm: String,
        post: Post,
    },
    /// A reader's board cursor moved.
    BoardRead {
        swarm: String,
        reader: String,
        upto: u64,
    },
    SwarmDone {
        name: String,
    },
    SwarmBudget {
        name: String,
        budget_usd: String,
    },
    SwarmSpend {
        name: String,
        spent_usd: String,
    },
    /// The worktree the swarm's members land on, recorded once when the first
    /// worktree member creates it.
    SwarmIntegration {
        name: String,
        branch: Option<String>,
        path: String,
        base_commit: Option<String>,
    },
    SwarmFinished {
        name: String,
        spent_usd: String,
    },
}

/// Records that replay to `conversation`, its nested audit, and its projection.
///
/// A fork journal starts a new session from the active branch rather than
/// cloning the source journal's history. Assistant tool calls are written with
/// their dispatch and result records so replay rebuilds the same tool messages
/// instead of synthesizing unknown outcomes. Nested audit calls survive only
/// when their parent call is still in `conversation`, and a projection covering
/// messages the conversation no longer has is dropped.
pub(crate) fn fork_records(
    conversation: &Conversation,
    nested_audit: &[dx_core::codemode::AuditCall],
    reasoning_history: &[dx_core::event::HistoryReasoning],
    projection: Option<&Projection>,
    model: &str,
) -> Vec<(Option<u64>, JournalRecord)> {
    let mut records = Vec::new();
    let messages = conversation.messages();
    let turn_of = |turn: u64| (turn > 0).then_some(turn);
    let active_parents: HashSet<_> = conversation
        .messages()
        .iter()
        .flat_map(Message::tool_calls)
        .map(|call| call.id.clone())
        .collect();
    let mut scoped_audit: std::collections::HashMap<(u64, u64), Vec<_>> =
        std::collections::HashMap::new();
    let mut legacy_audit: std::collections::HashMap<dx_core::CallId, Vec<_>> =
        std::collections::HashMap::new();
    for call in nested_audit
        .iter()
        .filter(|call| active_parents.contains(&call.parent_call_id))
    {
        if call.parent_occurrence > 0 {
            scoped_audit
                .entry((call.turn, call.parent_occurrence))
                .or_default()
                .push(call.clone());
        } else {
            legacy_audit
                .entry(call.parent_call_id.clone())
                .or_default()
                .push(call.clone());
        }
    }

    let mut next_reasoning = 0;
    let mut emit_reasoning = |up_to: usize, records: &mut Vec<(Option<u64>, JournalRecord)>| {
        while let Some(block) = reasoning_history.get(next_reasoning)
            && block.before_message <= up_to
        {
            if !block.text.trim().is_empty() {
                records.push((
                    turn_of(block.occurrence.turn),
                    JournalRecord::Reasoning(ReasoningRecord {
                        text: block.text.clone(),
                        block: block.occurrence.ordinal,
                    }),
                ));
            }

            next_reasoning += 1;
        }
    };
    let mut tool_ordinals: std::collections::BTreeMap<u64, u64> = std::collections::BTreeMap::new();
    let mut next_tool = |turn: u64| {
        let ordinal = tool_ordinals.entry(turn).or_insert(0);
        *ordinal += 1;
        *ordinal
    };
    let mut emit_nested = |records: &mut Vec<(Option<u64>, JournalRecord)>,
                           turn: u64,
                           call: &ToolCall,
                           occurrence: u64| {
        let mut children = scoped_audit.remove(&(turn, occurrence)).unwrap_or_default();
        children.extend(legacy_audit.remove(&call.id).unwrap_or_default());
        for audit in children {
            records.push((
                turn_of(turn),
                JournalRecord::Dispatch {
                    call: audit.call.clone(),
                    parent_call_id: Some(audit.parent_call_id.clone()),
                },
            ));
            records.push((
                turn_of(turn),
                JournalRecord::ToolResult {
                    result: audit.result.clone(),
                    parent_call_id: Some(audit.parent_call_id.clone()),
                    arguments: Some(audit.call.arguments.clone()),
                },
            ));
        }
    };
    let mut index = 0;

    while index < messages.len() {
        emit_reasoning(index, &mut records);
        let message = &messages[index];
        let turn = conversation.turn_at(index);

        if message.role == Role::Assistant {
            records.push((
                turn_of(turn),
                JournalRecord::Message {
                    queue_id: None,
                    message: message.clone(),
                },
            ));

            let calls = message.tool_calls().cloned().collect::<Vec<_>>();
            for call in calls {
                let occurrence = next_tool(turn);
                records.push((
                    turn_of(turn),
                    JournalRecord::Dispatch {
                        call: call.clone(),
                        parent_call_id: None,
                    },
                ));
                emit_nested(&mut records, turn, &call, occurrence);
            }

            index += 1;

            // The replay synthesizes one tool-result message per assistant
            // batch from dispatch/result evidence, so the conversation's own
            // tool-result messages become evidence records here.
            while index < messages.len() && messages[index].role == Role::Tool {
                emit_reasoning(index, &mut records);
                let tool_message = &messages[index];
                let tool_turn = conversation.turn_at(index);

                for result in tool_message.results() {
                    records.push((
                        turn_of(tool_turn),
                        JournalRecord::ToolResult {
                            result: result.clone(),
                            parent_call_id: None,
                            arguments: None,
                        },
                    ));
                }

                index += 1;
            }
        } else {
            records.push((
                turn_of(turn),
                JournalRecord::Message {
                    queue_id: None,
                    message: message.clone(),
                },
            ));
            index += 1;
        }
    }

    emit_reasoning(usize::MAX, &mut records);

    if let Some(projection) = projection.filter(|p| p.valid_for(conversation.messages())) {
        records.push((
            None,
            JournalRecord::Compaction(CompactionRecord {
                checkpoint: projection.checkpoint.clone(),
                summary: projection.summary.clone(),
                covered_messages: projection.covered_messages,
                model: model.to_owned(),
                chunks: 0,
            }),
        ));
    }

    records
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct JournalLine {
    #[serde(default = "journal_version")]
    v: u64,
    /// Unix seconds when the record was appended. Journals written before the
    /// field existed read as zero.
    #[serde(default)]
    at: u64,
    /// Agent turn that recorded this line, when known. Journals written before
    /// turn metadata existed read as `None`, which replays as turn zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn: Option<u64>,
    #[serde(flatten)]
    record: JournalRecord,
}

fn journal_version() -> u64 {
    JOURNAL_VERSION
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("cannot access session storage: {0}")]
    Io(#[from] std::io::Error),

    #[error("invalid input: {0}")]
    InvalidInput(String),

    #[error("session is busy: {0}")]
    Busy(String),

    #[error("session is locked: {0}")]
    Locked(String),

    #[error("session storage error: {0}")]
    Storage(String),

    #[error("session is closed")]
    Closed,

    #[error(transparent)]
    Provider(#[from] dx_core::ProviderError),

    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),

    #[error("turn failed: {0}")]
    Agent(dx_core::AgentError),

    #[error("invalid session id `{0}`")]
    InvalidId(String),

    #[error("unsafe session storage path: {0}")]
    Unsafe(String),

    #[error("session `{0}` does not exist")]
    NotFound(String),

    #[error("session is already open by another writer: {0}")]
    InUse(String),

    #[error("session `{0}` is active in another dx process; close it before deleting")]
    Active(String),

    #[error("session journal is corrupt at line {line}: {message}")]
    Corrupt { line: usize, message: String },

    #[error("session journal is empty or its header is missing")]
    Empty,

    #[error("session journal version {0} is not supported")]
    UnsupportedVersion(u64),

    #[error(
        "session journal {path} is larger than the {limit}-byte load limit; archive or delete \
         the session to continue"
    )]
    TooLarge { path: PathBuf, limit: u64 },

    #[error("session `{id}` belongs to project {stored}, not the current project {current}")]
    RootMismatch {
        id: String,
        stored: String,
        current: String,
    },

    #[error("cannot serialize a session record: {0}")]
    Serialize(String),

    #[error("session journal is sealed: {0}")]
    Failed(String),
}

impl SessionError {
    pub(crate) fn open_storage(path: &Path, error: std::io::Error) -> Self {
        if error.raw_os_error() == Some(nix::libc::ELOOP)
            || matches!(
                error.kind(),
                ErrorKind::InvalidData | ErrorKind::IsADirectory
            )
        {
            Self::Unsafe(format!("{} is not a regular file", path.display()))
        } else {
            Self::Io(error)
        }
    }
}

impl From<SessionError> for JournalError {
    fn from(error: SessionError) -> Self {
        JournalError::new(error.to_string())
    }
}

impl From<dx_core::AgentError> for SessionError {
    fn from(error: dx_core::AgentError) -> Self {
        match error {
            dx_core::AgentError::Provider(error) => Self::Provider(error),
            dx_core::AgentError::Journal(message) => Self::Storage(message),
            other => Self::Agent(other),
        }
    }
}

/// What a journal needs to know before it touches the disk.
///
/// Frozen at construction so a lazily created journal can materialize from any
/// writer without re-reading the caller's state.
struct JournalParams {
    id: SessionId,
    paths: StatePaths,
    /// Canonical project root recorded in the header.
    project_root: PathBuf,
    model: Option<String>,
    mode: Mode,
    reasoning_effort: ReasoningEffort,
    provider: Option<String>,
    ledger: Option<Arc<UsageLedger>>,
}

/// The file handle and exclusive lock of a materialized journal.
struct OpenJournal {
    file: File,
    _lock: nix::fcntl::Flock<File>,
    /// Records written since the last barrier.
    unsynced: bool,
}

enum WriterState {
    Pending,
    Healthy(OpenJournal),
    Failed { _held: Option<OpenJournal> },
}

/// Shared by the sealed writer, its failed pause outcomes and retirement.
/// A delayed observer must not keep the journal or its lock alive.
#[derive(Clone, Default)]
pub(crate) struct PauseFailureReceipt(Arc<AtomicBool>);

impl PauseFailureReceipt {
    pub(crate) fn observe(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub(crate) fn observed(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

struct JournalWriter {
    state: Mutex<WriterState>,
    failure: std::sync::OnceLock<String>,
    pause_failure: PauseFailureReceipt,
    failed: tokio::sync::Notify,
    /// Dispatched journal jobs (record writes and syncs) that have not
    /// finished yet. A dropped caller future does not release its job; teardown
    /// waits here before the final sync and owner release.
    in_flight: Arc<tokio::sync::watch::Sender<usize>>,
    /// Test observation of calls that reach the pending-write barrier. Never
    /// touched in production builds.
    #[cfg(test)]
    wait_entered: tokio::sync::watch::Sender<u64>,
    /// Barriers paid, for the one test that holds the batching contract.
    #[cfg(test)]
    barriers: AtomicU64,
    #[cfg(any(test, feature = "test-support"))]
    fail_next_write: std::sync::atomic::AtomicBool,
    #[cfg(test)]
    fail_next_write_containing: Mutex<Option<String>>,
    /// Held by a test that needs to observe what the caller does before its
    /// record lands on disk.
    #[cfg(test)]
    hold_next_write: Mutex<Option<std::sync::Arc<WriteHold>>>,
    /// Like `hold_next_write`, but only for the next record whose rendered
    /// bytes contain a needle, so a test can park one specific record behind
    /// other journal activity.
    #[cfg(test)]
    hold_next_write_containing: Mutex<Option<(String, std::sync::Arc<WriteHold>)>>,
    /// Park the next durable sync barrier.
    #[cfg(test)]
    hold_next_sync: Mutex<Option<std::sync::Arc<WriteHold>>>,
}

/// A record write a test can park, and release from either side.
///
/// The writer waits at most [`WriteHold::CEILING`] for the release, so a test
/// that never gets that far — or fails before it does — cannot leave a blocking
/// pool thread waiting for the life of the process. Releasing is a flag and a
/// notification, so the test side never blocks on the writer either.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct WriteHold {
    released: Mutex<bool>,
    ready: std::sync::Condvar,
    entered: tokio::sync::Notify,
}

#[cfg(test)]
impl WriteHold {
    /// How long a held write may wait for its release before it proceeds.
    const CEILING: std::time::Duration = std::time::Duration::from_secs(30);

    /// The writing side: block until released, and never past the ceiling.
    fn wait(&self) {
        self.entered.notify_one();
        let released = self
            .released
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (_released, timeout) = self
            .ready
            .wait_timeout_while(released, Self::CEILING, |released| !*released)
            .unwrap_or_else(|poison| poison.into_inner());

        if timeout.timed_out() {
            tracing::warn!("a held journal write was released by its ceiling");
        }
    }

    /// Resolves once a writer has reached this hold.
    pub(crate) async fn entered(&self) {
        self.entered.notified().await;
    }

    /// The test side: let the held write proceed. Never blocks.
    pub(crate) fn release(&self) {
        let mut released = self
            .released
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *released = true;
        self.ready.notify_all();
    }
}

/// Keeps one dispatched journal job counted until its blocking closure ends.
struct PendingWriteJob(Arc<tokio::sync::watch::Sender<usize>>);

impl PendingWriteJob {
    fn start(counter: &Arc<tokio::sync::watch::Sender<usize>>) -> Self {
        counter.send_modify(|active| *active = active.saturating_add(1));
        Self(Arc::clone(counter))
    }
}

impl Drop for PendingWriteJob {
    fn drop(&mut self) {
        self.0
            .send_modify(|active| *active = active.saturating_sub(1));
    }
}

/// Owns a blocking job's resources ahead of its completion guard. Struct
/// fields drop in declaration order, so the writer and every other captured
/// resource are released before `pending` decrements the in-flight count,
/// including when the operation panics.
struct BlockingJob<R> {
    resources: R,
    _pending: PendingWriteJob,
}

impl<R> BlockingJob<R> {
    fn new(resources: R, pending: PendingWriteJob) -> Self {
        Self {
            resources,
            _pending: pending,
        }
    }

    fn run<T>(self, operation: impl FnOnce(&R) -> T) -> T {
        let result = operation(&self.resources);
        drop(self);
        result
    }
}

struct SyncResources {
    writer: Arc<JournalWriter>,
    params: Arc<JournalParams>,
    #[cfg(test)]
    hold: Option<Arc<WriteHold>>,
}

struct WriteResources {
    writer: Arc<JournalWriter>,
    params: Arc<JournalParams>,
    rendered: Option<Vec<u8>>,
    #[cfg(test)]
    hold: Option<Arc<WriteHold>>,
    #[cfg(test)]
    matching_hold: Option<Arc<WriteHold>>,
}

impl JournalWriter {
    fn new(state: WriterState) -> Self {
        Self {
            state: Mutex::new(state),
            failure: std::sync::OnceLock::new(),
            pause_failure: PauseFailureReceipt::default(),
            failed: tokio::sync::Notify::new(),
            in_flight: Arc::new(tokio::sync::watch::channel(0).0),
            #[cfg(test)]
            wait_entered: tokio::sync::watch::channel(0).0,
            #[cfg(test)]
            barriers: AtomicU64::new(0),
            #[cfg(any(test, feature = "test-support"))]
            fail_next_write: std::sync::atomic::AtomicBool::new(false),
            #[cfg(test)]
            fail_next_write_containing: Mutex::new(None),
            #[cfg(test)]
            hold_next_write: Mutex::new(None),
            #[cfg(test)]
            hold_next_write_containing: Mutex::new(None),
            #[cfg(test)]
            hold_next_sync: Mutex::new(None),
        }
    }

    fn lock(&self) -> MutexGuard<'_, WriterState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn track_write(&self) -> PendingWriteJob {
        PendingWriteJob::start(&self.in_flight)
    }

    #[cfg(test)]
    fn fail_matching_write(&self, line: &[u8]) -> bool {
        let mut guard = self
            .fail_next_write_containing
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let matched = guard
            .as_ref()
            .is_some_and(|needle| String::from_utf8_lossy(line).contains(needle.as_str()));

        if matched {
            *guard = None;
        }

        matched
    }

    fn write(
        &self,
        params: &JournalParams,
        record: Option<&[u8]>,
        mut persist: impl FnMut(&mut File, &[u8]) -> std::io::Result<()>,
    ) -> Result<(), SessionError> {
        let mut state = self.lock();
        let result = match &mut *state {
            WriterState::Failed { .. } => return Err(self.sealed_error()),
            WriterState::Healthy(_) => Ok(()),
            WriterState::Pending => {
                // Render before claiming the file: a record that cannot be
                // serialized leaves nothing on disk, so the writer stays
                // pending instead of sealing over a journal it never wrote.
                let header = header_lines(params)?;

                create_open_journal(params).and_then(|open| {
                    *state = WriterState::Healthy(open);
                    let WriterState::Healthy(open) = &mut *state else {
                        unreachable!()
                    };
                    for line in &header {
                        persist(&mut open.file, line)?;
                        open.unsynced = true;
                    }
                    Ok(())
                })
            }
        };

        let result = result.and_then(|()| {
            if let (WriterState::Healthy(open), Some(record)) = (&mut *state, record) {
                persist(&mut open.file, record)?;
                open.unsynced = true;
            }
            Ok(())
        });

        if let Err(error) = result {
            return Err(self.seal(&mut state, params, error));
        }

        Ok(())
    }

    /// Put every record written since the last barrier on the disk.
    ///
    /// Nothing is appended here: the barrier is the one `sync_data` a step pays
    /// for all of its records. A journal that wrote nothing new costs nothing.
    fn sync(&self, params: &JournalParams) -> Result<(), SessionError> {
        let mut state = self.lock();

        let error = match &mut *state {
            WriterState::Failed { .. } => return Err(self.sealed_error()),
            // A journal that never recorded anything has nothing to flush.
            WriterState::Pending => return Ok(()),
            WriterState::Healthy(open) if !open.unsynced => return Ok(()),
            WriterState::Healthy(open) => {
                #[cfg(test)]
                self.barriers.fetch_add(1, Ordering::Relaxed);

                match open.file.sync_data() {
                    Ok(()) => {
                        open.unsynced = false;

                        return Ok(());
                    }
                    Err(error) => error,
                }
            }
        };

        Err(self.seal(&mut state, params, error))
    }

    /// Seal a writer whose disk is untrustworthy and report why.
    ///
    /// The caller holds the state lock. The open file stays held, so a failed
    /// writer keeps its exclusive lock for the life of the process.
    fn seal(
        &self,
        state: &mut WriterState,
        params: &JournalParams,
        error: impl std::fmt::Display,
    ) -> SessionError {
        let previous = std::mem::replace(state, WriterState::Failed { _held: None });
        if let WriterState::Healthy(open) = previous {
            *state = WriterState::Failed { _held: Some(open) };
        }
        let _ = self.failure.set(format!(
            "{error}; correct the storage issue and run /resume {}",
            params.id
        ));
        self.failed.notify_waiters();

        self.sealed_error()
    }

    fn sealed_error(&self) -> SessionError {
        SessionError::Failed(
            self.failure
                .get()
                .expect("failed writer has a cause")
                .clone(),
        )
    }
}

/// Root session ids that have a real directory under `paths.sessions`.
///
/// A missing sessions directory is empty. Symlinks and entries whose names are
/// not session ids are skipped so history scans never follow a directory out
/// of state or count an agent directory as a top-level session.
pub(crate) fn root_session_ids(paths: &StatePaths) -> Result<Vec<SessionId>, String> {
    let reader = match std::fs::read_dir(&paths.sessions) {
        Ok(reader) => reader,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("cannot list sessions: {error}")),
    };
    let mut ids = Vec::new();

    for entry in reader {
        let entry = entry.map_err(|error| format!("cannot list sessions: {error}"))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(id) = SessionId::parse(&name) else {
            continue;
        };
        let metadata = match std::fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(format!("cannot list sessions: {error}")),
        };

        if metadata.file_type().is_symlink() || !metadata.is_dir() {
            continue;
        }

        ids.push(id);
    }

    ids.sort();

    Ok(ids)
}

/// A journal opened under its writer lock before any accepted repair.
///
/// Clearing the writer lock is not enough: a caller deciding whether a session
/// may be resumed must inspect the accepted prefix without changing the file's
/// bytes. Calling [`Self::accept`] applies the pending tail repair, tightens the
/// journal's permissions, and returns the live writer.
pub struct JournalCandidate {
    paths: StatePaths,
    id: SessionId,
    ledger: Arc<UsageLedger>,
    file: File,
    _lock: nix::fcntl::Flock<File>,
    repair: load::TrailingRepair,
    loaded: LoadedSession,
}

impl std::fmt::Debug for JournalCandidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JournalCandidate")
            .field("id", &self.id)
            .finish()
    }
}

impl JournalCandidate {
    /// The validated prefix a resume policy inspects before accepting it.
    pub fn loaded(&self) -> &LoadedSession {
        &self.loaded
    }

    /// Apply the pending tail repair and install the writer.
    pub async fn accept(self) -> Result<(SessionJournal, LoadedSession), SessionError> {
        tokio::task::spawn_blocking(move || self.accept_blocking())
            .await
            .map_err(|error| SessionError::Io(std::io::Error::other(error)))?
    }

    fn check_journal_identity(&self) -> Result<(), SessionError> {
        checked_session_dir(&self.paths, &self.id)?;
        let current = std::fs::symlink_metadata(self.paths.journal_path(self.id.as_str()))?;
        let opened = self.file.metadata()?;

        if !current.is_file() || (current.dev(), current.ino()) != (opened.dev(), opened.ino()) {
            return Err(SessionError::Unsafe(format!(
                "session `{}` journal changed during resume",
                self.id
            )));
        }

        Ok(())
    }

    fn accept_blocking(mut self) -> Result<(SessionJournal, LoadedSession), SessionError> {
        self.check_journal_identity()?;
        load::apply_trailing_repair(&mut self.file, self.repair)?;
        self.file
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
        self.check_journal_identity()?;

        let Self {
            paths,
            id,
            ledger,
            file,
            _lock,
            repair: _,
            loaded,
        } = self;
        let journal = SessionJournal {
            params: Arc::new(JournalParams {
                id: id.clone(),
                paths: paths.clone(),
                project_root: loaded.header.project_root.clone(),
                model: loaded.model.clone(),
                mode: loaded.mode,
                reasoning_effort: loaded.reasoning_effort,
                provider: loaded.provider.clone(),
                ledger: Some(ledger),
            }),
            writer: Arc::new(JournalWriter::new(WriterState::Healthy(OpenJournal {
                file,
                _lock,
                // Accepting synced and repaired the tail before returning.
                unsynced: false,
            }))),
            current_turn: std::sync::atomic::AtomicU64::new(0),
            spend: Mutex::new(None),
            metrics: Arc::new(crate::metrics::SessionMetricsSink::at(
                paths.metrics_path(id.as_str()),
                id.as_str(),
            )),
        };

        Ok((journal, loaded))
    }
}

/// The single writer for one session journal.
///
/// The identifier exists from the moment the journal is requested; the journal
/// file appears on the first record. A session the user never writes to leaves
/// nothing behind on disk.
pub struct SessionJournal {
    params: Arc<JournalParams>,
    writer: Arc<JournalWriter>,
    /// Agent turn subsequent records belong to, or zero between turns.
    current_turn: std::sync::atomic::AtomicU64,
    /// The swarm's spend meter, installed once the hub exists.
    ///
    /// Every usage record the root journals is cost the coordinator spent, so the
    /// tap is fed here rather than by a reader of the journal.
    spend: Mutex<Option<Arc<dyn crate::swarm_hub::SpendTap>>>,
    /// Local measurement storage shared with this session's children.
    metrics: Arc<dyn MetricsSink>,
}

impl std::fmt::Debug for SessionJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionJournal")
            .field("id", &self.params.id)
            .finish()
    }
}

impl SessionJournal {
    /// Allocate a session and its journal file immediately.
    pub async fn create(
        paths: &StatePaths,
        project_root: &Path,
        model: Option<String>,
        mode: Mode,
        reasoning_effort: ReasoningEffort,
        ledger: Arc<UsageLedger>,
    ) -> Result<Self, SessionError> {
        let journal = Self::pending(
            paths,
            project_root,
            model,
            mode,
            reasoning_effort,
            None,
            Some(ledger),
        )?;

        journal.materialize().await?;

        Ok(journal)
    }

    /// Allocate a session identifier without touching the state directory.
    ///
    /// The journal file is created by the first record, so an interactive
    /// session that never records anything leaves no session behind.
    pub fn pending(
        paths: &StatePaths,
        project_root: &Path,
        model: Option<String>,
        mode: Mode,
        reasoning_effort: ReasoningEffort,
        provider: Option<String>,
        ledger: Option<Arc<UsageLedger>>,
    ) -> Result<Self, SessionError> {
        let canonical_root = std::fs::canonicalize(project_root)?;
        let id = new_session_id();
        let metrics = Arc::new(crate::metrics::SessionMetricsSink::at(
            paths.metrics_path(id.as_str()),
            id.as_str(),
        ));

        Ok(Self {
            params: Arc::new(JournalParams {
                id,
                paths: paths.clone(),
                project_root: canonical_root,
                model,
                mode,
                reasoning_effort,
                provider,
                ledger,
            }),
            writer: Arc::new(JournalWriter::new(WriterState::Pending)),
            current_turn: std::sync::atomic::AtomicU64::new(0),
            spend: Mutex::new(None),
            metrics,
        })
    }

    /// Reopen a session for resume, acquiring the exclusive writer lock.
    #[cfg(test)]
    pub async fn open(
        paths: &StatePaths,
        id: &SessionId,
        project_root: &Path,
        ledger: Arc<UsageLedger>,
    ) -> Result<(Self, LoadedSession), SessionError> {
        let candidate = Self::open_candidate(paths, id, project_root, ledger).await?;
        candidate.accept().await
    }

    /// Acquire the writer lock and inspect a session without repairing its tail.
    ///
    /// The candidate keeps the lock held until it is accepted or dropped, so a
    /// resume policy can validate the loaded prefix before any journal mutation.
    pub async fn open_candidate(
        paths: &StatePaths,
        id: &SessionId,
        project_root: &Path,
        ledger: Arc<UsageLedger>,
    ) -> Result<JournalCandidate, SessionError> {
        let (paths, id, project_root) = (paths.clone(), id.clone(), project_root.to_owned());
        tokio::task::spawn_blocking(move || {
            Self::open_candidate_blocking(&paths, &id, &project_root, ledger)
        })
        .await
        .map_err(|error| SessionError::Io(std::io::Error::other(error)))?
    }

    fn open_candidate_blocking(
        paths: &StatePaths,
        id: &SessionId,
        project_root: &Path,
        ledger: Arc<UsageLedger>,
    ) -> Result<JournalCandidate, SessionError> {
        checked_session_dir(paths, id)?;
        let lock = lock_writer(paths, id.as_str())?;
        let path = paths.journal_path(id.as_str());
        let mut file =
            private_state::open_regular(&path, OpenOptions::new().read(true).append(true))
                .map_err(|error| {
                    if error.kind() == ErrorKind::NotFound {
                        SessionError::Empty
                    } else {
                        SessionError::open_storage(&path, error)
                    }
                })?;

        let (loaded, repair) = load::inspect_trailing(&mut file, &path, project_root)?;
        check_session_id(&loaded, id)?;

        Ok(JournalCandidate {
            paths: paths.clone(),
            id: id.clone(),
            ledger,
            file,
            _lock: lock,
            repair,
            loaded,
        })
    }

    /// Install the swarm spend meter this journal feeds.
    ///
    /// Called once the hub exists; a journal that is replaced by a session switch
    /// gets the same hub installed again by the rebind.
    pub fn set_spend_tap(&self, tap: Arc<dyn crate::swarm_hub::SpendTap>) {
        *self
            .spend
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(tap);
    }

    pub fn id(&self) -> &SessionId {
        &self.params.id
    }

    /// The measurement sink shared by this session and its child agents.
    pub fn metrics_sink(&self) -> Arc<dyn MetricsSink> {
        Arc::clone(&self.metrics)
    }

    pub fn failure(&self) -> Option<&str> {
        self.writer.failure.get().map(String::as_str)
    }

    pub(crate) fn pause_failure_receipt(&self) -> PauseFailureReceipt {
        self.writer.pause_failure.clone()
    }

    pub(crate) fn has_pending_writes(&self) -> bool {
        *self.writer.in_flight.borrow() != 0
    }

    #[cfg(test)]
    pub async fn release_failed(&self) -> Result<(), SessionError> {
        let writer = Arc::clone(&self.writer);
        tokio::task::spawn_blocking(move || {
            if let WriterState::Failed { _held } = &mut *writer.lock() {
                drop(_held.take());
            }
        })
        .await
        .map_err(|error| SessionError::Io(std::io::Error::other(error)))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn fail_next_write_for_test(&self) {
        self.writer.fail_next_write.store(true, Ordering::Relaxed);
    }

    /// Fail the next record write whose rendered bytes contain `needle`.
    #[cfg(test)]
    pub(crate) fn fail_next_write_containing_for_test(&self, needle: impl Into<String>) {
        *self
            .writer
            .fail_next_write_containing
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(needle.into());
    }

    /// Hold the next record write whose rendered bytes contain `needle`.
    #[cfg(test)]
    pub(crate) fn hold_next_write_containing_for_test(
        &self,
        needle: impl Into<String>,
    ) -> std::sync::Arc<WriteHold> {
        let hold = std::sync::Arc::new(WriteHold::default());
        *self
            .writer
            .hold_next_write_containing
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) =
            Some((needle.into(), std::sync::Arc::clone(&hold)));

        hold
    }

    #[cfg(test)]
    pub(crate) fn hold_next_sync_for_test(&self) -> std::sync::Arc<WriteHold> {
        let hold = std::sync::Arc::new(WriteHold::default());
        *self
            .writer
            .hold_next_sync
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(std::sync::Arc::clone(&hold));

        hold
    }

    /// Claim the journal file and put its header on the disk.
    ///
    /// A session created up front is resumable from the moment it exists, so
    /// its header pays for its own barrier rather than waiting for a record.
    async fn materialize(&self) -> Result<(), SessionError> {
        self.persist(None).await?;

        self.sync().await
    }

    pub async fn append(&self, record: JournalRecord) -> Result<(), SessionError> {
        self.append_at_turn(record, None).await
    }

    async fn append_at_turn(
        &self,
        record: JournalRecord,
        turn: Option<u64>,
    ) -> Result<(), SessionError> {
        let rendered = render_line_at(now_seconds(), record, turn)?;

        self.persist(Some(rendered)).await
    }

    fn active_turn(&self) -> Option<u64> {
        let turn = self.current_turn.load(std::sync::atomic::Ordering::Relaxed);

        (turn > 0).then_some(turn)
    }

    /// Append a record that is a user-visible state change of its own and put it
    /// on the disk before returning.
    ///
    /// A model step's records are batched and flushed at the step boundary by
    /// [`Self::sync`]. A queued follow-up, a retraction, a mode switch, or an
    /// attachment is answered to the user as done, so its record is the thing
    /// that must survive, and it pays for its own barrier.
    pub async fn append_durable(&self, record: JournalRecord) -> Result<(), SessionError> {
        self.append(record).await?;

        self.sync().await
    }

    /// Append a batch of records as one write and put them on the disk together.
    ///
    /// A fork materializes its copied conversation this way: the records are
    /// rendered before the journal is claimed, and one barrier publishes them.
    pub async fn append_records_durable(
        &self,
        records: Vec<(Option<u64>, JournalRecord)>,
    ) -> Result<(), SessionError> {
        if records.is_empty() {
            return Ok(());
        }

        let at = now_seconds();
        let mut rendered = Vec::new();

        for (turn, record) in records {
            rendered.extend(render_line_at(at, record, turn)?);
        }

        self.persist(Some(rendered)).await?;
        self.sync().await
    }

    /// Put every record written so far on the disk.
    ///
    /// This is the step barrier: it flushes the journal, and the usage ledger
    /// that projects it, once for every record the step wrote. It is a no-op
    /// when nothing was written since the last barrier.
    pub async fn sync(&self) -> Result<(), SessionError> {
        let writer = Arc::clone(&self.writer);
        let params = Arc::clone(&self.params);
        let pending = writer.track_write();
        #[cfg(test)]
        let hold = writer
            .hold_next_sync
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();

        let started = std::time::Instant::now();
        let job = BlockingJob::new(
            SyncResources {
                writer,
                params,
                #[cfg(test)]
                hold,
            },
            pending,
        );
        let result = tokio::task::spawn_blocking(move || {
            job.run(|resources| {
                #[cfg(test)]
                if let Some(hold) = &resources.hold {
                    hold.wait();
                }
                resources.writer.sync(&resources.params)
            })
        })
        .await
        .map_err(|error| SessionError::Io(std::io::Error::other(error)))
        .and_then(|result| result);

        let session = self.id().as_str();
        let elapsed_ms = started.elapsed().as_millis();
        if result.is_err() {
            tracing::warn!(session, elapsed_ms, "journal sync failed");
        } else {
            tracing::debug!(session, elapsed_ms, "journal synced");
        }
        result?;

        // The ledger is a projection of the journals, so it rides the same
        // barrier: a ledger that cannot be flushed is rebuilt from them.
        if let Some(ledger) = &self.params.ledger
            && let Err(error) = ledger.sync().await
        {
            tracing::warn!(
                target: "dx::usage",
                "could not flush the usage ledger; it can be rebuilt from the session: {error}"
            );
        }

        Ok(())
    }

    /// Barriers this journal paid, for the batching contract's own test.
    #[cfg(test)]
    pub(crate) fn barriers_for_test(&self) -> u64 {
        self.writer.barriers.load(Ordering::Relaxed)
    }

    /// Wait until every dispatched record write and sync job has finished.
    ///
    /// Cancellation drops a caller's await, not the blocking job it dispatched.
    /// Teardown awaits this before the final sync and owner drop so no pending
    /// job can retain the writer lock or land after completion.
    pub(crate) async fn wait_for_pending_writes(&self) {
        #[cfg(test)]
        self.writer
            .wait_entered
            .send_modify(|entered| *entered = entered.saturating_add(1));
        let mut active = self.writer.in_flight.subscribe();
        let _ = active.wait_for(|count| *count == 0).await;
    }

    #[cfg(test)]
    pub(crate) fn pending_write_wait_observer_for_test(&self) -> tokio::sync::watch::Receiver<u64> {
        self.writer.wait_entered.subscribe()
    }

    async fn persist(&self, rendered: Option<Vec<u8>>) -> Result<(), SessionError> {
        let writer = Arc::clone(&self.writer);
        let params = Arc::clone(&self.params);
        let pending = writer.track_write();

        #[cfg(test)]
        let hold = writer
            .hold_next_write
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        #[cfg(test)]
        let matching_hold = {
            let mut guard = writer
                .hold_next_write_containing
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let matches = guard.as_ref().is_some_and(|(needle, _)| {
                rendered
                    .as_deref()
                    .is_some_and(|bytes| String::from_utf8_lossy(bytes).contains(needle.as_str()))
            });
            if matches {
                guard.take().map(|(_, hold)| hold)
            } else {
                None
            }
        };

        let resources = WriteResources {
            writer,
            params,
            rendered,
            #[cfg(test)]
            hold,
            #[cfg(test)]
            matching_hold,
        };
        let job = BlockingJob::new(resources, pending);
        tokio::task::spawn_blocking(move || {
            job.run(|resources| {
                #[cfg(test)]
                if let Some(hold) = &resources.hold {
                    hold.wait();
                }
                #[cfg(test)]
                if let Some(hold) = &resources.matching_hold {
                    hold.wait();
                }

                resources.writer.write(
                    &resources.params,
                    resources.rendered.as_deref(),
                    |file, line| {
                        #[cfg(test)]
                        if resources.writer.fail_matching_write(line) {
                            return Err(std::io::Error::other("injected journal write failure"));
                        }

                        #[cfg(any(test, feature = "test-support"))]
                        if resources
                            .writer
                            .fail_next_write
                            .swap(false, Ordering::Relaxed)
                        {
                            return Err(std::io::Error::other("injected journal write failure"));
                        }

                        file.write_all(line)
                    },
                )
            })
        })
        .await
        .map_err(|error| SessionError::Io(std::io::Error::other(error)))
        .and_then(|result| result)
        .inspect_err(|_| tracing::warn!(session = self.id().as_str(), "journal write failed"))
    }

    pub async fn record_settings(
        &self,
        model: Option<String>,
        mode: Mode,
        reasoning_effort: ReasoningEffort,
    ) -> Result<(), SessionError> {
        self.append_durable(JournalRecord::Settings {
            model,
            mode,
            reasoning_effort,
            provider: None,
        })
        .await
    }

    /// Record a model change together with the provider that serves it.
    ///
    /// The provider is written only when it is known; a journal without it
    /// falls back to the catalog index on resume.
    pub async fn record_settings_with_provider(
        &self,
        model: Option<String>,
        mode: Mode,
        reasoning_effort: ReasoningEffort,
        provider: Option<String>,
    ) -> Result<(), SessionError> {
        self.append_durable(JournalRecord::Settings {
            model,
            mode,
            reasoning_effort,
            provider,
        })
        .await
    }

    pub async fn record_attachment(&self, attachment: ImageInput) -> Result<(), SessionError> {
        self.append_durable(JournalRecord::Attachment { attachment })
            .await
    }

    pub async fn record_attachment_removed(&self, path: String) -> Result<(), SessionError> {
        self.append_durable(JournalRecord::AttachmentRemoved { path })
            .await
    }

    /// Record a rewind as one durable transition.
    ///
    /// Attachment removals are written before the rewind record so a partial
    /// write never truncates the conversation without also forgetting the
    /// images that belonged to the dropped prefix.
    pub async fn record_rewind(
        &self,
        user_index: usize,
        keep_messages: usize,
        keep_conversation: usize,
        prompt: String,
        removed_attachments: Vec<String>,
    ) -> Result<(), SessionError> {
        for path in removed_attachments {
            self.append(JournalRecord::AttachmentRemoved { path })
                .await?;
        }

        self.append(JournalRecord::Rewind {
            user_index,
            keep_messages,
            keep_conversation,
            prompt,
        })
        .await?;

        self.sync().await
    }

    pub async fn queue_add(&self, id: String, text: String) -> Result<(), SessionError> {
        self.queue_add_skill(id, text, None).await
    }

    pub async fn queue_add_skill(
        &self,
        id: String,
        text: String,
        skill: Option<dx_core::event::SkillActivation>,
    ) -> Result<(), SessionError> {
        self.append_durable(JournalRecord::QueueAdded { id, text, skill })
            .await
    }

    pub async fn queue_retract(&self) -> Result<(), SessionError> {
        self.append_durable(JournalRecord::QueueRetracted).await
    }

    pub async fn queue_paused(&self, paused: bool) -> Result<(), SessionError> {
        self.append_durable(JournalRecord::QueuePaused { paused })
            .await
    }

    async fn append_usage(&self, record: UsageRecord) -> Result<Vec<AgentEvent>, SessionError> {
        self.append(JournalRecord::Usage {
            record: record.clone(),
        })
        .await?;

        // The ledger projection is completed before budget accounting or any
        // display publication can suspend this operation.
        if let Some(ledger) = &self.params.ledger
            && let Err(error) = ledger.append(&self.params.id, &record).await
        {
            tracing::warn!(
                target: "dx::usage",
                "could not append the usage ledger; it can be rebuilt from the session: {error}"
            );
        }

        // Metered after the record is durable: a spend that the journal does not
        // hold would be a budget nobody can audit. Budget enforcement completes
        // here; the returned notifications are published by the caller's scope.
        let tap = self
            .spend
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();

        let notifications = if let Some(tap) = tap {
            tap.record_spend(
                &dx_core::subagent::AgentId::root(),
                record.usage.cost_usd.as_deref().and_then(Decimal::parse),
            )
            .await
        } else {
            Vec::new()
        };

        Ok(notifications)
    }
}

#[async_trait]
impl AgentJournal for SessionJournal {
    fn begin_turn(&self, turn: u64) {
        self.current_turn
            .store(turn, std::sync::atomic::Ordering::Relaxed);
    }

    fn end_turn(&self, _turn: u64) {
        self.current_turn
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    async fn record_message(&self, message: &Message) -> Result<(), JournalError> {
        self.append_at_turn(
            JournalRecord::Message {
                queue_id: None,
                message: message.clone(),
            },
            self.active_turn(),
        )
        .await
        .map_err(JournalError::from)
    }

    async fn record_reasoning(&self, reasoning: &ReasoningRecord) -> Result<(), JournalError> {
        self.append_at_turn(
            JournalRecord::Reasoning(reasoning.clone()),
            self.active_turn(),
        )
        .await
        .map_err(JournalError::from)
    }

    async fn record_model_attempt(&self, attempt: &ModelAttempt) -> Result<(), JournalError> {
        self.append(JournalRecord::ModelAttempt(attempt.clone()))
            .await
            .map_err(JournalError::from)
    }

    async fn record_dispatch(&self, call: &ToolCall) -> Result<(), JournalError> {
        self.append_at_turn(
            JournalRecord::Dispatch {
                call: call.clone(),
                parent_call_id: None,
            },
            self.active_turn(),
        )
        .await
        .map_err(JournalError::from)
    }

    async fn record_tool_result(&self, result: &ToolResult) -> Result<(), JournalError> {
        self.append_at_turn(
            JournalRecord::ToolResult {
                result: result.clone(),
                parent_call_id: None,
                arguments: None,
            },
            self.active_turn(),
        )
        .await
        .map_err(JournalError::from)
    }

    async fn record_nested_dispatch(
        &self,
        parent: &dx_core::CallId,
        call: &ToolCall,
    ) -> Result<(), JournalError> {
        self.append_at_turn(
            JournalRecord::Dispatch {
                call: call.clone(),
                parent_call_id: Some(parent.clone()),
            },
            self.active_turn(),
        )
        .await
        .map_err(JournalError::from)
    }

    async fn record_nested_result(
        &self,
        audit: &dx_core::codemode::AuditCall,
    ) -> Result<(), JournalError> {
        self.append_at_turn(
            JournalRecord::ToolResult {
                result: audit.result.clone(),
                parent_call_id: Some(audit.parent_call_id.clone()),
                arguments: Some(audit.call.arguments.clone()),
            },
            self.active_turn(),
        )
        .await
        .map_err(JournalError::from)
    }

    async fn record_usage(&self, usage: &UsageRecord) -> Result<Vec<AgentEvent>, JournalError> {
        self.append_usage(usage.clone())
            .await
            .map_err(JournalError::from)
    }

    async fn record_compaction(&self, projection: &CompactionRecord) -> Result<(), JournalError> {
        self.append(JournalRecord::Compaction(projection.clone()))
            .await
            .map_err(JournalError::from)
    }

    async fn sync(&self) -> Result<(), JournalError> {
        SessionJournal::sync(self).await.map_err(JournalError::from)
    }
}

impl SessionJournal {
    /// Append a user-visible message and return the durable write.
    #[cfg(test)]
    pub async fn record_user_message(&self, text: impl Into<String>) -> Result<(), SessionError> {
        self.append(JournalRecord::Message {
            queue_id: None,
            message: Message::user_text(text),
        })
        .await
    }
}

fn lock_writer(paths: &StatePaths, id: &str) -> Result<nix::fcntl::Flock<File>, SessionError> {
    let path = paths.session_dir(id).join("lock");
    private_state::try_lock_exclusive(&path).map_err(|error| {
        if error.kind() == ErrorKind::WouldBlock {
            SessionError::InUse(format!("{id}: {error}"))
        } else {
            SessionError::open_storage(&path, error)
        }
    })
}

/// Claim the session directory and open its journal under the writer lock.
fn create_open_journal(params: &JournalParams) -> Result<OpenJournal, SessionError> {
    let id = params.id.as_str();

    ensure_private_dir(&params.paths.sessions)?;

    // The identifier is handed out before the first write, so the directory may
    // already exist: an attachment claims it to store session-owned bytes. The
    // journal itself must not, or this id has already been used.
    ensure_private_dir(&params.paths.session_dir(id))?;
    ensure_private_dir(&params.paths.attachment_dir(id))?;

    if params.paths.journal_path(id).exists() {
        return Err(SessionError::InUse(format!(
            "{id}: the session already has a journal"
        )));
    }

    let lock = lock_writer(&params.paths, id)?;
    let journal_path = params.paths.journal_path(id);
    let file = open_private_append(&journal_path)?;

    // Publish the new journal file and its session directory entries before
    // the header is written, so a power loss cannot leave the directory missing
    // a journal whose records were later synced.
    for dir in journal_path.ancestors().skip(1).take(2) {
        File::open(dir)?.sync_all()?;
    }

    Ok(OpenJournal {
        file,
        _lock: lock,
        unsynced: false,
    })
}

/// Render one record as a newline-terminated journal line.
fn render_line(at: u64, record: JournalRecord) -> Result<Vec<u8>, SessionError> {
    render_line_at(at, record, None)
}

fn render_line_at(
    at: u64,
    record: JournalRecord,
    turn: Option<u64>,
) -> Result<Vec<u8>, SessionError> {
    let line = JournalLine {
        v: JOURNAL_VERSION,
        at,
        turn,
        record,
    };
    let mut rendered =
        serde_json::to_vec(&line).map_err(|error| SessionError::Serialize(error.to_string()))?;

    rendered.push(b'\n');

    Ok(rendered)
}

/// The header and initial settings of a new session, rendered and newline
/// terminated so they can be written before the file is published.
fn header_lines(params: &JournalParams) -> Result<Vec<Vec<u8>>, SessionError> {
    let created_at = now_seconds();
    let records = [
        JournalRecord::Header {
            session_id: params.id.as_str().to_owned(),
            project_root: params.project_root.display().to_string(),
            created_at,
            model: params.model.clone(),
            mode: params.mode,
        },
        initial_settings(params),
    ];

    records
        .into_iter()
        .map(|record| render_line(created_at, record))
        .collect()
}

fn initial_settings(params: &JournalParams) -> JournalRecord {
    let pin =
        crate::model_select::ModelPin::saved(params.provider.as_deref(), params.model.as_deref())
            .ok();
    JournalRecord::Settings {
        model: pin
            .as_ref()
            .map(|pin| pin.model.clone())
            .or_else(|| params.model.clone()),
        mode: params.mode,
        reasoning_effort: params.reasoning_effort,
        provider: pin
            .map(|pin| pin.route.id().to_owned())
            .or_else(|| params.provider.clone()),
    }
}

pub(crate) fn new_session_id() -> SessionId {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let counter = NEXT_ID.fetch_add(1, Ordering::Relaxed);

    SessionId(format!(
        "{:x}-{:x}-{:x}",
        nanos,
        std::process::id(),
        counter
    ))
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

/// Validate that a saved session is a real directory inside the state store.
pub(crate) fn checked_session_dir(
    paths: &StatePaths,
    id: &SessionId,
) -> Result<PathBuf, SessionError> {
    let dir = paths.session_dir(id.as_str());
    let metadata = std::fs::symlink_metadata(&dir).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SessionError::NotFound(id.to_string())
        } else {
            SessionError::Io(error)
        }
    })?;

    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(SessionError::Unsafe(format!(
            "session `{id}` is not a regular session directory"
        )));
    }

    Ok(dir)
}

/// Validate that a saved session journal is a real regular file.
pub(crate) fn checked_journal_path(
    paths: &StatePaths,
    id: &SessionId,
) -> Result<PathBuf, SessionError> {
    let _ = checked_session_dir(paths, id)?;
    let path = paths.journal_path(id.as_str());
    let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            SessionError::NotFound(id.to_string())
        } else {
            SessionError::Io(error)
        }
    })?;

    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(SessionError::Unsafe(format!(
            "session `{id}` journal is not a regular file"
        )));
    }

    Ok(path)
}

/// Open a journal read-only without following a final symlink and confirm it
/// is still a regular file after opening.
pub(crate) fn open_regular_nofollow(path: &Path) -> Result<File, SessionError> {
    private_state::open_regular(path, OpenOptions::new().read(true))
        .map_err(|error| SessionError::open_storage(path, error))
}

/// Read a session without taking the writer lock, for listing and ledger
/// rebuilding. Unreadable, malformed, or unsafe journals are reported to the
/// caller.
pub fn load_read_only(paths: &StatePaths, id: &SessionId) -> Result<LoadedSession, SessionError> {
    let path = checked_journal_path(paths, id)?;
    let file = open_regular_nofollow(&path)?;

    let loaded = load::load_from_file(file, &path, None)?;
    check_session_id(&loaded, id)?;

    Ok(loaded)
}

/// Rank only journals whose accepted prefix could be resumed in this project.
pub(crate) fn continuation_time(
    paths: &StatePaths,
    id: &SessionId,
    project_root: &Path,
) -> Option<u64> {
    let path = checked_journal_path(paths, id).ok()?;
    let mut file = open_regular_nofollow(&path).ok()?;
    let (loaded, _) = load::inspect_trailing(&mut file, &path, project_root).ok()?;
    check_session_id(&loaded, id).ok()?;

    has_prompt(&loaded.conversation)
        .then(|| activity_time(&path, loaded.last_message_at, loaded.header.created_at))
}

fn check_session_id(loaded: &LoadedSession, id: &SessionId) -> Result<(), SessionError> {
    if &loaded.header.id != id {
        return Err(SessionError::Corrupt {
            line: 1,
            message: format!("header session id does not match directory `{id}`"),
        });
    }

    Ok(())
}

/// Bytes read from the front of a journal before the scan widens its window.
const SUMMARY_PREFIX_BYTES: u64 = 256 * 1024;

/// Largest window the summary scan tries before it gives up.
const SUMMARY_MAX_BYTES: u64 = 4 * 1024 * 1024;

/// Longest session title kept before eliding.
const TITLE_MAX_CHARS: usize = 72;

/// Shown when a conversation holds no user prompt.
const NO_PROMPT_TITLE: &str = "(no prompt yet)";

/// A session list row: enough to identify a session without loading it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionListing {
    pub id: SessionId,
    pub created_at: u64,
    /// Unix seconds of the newest message, falling back to the header time.
    pub last_message_at: u64,
    pub project_root: PathBuf,
    pub title: String,
}

/// Summaries for every session holding at least one user prompt, newest
/// message first.
///
/// The scan is best-effort and bounded so the TUI can refresh it cheaply: only
/// the ends of each journal are read, and a journal that is unreadable, corrupt,
/// or missing its header is skipped instead of failing the whole list. A session
/// without a prompt is omitted, because there is nothing to resume.
pub fn summaries(paths: &StatePaths) -> Vec<SessionListing> {
    let Ok(entries) = std::fs::read_dir(&paths.sessions) else {
        return Vec::new();
    };

    let mut listings = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let id = SessionId::parse(name.to_str()?).ok()?;

            summary_for(paths, &id)
        })
        .collect::<Vec<_>>();

    listings.sort_by(|left, right| {
        right
            .last_message_at
            .cmp(&left.last_message_at)
            .then_with(|| left.id.cmp(&right.id))
    });

    listings
}

/// The first prompt in `conversation`, normalized to one line and elided.
pub fn title_from_prompt(conversation: &Conversation) -> String {
    conversation
        .messages()
        .iter()
        .filter(|message| journal_read::is_prompt(message))
        .find_map(|message| title_from_text(&message.text()))
        .unwrap_or_else(|| NO_PROMPT_TITLE.to_owned())
}

/// Whether `conversation` holds a prompt worth resuming.
pub fn has_prompt(conversation: &Conversation) -> bool {
    conversation.messages().iter().any(journal_read::is_prompt)
}

fn summary_for(paths: &StatePaths, id: &SessionId) -> Option<SessionListing> {
    let path = checked_journal_path(paths, id).ok()?;
    let scan = scan_prefix(&path, id)?;
    let title = title_from_text(scan.prompt.as_deref()?)?;
    let stored_root = PathBuf::from(scan.project_root);
    let project_root = std::fs::canonicalize(&stored_root).unwrap_or(stored_root);

    Some(SessionListing {
        id: id.clone(),
        created_at: scan.created_at,
        last_message_at: activity_time(&path, scan.last_message_at, scan.created_at),
        project_root,
        title,
    })
}

/// What the front of a journal says about a session.
struct PrefixScan {
    created_at: u64,
    project_root: String,
    /// The first active user prompt found, verbatim.
    prompt: Option<String>,
    /// Unix seconds of the newest active message, or zero when every record
    /// predates per-record timestamps.
    last_message_at: u64,
}

/// Read the header, active prompt, and newest timestamp of a journal.
///
/// The first pass reads a bounded prefix for speed. A prefix may hold only
/// assistant and tool records, or a rewind can drop the prompt seen there, so
/// the scan widens until it has read the whole journal (or its byte cap).
/// `None` means the journal cannot be summarized at all.
fn scan_prefix(path: &Path, id: &SessionId) -> Option<PrefixScan> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    let length = metadata.len().max(1);
    let mut window = SUMMARY_PREFIX_BYTES;

    loop {
        if let Some((scan, complete)) = read_prefix(path, window, length, id) {
            if complete {
                return Some(scan);
            }

            if window >= length || window >= SUMMARY_MAX_BYTES {
                return scan.prompt.is_some().then_some(scan);
            }
        }

        if window >= length || window >= SUMMARY_MAX_BYTES {
            return None;
        }

        window = (window.saturating_mul(4)).min(length);
    }
}

/// One windowed pass over the front of a journal.
///
/// The flag is false when the window stopped mid-record or before the end of
/// the file, which means the caller has to retry with a wider window.
fn read_prefix(
    path: &Path,
    window: u64,
    length: u64,
    id: &SessionId,
) -> Option<(PrefixScan, bool)> {
    let file = open_regular_nofollow(path).ok()?;
    let mut scan = journal_read::RecordScan::new(file, window.min(length));
    let mut line = Vec::new();
    let mut header: Option<(u64, String)> = None;
    let mut active: SummaryState = SummaryState::default();

    loop {
        match scan.read_record(&mut line) {
            Ok(true) => {}
            Ok(false) => break,
            Err(_) => return None,
        }

        let Some(record) = serde_json::from_slice::<JournalLine>(&line).ok() else {
            // Summaries are best-effort: a damaged tail after a prompt must not
            // hide a session that can still be listed and resumed. Before the
            // first prompt there is nothing safe to summarize.
            if active.prompts.is_empty() {
                return None;
            }

            break;
        };

        observe_record(record, id, &mut header, &mut active)?;
    }

    let complete = window >= length && !scan.truncated();

    let (created_at, project_root) = header?;
    let prompt = active.prompts.into_iter().next().map(|(_, text)| text);
    let last_message_at = active.ats.iter().copied().max().unwrap_or(0);

    Some((
        PrefixScan {
            created_at,
            project_root,
            prompt,
            last_message_at,
        },
        complete,
    ))
}

/// Active message timestamps and prompt candidates a summary scan replays.
#[derive(Default)]
struct SummaryState {
    /// Timestamp of every active message record, in active order.
    ats: Vec<u64>,
    /// Active prompt candidates keyed by message position.
    prompts: Vec<(usize, String)>,
}

fn observe_record(
    record: JournalLine,
    id: &SessionId,
    header: &mut Option<(u64, String)>,
    active: &mut SummaryState,
) -> Option<()> {
    match record.record {
        JournalRecord::Header {
            session_id,
            project_root,
            created_at,
            ..
        } => {
            if header.is_some() || session_id != id.as_str() {
                return None;
            }

            *header = Some((created_at, project_root));
        }
        JournalRecord::Message { message, .. } => {
            header.as_ref()?;

            let position = active.ats.len();
            active.ats.push(record.at);

            if journal_read::is_prompt(&message) {
                active.prompts.push((position, message.text()));
            }
        }
        JournalRecord::Rewind { keep_messages, .. } => {
            header.as_ref()?;

            active.ats.truncate(keep_messages.min(active.ats.len()));
            active
                .prompts
                .retain(|(position, _)| *position < keep_messages);
        }
        _ => {}
    }

    Some(())
}

/// Modification time is a legacy ordering hint, never evidence for deletion.
fn activity_time(path: &Path, last_message_at: u64, created_at: u64) -> u64 {
    if last_message_at > 0 {
        return last_message_at.max(created_at);
    }

    std::fs::symlink_metadata(path)
        .ok()
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default()
        .max(created_at)
}

/// The first non-blank line of `text`, whitespace collapsed, elided to a title.
pub(crate) fn title_from_text(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let collapsed = line.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut title = collapsed.chars().take(TITLE_MAX_CHARS).collect::<String>();

    if collapsed.chars().count() > TITLE_MAX_CHARS {
        title.pop();
        title.push('…');
    }

    Some(title)
}

// Exercise the actual Responses serializer without a live provider or widening
// the production provider API for the recovery test.
#[cfg(test)]
#[path = "../../dx-chatgpt/src/request.rs"]
mod responses_request;

/// The batching contract: a step's records cost one barrier, not one each.
#[cfg(test)]
mod sync_tests {
    use dx_core::policy::Mode;
    use dx_core::provider::ReasoningEffort;

    use super::{JournalLine, JournalRecord, SessionJournal};
    use crate::state::StatePaths;

    fn fixture() -> (tempfile::TempDir, StatePaths) {
        let dir = tempfile::TempDir::new().unwrap();
        let state = StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        };

        (dir, state)
    }

    fn kinds(path: &std::path::Path) -> Vec<JournalRecord> {
        let text = std::fs::read_to_string(path).unwrap();

        assert!(
            text.ends_with('\n'),
            "a barrier never leaves an unterminated record: {text:?}"
        );

        text.lines()
            .map(|line| serde_json::from_str::<JournalLine>(line).unwrap().record)
            .collect()
    }

    /// One documented performance contract: a step of records pays one disk
    /// barrier, and the records it wrote before that barrier are all readable,
    /// in order, by the time it lands.
    #[tokio::test]
    async fn a_step_of_records_costs_one_barrier() {
        let (_dir, state) = fixture();
        let project = state.root.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let journal = SessionJournal::pending(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            None,
            None,
        )
        .unwrap();
        let path = state.journal_path(journal.id().as_str());

        journal
            .append(JournalRecord::QueuePaused { paused: true })
            .await
            .unwrap();
        journal
            .append(JournalRecord::QueuePaused { paused: false })
            .await
            .unwrap();
        journal
            .append(JournalRecord::QueuePaused { paused: true })
            .await
            .unwrap();

        assert_eq!(journal.barriers_for_test(), 0, "appends are buffered");

        journal.sync().await.unwrap();

        assert_eq!(journal.barriers_for_test(), 1, "one barrier for the step");
        assert_eq!(
            kinds(&path).len(),
            5,
            "the header, the settings, and all three records"
        );

        // A barrier with nothing new behind it costs nothing.
        journal.sync().await.unwrap();

        assert_eq!(journal.barriers_for_test(), 1);

        // A record that answers to the user carries its own barrier.
        journal
            .queue_add("queued-id".to_owned(), "held input".to_owned())
            .await
            .unwrap();

        assert_eq!(journal.barriers_for_test(), 2);

        let written = kinds(&path);
        let paused: Vec<_> = written
            .iter()
            .filter_map(|record| match record {
                JournalRecord::QueuePaused { paused } => Some(*paused),
                _ => None,
            })
            .collect();

        assert_eq!(paused, vec![true, false, true], "in append order");

        assert!(matches!(
            written.last(),
            Some(JournalRecord::QueueAdded { id, .. }) if id == "queued-id"
        ));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use dx_core::journal::AgentJournal;
    use dx_core::policy::Mode;
    use dx_core::provider::ReasoningEffort;
    use dx_core::tool::{ToolCall, ToolResult};
    use tempfile::TempDir;

    use super::{
        BlockingJob, JournalLine, JournalRecord, PendingWriteJob, SessionError, SessionId,
        SessionJournal,
    };
    use crate::state::StatePaths;
    use crate::usage::UsageLedger;

    struct DropProbe {
        active: tokio::sync::watch::Receiver<usize>,
        released_before_guard: Arc<AtomicBool>,
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            if *self.active.borrow() == 1 {
                self.released_before_guard.store(true, Ordering::SeqCst);
            }
        }
    }

    #[test]
    fn blocking_job_releases_resources_before_the_pending_guard_including_unwind() {
        for panic_inside in [false, true] {
            let (counter, _) = tokio::sync::watch::channel(0usize);
            let counter = Arc::new(counter);
            let pending = PendingWriteJob::start(&counter);
            let released = Arc::new(AtomicBool::new(false));
            let probe = DropProbe {
                active: counter.subscribe(),
                released_before_guard: Arc::clone(&released),
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                BlockingJob::new(probe, pending).run(|_| {
                    if panic_inside {
                        panic!("blocking job unwind");
                    }
                    7
                })
            }));
            if panic_inside {
                assert!(result.is_err(), "probe panic propagates");
            } else {
                assert_eq!(result.expect("job returns"), 7);
            }
            assert!(
                released.load(Ordering::SeqCst),
                "resources drop while the guard still counts the job (panic={panic_inside})"
            );
            assert_eq!(
                *counter.borrow(),
                0,
                "the guard decrements after resources drop (panic={panic_inside})"
            );
        }
    }

    #[test]
    fn a_journal_read_is_bounded() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("journal.jsonl");
        let over = std::io::Cursor::new(b"0123456789".to_vec());
        let error = super::load::read_bounded(over, &path, 5).expect_err("over the limit");

        assert!(matches!(error, SessionError::TooLarge { .. }), "{error}");
        assert!(error.to_string().contains("larger than"), "{error}");

        let at_limit = std::io::Cursor::new(b"12345".to_vec());

        assert_eq!(
            super::load::read_bounded(at_limit, &path, 5).expect("at the limit"),
            b"12345"
        );
    }

    fn fixture() -> (TempDir, std::path::PathBuf, StatePaths, Arc<UsageLedger>) {
        let dir = TempDir::new().unwrap();
        let state = StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        };
        // The state root and the project root must be separate.
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let ledger = Arc::new(UsageLedger::open(&state));

        (dir, project, state, ledger)
    }

    #[tokio::test]
    async fn failed_writes_seal_the_file_until_explicit_reopen() {
        use std::io::Write;

        for fault in ["torn header", "torn append", "failed sync"] {
            let (_dir, project, state, ledger) = fixture();
            let journal = Arc::new(
                SessionJournal::pending(
                    &state,
                    &project,
                    None,
                    Mode::Coding,
                    ReasoningEffort::Default,
                    None,
                    None,
                )
                .unwrap(),
            );
            if fault != "torn header" {
                journal.record_user_message("previous").await.unwrap();
            }
            let path = state.journal_path(journal.id().as_str());
            let mut line = serde_json::to_vec(&JournalLine {
                v: super::JOURNAL_VERSION,
                at: 0,
                turn: None,
                record: JournalRecord::Message {
                    queue_id: None,
                    message: dx_core::Message::user_text("complete"),
                },
            })
            .unwrap();
            line.push(b'\n');

            let (written, after_write) = tokio::sync::oneshot::channel();
            let (fail, fail_now) = std::sync::mpsc::channel();
            let failing = Arc::clone(&journal);
            let first = tokio::task::spawn_blocking(move || {
                let mut written = Some(written);
                failing
                    .writer
                    .write(&failing.params, Some(&line), |file, bytes| {
                        file.write_all(if fault == "failed sync" {
                            bytes
                        } else {
                            &bytes[..5]
                        })?;
                        written.take().unwrap().send(()).unwrap();
                        fail_now.recv().unwrap();
                        Err(std::io::Error::other(fault))
                    })
            });
            after_write.await.unwrap();
            let prefix = std::fs::read(&path).unwrap();
            let waiting = Arc::clone(&journal);
            let (queued, queued_rx) = tokio::sync::oneshot::channel();
            let second = tokio::task::spawn_blocking(move || {
                queued.send(()).unwrap();
                waiting
                    .writer
                    .write(&waiting.params, Some(b"must not append"), |_, _| {
                        panic!("sealed writer touched disk")
                    })
            });
            queued_rx.await.unwrap();
            fail.send(()).unwrap();
            assert!(
                first
                    .await
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains(fault)
            );
            assert!(
                second
                    .await
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains(fault)
            );
            assert_eq!(std::fs::read(&path).unwrap(), prefix);
            assert!(matches!(
                SessionJournal::open(&state, journal.id(), &project, Arc::clone(&ledger)).await,
                Err(SessionError::InUse(_))
            ));

            journal.release_failed().await.unwrap();
            assert!(journal.record_user_message("stale writer").await.is_err());
            let reopened = SessionJournal::open(&state, journal.id(), &project, ledger).await;
            if fault == "torn header" {
                assert!(matches!(
                    reopened,
                    Err(SessionError::Corrupt { line: 1, .. })
                ));
                assert_eq!(std::fs::read(&path).unwrap(), prefix);
            } else {
                let (fresh, loaded) = reopened.unwrap();
                let texts: Vec<_> = loaded
                    .conversation
                    .messages()
                    .iter()
                    .map(dx_core::Message::text)
                    .collect();
                assert_eq!(
                    texts,
                    if fault == "failed sync" {
                        vec!["previous", "complete"]
                    } else {
                        vec!["previous"]
                    }
                );
                fresh.record_user_message("fresh writer").await.unwrap();
            }
        }
    }

    #[tokio::test]
    async fn a_new_session_writes_a_private_header_and_reloads() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            Some("vendor/model".to_owned()),
            Mode::Plan,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();

        journal.record_user_message("hello").await.unwrap();
        drop(journal);

        let (loaded_journal, loaded) = SessionJournal::open(&state, &id, &project, ledger)
            .await
            .unwrap();

        assert_eq!(loaded.mode, Mode::Plan);
        assert_eq!(loaded.model.as_deref(), Some("vendor/model"));
        assert_eq!(loaded.conversation.messages().len(), 1);
        assert_eq!(loaded.conversation.messages()[0].text(), "hello");
        assert_eq!(loaded.records, 3);

        let mode = std::os::unix::fs::PermissionsExt::mode(
            &std::fs::metadata(state.journal_path(id.as_str()))
                .unwrap()
                .permissions(),
        );

        assert_eq!(mode & 0o777, 0o600);
        drop(loaded_journal);
    }

    #[tokio::test]
    async fn a_pending_session_writes_nothing_until_its_first_record() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::pending(
            &state,
            &project,
            Some("vendor/model".to_owned()),
            Mode::Coding,
            ReasoningEffort::Default,
            None,
            Some(Arc::clone(&ledger)),
        )
        .unwrap();
        let id = journal.id().clone();

        assert!(
            !state.session_dir(id.as_str()).exists(),
            "allocating a session must not touch the state directory"
        );
        assert!(!state.journal_path(id.as_str()).exists());

        journal.record_user_message("first").await.unwrap();

        assert!(state.journal_path(id.as_str()).exists());
        assert_eq!(journal.id(), &id, "the id never changes once handed out");

        drop(journal);

        let (journal, loaded) = SessionJournal::open(&state, &id, &project, ledger)
            .await
            .unwrap();

        assert_eq!(loaded.conversation.messages().len(), 1);
        assert_eq!(loaded.conversation.messages()[0].text(), "first");
        assert_eq!(loaded.records, 3, "header, settings, and the prompt");
        assert!(loaded.last_message_at > 0, "records are timestamped");
        drop(journal);
    }

    #[tokio::test]
    async fn every_record_is_stamped_and_the_newest_message_wins() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();

        journal.record_user_message("hello").await.unwrap();

        let path = state.journal_path(id.as_str());
        let first = std::fs::read_to_string(&path).unwrap();

        assert_eq!(first.lines().count(), 3, "{first}");
        assert!(
            first
                .lines()
                .all(|line| serde_json::from_str::<serde_json::Value>(line)
                    .unwrap()
                    .get("at")
                    .and_then(serde_json::Value::as_u64)
                    .is_some_and(|at| at > 0)),
            "{first}"
        );

        // A later message must be stamped with at least the same second; a
        // pinned clock is impossible here, so only the ordering holds.
        journal.record_user_message("again").await.unwrap();
        drop(journal);

        let contents = std::fs::read_to_string(&path).unwrap();
        let newest = contents
            .lines()
            .filter_map(|line| serde_json::from_str::<JournalLine>(line).ok())
            .filter(|line| matches!(line.record, JournalRecord::Message { .. }))
            .map(|line| line.at)
            .next_back()
            .expect("a message record");
        let loaded = super::load_read_only(&state, &id).unwrap();

        assert_eq!(loaded.last_message_at, newest);
        assert_eq!(loaded.conversation.messages().len(), 2);
        assert!(newest > 0);
    }

    #[tokio::test]
    async fn reasoning_effort_round_trips_through_settings() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            Some("vendor/model".to_owned()),
            Mode::Coding,
            ReasoningEffort::High,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();

        drop(journal);

        let (journal, loaded) = SessionJournal::open(&state, &id, &project, Arc::clone(&ledger))
            .await
            .unwrap();

        assert_eq!(loaded.reasoning_effort, ReasoningEffort::High);

        journal
            .record_settings(None, Mode::Plan, ReasoningEffort::Low)
            .await
            .unwrap();
        drop(journal);

        let (_, loaded) = SessionJournal::open(&state, &id, &project, Arc::clone(&ledger))
            .await
            .unwrap();

        assert_eq!(loaded.reasoning_effort, ReasoningEffort::Low);
    }

    #[tokio::test]
    async fn a_resumed_session_keeps_its_continuation_state() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();
        let continuation = dx_core::Continuation::new(
            "signed-provider",
            "signed-model",
            serde_json::json!({ "opaque": "CONTINUATION-SENTINEL" }),
        );
        let reply = dx_core::Message::assistant(vec![
            dx_core::Content::text("answer"),
            dx_core::Content::continuation(continuation.clone()),
        ]);

        journal.record_user_message("go").await.unwrap();
        journal.record_message(&reply).await.unwrap();
        drop(journal);

        let (journal, loaded) = SessionJournal::open(&state, &id, &project, ledger)
            .await
            .unwrap();

        assert_eq!(loaded.conversation.messages().len(), 2);
        assert_eq!(loaded.conversation.messages()[1], reply);
        assert_eq!(
            loaded.conversation.messages()[1].continuation(),
            Some(&continuation),
            "the originating route and model must survive the resume"
        );
        assert_eq!(loaded.conversation.messages()[1].text(), "answer");
        drop(journal);
    }

    #[test]
    fn a_journal_written_before_continuation_state_still_loads() {
        // A journal from an older build has no continuation record anywhere; it
        // must load without a migration pass.
        let bytes = br#"{"v":1,"at":1,"kind":"header","session_id":"ses_legacy","project_root":"/project","created_at":1,"model":null,"mode":"coding"}
{"v":1,"at":2,"kind":"message","message":{"role":"user","content":[{"kind":"text","text":"hello"}]}}
{"v":1,"at":3,"kind":"message","message":{"role":"assistant","content":[{"kind":"text","text":"hi"}]}}
"#;

        let loaded =
            super::load::load_from_bytes(&bytes[..], None).expect("a legacy journal loads");

        assert_eq!(loaded.header.id.as_str(), "ses_legacy");
        assert_eq!(loaded.conversation.messages().len(), 2);
        assert_eq!(loaded.conversation.messages()[1].text(), "hi");
        assert!(
            loaded
                .conversation
                .messages()
                .iter()
                .all(|message| message.continuation().is_none()),
            "{:?}",
            loaded.conversation.messages()
        );
    }

    #[tokio::test]
    async fn a_recorded_provider_survives_a_resume() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            Some("deepseek-v4.1-flash".to_owned()),
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();

        journal
            .record_settings_with_provider(
                Some("deepseek-v4.1-flash".to_owned()),
                Mode::Coding,
                ReasoningEffort::Default,
                Some("opencode-go".to_owned()),
            )
            .await
            .unwrap();
        drop(journal);

        let (_, loaded) = SessionJournal::open(&state, &id, &project, Arc::clone(&ledger))
            .await
            .unwrap();

        // A duplicated id must re-select the same provider after a resume.
        assert_eq!(loaded.provider.as_deref(), Some("opencode-go"));
    }

    #[tokio::test]
    async fn a_journal_without_a_provider_reads_none() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            Some("vendor/model".to_owned()),
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();

        journal.record_user_message("hello").await.unwrap();
        drop(journal);

        let (_, loaded) = SessionJournal::open(&state, &id, &project, Arc::clone(&ledger))
            .await
            .unwrap();

        // Older journals carry no provider and fall back to the catalog index.
        assert_eq!(loaded.provider, None);
    }

    #[tokio::test]
    async fn an_old_settings_record_without_an_effort_reads_as_default() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::High,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();
        let path = state.journal_path(id.as_str());

        drop(journal);

        use std::io::Write;

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();

        file.write_all(b"{\"v\":1,\"kind\":\"settings\",\"model\":null,\"mode\":\"coding\"}\n")
            .unwrap();
        drop(file);

        let (_, loaded) = SessionJournal::open(&state, &id, &project, ledger)
            .await
            .unwrap();

        assert_eq!(loaded.reasoning_effort, ReasoningEffort::Default);
    }

    #[tokio::test]
    async fn an_oversized_journal_is_refused_without_truncation() {
        let (_dir, project, state, ledger) = fixture();
        let id = SessionId::parse("oversized-session").unwrap();
        let dir = state.session_dir(id.as_str());
        let path = state.journal_path(id.as_str());

        std::fs::create_dir_all(&dir).unwrap();
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(super::MAX_JOURNAL_BYTES + 1).unwrap();
        drop(file);

        let error = SessionJournal::open(&state, &id, &project, ledger)
            .await
            .expect_err("over the load limit");

        assert!(matches!(error, SessionError::TooLarge { .. }), "{error}");
        assert!(error.to_string().contains("archive or delete"), "{error}");
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            super::MAX_JOURNAL_BYTES + 1,
            "a refused journal must not be modified"
        );
    }

    #[test]
    fn a_fifo_replacing_a_checked_journal_is_refused_without_waiting() {
        let (_dir, _, state, _) = fixture();
        let id = super::new_session_id();
        std::fs::create_dir_all(state.session_dir(id.as_str())).unwrap();
        std::fs::write(state.journal_path(id.as_str()), b"").unwrap();
        let path = super::checked_journal_path(&state, &id).unwrap();
        std::fs::remove_file(&path).unwrap();
        nix::unistd::mkfifo(&path, nix::sys::stat::Mode::S_IRWXU).unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || tx.send(super::open_regular_nofollow(&path)).unwrap());
        let result = rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert!(matches!(result, Err(SessionError::Unsafe(_))));
    }

    #[tokio::test]
    async fn accepting_a_candidate_rejects_replaced_journals_before_repair() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let (dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();
        drop(journal);
        let path = state.journal_path(id.as_str());
        let torn = format!("{}{{", std::fs::read_to_string(&path).unwrap());
        std::fs::write(&path, &torn).unwrap();
        let candidate = SessionJournal::open_candidate(&state, &id, &project, Arc::clone(&ledger))
            .await
            .unwrap();
        let original = dir.path().join("original");
        std::fs::rename(&path, &original).unwrap();
        std::fs::write(&path, &torn).unwrap();

        assert!(matches!(
            candidate.accept().await,
            Err(SessionError::Unsafe(_))
        ));
        assert_eq!(std::fs::read_to_string(original).unwrap(), torn);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), torn);

        let candidate = SessionJournal::open_candidate(&state, &id, &project, ledger)
            .await
            .unwrap();

        let target = dir.path().join("target");
        std::fs::write(&target, b"unrelated").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        std::fs::remove_file(&path).unwrap();
        symlink(&target, path).unwrap();

        assert!(matches!(
            candidate.accept().await,
            Err(SessionError::Unsafe(_))
        ));
        assert_eq!(
            std::fs::metadata(target).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[tokio::test]
    async fn a_second_writer_is_refused() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();

        let error = SessionJournal::open(&state, &id, &project, ledger)
            .await
            .expect_err("second writer");

        assert!(matches!(error, SessionError::InUse(_)), "{error}");
        drop(journal);
    }

    #[tokio::test]
    async fn an_incomplete_trailing_record_is_removed_but_earlier_corruption_is_rejected() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();
        let path = state.journal_path(id.as_str());

        journal.record_user_message("kept").await.unwrap();
        drop(journal);

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        use std::io::Write;
        file.write_all(b"{\"kind\":\"message\",\"message\":")
            .unwrap();
        drop(file);

        let (journal, loaded) = SessionJournal::open(&state, &id, &project, ledger.clone())
            .await
            .unwrap();
        assert_eq!(loaded.conversation.messages().len(), 1);
        drop(journal);

        let mut contents = std::fs::read_to_string(&path).unwrap();
        contents.insert_str(contents.find('\n').unwrap() + 1, "not-json\n");
        std::fs::write(&path, contents).unwrap();

        let error = SessionJournal::open(&state, &id, &project, ledger)
            .await
            .expect_err("corruption");

        assert!(matches!(error, SessionError::Corrupt { .. }), "{error}");
    }

    #[tokio::test]
    async fn a_complete_schema_invalid_tail_is_reported_without_being_truncated() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();
        let path = state.journal_path(id.as_str());

        journal.record_user_message("kept").await.unwrap();
        drop(journal);

        let unknown = br#"{"v":1,"at":3,"kind":"not_a_record"}"#;
        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        use std::io::Write;
        file.write_all(unknown).unwrap();
        drop(file);

        let before = std::fs::read(&path).unwrap();
        let error = SessionJournal::open(&state, &id, &project, ledger)
            .await
            .expect_err("unknown schema");

        assert!(
            matches!(error, SessionError::Corrupt { line: 4, .. }),
            "{error}"
        );
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "a complete but incompatible record is not treated as a torn write"
        );
    }

    #[tokio::test]
    async fn flush_journal_syncs_buffered_session_records_before_shutdown() {
        let (_dir, project, state, ledger) = fixture();
        let journal = Arc::new(
            SessionJournal::create(
                &state,
                &project,
                None,
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let id = journal.id().clone();
        let barriers = journal.barriers_for_test();

        journal
            .record_user_message("buffered before shutdown")
            .await
            .unwrap();

        assert_eq!(
            journal.barriers_for_test(),
            barriers,
            "an ordinary append is not itself durable"
        );

        crate::metrics::flush_journal(Some(&journal)).await;

        assert!(
            journal.barriers_for_test() > barriers,
            "shutdown must pay the journal barrier after buffered records"
        );
        drop(journal);

        let (reopened, loaded) = SessionJournal::open(&state, &id, &project, ledger)
            .await
            .expect("reopen");

        assert_eq!(loaded.conversation.messages().len(), 1);
        drop(reopened);
    }

    #[tokio::test]
    async fn legacy_duplicates_recover_only_batch_local_evidence() {
        use dx_core::{Content, Message, ProviderRequest, ToolStatus};

        let (dir, project, paths, ledger) = fixture();
        let journal = SessionJournal::create(
            &paths,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let repeated = ToolCall::new("call_legacy", "read", serde_json::json!({"path":"x"}));
        let reserved = ToolCall::new("call_recovered_1", "read", serde_json::json!({}));
        let image_path = dir.path().join("image.png");
        std::fs::write(&image_path, b"fixture").unwrap();
        let image = dx_core::ImageInput::new("image/png", image_path, 1, 1, 7);
        let batches = [
            (vec![repeated.clone()], Some("first output"), true),
            (vec![repeated.clone()], None, false),
            (vec![repeated.clone()], Some("later output"), true),
            (
                vec![repeated.clone(), repeated.clone()],
                Some("ambiguous output"),
                true,
            ),
            (vec![reserved], None, false),
            (vec![repeated.clone(), repeated.clone()], None, false),
        ];
        for (calls, output, intent) in batches {
            journal
                .record_message(&Message::assistant(
                    calls.into_iter().map(Content::ToolCall).collect(),
                ))
                .await
                .unwrap();
            journal
                .record_settings(None, Mode::Coding, ReasoningEffort::Default)
                .await
                .unwrap();
            if intent {
                journal.record_dispatch(&repeated).await.unwrap();
            }
            if let Some(output) = output {
                let mut result = ToolResult::new(&repeated, ToolStatus::Ok, output, false);
                if output != "later output" {
                    result.images.push(image.clone());
                }
                journal.record_tool_result(&result).await.unwrap();
            }
        }
        journal
            .record_compaction(&dx_core::CompactionRecord {
                checkpoint: None,
                summary: "summary".to_owned(),
                covered_messages: 10,
                model: "test/model".to_owned(),
                chunks: 1,
            })
            .await
            .unwrap();
        let id = journal.id().clone();
        let path = paths.journal_path(id.as_str());
        let bytes = std::fs::read(&path).unwrap();
        drop(journal);

        let (fresh, loaded) = SessionJournal::open(&paths, &id, &project, ledger)
            .await
            .unwrap();
        let messages = loaded.conversation.messages();
        assert_eq!(messages.len(), 12);
        assert_eq!(loaded.projection.unwrap().covered_messages, 10);
        assert_eq!(std::fs::read(path).unwrap(), bytes);
        assert_eq!(
            super::load_read_only(&paths, &id).unwrap().conversation,
            loaded.conversation
        );
        drop(fresh);

        let calls: Vec<_> = messages.iter().flat_map(Message::tool_calls).collect();
        let results: Vec<_> = messages.iter().flat_map(Message::results).collect();
        assert_eq!(calls.len(), results.len());
        assert_eq!(
            calls
                .iter()
                .map(|call| call.id.as_str())
                .collect::<Vec<_>>(),
            [
                "call_legacy",
                "call_recovered_2",
                "call_recovered_3",
                "call_recovered_4",
                "call_recovered_5",
                "call_recovered_1",
                "call_recovered_6",
                "call_recovered_7",
            ]
        );
        for (index, (call, result)) in calls.iter().zip(&results).enumerate() {
            assert_eq!(call.id, result.call_id);
            assert_eq!(
                result.status,
                match index {
                    0 | 2 => ToolStatus::Ok,
                    3 | 4 => ToolStatus::Indeterminate,
                    _ => ToolStatus::NotExecuted,
                }
            );
            assert_eq!(result.images.len(), usize::from(index == 0));
            match index {
                0 => assert_eq!(result.content, "first output"),
                2 => assert_eq!(result.content, "later output"),
                _ => assert!(!result.content.contains("output"), "{result:?}"),
            }
        }

        let request = ProviderRequest {
            model: "test/model".to_owned(),
            system: String::new(),
            messages: messages.to_vec().into(),
            tools: vec![],
            supports_parallel_tool_calls: None,
            max_output_tokens: Some(64),
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: None,
            cache_policy: dx_core::CachePolicy::Default,
            measurement: None,
            automatic_retries: true,
        };
        let chat = dx_openai::messages::request_body(&request).unwrap();
        let responses = super::responses_request::body(&request).unwrap();
        let chat_ids: Vec<_> = chat["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item["tool_call_id"].as_str())
            .collect();
        let response_ids: Vec<_> = responses["input"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "function_call_output")
            .map(|item| item["call_id"].as_str().unwrap())
            .collect();
        let ids: Vec<_> = calls.iter().map(|call| call.id.as_str()).collect();
        assert_eq!(chat_ids, ids);
        assert_eq!(response_ids, ids);
    }

    #[tokio::test]
    async fn resume_reconstructs_indeterminate_and_not_executed_calls() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();
        let first = ToolCall::new("call-1", "write_file", serde_json::json!({}));
        let second = ToolCall::new("call-2", "read_file", serde_json::json!({}));
        let assistant = dx_core::message::Message::assistant(vec![
            dx_core::content::Content::ToolCall(first.clone()),
            dx_core::content::Content::ToolCall(second.clone()),
        ]);

        journal.record_message(&assistant).await.unwrap();
        journal.record_dispatch(&first).await.unwrap();
        journal
            .record_tool_result(&ToolResult::new(
                &first,
                dx_core::tool::ToolStatus::Ok,
                "done",
                false,
            ))
            .await
            .unwrap();
        drop(journal);

        let (journal, loaded) = SessionJournal::open(&state, &id, &project, ledger)
            .await
            .unwrap();
        let messages = loaded.conversation.messages();

        assert_eq!(messages.len(), 2);
        let results = messages[1].results().collect::<Vec<_>>();

        assert_eq!(results[0].status, dx_core::tool::ToolStatus::Ok);
        assert_eq!(results[1].status, dx_core::tool::ToolStatus::NotExecuted);
        drop(journal);
    }

    #[tokio::test]
    async fn a_different_project_root_is_rejected() {
        let (dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();
        let other = dir.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        drop(journal);

        let error = SessionJournal::open(&state, &id, &other, ledger)
            .await
            .expect_err("root mismatch");

        assert!(
            matches!(error, SessionError::RootMismatch { .. }),
            "{error}"
        );
    }

    #[test]
    fn ids_reject_path_separators() {
        assert!(SessionId::parse("2025-abc_1").is_ok());
        assert!(SessionId::parse("../escape").is_err());
        assert!(SessionId::parse("a/b").is_err());
        assert!(SessionId::parse("").is_err());
    }

    /// The records resume classifies tool calls from keep their journal shape.
    ///
    /// Resume decides `Indeterminate` versus `NotExecuted` from these lines, so
    /// a serde change that silently renames a tag or field would change what a
    /// resumed session believes already ran.
    #[test]
    fn no_replay_records_keep_their_journal_shape() {
        use dx_core::{CompactionRecord, Content, Message, ToolStatus};
        use serde_json::json;

        let call = ToolCall::new("call-1", "write_file", json!({"path": "a"}));
        let wire_call = json!({"id": "call-1", "name": "write_file", "arguments": {"path": "a"}});
        let cases = [
            (
                JournalRecord::Message {
                    message: Message::assistant(vec![Content::ToolCall(call.clone())]),
                    queue_id: None,
                },
                json!({
                    "kind": "message",
                    "message": {
                        "role": "assistant",
                        "content": [{"kind": "tool_call", "id": "call-1", "name": "write_file",
                                     "arguments": {"path": "a"}}],
                    },
                }),
            ),
            (
                JournalRecord::Dispatch {
                    call: call.clone(),
                    parent_call_id: None,
                },
                json!({"kind": "dispatch", "call": wire_call}),
            ),
            (
                JournalRecord::ToolResult {
                    result: ToolResult::new(&call, ToolStatus::Ok, "done", false),
                    parent_call_id: None,
                    arguments: None,
                },
                json!({
                    "kind": "tool_result",
                    "result": {"call_id": "call-1", "name": "write_file", "status": "ok",
                               "content": "done", "truncated": false, "images": []},
                }),
            ),
            (
                JournalRecord::ToolResult {
                    result: ToolResult::new(&call, ToolStatus::Indeterminate, "unknown", true),
                    parent_call_id: None,
                    arguments: None,
                },
                json!({
                    "kind": "tool_result",
                    "result": {"call_id": "call-1", "name": "write_file",
                               "status": "indeterminate", "content": "unknown",
                               "truncated": true, "images": []},
                }),
            ),
            (
                JournalRecord::Compaction(CompactionRecord {
                    checkpoint: None,
                    summary: "summary".to_owned(),
                    covered_messages: 3,
                    model: "test/model".to_owned(),
                    chunks: 1,
                }),
                json!({"kind": "compaction", "summary": "summary", "covered_messages": 3,
                   "model": "test/model", "chunks": 1}),
            ),
        ];

        for (record, mut expected) in cases {
            expected["v"] = json!(super::JOURNAL_VERSION);
            expected["at"] = json!(7);

            let line = JournalLine {
                v: super::JOURNAL_VERSION,
                at: 7,
                turn: None,
                record,
            };

            assert_eq!(serde_json::to_value(&line).unwrap(), expected);
            assert_eq!(
                serde_json::from_value::<JournalLine>(expected).unwrap(),
                line
            );
        }
    }

    /// Resume classifies each call from the evidence on disk, written here as
    /// literal journal lines so the decoder, not the writer, is under test.
    #[test]
    fn resume_classifies_literal_evidence_without_replaying() {
        use dx_core::ToolStatus;

        let header = r#"{"v":1,"at":1,"kind":"header","session_id":"s1","project_root":"/","created_at":1,"model":null,"mode":"coding"}"#;
        let assistant = r#"{"v":1,"at":2,"kind":"message","message":{"role":"assistant","content":[{"kind":"tool_call","id":"c","name":"write_file","arguments":{}}]}}"#;
        let dispatch = r#"{"v":1,"at":3,"kind":"dispatch","call":{"id":"c","name":"write_file","arguments":{}}}"#;
        // No `images`: journals written before the field existed must still load.
        let result = r#"{"v":1,"at":4,"kind":"tool_result","result":{"call_id":"c","name":"write_file","status":"ok","content":"done","truncated":false}}"#;
        let conflicting = r#"{"v":1,"at":3,"kind":"dispatch","call":{"id":"c","name":"write_file","arguments":{"path":"other"}}}"#;
        let cases = [
            (
                "dispatched and answered",
                vec![dispatch, result],
                ToolStatus::Ok,
            ),
            (
                "dispatched without a result",
                vec![dispatch],
                ToolStatus::Indeterminate,
            ),
            (
                "dispatched with other arguments",
                vec![conflicting],
                ToolStatus::Indeterminate,
            ),
            ("never dispatched", vec![], ToolStatus::NotExecuted),
        ];

        for (name, evidence, expected) in cases {
            let mut lines = vec![header, assistant];

            lines.extend(evidence);

            let bytes = lines.join("\n");
            let loaded = super::load::load_from_bytes(bytes.as_bytes(), None).unwrap();
            let results: Vec<_> = loaded
                .conversation
                .messages()
                .iter()
                .flat_map(dx_core::Message::results)
                .collect();

            assert_eq!(results.len(), 1, "{name}");
            assert_eq!(results[0].call_id.as_str(), "c", "{name}");
            assert_eq!(results[0].status, expected, "{name}");
            assert_eq!(
                results[0].content == "done",
                expected == ToolStatus::Ok,
                "{name}"
            );
        }
    }

    /// A provider that reuses a tool-call id from a resumed session is refused
    /// before anything is dispatched or journaled as conversation state.
    #[tokio::test]
    async fn a_resumed_session_refuses_a_reused_call_id_before_dispatch() {
        use std::sync::Mutex;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use async_trait::async_trait;
        use dx_core::provider::{
            FinishReason, ModelInfo, Provider, ProviderEvent, ProviderRequest, ProviderStream,
        };
        use dx_core::tool::{Tool, ToolContext, ToolError, ToolOutput, ToolSpec};
        use dx_core::{
            Agent, AgentConfig, AgentError, Content, Message, Policy, ProviderError, ToolRegistry,
            ToolStatus,
        };
        use tokio_util::sync::CancellationToken;

        struct ReusingProvider {
            call: Mutex<Option<ToolCall>>,
        }

        #[async_trait]
        impl Provider for ReusingProvider {
            async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
                Ok(Vec::new())
            }

            fn stream(&self, _request: ProviderRequest) -> ProviderStream {
                let call = self.call.lock().unwrap().take().expect("one request");

                Box::pin(futures_util::stream::iter([
                    Ok(ProviderEvent::ToolCallComplete(call)),
                    Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
                ]))
            }
        }

        struct CountingTool(Arc<AtomicUsize>);

        #[async_trait]
        impl Tool for CountingTool {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: "write_file".to_owned(),
                    description: "counts invocations".to_owned(),
                    parameters: serde_json::json!({"type": "object"}),
                }
            }

            async fn execute(
                &self,
                _call: &ToolCall,
                _context: &ToolContext,
            ) -> Result<ToolOutput, ToolError> {
                self.0.fetch_add(1, Ordering::SeqCst);

                Ok(ToolOutput::text("ran"))
            }
        }

        fn kinds(path: &std::path::Path) -> Vec<String> {
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|line| {
                    let value: serde_json::Value = serde_json::from_str(line).unwrap();

                    value["kind"].as_str().unwrap().to_owned()
                })
                .collect()
        }

        let answered = ToolCall::new("call-answered", "write_file", serde_json::json!({}));
        let unanswered = ToolCall::new("call-unanswered", "write_file", serde_json::json!({}));

        // Both a completed call and an indeterminate one must stay unrepeatable.
        for reused in [&answered, &unanswered] {
            let (_dir, project, paths, ledger) = fixture();
            let journal = SessionJournal::create(
                &paths,
                &project,
                None,
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap();
            let id = journal.id().clone();

            journal
                .record_message(&Message::assistant(vec![
                    Content::ToolCall(answered.clone()),
                    Content::ToolCall(unanswered.clone()),
                ]))
                .await
                .unwrap();
            journal.record_dispatch(&answered).await.unwrap();
            journal
                .record_tool_result(&ToolResult::new(&answered, ToolStatus::Ok, "done", false))
                .await
                .unwrap();
            journal.record_dispatch(&unanswered).await.unwrap();
            drop(journal);

            let (journal, mut loaded) =
                SessionJournal::open(&paths, &id, &project, Arc::clone(&ledger))
                    .await
                    .unwrap();
            let history = loaded.conversation.clone();
            let path = paths.journal_path(id.as_str());
            let before = kinds(&path).len();
            let calls = Arc::new(AtomicUsize::new(0));
            let mut registry = ToolRegistry::new();

            registry.register(CountingTool(Arc::clone(&calls)));

            let mut agent = Agent::new(
                Arc::new(ReusingProvider {
                    call: Mutex::new(Some(reused.clone())),
                }),
                Arc::new(registry),
                Policy::new(Mode::Coding),
                AgentConfig::new("test/model", "you are a test agent"),
                ToolContext::new(project.clone(), project.clone()),
            );

            agent.set_journal(Arc::new(journal));

            let (sink, _events) = dx_core::BoundedEventSink::new(256);
            let emitter = sink.emitter(tokio_util::sync::CancellationToken::new());
            let error = agent
                .run(
                    &mut loaded.conversation,
                    &emitter,
                    &CancellationToken::new(),
                )
                .await
                .expect_err("a reused id is refused");

            assert!(matches!(error, AgentError::Provider(_)), "{error}");
            assert!(error.to_string().contains(reused.id.as_str()), "{error}");
            assert_eq!(calls.load(Ordering::SeqCst), 0, "{}", reused.id);
            assert_eq!(loaded.conversation, history, "{}", reused.id);

            let appended = kinds(&path).split_off(before);

            assert!(
                appended
                    .iter()
                    .all(|kind| !matches!(kind.as_str(), "message" | "dispatch" | "tool_result")),
                "{}: {appended:?}",
                reused.id
            );

            // Release the writer lock before reopening.
            drop(agent);

            let (_journal, reloaded) = SessionJournal::open(&paths, &id, &project, ledger)
                .await
                .unwrap();

            assert_eq!(reloaded.conversation, history, "{}", reused.id);
        }
    }
}

#[cfg(test)]
mod extra_tests {
    use std::sync::Arc;

    use crate::session::JournalRecord;

    use dx_core::journal::AgentJournal;
    use dx_core::policy::Mode;
    use dx_core::provider::ReasoningEffort;
    use tempfile::TempDir;

    use super::SessionJournal;
    use crate::state::StatePaths;
    use crate::usage::UsageLedger;

    fn fixture() -> (TempDir, std::path::PathBuf, StatePaths, Arc<UsageLedger>) {
        let dir = TempDir::new().unwrap();
        let state = StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        };
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let ledger = Arc::new(UsageLedger::open(&state));

        (dir, project, state, ledger)
    }

    #[tokio::test]
    async fn a_valid_unterminated_record_is_retained() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();
        let path = state.journal_path(id.as_str());

        journal.record_user_message("kept").await.unwrap();
        drop(journal);

        let contents = std::fs::read(&path).unwrap();
        let without_newline = contents.strip_suffix(b"\n").unwrap_or(&contents).to_vec();

        std::fs::write(&path, without_newline).unwrap();

        let (journal, loaded) = SessionJournal::open(&state, &id, &project, ledger)
            .await
            .unwrap();

        assert_eq!(loaded.conversation.messages().len(), 1);
        assert!(std::fs::read(&path).unwrap().ends_with(b"\n"));
        drop(journal);
    }

    #[tokio::test]
    async fn loading_a_repair_buffer_matches_loading_the_file() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            Some("vendor/model".to_owned()),
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();
        let path = state.journal_path(id.as_str());

        journal.record_user_message("first").await.unwrap();
        journal
            .record_settings(
                Some("vendor/other".to_owned()),
                Mode::Plan,
                ReasoningEffort::High,
            )
            .await
            .unwrap();
        journal.record_user_message("second").await.unwrap();
        journal
            .record_attachment(dx_core::content::ImageInput::new(
                "image/png",
                std::path::PathBuf::from("/tmp/image.png"),
                4,
                3,
                100,
            ))
            .await
            .unwrap();
        journal
            .queue_add("queue-1".to_owned(), "later".to_owned())
            .await
            .unwrap();
        drop(journal);

        let bytes = std::fs::read(&path).unwrap();
        let loaded_bytes = super::load::load_from_bytes(&bytes, Some(&project)).unwrap();
        let loaded_path = super::load::load_from_path(&path, Some(&project)).unwrap();

        assert_eq!(loaded_bytes, loaded_path);
        assert_eq!(loaded_bytes.records, 7);
        assert_eq!(loaded_bytes.conversation.messages().len(), 2);
        assert_eq!(loaded_bytes.model.as_deref(), Some("vendor/other"));
        assert_eq!(loaded_bytes.mode, Mode::Plan);
        assert_eq!(loaded_bytes.reasoning_effort, ReasoningEffort::High);
        assert_eq!(loaded_bytes.queued.len(), 1);
        assert!(loaded_bytes.queue_paused);
        assert_eq!(loaded_bytes.attachments.len(), 1);
    }

    #[tokio::test]
    async fn a_submitted_attachment_is_not_restored_as_pending() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let image = dx_core::content::ImageInput::new(
            "image/png",
            std::path::PathBuf::from("/tmp/submitted.png"),
            4,
            3,
            100,
        );
        let pending = dx_core::content::ImageInput::new(
            "image/png",
            std::path::PathBuf::from("/tmp/pending.png"),
            2,
            2,
            80,
        );

        journal.record_attachment(image.clone()).await.unwrap();
        journal.record_attachment(pending.clone()).await.unwrap();
        journal
            .append(JournalRecord::Message {
                queue_id: None,
                message: dx_core::message::Message::user_with_images(
                    Some("look".to_owned()),
                    vec![image],
                ),
            })
            .await
            .unwrap();
        let id = journal.id().clone();
        let path = state.journal_path(id.as_str());

        drop(journal);

        let loaded = super::load::load_from_path(&path, Some(&project)).unwrap();

        assert_eq!(loaded.attachments, vec![pending]);
    }

    #[tokio::test]
    async fn a_removed_attachment_is_not_restored_as_pending() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let kept = dx_core::content::ImageInput::new(
            "image/png",
            std::path::PathBuf::from("/tmp/kept.png"),
            2,
            2,
            80,
        );
        let removed = dx_core::content::ImageInput::new(
            "image/png",
            std::path::PathBuf::from("/tmp/removed.png"),
            4,
            3,
            100,
        );

        journal.record_attachment(kept.clone()).await.unwrap();
        journal.record_attachment(removed.clone()).await.unwrap();
        journal
            .record_attachment_removed(removed.path.display().to_string())
            .await
            .unwrap();
        let id = journal.id().clone();
        let path = state.journal_path(id.as_str());

        drop(journal);

        let loaded = super::load::load_from_path(&path, Some(&project)).unwrap();

        assert_eq!(loaded.attachments, vec![kept]);
    }

    #[tokio::test]
    async fn queued_message_replay_consumes_pending_input_only_on_a_complete_record() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            Some("openrouter:vendor/model".into()),
            Mode::Coding,
            ReasoningEffort::Default,
            ledger,
        )
        .await
        .unwrap();
        journal
            .queue_add("queued".into(), "follow up".into())
            .await
            .unwrap();
        let path = state.journal_path(journal.id().as_str());
        drop(journal);
        let mut bytes = std::fs::read(&path).unwrap();
        let line = serde_json::to_vec(&serde_json::json!({
            "v": 1, "kind": "message", "queue_id": "queued",
            "message": dx_core::message::Message::user_text("follow up"),
        }))
        .unwrap();
        bytes.extend(&line[..line.len() - 1]);
        std::fs::write(&path, &bytes).unwrap();
        let mut file = super::open_private_append(&path).unwrap();
        let (torn, repair) = super::load::inspect_trailing(&mut file, &path, &project).unwrap();
        super::load::apply_trailing_repair(&mut file, repair).unwrap();
        assert!(torn.conversation.messages().is_empty());
        assert_eq!(torn.queued[0].text, "follow up");

        bytes.extend(&line[line.len() - 1..]);
        bytes.push(b'\n');
        let complete = super::load::load_from_bytes(&bytes, Some(&project)).unwrap();
        assert_eq!(complete.conversation.messages().len(), 1);
        assert!(complete.queued.is_empty());
    }

    /// Journals written before consumption became one record marked a queued
    /// follow-up as delivered with a separate `QueueDelivered` record and then
    /// recorded the user message without a queue id. Resume must still read
    /// them: the consumed entry does not come back, and an entry no marker
    /// consumed stays queued.
    #[tokio::test]
    async fn an_old_journal_restores_its_queue_without_replaying_delivered_input() {
        use super::JournalLine;
        use dx_core::message::{Message, Role};

        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let path = state.journal_path(journal.id().as_str());
        drop(journal);

        let mut bytes = std::fs::read(&path).unwrap();
        let old = [
            JournalRecord::QueueAdded {
                id: "sent".to_owned(),
                text: "delivered follow-up".to_owned(),
                skill: None,
            },
            JournalRecord::QueueDelivered {
                id: "sent".to_owned(),
            },
            JournalRecord::Message {
                queue_id: None,
                message: Message::user_text("delivered follow-up"),
            },
            JournalRecord::QueueAdded {
                id: "held".to_owned(),
                text: "still waiting".to_owned(),
                skill: None,
            },
        ];
        for record in old {
            bytes.extend(
                serde_json::to_vec(&JournalLine {
                    v: super::JOURNAL_VERSION,
                    at: 0,
                    turn: None,
                    record,
                })
                .unwrap(),
            );
            bytes.push(b'\n');
        }

        let loaded = super::load::load_from_bytes(&bytes, Some(&project)).unwrap();
        let user: Vec<String> = loaded
            .conversation
            .messages()
            .iter()
            .filter(|message| message.role == Role::User)
            .map(Message::text)
            .collect();

        assert_eq!(user, ["delivered follow-up"]);
        assert_eq!(
            loaded.queued,
            [super::QueuedInput {
                id: "held".to_owned(),
                text: "still waiting".to_owned(),
                skill: None,
            }]
        );
    }

    #[tokio::test]
    async fn compaction_and_queue_state_are_restored() {
        let (_dir, project, state, ledger) = fixture();
        let journal = SessionJournal::create(
            &state,
            &project,
            None,
            Mode::Plan,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();

        journal.record_user_message("older").await.unwrap();
        journal.record_user_message("newer").await.unwrap();
        journal
            .record_compaction(&dx_core::CompactionRecord {
                checkpoint: None,
                summary: "older summary".to_owned(),
                covered_messages: 1,
                model: "vendor/model".to_owned(),
                chunks: 1,
            })
            .await
            .unwrap();
        journal
            .queue_add("queue-1".to_owned(), "follow up".to_owned())
            .await
            .unwrap();
        drop(journal);

        let (journal, loaded) = SessionJournal::open(&state, &id, &project, ledger)
            .await
            .unwrap();

        assert_eq!(loaded.mode, Mode::Plan);
        assert_eq!(loaded.projection.unwrap().summary, "older summary");
        assert_eq!(loaded.queued.len(), 1);
        assert_eq!(loaded.queued[0].text, "follow up");
        assert!(loaded.queue_paused);
        drop(journal);
    }
}

#[cfg(test)]
mod summary_tests {
    use std::time::{Duration, SystemTime};

    use dx_core::message::{Conversation, Message};
    use dx_core::policy::Mode;
    use tempfile::TempDir;

    use super::{
        JournalLine, JournalRecord, NO_PROMPT_TITLE, SessionId, TITLE_MAX_CHARS, has_prompt,
        summaries, title_from_prompt,
    };
    use crate::state::StatePaths;

    fn paths(dir: &TempDir) -> StatePaths {
        StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        }
    }

    fn project(dir: &TempDir) -> std::path::PathBuf {
        let project = dir.path().join("project");

        std::fs::create_dir_all(&project).unwrap();

        project
    }

    fn header(id: &str, project_root: &str, created_at: u64) -> JournalRecord {
        JournalRecord::Header {
            session_id: id.to_owned(),
            project_root: project_root.to_owned(),
            created_at,
            model: None,
            mode: Mode::Coding,
        }
    }

    fn user(text: &str) -> JournalRecord {
        JournalRecord::Message {
            queue_id: None,
            message: Message::user_text(text),
        }
    }

    fn skill_user(invocation: dx_core::event::SkillInvocation, truncated: bool) -> JournalRecord {
        JournalRecord::Message {
            queue_id: None,
            message: Message::user_text(format!(
                "<skill name=\"{}\" root=\"/skills/{}\">\nbody\n</skill>",
                invocation.name, invocation.name
            ))
            .with_skill_invocation(invocation, truncated),
        }
    }

    fn assistant(text: &str) -> JournalRecord {
        JournalRecord::Message {
            queue_id: None,
            message: Message::assistant(vec![dx_core::content::Content::text(text)]),
        }
    }

    /// Write a journal whose records carry the given timestamps.
    fn write_journal_at(paths: &StatePaths, id: &str, records: Vec<(u64, JournalRecord)>) {
        let dir = paths.sessions.join(id);

        std::fs::create_dir_all(&dir).unwrap();

        let body = records
            .into_iter()
            .map(|(at, record)| {
                serde_json::to_string(&JournalLine {
                    v: 1,
                    at,
                    turn: None,
                    record,
                })
                .unwrap()
            })
            .collect::<Vec<_>>()
            .join("\n");

        std::fs::write(dir.join("journal.jsonl"), format!("{body}\n")).unwrap();
    }

    /// Write a journal whose records all share the header's timestamp.
    fn write_journal(paths: &StatePaths, id: &str, records: Vec<JournalRecord>) {
        let at = records
            .iter()
            .find_map(|record| match record {
                JournalRecord::Header { created_at, .. } => Some(*created_at),
                _ => None,
            })
            .unwrap_or_default();

        write_journal_at(
            paths,
            id,
            records.into_iter().map(|record| (at, record)).collect(),
        );
    }

    fn listing<'a>(listings: &'a [super::SessionListing], id: &str) -> &'a super::SessionListing {
        listings
            .iter()
            .find(|listing| listing.id.as_str() == id)
            .unwrap_or_else(|| panic!("{id} was not listed: {listings:?}"))
    }

    #[test]
    fn the_first_prompt_becomes_the_title() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = project(&dir);

        write_journal(
            &paths,
            "session-a",
            vec![
                header("session-a", project.to_str().unwrap(), 10),
                assistant("thinking"),
                user("add a fuzzy picker\nand keep it small"),
            ],
        );

        let listings = summaries(&paths);

        assert_eq!(listings.len(), 1);
        assert_eq!(listings[0].id, SessionId::parse("session-a").unwrap());
        assert_eq!(listings[0].created_at, 10);
        assert_eq!(listings[0].title, "add a fuzzy picker");
        assert_eq!(
            listings[0].project_root,
            std::fs::canonicalize(&project).unwrap()
        );
    }

    #[test]
    fn titles_collapse_whitespace_and_elide_long_prompts() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = project(&dir);
        let long = "word ".repeat(40);

        write_journal(
            &paths,
            "session-spaced",
            vec![
                header("session-spaced", project.to_str().unwrap(), 1),
                user("\n\n  fix   the\tspacing \nsecond line"),
            ],
        );
        write_journal(
            &paths,
            "session-long",
            vec![
                header("session-long", project.to_str().unwrap(), 2),
                user(&long),
            ],
        );

        let listings = summaries(&paths);

        assert_eq!(
            listing(&listings, "session-spaced").title,
            "fix the spacing"
        );

        let title = listing(&listings, "session-long").title.clone();

        assert_eq!(title.chars().count(), TITLE_MAX_CHARS);
        assert!(title.ends_with('…'));
    }

    #[test]
    fn a_journal_without_a_prompt_is_not_listed() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = project(&dir);

        write_journal(
            &paths,
            "session-assistant-only",
            vec![
                header("session-assistant-only", project.to_str().unwrap(), 3),
                assistant("I have nothing to do yet"),
            ],
        );
        write_journal(
            &paths,
            "session-header-only",
            vec![header("session-header-only", project.to_str().unwrap(), 4)],
        );

        assert!(summaries(&paths).is_empty());
    }

    #[test]
    fn a_journal_holding_only_a_skill_message_is_not_listed() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = project(&dir);

        write_journal(
            &paths,
            "session-skill",
            vec![
                header("session-skill", project.to_str().unwrap(), 5),
                skill_user(dx_core::event::SkillInvocation::new("review", None), false),
            ],
        );

        assert!(summaries(&paths).is_empty());
    }

    #[test]
    fn a_prompt_beyond_the_first_window_is_still_found() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = project(&dir);
        let filler = "x".repeat(300 * 1024);

        write_journal(
            &paths,
            "session-quiet",
            vec![
                header("session-quiet", project.to_str().unwrap(), 6),
                assistant(&filler),
                user("far into the journal"),
            ],
        );

        let listings = summaries(&paths);

        assert_eq!(listings.len(), 1);
        assert_eq!(listings[0].title, "far into the journal");
    }

    #[test]
    fn corrupt_and_headerless_journals_are_skipped() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = project(&dir);

        write_journal(
            &paths,
            "session-good",
            vec![
                header("session-good", project.to_str().unwrap(), 7),
                user("kept"),
            ],
        );

        for id in ["session-garbage", "session-headerless"] {
            std::fs::create_dir_all(paths.sessions.join(id)).unwrap();
        }

        std::fs::write(
            paths.sessions.join("session-garbage/journal.jsonl"),
            b"{not json}\n",
        )
        .unwrap();
        write_journal(&paths, "session-headerless", vec![user("no header")]);

        let listings = summaries(&paths);

        assert_eq!(listings.len(), 1);
        assert_eq!(listings[0].id.as_str(), "session-good");
    }

    #[test]
    fn listings_are_newest_message_first_and_ties_break_by_id() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = project(&dir);
        let root = project.to_str().unwrap().to_owned();

        // `session-old` started first but was resumed last, so it leads.
        write_journal_at(
            &paths,
            "session-old",
            vec![
                (10, header("session-old", &root, 10)),
                (20, user("first")),
                (90, assistant("later")),
            ],
        );
        write_journal_at(
            &paths,
            "session-new",
            vec![(30, header("session-new", &root, 30)), (30, user("new"))],
        );
        write_journal_at(
            &paths,
            "session-b",
            vec![(20, header("session-b", &root, 20)), (20, user("b"))],
        );
        write_journal_at(
            &paths,
            "session-a",
            vec![(20, header("session-a", &root, 20)), (20, user("a"))],
        );

        let listings = summaries(&paths);

        assert_eq!(
            listings
                .iter()
                .map(|listing| listing.id.to_string())
                .collect::<Vec<_>>(),
            vec!["session-old", "session-new", "session-a", "session-b"]
        );
        assert_eq!(listing(&listings, "session-old").created_at, 10);
        assert_eq!(listing(&listings, "session-old").last_message_at, 90);
    }

    #[test]
    fn the_newest_message_is_read_from_beyond_one_tail_window() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = project(&dir);
        let root = project.to_str().unwrap().to_owned();
        let filler = "x".repeat(300 * 1024);

        // The last record is larger than the tail window, so only a wider
        // window can see the timestamp it carries.
        write_journal_at(
            &paths,
            "session-big",
            vec![
                (5, header("session-big", &root, 5)),
                (6, user("start")),
                (7, assistant(&filler)),
            ],
        );

        let listings = summaries(&paths);

        assert_eq!(listing(&listings, "session-big").last_message_at, 7);
    }

    #[test]
    fn a_journal_without_record_timestamps_falls_back_to_its_modification_time() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = project(&dir);
        let root = project.to_str().unwrap().to_owned();
        let directory = paths.sessions.join("session-legacy");

        std::fs::create_dir_all(&directory).unwrap();

        // An `at`-less journal is what a build before the field wrote.
        let body = [
            header("session-legacy", &root, 11),
            user("from before the field"),
        ]
        .into_iter()
        .map(|record| {
            let mut value = serde_json::to_value(&JournalLine {
                v: 1,
                at: 0,
                turn: None,
                record,
            })
            .unwrap();

            value.as_object_mut().unwrap().remove("at");

            serde_json::to_string(&value).unwrap()
        })
        .collect::<Vec<_>>()
        .join("\n");
        let journal = directory.join("journal.jsonl");

        std::fs::write(&journal, format!("{body}\n")).unwrap();

        let modified = SystemTime::UNIX_EPOCH + Duration::from_secs(4_242);
        std::fs::File::options()
            .write(true)
            .open(&journal)
            .unwrap()
            .set_modified(modified)
            .unwrap();

        let listings = summaries(&paths);

        assert_eq!(listing(&listings, "session-legacy").last_message_at, 4_242);
    }

    #[test]
    fn a_loaded_conversation_yields_the_same_title() {
        let mut conversation = Conversation::new();

        conversation.push(Message::system_text("system"));
        conversation.push(Message::user_text("  first\nsecond  "));

        assert_eq!(title_from_prompt(&conversation), "first");
        assert!(has_prompt(&conversation));
        assert_eq!(title_from_prompt(&Conversation::new()), NO_PROMPT_TITLE);
        assert!(!has_prompt(&Conversation::new()));
    }

    #[test]
    fn a_skill_message_alone_is_not_a_prompt() {
        let mut conversation = Conversation::new();

        conversation.push(
            Message::user_text("<skill name=\"review\" root=\"/skills/review\">\nbody\n</skill>")
                .with_skill_invocation(dx_core::event::SkillInvocation::new("review", None), false),
        );

        assert!(!has_prompt(&conversation));

        conversation.push(Message::user_text("now review it"));

        assert!(has_prompt(&conversation));
        assert_eq!(title_from_prompt(&conversation), "now review it");
    }

    #[test]
    fn fake_skill_wrapper_text_stays_an_ordinary_prompt() {
        let mut conversation = Conversation::new();
        conversation.push(Message::user_text(
            "<skill name=\"review\" root=\"/skills/review\">\nbody\n</skill>",
        ));

        assert!(has_prompt(&conversation));
        assert_eq!(conversation.messages()[0].skill_invocation(), None);
    }

    /// Fork synthesis copies the retained branch. Dropped audit parents and a
    /// projection covering dropped messages do not leak into the new journal,
    /// which is what makes a fork after a rewind start from the retained state.
    #[test]
    fn fork_records_copy_the_retained_conversation_audit_and_projection() {
        use dx_core::codemode::AuditCall;
        use dx_core::context::Projection;
        use dx_core::tool::{ToolCall, ToolResult, ToolStatus};

        use super::{fork_records, render_line};

        let call = ToolCall::new(
            "kept",
            "read_file",
            serde_json::json!({ "path": "src/lib.rs" }),
        );
        let result = ToolResult::new(&call, ToolStatus::Ok, "contents", false);
        let mut conversation = Conversation::new();

        conversation.push(Message::user_text("first prompt"));
        conversation.push(Message::assistant(vec![
            dx_core::Content::text("checking"),
            dx_core::Content::ToolCall(call.clone()),
        ]));
        conversation.push(Message::tool_results([result.clone()]));
        conversation.push(Message::user_text("second prompt"));
        conversation.push(Message::assistant(vec![dx_core::Content::text("done")]));

        let audit_call = |parent: &str, id: &str| {
            let call = ToolCall::new(
                id,
                "read_file",
                serde_json::json!({ "path": format!("{id}.txt") }),
            );
            let result = ToolResult::new(&call, ToolStatus::Ok, id, false);

            AuditCall {
                pending: false,
                parent_call_id: dx_core::CallId::from(parent),
                turn: 0,
                parent_occurrence: 0,
                call,
                result,
            }
        };
        let audit = vec![
            audit_call("kept", "nested-kept"),
            audit_call("dropped", "nested-dropped"),
        ];
        let stale_projection = Projection {
            checkpoint: None,
            summary: "old summary".to_owned(),
            covered_messages: 10,
        };
        let records = fork_records(
            &conversation,
            &audit,
            &[],
            Some(&stale_projection),
            "vendor/model-a",
        );
        let mut bytes = Vec::new();

        bytes.extend(
            render_line(
                1,
                JournalRecord::Header {
                    session_id: "fork-1".to_owned(),
                    project_root: project(&tempfile::TempDir::new().unwrap())
                        .display()
                        .to_string(),
                    created_at: 1,
                    model: Some("openrouter:vendor/model-a".to_owned()),
                    mode: Mode::Coding,
                },
            )
            .unwrap(),
        );
        for (turn, record) in records {
            bytes.extend(super::render_line_at(2, record, turn).unwrap());
        }

        let loaded = super::load::load_from_bytes(&bytes, None).unwrap();

        assert_eq!(loaded.conversation, conversation);
        assert_eq!(loaded.nested_audit.len(), 1);
        assert_eq!(loaded.nested_audit[0].call.id.as_str(), "nested-kept");
        assert_eq!(loaded.nested_audit[0].result.content, "nested-kept");
        assert_eq!(
            loaded.projection, None,
            "a stale projection must be dropped"
        );

        let projection = Projection {
            checkpoint: None,
            summary: "valid summary".to_owned(),
            covered_messages: 2,
        };
        let records = fork_records(
            &conversation,
            &audit,
            &[],
            Some(&projection),
            "vendor/model-a",
        );
        let mut bytes = Vec::new();

        bytes.extend(
            render_line(
                1,
                JournalRecord::Header {
                    session_id: "fork-2".to_owned(),
                    project_root: project(&tempfile::TempDir::new().unwrap())
                        .display()
                        .to_string(),
                    created_at: 1,
                    model: Some("openrouter:vendor/model-a".to_owned()),
                    mode: Mode::Coding,
                },
            )
            .unwrap(),
        );
        for (turn, record) in records {
            bytes.extend(super::render_line_at(2, record, turn).unwrap());
        }

        let loaded = super::load::load_from_bytes(&bytes, None).unwrap();

        assert_eq!(loaded.projection, Some(projection));
    }

    #[test]
    fn a_rewind_takes_the_title_from_the_active_prompt_not_a_dropped_one() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = project(&dir);
        let root = project.to_str().unwrap().to_owned();

        write_journal_at(
            &paths,
            "session-rewound",
            vec![
                (10, header("session-rewound", &root, 10)),
                (20, user("dropped prompt")),
                (30, assistant("reply")),
                (40, user("second")),
                (
                    50,
                    JournalRecord::Rewind {
                        user_index: 1,
                        keep_messages: 2,
                        keep_conversation: 2,
                        prompt: "second".to_owned(),
                    },
                ),
                (
                    60,
                    JournalRecord::Rewind {
                        user_index: 0,
                        keep_messages: 0,
                        keep_conversation: 0,
                        prompt: "dropped prompt".to_owned(),
                    },
                ),
                (70, user("fresh title")),
            ],
        );

        let listings = summaries(&paths);

        assert_eq!(listing(&listings, "session-rewound").title, "fresh title");
        assert_eq!(listing(&listings, "session-rewound").last_message_at, 70);
    }

    #[test]
    fn the_newest_message_timestamp_ignores_the_dropped_tail() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = project(&dir);
        let root = project.to_str().unwrap().to_owned();

        write_journal_at(
            &paths,
            "session-drop-tail",
            vec![
                (10, header("session-drop-tail", &root, 10)),
                (20, user("kept prompt")),
                (30, assistant("kept reply")),
                (40, user("dropped tail")),
                (
                    50,
                    JournalRecord::Rewind {
                        user_index: 1,
                        keep_messages: 2,
                        keep_conversation: 2,
                        prompt: "dropped tail".to_owned(),
                    },
                ),
            ],
        );

        let listings = summaries(&paths);

        assert_eq!(listing(&listings, "session-drop-tail").title, "kept prompt");
        assert_eq!(listing(&listings, "session-drop-tail").last_message_at, 30);
    }

    #[test]
    fn a_session_emptied_by_rewind_is_not_listed() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = project(&dir);
        let root = project.to_str().unwrap().to_owned();

        write_journal_at(
            &paths,
            "session-empty",
            vec![
                (10, header("session-empty", &root, 10)),
                (20, user("gone")),
                (
                    30,
                    JournalRecord::Rewind {
                        user_index: 0,
                        keep_messages: 0,
                        keep_conversation: 0,
                        prompt: "gone".to_owned(),
                    },
                ),
            ],
        );

        assert!(summaries(&paths).is_empty());
    }
    #[test]
    fn fork_preserves_turn_metadata_and_occurrences() {
        use dx_core::Content;
        use dx_core::event::{HistoryReasoning, HistoryRole, OccurrenceId};
        use dx_core::tool::{ToolCall, ToolResult, ToolStatus};

        let mut conversation = Conversation::new();
        let call = ToolCall::new("dup", "bash", serde_json::json!({ "command": "one" }));
        let second_call = ToolCall::new(
            "dup",
            dx_core::codemode::NAME,
            serde_json::json!({ "code": "two" }),
        );
        conversation.push_at_turn(Message::user_text("prompt one"), 0);
        conversation.push_at_turn(
            Message::assistant(vec![
                Content::text("working"),
                Content::ToolCall(call.clone()),
            ]),
            1,
        );
        conversation.push_at_turn(
            Message::tool_results([ToolResult::new(&call, ToolStatus::Ok, "one-result", false)]),
            1,
        );
        conversation.push_at_turn(Message::user_text("prompt two"), 2);
        conversation.push_at_turn(
            Message::assistant(vec![
                Content::text("again"),
                Content::ToolCall(second_call.clone()),
            ]),
            2,
        );
        conversation.push_at_turn(
            Message::tool_results([ToolResult::new(
                &second_call,
                ToolStatus::Ok,
                "two-result",
                false,
            )]),
            2,
        );
        let reasoning = vec![
            HistoryReasoning {
                before_message: 1,
                text: "first thought".to_owned(),
                occurrence: OccurrenceId::new(1, HistoryRole::Reasoning, 1),
            },
            HistoryReasoning {
                before_message: 4,
                text: "second thought".to_owned(),
                occurrence: OccurrenceId::new(2, HistoryRole::Reasoning, 1),
            },
        ];
        let nested_child = ToolCall::new("nested", "read_file", serde_json::json!({ "path": "n" }));
        let audit = vec![dx_core::codemode::AuditCall {
            pending: false,
            parent_call_id: second_call.id.clone(),
            turn: 2,
            parent_occurrence: 1,
            call: nested_child.clone(),
            result: ToolResult::new(&nested_child, ToolStatus::Ok, "nested-two", false),
        }];
        let records = super::fork_records(&conversation, &audit, &reasoning, None, "vendor/model");
        assert!(
            records.iter().any(|(turn, _)| *turn == Some(1)),
            "fork records lost turn 1: {records:?}"
        );
        assert!(
            records.iter().any(|(turn, _)| *turn == Some(2)),
            "fork records lost turn 2: {records:?}"
        );

        let mut bytes = Vec::new();
        bytes.extend(
            super::render_line(
                1,
                JournalRecord::Header {
                    session_id: "fork-turns".to_owned(),
                    project_root: project(&tempfile::TempDir::new().unwrap())
                        .display()
                        .to_string(),
                    created_at: 1,
                    model: Some("openrouter:vendor/model".to_owned()),
                    mode: Mode::Coding,
                },
            )
            .unwrap(),
        );
        for (turn, record) in records {
            bytes.extend(super::render_line_at(2, record, turn).unwrap());
        }
        let loaded = super::load::load_from_bytes(&bytes, None).unwrap();
        assert_eq!(loaded.conversation.turn_at(0), 0);
        assert_eq!(loaded.conversation.turn_at(1), 1);
        assert_eq!(loaded.conversation.turn_at(3), 2);
        assert_eq!(
            loaded.reasoning_history, reasoning,
            "fork replay lost reasoning occurrences or turns"
        );
        let entries = crate::runtime::requests::history_entries_with_audit(
            &loaded.conversation,
            loaded.nested_audit,
            &loaded.reasoning_history,
        );
        let tools: Vec<_> = entries
            .iter()
            .filter(|entry| entry.role == HistoryRole::Tool)
            .map(|entry| {
                (
                    entry.text.as_str(),
                    entry
                        .identity
                        .call
                        .clone()
                        .map(|call| (call.turn, call.occurrence)),
                )
            })
            .collect();
        assert_eq!(
            tools,
            vec![("one-result", Some((1, 1))), ("two-result", Some((2, 1)))],
            "reused call id across turns collided after fork replay"
        );
        let tool_entries: Vec<_> = entries
            .iter()
            .filter(|entry| entry.role == HistoryRole::Tool)
            .collect();
        assert!(tool_entries[0].nested_audit.is_empty());
        assert_eq!(tool_entries[1].nested_audit.len(), 1);
        assert_eq!(tool_entries[1].nested_audit[0].result.content, "nested-two");
    }
}
