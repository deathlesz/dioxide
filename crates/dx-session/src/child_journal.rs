//! Per-agent journals.
//!
//! A child agent gets its own append-only file under
//! `sessions/<session>/agents/<agent>/journal.jsonl`. It uses the same record
//! schema as the root journal, so the same reader can inspect it, but the two
//! never interleave: a child's message, dispatch, result, and usage records land
//! in its own file, and the root journal keeps the member's roster and state
//! records plus one `AgentFinished` per turn.
//!
//! Usage records still reach the shared ledger, so cost is attributed per agent
//! without a screen of the child's conversation passing through the parent.

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use dx_core::event::{AgentEvent, MemberFailureRecord};
use dx_core::journal::{
    AgentJournal, CompactionRecord, JournalError, ModelAttempt, ReasoningRecord, UsageRecord,
};
use dx_core::message::Message;
use dx_core::subagent::AgentId;
use dx_core::tool::{ToolCall, ToolResult};
use dx_core::usage::Usage;

use crate::session::MAX_JOURNAL_BYTES;
#[cfg(test)]
use crate::session::journal_read::RecordScan;
use crate::session::load::{ChildTailRepair, child_tail_repair};
use crate::state::{ensure_private_dir, ensure_private_file};
use crate::usage::{Decimal, UsageLedger};

/// Version of the child journal format. Shares the root journal's schema, so the
/// same number means the same shape.
const JOURNAL_VERSION: u64 = crate::session::JOURNAL_VERSION;

/// One journal line: the envelope plus the record under its own key.
///
/// The record is nested rather than flattened because a flattened usage record
/// carries its own `kind` field, which would silently overwrite the envelope's
/// and make the line ambiguous to a reader.
#[derive(serde::Serialize)]
struct Line<'a, T: serde::Serialize> {
    v: u64,
    at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    turn: Option<u64>,
    kind: &'static str,
    record: &'a T,
}

/// One member's journal, read once for its transcript view.
///
/// The conversation and the usage records come from the same bytes: a view's
/// footer and the cards it shows describe one journal, and a request identity
/// lets the live event for the same request merge without counting twice.
pub struct ChildView {
    pub nested_audit: Vec<dx_core::codemode::AuditCall>,
    /// Display-only reasoning blocks replayed ahead of the messages they
    /// preceded; never part of `conversation`.
    pub reasoning_history: Vec<dx_core::event::HistoryReasoning>,
    /// The member's conversation as its transcript view shows it.
    pub conversation: dx_core::message::Conversation,
    /// Every usage record the journal carries, in the order it recorded them.
    pub usage: Vec<UsageRecord>,
    /// The display-only terminal failure record, when the member failed.
    pub failure: Option<MemberFailureRecord>,
    /// Journal records the snapshot actually parsed.
    pub records: u64,
}

/// A member's journal replayed: the conversation it continues from and the
/// summary projection that belongs with it.
pub struct ChildResume {
    pub conversation: dx_core::message::Conversation,
    /// The latest compaction the journal committed, when the replay still holds
    /// every message it covered.
    pub projection: Option<dx_core::context::Projection>,
    /// Highest turn the journal recorded, so new turns continue after it.
    pub last_turn: u64,
}

/// The journal one child agent writes to.
pub struct ChildJournal {
    path: PathBuf,
    /// The open file, shared with the blocking task that appends to it.
    file: std::sync::Arc<Mutex<Option<File>>>,
    agent: String,
    session: String,
    ledger: Option<std::sync::Arc<UsageLedger>>,
    /// Total of every usage record this child wrote, for its final report.
    usage: std::sync::Arc<std::sync::Mutex<Usage>>,
    /// The swarm's spend meter, when this member belongs to a swarm.
    spend: std::sync::Mutex<Option<std::sync::Arc<dyn crate::swarm_hub::SpendTap>>>,
    /// Agent turn subsequent records belong to, or zero between turns.
    current_turn: std::sync::atomic::AtomicU64,
}

impl std::fmt::Debug for ChildJournal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ChildJournal")
            .field("agent", &self.agent)
            .field("session", &self.session)
            .field("path", &self.path)
            .finish()
    }
}

impl ChildJournal {
    /// The journal path for one agent. Created on the first record.
    pub fn path_for(session_dir: &Path, agent: &str) -> PathBuf {
        session_dir.join("agents").join(agent).join("journal.jsonl")
    }

    /// Every agent that already has a journal directory in this session.
    ///
    /// A resumed session appends to these, so a new child must not reuse one of
    /// their ids. A session no child has written to has none.
    pub fn existing_agents(session_dir: &Path) -> std::io::Result<Vec<AgentId>> {
        let entries = match std::fs::read_dir(session_dir.join("agents")) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };

        let mut agents = Vec::new();

        for entry in entries {
            let entry = entry?;

            if let Some(name) = entry.file_name().to_str() {
                agents.push(AgentId::new(name));
            }
        }

        Ok(agents)
    }

    pub fn new(
        session_dir: &Path,
        session: &str,
        agent: &str,
        ledger: Option<std::sync::Arc<UsageLedger>>,
    ) -> Self {
        Self {
            path: Self::path_for(session_dir, agent),
            file: std::sync::Arc::new(Mutex::new(None)),
            agent: agent.to_owned(),
            session: session.to_owned(),
            ledger,
            usage: std::sync::Arc::new(std::sync::Mutex::new(Usage::default())),
            spend: std::sync::Mutex::new(None),
            current_turn: std::sync::atomic::AtomicU64::new(0),
        }
    }

    /// Install the swarm spend meter this member's usage feeds.
    ///
    /// A member that does not belong to a swarm has none: the hub would ignore
    /// its records anyway, but not installing the tap says so structurally.
    pub fn with_spend_tap(
        self,
        tap: Option<std::sync::Arc<dyn crate::swarm_hub::SpendTap>>,
    ) -> Self {
        if let Ok(mut spend) = self.spend.lock() {
            *spend = tap;
        }

        self
    }

    /// The running total of this child's usage.
    pub fn usage(&self) -> std::sync::Arc<std::sync::Mutex<Usage>> {
        std::sync::Arc::clone(&self.usage)
    }

    /// Rebuild a member's conversation, and the summary it continues from, from
    /// the journal it left behind.
    ///
    /// A member that is restored continues the conversation it had: dropping it
    /// would throw away every tool result it collected, and replaying it would
    /// repeat side effects. A journal that does not exist is a member that never
    /// ran a turn, so the conversation starts empty.
    pub fn load_resume(session_dir: &Path, agent: &str) -> Result<ChildResume, JournalError> {
        let path = Self::path_for(session_dir, agent);
        // Reopen for append only after any torn final record has been repaired,
        // so the next record cannot be concatenated onto a partial line.
        let bytes = repair_tail(&path)?;

        crate::session::load::replay_child_resume(&bytes).map_err(|error| {
            JournalError::new(format!("cannot rebuild {}: {error}", path.display()))
        })
    }

    /// Rebuild a member's conversation as its transcript view shows it.
    ///
    /// The scan and the conversation are the same as [`Self::load_resume`]'s,
    /// except that a call the journal dispatched and never answered is reported as
    /// running while `working`. A view knows the member is inside the call; a
    /// resume cannot, which is why it keeps the strict classifier.
    ///
    /// The usage records come from the same bytes as the conversation, so the
    /// view's footer describes the transcript it is shown with and a request is
    /// never counted from two different reads of the journal.
    pub fn load_view(
        session_dir: &Path,
        agent: &str,
        working: bool,
    ) -> Result<ChildView, JournalError> {
        let (path, bytes) = Self::read(session_dir, agent)?;
        let replay =
            crate::session::load::replay_child_journal_for_view_with_failure(&bytes, working)
                .map_err(|error| {
                    JournalError::new(format!("cannot rebuild {}: {error}", path.display()))
                })?;

        Ok(ChildView {
            conversation: replay.conversation,
            nested_audit: replay.audit,
            reasoning_history: replay.reasoning,
            usage: scanned_usage(&bytes),
            failure: replay.failure,
            records: replay.records,
        })
    }

    /// The journal's path and bytes. A journal that does not exist is a member
    /// that never ran a turn, so it reads as empty.
    fn read(session_dir: &Path, agent: &str) -> Result<(PathBuf, Vec<u8>), JournalError> {
        let path = Self::path_for(session_dir, agent);
        let bytes = read_bounded(&path)?;

        Ok((path, bytes))
    }

    /// The file this journal appends to.
    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The line one record becomes: the envelope, the record, and a newline.
    fn render_record<T: serde::Serialize>(
        kind: &'static str,
        record: &T,
        turn: Option<u64>,
    ) -> Result<Vec<u8>, JournalError> {
        let at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0);
        let mut rendered = serde_json::to_vec(&Line {
            v: JOURNAL_VERSION,
            at,
            turn,
            kind,
            record,
        })
        .map_err(|error| JournalError::new(format!("cannot serialize a record: {error}")))?;

        rendered.push(b'\n');

        Ok(rendered)
    }

    /// Render one record, then append and flush it on a blocking thread.
    ///
    /// Serializing is cheap and stays on the caller; the append is a file write
    /// and a flush, and a child's record can be tens of kilobytes. It runs off
    /// the async workers because every task that shares the runtime — the
    /// render loop of the interface among them — waits behind a blocking call
    /// made on one of them. The append still completes, and is flushed, before
    /// this returns: a record stays on disk before anything that depends on it
    /// can observe it.
    async fn record<T: serde::Serialize>(
        &self,
        kind: &'static str,
        record: &T,
    ) -> Result<(), JournalError> {
        self.record_at(kind, record, None).await
    }

    /// Append one record with the turn metadata its envelope carries.
    async fn record_at<T: serde::Serialize>(
        &self,
        kind: &'static str,
        record: &T,
        turn: Option<u64>,
    ) -> Result<(), JournalError> {
        let rendered = Self::render_record(kind, record, turn)?;
        let file = std::sync::Arc::clone(&self.file);
        let path = self.path.clone();

        tokio::task::spawn_blocking(move || append_record(&file, &path, &rendered))
            .await
            .map_err(|error| JournalError::new(format!("the journal writer stopped: {error}")))?
    }

    /// Create the directory and file at startup so a failed child still leaves a
    /// trace saying it was started.
    pub fn materialize(&self) -> Result<(), JournalError> {
        if let Some(parent) = self.path.parent() {
            ensure_private_dir(parent).map_err(|error| {
                JournalError::new(format!("cannot create {}: {error}", parent.display()))
            })?;
        }

        ensure_open(&self.file, &self.path)
    }
}

/// Open the journal file if it is not open yet, creating it.
///
/// The file is opened once and kept: a record is one append to an open handle,
/// not an open and a close of the same path.
fn ensure_open(file: &Mutex<Option<File>>, path: &Path) -> Result<(), JournalError> {
    let mut guard = file.lock().unwrap_or_else(|poison| poison.into_inner());

    if guard.is_none() {
        ensure_private_file(path).map_err(|error| {
            JournalError::new(format!("cannot create {}: {error}", path.display()))
        })?;
        repair_pending_tail(path)?;

        let opened = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|error| {
                JournalError::new(format!("cannot open {}: {error}", path.display()))
            })?;

        *guard = Some(opened);
    }

    Ok(())
}

/// Read a child journal through the same memory bound as the root journal.
fn read_bounded(path: &Path) -> Result<Vec<u8>, JournalError> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(JournalError::new(format!(
                "cannot read {}: {error}",
                path.display()
            )));
        }
    };
    let mut bytes = Vec::new();

    file.take(MAX_JOURNAL_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| JournalError::new(format!("cannot read {}: {error}", path.display())))?;

    if bytes.len() as u64 > MAX_JOURNAL_BYTES {
        return Err(JournalError::new(format!(
            "session journal {} is larger than the {MAX_JOURNAL_BYTES}-byte load limit; archive or delete it to resume",
            path.display()
        )));
    }

    Ok(bytes)
}

/// Sync the journal file and the three ancestor directories that publish it.
fn sync_directories(path: &Path) -> std::io::Result<()> {
    for dir in path.ancestors().skip(1).take(3) {
        File::open(dir)?.sync_all()?;
    }

    Ok(())
}

/// Repair a child journal's torn tail if its last byte is not a newline.
///
/// A journal already ending on a record boundary needs no read or rewrite, so
/// the common append path does not scan an existing transcript.
fn repair_pending_tail(path: &Path) -> Result<(), JournalError> {
    let mut probe = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(JournalError::new(format!(
                "cannot read {}: {error}",
                path.display()
            )));
        }
    };

    if probe.metadata().map(|meta| meta.len()).unwrap_or(0) == 0 {
        return Ok(());
    }

    probe
        .seek(SeekFrom::End(-1))
        .map_err(|error| JournalError::new(format!("cannot read {}: {error}", path.display())))?;
    let mut last = [0_u8; 1];
    probe
        .read_exact(&mut last)
        .map_err(|error| JournalError::new(format!("cannot read {}: {error}", path.display())))?;

    if last[0] == b'\n' {
        return Ok(());
    }

    let _ = repair_tail(path)?;

    Ok(())
}

/// Validate and repair the unterminated final record of a child journal.
///
/// A complete record missing only its newline is terminated. A torn write is
/// truncated to the previous record boundary. Complete JSON that this build
/// cannot decode is left alone so the strict replay reports it instead of
/// silently losing a record. The repaired file and its directories are synced
/// before the caller appends or replays it.
fn repair_tail(path: &Path) -> Result<Vec<u8>, JournalError> {
    let bytes = read_bounded(path)?;

    if bytes.is_empty() {
        return Ok(bytes);
    }

    let accepted = match child_tail_repair(&bytes) {
        ChildTailRepair::Clean => return Ok(bytes),
        ChildTailRepair::Terminate => {
            let mut file = OpenOptions::new().write(true).open(path).map_err(|error| {
                JournalError::new(format!("cannot open {}: {error}", path.display()))
            })?;
            file.seek(SeekFrom::End(0)).map_err(|error| {
                JournalError::new(format!("cannot repair {}: {error}", path.display()))
            })?;
            file.write_all(b"\n").map_err(|error| {
                JournalError::new(format!("cannot repair {}: {error}", path.display()))
            })?;
            file.sync_data().map_err(|error| {
                JournalError::new(format!("cannot sync {}: {error}", path.display()))
            })?;
            sync_directories(path).map_err(|error| {
                JournalError::new(format!("cannot sync {}: {error}", path.display()))
            })?;

            return Ok(bytes);
        }
        ChildTailRepair::Truncate(accepted) => accepted,
    };

    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| JournalError::new(format!("cannot open {}: {error}", path.display())))?;
    file.set_len(accepted as u64)
        .map_err(|error| JournalError::new(format!("cannot repair {}: {error}", path.display())))?;
    file.sync_data()
        .map_err(|error| JournalError::new(format!("cannot sync {}: {error}", path.display())))?;
    sync_directories(path)
        .map_err(|error| JournalError::new(format!("cannot sync {}: {error}", path.display())))?;

    Ok(bytes[..accepted].to_vec())
}

/// Put the child journal file and the directories publishing it on disk.
async fn sync_child_journal(
    file: &std::sync::Arc<Mutex<Option<File>>>,
    path: &Path,
) -> Result<(), JournalError> {
    let file = std::sync::Arc::clone(file);
    let path = path.to_path_buf();

    tokio::task::spawn_blocking(move || {
        let guard = file.lock().unwrap_or_else(|poison| poison.into_inner());
        let file = guard
            .as_ref()
            .ok_or_else(|| JournalError::new("no child journal to sync"))?;
        let failure = |error| JournalError::new(format!("cannot sync {}: {error}", path.display()));
        file.sync_data().map_err(failure)?;
        sync_directories(&path).map_err(failure)?;
        Ok(())
    })
    .await
    .map_err(|error| JournalError::new(format!("the journal sync stopped: {error}")))?
}

/// Append one rendered record to the open file, and flush it.
fn append_record(
    file: &Mutex<Option<File>>,
    path: &Path,
    rendered: &[u8],
) -> Result<(), JournalError> {
    ensure_open(file, path)?;

    let mut guard = file.lock().unwrap_or_else(|poison| poison.into_inner());
    let file = guard.as_mut().expect("opened above");

    file.write_all(rendered)
        .map_err(|error| JournalError::new(format!("append failed: {error}")))?;
    file.flush()
        .map_err(|error| JournalError::new(format!("flush failed: {error}")))
}

impl ChildJournal {
    /// Append one display-only terminal member failure record.
    pub async fn record_member_failure(
        &self,
        failure: &MemberFailureRecord,
    ) -> Result<(), JournalError> {
        self.record_at(
            "member_failure",
            failure,
            (failure.turn > 0).then_some(failure.turn),
        )
        .await
    }

    fn active_turn(&self) -> Option<u64> {
        let turn = self.current_turn.load(std::sync::atomic::Ordering::Relaxed);

        (turn > 0).then_some(turn)
    }
}

/// Append a failure record to an existing child journal, returning `false`
/// when no child journal exists yet.
///
/// The member loop only has the journal trait object, so this opens the known
/// child-journal path itself. A missing file is the caller's signal to use the
/// session-scoped fallback instead of creating a journal just for a failure.
pub(crate) async fn append_member_failure(
    session_dir: &Path,
    agent: &str,
    failure: &MemberFailureRecord,
) -> Result<bool, JournalError> {
    let path = ChildJournal::path_for(session_dir, agent);

    if !path.exists() {
        return Ok(false);
    }

    let journal = ChildJournal::new(session_dir, "", agent, None);

    journal.record_member_failure(failure).await?;
    journal.sync().await?;

    Ok(true)
}

#[async_trait]
impl AgentJournal for ChildJournal {
    fn begin_turn(&self, turn: u64) {
        self.current_turn
            .store(turn, std::sync::atomic::Ordering::Relaxed);
    }

    fn end_turn(&self, _turn: u64) {
        self.current_turn
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    async fn record_message(&self, message: &Message) -> Result<(), JournalError> {
        #[derive(serde::Serialize)]
        struct Record<'a> {
            message: &'a Message,
        }

        self.record_at("message", &Record { message }, self.active_turn())
            .await
    }

    async fn record_reasoning(&self, reasoning: &ReasoningRecord) -> Result<(), JournalError> {
        self.record_at("reasoning", reasoning, self.active_turn())
            .await
    }

    async fn record_model_attempt(&self, attempt: &ModelAttempt) -> Result<(), JournalError> {
        self.record("model_attempt", attempt).await
    }

    async fn record_dispatch(&self, call: &ToolCall) -> Result<(), JournalError> {
        #[derive(serde::Serialize)]
        struct Record<'a> {
            call: &'a ToolCall,
        }

        self.record_at("dispatch", &Record { call }, self.active_turn())
            .await
    }

    async fn record_tool_result(&self, result: &ToolResult) -> Result<(), JournalError> {
        #[derive(serde::Serialize)]
        struct Record<'a> {
            result: &'a ToolResult,
        }

        self.record_at("tool_result", &Record { result }, self.active_turn())
            .await
    }

    async fn record_nested_dispatch(
        &self,
        parent: &dx_core::CallId,
        call: &ToolCall,
    ) -> Result<(), JournalError> {
        #[derive(serde::Serialize)]
        struct Record<'a> {
            parent_call_id: &'a dx_core::CallId,
            call: &'a ToolCall,
        }
        self.record_at(
            "dispatch",
            &Record {
                parent_call_id: parent,
                call,
            },
            self.active_turn(),
        )
        .await
    }

    async fn record_nested_result(
        &self,
        audit: &dx_core::codemode::AuditCall,
    ) -> Result<(), JournalError> {
        #[derive(serde::Serialize)]
        struct Record<'a> {
            parent_call_id: &'a dx_core::CallId,
            result: &'a ToolResult,
            arguments: &'a serde_json::Value,
        }
        self.record_at(
            "tool_result",
            &Record {
                parent_call_id: &audit.parent_call_id,
                result: &audit.result,
                arguments: &audit.call.arguments,
            },
            self.active_turn(),
        )
        .await
    }

    async fn record_usage(&self, usage: &UsageRecord) -> Result<Vec<AgentEvent>, JournalError> {
        {
            let mut total = self
                .usage
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            add_usage(&mut total, &usage.usage);
        }

        self.record("usage", usage).await?;

        // The ledger is shared with the root session so per-agent cost is
        // attributed in one place. A ledger failure must not stop the child: the
        // journal still has the record, and the ledger is rebuildable from it.
        if let Some(ledger) = &self.ledger {
            match crate::session::SessionId::from_generated(&self.session) {
                Ok(id) => {
                    if let Err(_error) = ledger.append(&id, usage).await {
                        tracing::warn!(
                            target: "dx::usage",
                            agent = %self.agent,
                            "could not append the usage ledger for a child agent"
                        );
                    }
                }
                Err(_error) => tracing::warn!(
                    target: "dx::usage",
                    agent = %self.agent,
                    "session id is not usable as a ledger key"
                ),
            }
        }

        // Metered for every member that belongs to a swarm; the hub ignores
        // records from anyone else. Enforcement completes before returning;
        // returned notifications belong to the caller's cancellation scope.
        let tap = self
            .spend
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();

        let notifications = if let Some(tap) = tap {
            tap.record_spend(
                &AgentId::new(self.agent.clone()),
                usage.usage.cost_usd.as_deref().and_then(Decimal::parse),
            )
            .await
        } else {
            Vec::new()
        };

        Ok(notifications)
    }

    async fn record_compaction(&self, projection: &CompactionRecord) -> Result<(), JournalError> {
        self.record("compaction", projection).await
    }

    async fn sync_nested(&self) -> Result<(), JournalError> {
        sync_child_journal(&self.file, &self.path).await
    }

    /// Make every record written so far durable.
    ///
    /// A child's top-level dispatch intent and outcome use this barrier before
    /// the tool runs or the result is returned, so an OS crash or power loss
    /// cannot lose the record after a side effect. The file and the three
    /// directories that publish it are synced, exactly like a nested call's
    /// separate barrier.
    async fn sync(&self) -> Result<(), JournalError> {
        sync_child_journal(&self.file, &self.path).await
    }
}

#[cfg(test)]
#[tokio::test]
async fn codemode_child_sync_refuses_an_unreachable_audit_file() {
    let temporary = tempfile::tempdir().unwrap();
    let journal = ChildJournal::new(temporary.path(), "session", "child", None);
    journal.materialize().unwrap();
    let parent = dx_core::CallId::new("outer");
    let call = ToolCall::new("nested", "edit_file", serde_json::json!({"path":"test"}));
    journal
        .record_nested_dispatch(&parent, &call)
        .await
        .unwrap();
    std::fs::rename(
        temporary.path().join("agents"),
        temporary.path().join("moved"),
    )
    .unwrap();
    assert!(
        journal.sync_nested().await.is_err(),
        "cannot guarantee durability if the journal directory is gone"
    );
}

/// Sum one provider-reported usage into a running total.
fn add_usage(total: &mut Usage, usage: &Usage) {
    total.input_tokens = add_optional(total.input_tokens, usage.input_tokens);
    total.output_tokens = add_optional(total.output_tokens, usage.output_tokens);
    total.cache_read_tokens = add_optional(total.cache_read_tokens, usage.cache_read_tokens);
    total.cache_write_tokens = add_optional(total.cache_write_tokens, usage.cache_write_tokens);
    total.reasoning_tokens = add_optional(total.reasoning_tokens, usage.reasoning_tokens);
    total.cost_usd = match (total.cost_usd.take(), usage.cost_usd.as_deref()) {
        (Some(left), Some(right)) => match (Decimal::parse(&left), Decimal::parse(right)) {
            (Some(left), Some(right)) => Some(left.plus(right).render()),
            _ => Some(left),
        },
        (left, right) => left.or_else(|| right.map(str::to_owned)),
    };
}

fn add_optional(left: Option<u64>, right: Option<u64>) -> Option<u64> {
    match (left, right) {
        (None, None) => None,
        (left, right) => Some(left.unwrap_or(0).saturating_add(right.unwrap_or(0))),
    }
}

/// One journal line, as far as the usage scan reads it.
///
/// Only the envelope's kind and the usage record matter, so a transcript record
/// of any shape decodes to no record here and is skipped.
#[derive(serde::Deserialize)]
struct ScannedLine {
    kind: String,
    record: Option<UsageRecord>,
}

/// The usage record one journal line carries, if it carries one.
///
/// A line that is not complete JSON decodes to nothing, which is what makes a
/// torn tail harmless.
fn decoded_usage(line: &[u8]) -> Option<UsageRecord> {
    let scanned = serde_json::from_slice::<ScannedLine>(line).ok()?;

    if scanned.kind != "usage" {
        return None;
    }

    scanned.record
}

/// Every usage record in one journal the caller already read into memory.
///
/// A record the file did not terminate is still a record when it decodes whole,
/// which is the rule [`load_usage`] applies to the file it streams. A torn write
/// fails to decode and is skipped.
fn scanned_usage(bytes: &[u8]) -> Vec<UsageRecord> {
    bytes
        .split(|byte| *byte == b'\n')
        .filter_map(decoded_usage)
        .collect()
}

/// Read every usage record from this session's child journals.
///
/// One malformed line is skipped rather than rejecting the session: a child
/// journal is append-only and a torn write must not lose the rest of the cost
/// ledger. Directories and records are visited in a stable order, and each
/// journal is streamed a record at a time, so the scan costs one record of
/// memory rather than the whole transcript.
#[cfg(test)]
pub fn load_usage(session_dir: &Path) -> Vec<UsageRecord> {
    let agents = session_dir.join("agents");
    let Ok(entries) = std::fs::read_dir(&agents) else {
        return Vec::new();
    };
    let mut directories = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();

    directories.sort();

    let mut records = Vec::new();

    for directory in directories {
        let path = directory.join("journal.jsonl");
        let Ok(file) = File::open(&path) else {
            continue;
        };
        // Usage records are scattered through the journal, so the whole file is
        // scanned; the scan stops on its own at a record a crash left cut.
        let mut scan = RecordScan::new(file, u64::MAX);
        let mut line = Vec::new();

        while let Ok(true) = scan.read_record(&mut line) {
            if let Some(record) = decoded_usage(&line) {
                records.push(record);
            }
        }

        // A record the file does not terminate is still a record when it decodes
        // whole: the writer appends one complete record at a time, so a cut tail
        // fails to decode, and a whole one is exactly what a resumed root journal
        // keeps. The tail sits in `line` because the scan cannot frame it.
        if scan.truncated()
            && let Some(record) = decoded_usage(&line)
        {
            records.push(record);
        }
    }

    records
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dx_core::journal::{AgentJournal, UsageRecord};
    use dx_core::message::Message;
    use dx_core::usage::Usage;

    use super::ChildJournal;

    fn lines(path: &std::path::Path) -> Vec<serde_json::Value> {
        let text = std::fs::read_to_string(path).expect("read");

        text.lines()
            .map(|line| serde_json::from_str(line).expect("json line"))
            .collect()
    }

    fn usage_record(request: &str, agent: &str, input: u64) -> UsageRecord {
        UsageRecord {
            request_id: request.to_owned(),
            model: "test/model".to_owned(),
            agent: agent.to_owned(),
            kind: "turn".to_owned(),
            usage: Usage {
                input_tokens: Some(input),
                ..Usage::default()
            },
        }
    }

    /// Append bytes verbatim, so a test can build records the writer never
    /// produces, such as a line cut mid-record.
    fn append_raw(path: &std::path::Path, bytes: &str) {
        use std::io::Write as _;

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(path)
            .expect("open");

        file.write_all(bytes.as_bytes()).expect("append");
    }

    fn requested(usage: &[UsageRecord]) -> Vec<&str> {
        usage
            .iter()
            .map(|record| record.request_id.as_str())
            .collect()
    }

    fn total_input(usage: &[UsageRecord]) -> u64 {
        usage
            .iter()
            .filter_map(|record| record.usage.input_tokens)
            .sum()
    }

    #[tokio::test]
    async fn records_land_in_the_agents_own_file() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);

        journal
            .record_message(&Message::user_text("go and look"))
            .await
            .expect("recorded");

        let path = ChildJournal::path_for(dir.path(), "a1");

        assert!(path.exists());
        assert_eq!(journal.path(), path);

        let written = lines(&path);

        assert_eq!(written.len(), 1);
        assert_eq!(written[0]["kind"], "message");
        assert_eq!(written[0]["record"]["message"]["role"], "user");
        assert!(written[0]["at"].as_u64().is_some());
        assert_eq!(written[0]["v"], crate::session::JOURNAL_VERSION);
    }

    #[tokio::test]
    async fn two_children_never_share_a_file() {
        let dir = tempfile::tempdir().expect("dir");
        let first = ChildJournal::new(dir.path(), "s1", "a1", None);
        let second = ChildJournal::new(dir.path(), "s1", "a2", None);

        first
            .record_message(&Message::user_text("first child"))
            .await
            .expect("first");
        second
            .record_message(&Message::user_text("second child"))
            .await
            .expect("second");

        assert_ne!(first.path(), second.path());
        assert_eq!(lines(first.path()).len(), 1);
        assert_eq!(lines(second.path()).len(), 1);
        assert!(lines(first.path())[0].to_string().contains("first child"));
        assert!(lines(second.path())[0].to_string().contains("second child"));
    }

    #[tokio::test]
    async fn usage_is_journaled_with_the_child_as_its_agent() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = ChildJournal::new(dir.path(), "s1", "a3", None);

        journal
            .record_usage(&UsageRecord {
                request_id: "s1-pid-a3-1-1".to_owned(),
                model: "test/model".to_owned(),
                agent: "a3".to_owned(),
                kind: "turn".to_owned(),
                usage: Usage {
                    input_tokens: Some(100),
                    output_tokens: Some(20),
                    ..Usage::default()
                },
            })
            .await
            .expect("recorded");

        let written = lines(journal.path());

        // The envelope says what kind of record this is; the record keeps its own
        // fields, including the agent it belongs to.
        assert_eq!(written[0]["kind"], "usage");
        assert_eq!(written[0]["record"]["agent"], "a3");
        assert_eq!(written[0]["record"]["request_id"], "s1-pid-a3-1-1");
        assert_eq!(written[0]["record"]["kind"], "turn");
        assert_eq!(written[0]["record"]["usage"]["input_tokens"], 100);
        assert_eq!(written[0]["record"]["usage"]["output_tokens"], 20);
    }

    #[tokio::test]
    async fn usage_records_sum_into_the_child_total() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);

        for (request, input, output, cost) in [("r1", 100, 20, "0.5"), ("r2", 200, 40, "0.25")] {
            journal
                .record_usage(&UsageRecord {
                    request_id: request.to_owned(),
                    model: "test/model".to_owned(),
                    agent: "a1".to_owned(),
                    kind: "turn".to_owned(),
                    usage: Usage {
                        input_tokens: Some(input),
                        output_tokens: Some(output),
                        cost_usd: Some(cost.to_owned()),
                        ..Usage::default()
                    },
                })
                .await
                .expect("recorded");
        }

        let total = journal
            .usage()
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();

        assert_eq!(total.input_tokens, Some(300));
        assert_eq!(total.output_tokens, Some(60));
        assert_eq!(total.cost_usd.as_deref(), Some("0.75"));
    }

    #[tokio::test]
    async fn loading_child_usage_reads_every_agent_and_skips_bad_lines() {
        let dir = tempfile::tempdir().expect("dir");
        let first = ChildJournal::new(dir.path(), "s1", "a1", None);
        let second = ChildJournal::new(dir.path(), "s1", "a2", None);

        for (journal, request, agent) in [(&first, "r1", "a1"), (&second, "r2", "a2")] {
            journal
                .record_usage(&UsageRecord {
                    request_id: request.to_owned(),
                    model: "test/model".to_owned(),
                    agent: agent.to_owned(),
                    kind: "turn".to_owned(),
                    usage: Usage {
                        input_tokens: Some(10),
                        ..Usage::default()
                    },
                })
                .await
                .expect("recorded");
        }

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(first.path())
            .expect("open");
        std::io::Write::write_all(&mut file, b"{ not json\n").expect("write");

        let usage = super::load_usage(dir.path());

        assert_eq!(usage.len(), 2);
        assert_eq!(usage[0].agent, "a1");
        assert_eq!(usage[1].agent, "a2");
    }

    #[tokio::test]
    async fn usage_totals_survive_transcript_records_larger_than_the_scan_needs() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);
        let transcript = format!(
            "{}\n",
            serde_json::json!({
                "v": crate::session::JOURNAL_VERSION,
                "at": 1,
                "kind": "tool_result",
                "record": { "result": { "tool": "bash", "output": "x".repeat(256 * 1024) } },
            })
        );

        journal
            .record_usage(&usage_record("r1", "a1", 100))
            .await
            .expect("first");
        append_raw(journal.path(), &transcript);
        journal
            .record_usage(&usage_record("r2", "a1", 200))
            .await
            .expect("second");
        append_raw(journal.path(), &transcript);

        let usage = super::load_usage(dir.path());

        assert_eq!(requested(&usage), ["r1", "r2"]);
        assert_eq!(total_input(&usage), 300);
    }

    #[tokio::test]
    async fn a_usage_record_without_a_trailing_newline_is_still_counted() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);

        journal
            .record_usage(&usage_record("r1", "a1", 10))
            .await
            .expect("first");
        // A whole record whose final newline never landed. The JSON is complete,
        // so it is a record, the same rule a resumed root journal applies to its
        // own unterminated tail.
        let last = serde_json::json!({
            "v": crate::session::JOURNAL_VERSION,
            "at": 2,
            "kind": "usage",
            "record": {
                "request_id": "r2",
                "model": "test/model",
                "agent": "a1",
                "kind": "turn",
                "usage": { "input_tokens": 20 },
            },
        });

        append_raw(journal.path(), &last.to_string());

        let usage = super::load_usage(dir.path());

        assert_eq!(requested(&usage), ["r1", "r2"]);
        assert_eq!(total_input(&usage), 30);
    }

    #[tokio::test]
    async fn an_oversized_line_and_a_torn_tail_leave_the_totals_alone() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);
        let oversized = format!(
            "{}\n",
            serde_json::json!({ "kind": "message", "filler": "y".repeat(512 * 1024) })
        );

        journal
            .record_usage(&usage_record("r1", "a1", 10))
            .await
            .expect("first");
        // A record far larger than any usage line, and not one: skipped like any
        // other record the scan does not need.
        append_raw(journal.path(), &oversized);
        journal
            .record_usage(&usage_record("r2", "a1", 20))
            .await
            .expect("second");
        // A write cut mid-record: the unterminated tail is not a record and says
        // nothing about the ones before it.
        append_raw(
            journal.path(),
            "{\"v\":1,\"at\":0,\"kind\":\"usage\",\"record\":{\"request_id\":\"torn\"",
        );

        let usage = super::load_usage(dir.path());

        assert_eq!(requested(&usage), ["r1", "r2"]);
        assert_eq!(total_input(&usage), 30);
    }

    /// A member's view reads its conversation and its usage from one capture of
    /// the journal, so the footer it shows and the cards it shows describe the
    /// same records; a torn usage tail is skipped like any other torn record.
    #[tokio::test]
    async fn a_member_view_reads_usage_from_the_same_journal_capture() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);

        journal
            .record_message(&Message::user_text("check the parser"))
            .await
            .expect("message");
        journal
            .record_usage(&usage_record("r1", "a1", 100))
            .await
            .expect("usage");
        journal
            .record_message(&Message::user_text("one more thing"))
            .await
            .expect("message");
        append_raw(
            journal.path(),
            "{\"v\":1,\"at\":0,\"kind\":\"usage\",\"record\":{\"request_id\":\"torn\"",
        );

        let view = ChildJournal::load_view(dir.path(), "a1", false).expect("view");

        assert_eq!(view.conversation.messages().len(), 2);
        assert_eq!(requested(&view.usage), ["r1"]);
        assert_eq!(total_input(&view.usage), 100);
    }

    #[tokio::test]
    async fn a_child_file_is_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("dir");
        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);

        journal.materialize().expect("materialized");

        let mode = std::fs::metadata(journal.path())
            .expect("metadata")
            .permissions()
            .mode()
            & 0o777;

        assert_eq!(mode, 0o600, "a child journal is owner-only");
    }

    #[tokio::test]
    async fn a_torn_child_tail_is_repaired_before_the_next_append() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);
        let path = ChildJournal::path_for(dir.path(), "a1");

        journal
            .record_message(&Message::user_text("before"))
            .await
            .expect("message");
        append_raw(
            &path,
            "{\"v\":1,\"at\":2,\"kind\":\"message\",\"record\":{\"message\":",
        );
        drop(journal);

        // The in-memory replay ignores a torn tail, and the repair removes it
        // from the file before a new writer can append onto the partial line.
        let resumed = ChildJournal::load_resume(dir.path(), "a1").expect("resume");

        assert_eq!(resumed.conversation.messages().len(), 1);
        assert!(std::fs::read(&path).expect("read").ends_with(b"\n"));
        assert_eq!(lines(&path).len(), 1);

        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);

        journal
            .record_message(&Message::user_text("after"))
            .await
            .expect("append after torn tail");
        drop(journal);

        let resumed = ChildJournal::load_resume(dir.path(), "a1").expect("reload");
        let texts: Vec<String> = resumed
            .conversation
            .messages()
            .iter()
            .map(Message::text)
            .collect();

        assert_eq!(texts, ["before", "after"]);
        assert_eq!(lines(&path).len(), 2, "every record remains a JSON line");
    }

    #[tokio::test]
    async fn a_complete_unterminated_child_record_is_terminated_before_append() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);
        let path = ChildJournal::path_for(dir.path(), "a1");

        journal
            .record_message(&Message::user_text("before"))
            .await
            .expect("message");
        drop(journal);

        let bytes = std::fs::read(&path).expect("read");
        let without_newline = bytes.strip_suffix(b"\n").expect("newline").to_vec();

        std::fs::write(&path, &without_newline).expect("strip newline");

        // Replay keeps the complete record and terminates it in place.
        let resumed = ChildJournal::load_resume(dir.path(), "a1").expect("resume");

        assert_eq!(resumed.conversation.messages().len(), 1);
        assert!(std::fs::read(&path).expect("read").ends_with(b"\n"));

        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);

        journal
            .record_message(&Message::user_text("after"))
            .await
            .expect("append after complete unterminated record");
        drop(journal);

        let resumed = ChildJournal::load_resume(dir.path(), "a1").expect("reload");
        let texts: Vec<String> = resumed
            .conversation
            .messages()
            .iter()
            .map(Message::text)
            .collect();

        assert_eq!(texts, ["before", "after"]);
        assert_eq!(lines(&path).len(), 2);
    }

    #[tokio::test]
    async fn a_child_journal_refuses_an_unknown_version() {
        let dir = tempfile::tempdir().expect("dir");
        let path = ChildJournal::path_for(dir.path(), "a1");

        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");
        std::fs::write(
            &path,
            "{\"v\":9,\"at\":2,\"kind\":\"message\",\"record\":{\"message\":{\"role\":\"user\",\"content\":[{\"kind\":\"text\",\"text\":\"future\"}]}}}\n",
        )
        .expect("write future version");

        let error = ChildJournal::load_resume(dir.path(), "a1")
            .err()
            .expect("future version");

        assert!(
            error
                .to_string()
                .contains("unsupported child journal version 9"),
            "{error}"
        );

        let error = ChildJournal::load_view(dir.path(), "a1", false)
            .err()
            .expect("view");

        assert!(
            error
                .to_string()
                .contains("unsupported child journal version 9"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_child_journal_read_is_bounded() {
        let dir = tempfile::tempdir().expect("dir");
        let path = ChildJournal::path_for(dir.path(), "a1");

        std::fs::create_dir_all(path.parent().expect("parent")).expect("dirs");

        let file = std::fs::File::create(&path).expect("create");

        file.set_len(crate::session::MAX_JOURNAL_BYTES + 1)
            .expect("sparse over-limit journal");
        drop(file);

        let error = ChildJournal::load_view(dir.path(), "a1", false)
            .err()
            .expect("too large");

        assert!(error.to_string().contains("larger than"), "{error}");

        let error = ChildJournal::load_resume(dir.path(), "a1")
            .err()
            .expect("too large");

        assert!(error.to_string().contains("larger than"), "{error}");
    }

    #[tokio::test]
    async fn a_top_level_child_sync_barrier_refuses_an_unreachable_journal() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);

        journal
            .record_message(&Message::user_text("intent"))
            .await
            .expect("recorded");
        std::fs::rename(dir.path().join("agents"), dir.path().join("moved"))
            .expect("move directory");

        assert!(
            journal.sync().await.is_err(),
            "the top-level barrier must sync the file and its publishing directories"
        );
    }

    #[tokio::test]
    async fn a_usage_record_without_a_ledger_still_journals() {
        let dir = tempfile::tempdir().expect("dir");
        let journal = ChildJournal::new(dir.path(), "s1", "a1", None);
        let ledger: Option<Arc<crate::usage::UsageLedger>> = None;

        assert!(ledger.is_none());

        journal
            .record_usage(&UsageRecord {
                request_id: "r1".to_owned(),
                model: "m".to_owned(),
                agent: "a1".to_owned(),
                kind: "turn".to_owned(),
                usage: Usage::default(),
            })
            .await
            .expect("recorded");
    }
}
