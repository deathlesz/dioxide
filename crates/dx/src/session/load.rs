//! Rebuilding a session from its journal.
//!
//! Loading runs in ordered phases, each with its own input and output:
//!
//! 1. [`scan_records`] decodes every record through the shared framing rules,
//!    rejects a foreign version, requires the header first, and sorts the
//!    remaining records into messages, settings, the pending queue, usage, task
//!    changes, and attachments.
//! 2. [`check_project_root`] canonicalizes the recorded project root and refuses
//!    a journal that belongs to another project.
//! 3. [`replay_messages`] rebuilds the conversation, reconciling every assistant
//!    tool call with the dispatch and result records that followed it.
//! 4. [`check_projection`] refuses a compaction summary covering more messages
//!    than the journal holds.
//! 5. [`pending_inputs`] restores the queue and the attachments no submitted
//!    message already carries.
//!
//! Strict recovery is this module's policy: a record that cannot be decoded or
//! that contradicts the header fails the whole load instead of being skipped.
//! The one exception is the incomplete tail, which [`repair_trailing`] cuts
//! before loading so a crash mid-append stays recoverable.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use dx_core::CallId;
use dx_core::content::ImageInput;
use dx_core::context::Projection;
use dx_core::journal::UsageRecord;
use dx_core::message::{Conversation, Message, Role};
use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use dx_core::swarm::Swarm;
use dx_core::task::TaskRecord;
use dx_core::tool::{ToolCall, ToolResult, ToolStatus};
use dx_core::usage::Decimal;

use super::journal_read;
use super::{
    JOURNAL_VERSION, JournalLine, JournalRecord, LoadedSession, MAX_JOURNAL_BYTES, QueuedInput,
    SessionError, SessionHeader, SessionId,
};

/// Parse journal bytes that are already in memory.
///
/// A resume reads the journal once, repairs it, and hands the same buffer here;
/// records are decoded straight into the conversation instead of being kept in
/// a second, parallel vector of parsed records.
pub(super) fn load_from_bytes(
    bytes: &[u8],
    current_root: Option<&Path>,
) -> Result<LoadedSession, SessionError> {
    if bytes.is_empty() {
        return Err(SessionError::Empty);
    }

    let mut scan = scan_records(bytes)?;
    let project_root = check_project_root(&scan, current_root)?;
    let replayed = replay_messages(scan.messages, &mut scan.original_ids);
    check_projection(scan.projection.as_ref(), &replayed.conversation)?;
    let pending = pending_inputs(scan.queue, scan.attachments, &replayed.conversation);

    Ok(LoadedSession {
        header: SessionHeader {
            id: scan.header.id,
            project_root,
            created_at: scan.header.created_at,
            model: scan.model.clone(),
            mode: scan.mode,
        },
        conversation: replayed.conversation,
        projection: scan.projection,
        model: scan.model,
        mode: scan.mode,
        reasoning_effort: scan.reasoning_effort,
        provider: scan.provider,
        queued: pending.queued,
        queue_paused: pending.paused,
        attachments: pending.attachments,
        usage: scan.usage,
        tasks: scan.tasks,
        swarm: scan.swarm,
        last_message_at: replayed.last_message_at,
        records: scan.records,
    })
}

/// Read a journal from disk and load it.
pub(super) fn load_from_path(
    path: &Path,
    current_root: Option<&Path>,
) -> Result<LoadedSession, SessionError> {
    load_from_bytes(
        &read_journal_bounded(File::open(path)?, path)?,
        current_root,
    )
}

/// Validate the accepted prefix before changing the journal. A valid record
/// without a final newline is retained and terminated; only a torn tail is cut.
pub(super) fn repair_trailing(
    file: &mut File,
    path: &Path,
    root: &Path,
) -> Result<LoadedSession, SessionError> {
    let bytes = read_journal_bounded(file.try_clone()?, path)?;
    let mut accepted = bytes.len();

    if let Some((start, tail)) = journal_read::unterminated_record(&bytes)
        && serde_json::from_slice::<JournalLine>(tail).is_err()
    {
        if start == 0 {
            return Err(SessionError::Corrupt {
                line: 1,
                message: "the session header is incomplete".to_owned(),
            });
        }

        accepted = start;
    }

    let loaded = load_from_bytes(&bytes[..accepted], Some(root))?;
    if accepted < bytes.len() {
        file.set_len(accepted as u64)?;
    } else if bytes.last() != Some(&b'\n') {
        file.write_all(b"\n")?;
    }
    file.sync_data()?;

    Ok(loaded)
}

/// Read a journal through the resume/listing memory bound.
fn read_journal_bounded(reader: impl Read, path: &Path) -> Result<Vec<u8>, SessionError> {
    read_bounded(reader, path, MAX_JOURNAL_BYTES)
}

/// Read at most `limit` bytes, refusing a journal that is larger.
pub(super) fn read_bounded(
    mut reader: impl Read,
    path: &Path,
    limit: u64,
) -> Result<Vec<u8>, SessionError> {
    let mut bytes = Vec::new();

    reader
        .by_ref()
        .take(limit.saturating_add(1))
        .read_to_end(&mut bytes)?;

    if bytes.len() as u64 > limit {
        return Err(SessionError::TooLarge {
            path: path.to_path_buf(),
            limit,
        });
    }

    Ok(bytes)
}

/// The identity of the session a journal belongs to, as its header records it.
///
/// The project root is canonicalized by [`check_project_root`], so it stays a
/// plain path here.
struct StoredHeader {
    id: SessionId,
    project_root: PathBuf,
    created_at: u64,
}

/// Everything one pass over a journal's records yields, before any of it is
/// interpreted as a conversation.
struct JournalScan {
    header: StoredHeader,
    messages: Vec<RecordedMessage>,
    /// Every tool-call id the journal mentions, so a recovered id cannot take
    /// one an earlier call already used.
    original_ids: HashSet<CallId>,
    projection: Option<Projection>,
    model: Option<String>,
    mode: Mode,
    reasoning_effort: ReasoningEffort,
    provider: Option<String>,
    queue: QueueReplay,
    attachments: Vec<ImageInput>,
    usage: Vec<UsageRecord>,
    tasks: Vec<TaskRecord>,
    swarm: Option<Swarm>,
    records: u64,
}

impl JournalScan {
    /// Start a scan from the journal's first record, which must be the header.
    fn open(number: usize, raw: &[u8]) -> Result<Self, SessionError> {
        let line = decode_line(number, raw)?;

        let JournalRecord::Header {
            session_id,
            project_root,
            created_at,
            model,
            mode,
        } = line.record
        else {
            return Err(SessionError::Corrupt {
                line: 1,
                message: "the first record is not a session header".to_owned(),
            });
        };

        Ok(Self {
            header: StoredHeader {
                id: SessionId::parse(&session_id)?,
                project_root: PathBuf::from(project_root),
                created_at,
            },
            messages: Vec::new(),
            original_ids: HashSet::new(),
            projection: None,
            model,
            mode,
            reasoning_effort: ReasoningEffort::Default,
            provider: None,
            queue: QueueReplay::default(),
            attachments: Vec::new(),
            usage: Vec::new(),
            tasks: Vec::new(),
            swarm: None,
            records: 1,
        })
    }

    /// Fold one record into the scan.
    ///
    /// Record order is meaning: a dispatch or result belongs to the assistant
    /// message recorded before it, and queue entries are consumed in the order
    /// the journal delivered them.
    fn apply(&mut self, line: JournalLine) -> Result<(), SessionError> {
        let JournalLine { at, record, .. } = line;

        match record {
            JournalRecord::Message { message, queue_id } => {
                if message.role == Role::User
                    && let Some(id) = queue_id
                    && !self.queue.deliver(&id)
                {
                    return Ok(());
                }

                self.original_ids
                    .extend(message.tool_calls().map(|call| call.id.clone()));
                self.original_ids
                    .extend(message.results().map(|result| result.call_id.clone()));
                self.messages.push(RecordedMessage {
                    message,
                    at,
                    evidence: BTreeMap::new(),
                });
            }
            JournalRecord::Settings {
                model: selected,
                mode: selected_mode,
                reasoning_effort: selected_effort,
                provider: selected_provider,
            } => {
                if selected.is_some() {
                    self.model = selected;
                    self.provider = selected_provider;
                }

                self.mode = selected_mode;
                self.reasoning_effort = selected_effort;
            }
            JournalRecord::QueueAdded { id, text } => self.queue.add(id, text),
            // Journals written before consumption became one record marked a
            // delivery separately and then recorded the message without an id.
            // Nothing writes this record now; reading it keeps those journals
            // resumable without replaying the follow-up.
            JournalRecord::QueueDelivered { id } => self.queue.forget(&id),
            JournalRecord::QueueCleared => self.queue.pending.clear(),
            JournalRecord::QueueRetracted => {
                self.queue.pending.clear();
                self.queue.paused = false;
            }
            JournalRecord::QueuePaused { paused } => self.queue.paused = paused,
            JournalRecord::Dispatch { call } => {
                self.original_ids.insert(call.id.clone());

                if let Some(batch) = self
                    .messages
                    .last_mut()
                    .filter(|entry| entry.message.role == Role::Assistant)
                {
                    batch
                        .evidence
                        .entry(call.id.clone())
                        .or_default()
                        .dispatches
                        .push(call);
                }
            }
            JournalRecord::ToolResult { result } => {
                self.original_ids.insert(result.call_id.clone());

                if let Some(batch) = self
                    .messages
                    .last_mut()
                    .filter(|entry| entry.message.role == Role::Assistant)
                {
                    batch
                        .evidence
                        .entry(result.call_id.clone())
                        .or_default()
                        .results
                        .push(result);
                }
            }
            JournalRecord::Compaction(record) => {
                self.projection = Some(Projection {
                    summary: record.summary,
                    covered_messages: record.covered_messages,
                });
            }
            JournalRecord::Attachment { attachment } => {
                if !self
                    .attachments
                    .iter()
                    .any(|item| item.path == attachment.path)
                {
                    self.attachments.push(attachment);
                }
            }
            JournalRecord::Header { .. } => {
                return Err(SessionError::Corrupt {
                    line: 1,
                    message: "a second session header was found".to_owned(),
                });
            }
            JournalRecord::ModelAttempt(_) => {}
            JournalRecord::Usage { record } => self.usage.push(record),
            // Tasks and child agents are rebuilt by the driver from the journal
            // separately; they never contribute conversation messages.
            JournalRecord::Task(record) => self.tasks.push(record),
            JournalRecord::AgentSpawned { .. } | JournalRecord::AgentFinished { .. } => {}
            JournalRecord::SwarmStarted {
                name,
                task,
                budget_usd,
                at_ms,
            } => {
                self.swarm = Some(Swarm::start(name, task, journaled_usd(&budget_usd), at_ms));
            }
            JournalRecord::BoardPost { swarm, post } => {
                if let Some(current) = self.current_swarm(&swarm) {
                    current.board_mut().apply(post);
                }
            }
            JournalRecord::BoardRead {
                swarm,
                reader,
                upto,
            } => {
                if let Some(current) = self.current_swarm(&swarm) {
                    current.board_mut().mark_read(&reader, upto);
                }
            }
            JournalRecord::SwarmDone { name } => {
                if let Some(current) = self.current_swarm(&name) {
                    current.mark_done();
                }
            }
            JournalRecord::SwarmBudget { name, budget_usd } => {
                if let Some(current) = self.current_swarm(&name) {
                    let _ = current.raise_budget(journaled_usd(&budget_usd));
                }
            }
            JournalRecord::SwarmSpend { name, spent_usd } => {
                if let Some(current) = self.current_swarm(&name) {
                    current.restore_spent(journaled_usd(&spent_usd));
                }
            }
            JournalRecord::SwarmFinished { name, spent_usd } => {
                if let Some(current) = self.current_swarm(&name) {
                    current.restore_spent(journaled_usd(&spent_usd));
                    current.finish();
                }
            }
        }

        Ok(())
    }

    /// The swarm a board record belongs to, when it names the one this journal
    /// replays. Records for a superseded swarm are history and are dropped.
    fn current_swarm(&mut self, name: &str) -> Option<&mut Swarm> {
        self.swarm.as_mut().filter(|swarm| swarm.name() == name)
    }
}

/// A journaled dollar amount. Records are written from parsed amounts, so a
/// value that does not parse counts as zero, the same way an unknown cost does.
fn journaled_usd(value: &str) -> Decimal {
    Decimal::parse(value).unwrap_or_else(Decimal::zero)
}

/// Decode one journal line, refusing a version this build cannot read.
fn decode_line(number: usize, raw: &[u8]) -> Result<JournalLine, SessionError> {
    let line =
        serde_json::from_slice::<JournalLine>(raw).map_err(|error| SessionError::Corrupt {
            line: number,
            message: error.to_string(),
        })?;

    if line.v != JOURNAL_VERSION {
        return Err(SessionError::UnsupportedVersion(line.v));
    }

    Ok(line)
}

/// Read and decode every record of a journal.
fn scan_records(bytes: &[u8]) -> Result<JournalScan, SessionError> {
    let mut lines = journal_read::records(bytes);

    let Some((number, raw)) = lines.next() else {
        return Err(SessionError::Empty);
    };

    let mut scan = JournalScan::open(number, raw)?;

    for (number, raw) in lines {
        let line = decode_line(number, raw)?;
        scan.records += 1;
        scan.apply(line)?;
    }

    Ok(scan)
}

/// The queue state a scan replays, and the entries a message already consumed.
#[derive(Default)]
struct QueueReplay {
    pending: VecDeque<QueuedInput>,
    /// Ids a journaled user message already answered. A repeated record for one
    /// of them is an artifact of an earlier delivery, not new input.
    delivered: HashSet<String>,
    paused: bool,
}

impl QueueReplay {
    /// Queue an entry. Re-adding one that is still pending is a no-op.
    fn add(&mut self, id: String, text: String) {
        if !self.pending.iter().any(|item| item.id == id) {
            self.pending.push_back(QueuedInput { id, text });
        }
    }

    /// Drop an entry the journal says was delivered without a message.
    fn forget(&mut self, id: &str) {
        self.pending.retain(|item| item.id != id);
    }

    /// Consume the entry a journaled user message answers.
    ///
    /// `false` means the entry had already been consumed, so this message
    /// record repeats one that is already in the conversation.
    fn deliver(&mut self, id: &str) -> bool {
        self.forget(id);
        self.delivered.insert(id.to_owned())
    }
}

/// Canonicalize the recorded project root and refuse a journal from elsewhere.
fn check_project_root(
    scan: &JournalScan,
    current_root: Option<&Path>,
) -> Result<PathBuf, SessionError> {
    let stored = std::fs::canonicalize(&scan.header.project_root)
        .unwrap_or_else(|_| scan.header.project_root.clone());

    let Some(current_root) = current_root else {
        return Ok(stored);
    };

    let current = std::fs::canonicalize(current_root)?;

    if stored != current {
        return Err(SessionError::RootMismatch {
            id: scan.header.id.as_str().to_owned(),
            stored: stored.display().to_string(),
            current: current.display().to_string(),
        });
    }

    Ok(stored)
}

struct RecordedMessage {
    message: Message,
    at: u64,
    evidence: BTreeMap<CallId, ToolEvidence>,
}

/// What the journal recorded about one tool call: where it was dispatched, and
/// which results came back under its id.
#[derive(Default)]
struct ToolEvidence {
    dispatches: Vec<ToolCall>,
    results: Vec<ToolResult>,
}

impl ToolEvidence {
    /// The outcome a resume attributes to `call`, from evidence and nothing else.
    ///
    /// A call is only reported as executed when exactly one result matches its
    /// name and no dispatch contradicts its arguments. Everything else that left
    /// evidence is `Indeterminate`, so a possibly side-effecting call is never
    /// reported as not executed and never replayed.
    fn recover(&mut self, call: &ToolCall, repeated: bool) -> ToolResult {
        let matching_intent = self.dispatches.iter().any(|intent| intent == call);
        let mut matching_results = self
            .results
            .iter()
            .filter(|result| result.name == call.name);

        let has_result = matching_results.next().is_some();
        let unique = has_result && matching_results.next().is_none();
        let conflicting_intent = self
            .dispatches
            .iter()
            .any(|intent| intent.name == call.name && intent != call);

        if !repeated && unique && !conflicting_intent {
            let index = self
                .results
                .iter()
                .position(|result| result.name == call.name)
                .expect("matching result");
            return self.results.swap_remove(index);
        }

        // A dispatch under this id with different arguments is still evidence
        // that something ran, so it can never be reported as not executed.
        if matching_intent
            || conflicting_intent
            || has_result
            || (repeated && (!self.dispatches.is_empty() || !self.results.is_empty()))
        {
            return ToolResult::new(
                call,
                ToolStatus::Indeterminate,
                "the journal has execution evidence but no unambiguous result; the outcome is unknown and the call was not replayed",
                false,
            );
        }

        ToolResult::not_executed(
            call,
            "not executed: no matching dispatch or result was recorded",
        )
    }
}

/// The conversation a journal replays to, and the timestamp resume reports.
struct ReplayedConversation {
    conversation: Conversation,
    last_message_at: u64,
}

/// Rebuild the conversation, giving every assistant tool call its outcome.
///
/// A call reusing an id from earlier in the journal is renamed: recovery then
/// attributes no other call's result to it, and the driver can refuse the reused
/// id in a fresh turn.
fn replay_messages(
    messages: Vec<RecordedMessage>,
    original_ids: &mut HashSet<CallId>,
) -> ReplayedConversation {
    let mut conversation = Conversation::new();
    let mut last_message_at = 0;

    let mut seen_ids = HashSet::new();
    let mut ordinal = 0;

    for RecordedMessage {
        mut message,
        at,
        mut evidence,
    } in messages
    {
        let mut results = Vec::new();

        if message.role == Role::Assistant {
            let mut counts = BTreeMap::new();

            for call in message.tool_calls() {
                *counts.entry(call.id.clone()).or_insert(0usize) += 1;
            }

            for content in &mut message.content {
                let dx_core::Content::ToolCall(call) = content else {
                    continue;
                };

                let mut result = evidence
                    .entry(call.id.clone())
                    .or_default()
                    .recover(call, counts[&call.id] > 1);

                if !seen_ids.insert(call.id.clone()) {
                    loop {
                        ordinal += 1;
                        let candidate = CallId::from(format!("call_recovered_{ordinal}"));
                        if original_ids.insert(candidate.clone()) {
                            call.id = candidate;
                            break;
                        }
                    }
                }

                result.call_id = call.id.clone();
                results.push(result);
            }
        }

        last_message_at = at;
        conversation.push(message);

        if !results.is_empty() {
            conversation.push(Message::tool_results(results));
        }
    }

    ReplayedConversation {
        conversation,
        last_message_at,
    }
}

/// Refuse a compaction summary covering more messages than the journal holds.
fn check_projection(
    projection: Option<&Projection>,
    conversation: &Conversation,
) -> Result<(), SessionError> {
    let Some(projection) = projection else {
        return Ok(());
    };

    let present = conversation.messages().len();

    if projection.covered_messages > present {
        return Err(SessionError::Corrupt {
            line: 0,
            message: format!(
                "compaction projection covers {} messages, but only {} are present",
                projection.covered_messages, present
            ),
        });
    }

    Ok(())
}

/// The pending input a resume restores.
struct PendingInputs {
    queued: Vec<QueuedInput>,
    paused: bool,
    attachments: Vec<ImageInput>,
}

/// Collect the queued prompts and unattached images a resumed session keeps.
fn pending_inputs(
    queue: QueueReplay,
    mut attachments: Vec<ImageInput>,
    conversation: &Conversation,
) -> PendingInputs {
    let queued: Vec<QueuedInput> = queue.pending.into_iter().collect();

    // Prompts left in the queue mean the last submission never happened, so the
    // queue stays paused until the user resumes it.
    let paused = queue.paused || !queued.is_empty();

    // An attachment that already appears in a submitted message is history, not
    // a pending upload. Requeuing it would attach the image a second time.
    let submitted = conversation
        .messages()
        .iter()
        .flat_map(Message::images)
        .map(|image| image.path.clone())
        .collect::<HashSet<_>>();

    attachments.retain(|attachment| !submitted.contains(&attachment.path));

    PendingInputs {
        queued,
        paused,
        attachments,
    }
}

#[cfg(test)]
mod tests {
    use dx_core::swarm::SwarmPhase;
    use dx_core::usage::Decimal;

    use super::load_from_bytes;
    use crate::session::SessionError;

    const HEADER: &str = r#"{"v":1,"at":1,"kind":"header","session_id":"s1","project_root":"/","created_at":1,"model":null,"mode":"coding"}"#;
    const SETTINGS: &str = r#"{"v":1,"at":1,"kind":"settings","model":null,"mode":"coding"}"#;
    const USER: &str = r#"{"v":1,"at":2,"kind":"message","message":{"role":"user","content":[{"kind":"text","text":"hi"}]}}"#;

    /// The reason a load refuses a journal, as it reaches the caller.
    #[derive(Debug, PartialEq, Eq)]
    enum Failure {
        Empty,
        InvalidId,
        UnsupportedVersion(u64),
        Corrupt { line: usize, message: String },
    }

    impl Failure {
        fn of(error: &SessionError) -> Self {
            match error {
                SessionError::Empty => Self::Empty,
                SessionError::InvalidId(_) => Self::InvalidId,
                SessionError::UnsupportedVersion(version) => Self::UnsupportedVersion(*version),
                SessionError::Corrupt { line, message } => Self::Corrupt {
                    line: *line,
                    message: message.clone(),
                },
                other => panic!("an unexpected load failure: {other}"),
            }
        }
    }

    fn line(record: &str) -> String {
        format!("{record}\n")
    }

    fn corrupt(line: usize, message: &str) -> Failure {
        Failure::Corrupt {
            line,
            message: message.to_owned(),
        }
    }

    /// Every rejection inside the load phases, pinned to its variant, line, and
    /// message, so reordering the phases or dropping a check cannot pass unseen.
    #[test]
    fn a_journal_that_cannot_be_trusted_fails_with_the_phase_that_rejected_it() {
        let foreign_version = HEADER.replace("\"v\":1", "\"v\":9");
        let other_header = HEADER.replace("\"s1\"", "\"s2\"");
        let path_id = HEADER.replace("\"s1\"", "\"../escape\"");
        let compaction = |covered: usize| {
            line(&format!(
                r#"{{"v":1,"at":3,"kind":"compaction","summary":"s","covered_messages":{covered},"model":"m","chunks":1}}"#
            ))
        };
        let cases = [
            ("no bytes at all", String::new(), Failure::Empty),
            (
                "no records, only blank lines",
                "\n\n".to_owned(),
                Failure::Empty,
            ),
            (
                "a version this build does not read",
                line(&foreign_version),
                Failure::UnsupportedVersion(9),
            ),
            (
                "a first record that is not the header",
                line(SETTINGS),
                corrupt(1, "the first record is not a session header"),
            ),
            (
                "a second header",
                format!("{}{}", line(HEADER), line(&other_header)),
                corrupt(1, "a second session header was found"),
            ),
            (
                "a header whose id is a path",
                line(&path_id),
                Failure::InvalidId,
            ),
            (
                "a projection covering messages the journal does not hold",
                format!("{}{}{}", line(HEADER), line(USER), compaction(2)),
                corrupt(
                    0,
                    "compaction projection covers 2 messages, but only 1 are present",
                ),
            ),
        ];

        for (name, body, expected) in cases {
            let error = load_from_bytes(body.as_bytes(), None).expect_err(name);

            assert_eq!(Failure::of(&error), expected, "{name}: {error}");
        }
    }

    /// The rejecting table above must not be satisfied by a decoder that refuses
    /// every journal, so the bound itself is pinned: a summary covering exactly
    /// the messages present is accepted.
    #[test]
    fn a_summary_covering_every_present_message_is_accepted() {
        let compaction = line(
            r#"{"v":1,"at":3,"kind":"compaction","summary":"s","covered_messages":1,"model":"m","chunks":1}"#,
        );
        let body = format!("{}{}{}", line(HEADER), line(USER), compaction);

        let loaded = load_from_bytes(body.as_bytes(), None).expect("an accepted journal");

        assert_eq!(loaded.header.id.as_str(), "s1");
        assert_eq!(loaded.conversation.messages().len(), 1);
        assert_eq!(loaded.projection.map(|it| it.covered_messages), Some(1));
        assert_eq!(loaded.records, 3);
    }

    const SWARM_STARTED: &str = r#"{"v":1,"at":10,"kind":"swarm_started","name":"auth-fix","task":"fix the auth flow","budget_usd":"5","at_ms":1000}"#;
    const FIRST_POST: &str = r#"{"v":1,"at":11,"kind":"board_post","swarm":"auth-fix","post":{"id":1,"at_ms":1100,"from":"coordinator","to":["all"],"text":"the brief","done":false}}"#;
    const SECOND_POST: &str = r#"{"v":1,"at":12,"kind":"board_post","swarm":"auth-fix","post":{"id":2,"at_ms":1200,"from":"a2","to":["coordinator"],"text":"parser checked"}}"#;
    const THIRD_POST: &str = r#"{"v":1,"at":13,"kind":"board_post","swarm":"auth-fix","post":{"id":3,"at_ms":1300,"from":"a2","to":["a3","review"],"text":"your turn"}}"#;
    const BOARD_READ: &str =
        r#"{"v":1,"at":14,"kind":"board_read","swarm":"auth-fix","reader":"a2","upto":2}"#;
    const SWARM_SPEND: &str =
        r#"{"v":1,"at":15,"kind":"swarm_spend","name":"auth-fix","spent_usd":"1.20"}"#;
    const SWARM_FINISHED: &str =
        r#"{"v":1,"at":16,"kind":"swarm_finished","name":"auth-fix","spent_usd":"1.20"}"#;

    /// A swarm replays from the records it wrote: the same posts and ids, the
    /// read cursor, the spend, and the phase it ended in.
    #[test]
    fn a_swarm_replays_from_its_journal_records() {
        let body = [
            line(HEADER),
            line(SWARM_STARTED),
            line(FIRST_POST),
            line(SECOND_POST),
            line(THIRD_POST),
            line(BOARD_READ),
            line(SWARM_SPEND),
            line(SWARM_FINISHED),
        ]
        .concat();

        let loaded = load_from_bytes(body.as_bytes(), None).expect("an accepted journal");
        let swarm = loaded.swarm.expect("the swarm replays");

        assert_eq!(swarm.name(), "auth-fix");
        assert_eq!(swarm.task(), "fix the auth flow");
        assert_eq!(swarm.started_at_ms(), 1_000);
        assert_eq!(swarm.budget(), Decimal::parse("5").expect("a budget"));
        assert_eq!(swarm.spent(), Decimal::parse("1.2").expect("a spend"));
        assert_eq!(swarm.phase(), SwarmPhase::Finished);
        assert!(!swarm.is_active());
        assert_eq!(
            swarm
                .board()
                .posts()
                .iter()
                .map(|post| post.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3]
        );
        assert_eq!(swarm.board().posts()[2].text, "your turn");
        assert_eq!(swarm.board().last_read("a2"), 2);
        assert_eq!(loaded.conversation.messages().len(), 0);
    }

    /// A session runs one swarm at a time, so a later start replaces the one
    /// before it instead of merging two boards.
    #[test]
    fn a_later_swarm_replaces_the_one_before_it() {
        let second_start = SWARM_STARTED.replace("auth-fix", "loader-fix");
        let second_post = r#"{"v":1,"at":21,"kind":"board_post","swarm":"loader-fix","post":{"id":1,"at_ms":2100,"from":"coordinator","to":["all"],"text":"second brief"}}"#;
        let body = [
            line(HEADER),
            line(SWARM_STARTED),
            line(FIRST_POST),
            line(&second_start),
            line(second_post),
        ]
        .concat();

        let loaded = load_from_bytes(body.as_bytes(), None).expect("an accepted journal");
        let swarm = loaded.swarm.expect("the latest swarm replays");

        assert_eq!(swarm.name(), "loader-fix");
        assert_eq!(swarm.board().posts().len(), 1);
        assert_eq!(swarm.board().posts()[0].text, "second brief");
    }

    /// Journals written before swarms existed must keep loading.
    #[test]
    fn a_journal_without_swarm_records_loads_with_no_swarm() {
        let body = format!("{}{}", line(HEADER), line(USER));

        let loaded = load_from_bytes(body.as_bytes(), None).expect("an old journal");

        assert!(loaded.swarm.is_none());
    }
}
