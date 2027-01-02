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

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use dx_core::CallId;
use dx_core::content::ImageInput;
use dx_core::context::Projection;
use dx_core::event::{HistoryReasoning, MemberFailureRecord, OccurrenceId};
use dx_core::journal::{ReasoningRecord, UsageRecord};
use dx_core::message::{Conversation, Message, Role};
use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use dx_core::subagent::{AgentId, ChildStatus, RestoredMember, SpawnRequest};
use dx_core::swarm::Swarm;
use dx_core::task::TaskRecord;
use dx_core::tool::{ToolCall, ToolResult, ToolStatus};
use dx_core::usage::Decimal;
use serde::Deserialize;

use super::journal_read;
use super::{
    JOURNAL_VERSION, JournalLine, JournalRecord, LoadedSession, MAX_JOURNAL_BYTES, QueuedInput,
    SessionError, SessionHeader, SessionId,
};
use crate::child_journal::ChildResume;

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
    let members = restore_members(&scan.members);
    let mut replayed = replay_messages(scan.messages, &mut scan.original_ids);
    append_trailing_reasoning(
        &mut replayed.reasoning,
        replayed.conversation.messages().len(),
        std::mem::take(&mut scan.pending_reasoning),
    );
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
        reasoning_history: replayed.reasoning,
        nested_audit: scan.audit.stopped(),
        projection: scan.projection,
        model: scan.model,
        mode: scan.mode,
        reasoning_effort: scan.reasoning_effort,
        provider: scan.provider,
        queued: pending.queued,
        queue_paused: pending.paused,
        attachments: pending.attachments,
        usage: scan.usage,
        members,
        tasks: scan.tasks,
        swarm: scan.swarm,
        last_message_at: replayed.last_message_at,
        records: scan.records,
        last_turn: scan.last_turn,
    })
}

/// Read an already-opened journal and load it.
pub(super) fn load_from_file(
    file: File,
    path: &Path,
    current_root: Option<&Path>,
) -> Result<LoadedSession, SessionError> {
    load_from_bytes(&read_journal_bounded(file, path)?, current_root)
}

/// Read a journal from disk and load it.
#[cfg(test)]
pub(super) fn load_from_path(
    path: &Path,
    current_root: Option<&Path>,
) -> Result<LoadedSession, SessionError> {
    load_from_file(File::open(path)?, path, current_root)
}

/// Validate the accepted prefix before changing the journal. A valid record
/// without a final newline is retained and terminated; only a torn tail is cut.
///
/// A final record that is complete JSON but does not match this build's schema
/// or version is not treated as a torn write: the strict load below reports it
/// instead of silently discarding a complete record.
/// What accepting one journal's loaded prefix has to do to its tail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TrailingRepair {
    Clean,
    Truncate(u64),
    Terminate,
}

/// Load a journal without changing its bytes.
///
/// Resume policy is checked against this result while the writer lock is held,
/// before a rejected candidate could have its tail repaired or permissions
/// changed.
pub(super) fn inspect_trailing(
    file: &mut File,
    path: &Path,
    root: &Path,
) -> Result<(LoadedSession, TrailingRepair), SessionError> {
    let bytes = read_journal_bounded(file.try_clone()?, path)?;
    let mut accepted = bytes.len();

    if let Some((start, tail)) = journal_read::unterminated_record(&bytes)
        && serde_json::from_slice::<JournalLine>(tail).is_err()
        && serde_json::from_slice::<serde_json::Value>(tail).is_err()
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
    let repair = if accepted < bytes.len() {
        TrailingRepair::Truncate(accepted as u64)
    } else if bytes.last() != Some(&b'\n') {
        TrailingRepair::Terminate
    } else {
        TrailingRepair::Clean
    };

    Ok((loaded, repair))
}

pub(super) fn apply_trailing_repair(
    file: &mut File,
    repair: TrailingRepair,
) -> Result<(), SessionError> {
    match repair {
        TrailingRepair::Clean => {}
        TrailingRepair::Truncate(length) => file.set_len(length)?,
        TrailingRepair::Terminate => file.write_all(b"\n")?,
    }
    file.sync_data()?;

    Ok(())
}

/// What repair must do to a child journal's trailing record before appending.
///
/// A child journal has no header record, so a torn first record can simply be
/// cut. Only malformed bytes are treated as a torn write: complete JSON that
/// fails this build's schema or version is left for the strict replay to report.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ChildTailRepair {
    Clean,
    /// The final record is complete but lacks its newline; terminate it.
    Terminate,
    /// The final record is a torn write; truncate to this byte offset.
    Truncate(usize),
}

/// Classify the unterminated tail of a child journal.
pub(crate) fn child_tail_repair(bytes: &[u8]) -> ChildTailRepair {
    let Some((start, tail)) = journal_read::unterminated_record(bytes) else {
        return ChildTailRepair::Clean;
    };

    if child_line(tail).is_ok() {
        return ChildTailRepair::Terminate;
    }

    if serde_json::from_slice::<serde_json::Value>(tail).is_err() {
        return ChildTailRepair::Truncate(start);
    }

    // Complete JSON that this build cannot decode is not a torn write.
    ChildTailRepair::Clean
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
    /// The roster the journal rebuilt, keyed by id so the order is stable.
    members: BTreeMap<AgentId, MemberReplay>,
    audit: NestedReplay,
    swarm: Option<Swarm>,
    /// Display-only reasoning recorded since the last message record, waiting
    /// to be attached to the message that follows it.
    pending_reasoning: Vec<(String, OccurrenceId)>,
    /// Fallback reasoning block counters for records written before identity
    /// metadata existed, keyed by turn.
    reasoning_blocks: BTreeMap<u64, u64>,
    /// Tracks top-level call slots so nested audit records carry their parent's
    /// turn and dispatch occurrence.
    audit_scope: AuditScope,
    records: u64,
    last_turn: u64,
}

/// One member as its records rebuild it.
///
/// The request is the member's identity and configuration, so everything else
/// hangs off it: the status and report are what the journal said last.
struct MemberReplay {
    request: SpawnRequest,
    status: ChildStatus,
    report: Option<dx_core::subagent::AgentReport>,
    turns: u64,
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
            audit: NestedReplay::default(),
            projection: None,
            model,
            mode,
            reasoning_effort: ReasoningEffort::Default,
            provider: None,
            queue: QueueReplay::default(),
            attachments: Vec::new(),
            usage: Vec::new(),
            tasks: Vec::new(),
            members: BTreeMap::new(),
            swarm: None,
            pending_reasoning: Vec::new(),
            reasoning_blocks: BTreeMap::new(),
            audit_scope: AuditScope::default(),
            records: 1,
            last_turn: 0,
        })
    }

    /// Fold one record into the scan.
    ///
    /// Record order is meaning: a dispatch or result belongs to the assistant
    /// message recorded before it, and queue entries are consumed in the order
    /// the journal delivered them.
    fn apply(&mut self, line: JournalLine) -> Result<(), SessionError> {
        let JournalLine {
            at, turn, record, ..
        } = line;
        let turn_number = turn.unwrap_or(0);
        self.last_turn = self.last_turn.max(turn_number);

        match record {
            JournalRecord::Message { message, queue_id } => {
                if message.role == Role::User
                    && let Some(id) = queue_id
                    && !self.queue.deliver(&id)
                {
                    return Ok(());
                }

                self.audit_scope.observe_message(&message, turn_number);
                self.original_ids
                    .extend(message.tool_calls().map(|call| call.id.clone()));
                self.original_ids
                    .extend(message.results().map(|result| result.call_id.clone()));
                let reasoning = std::mem::take(&mut self.pending_reasoning);
                self.messages.push(RecordedMessage {
                    message,
                    at,
                    turn: turn_number,
                    evidence: BTreeMap::new(),
                    reasoning,
                });
            }
            JournalRecord::Reasoning(ReasoningRecord { text, block }) => {
                let block = reasoning_block(&mut self.reasoning_blocks, turn_number, block, &text);
                if !text.trim().is_empty() {
                    self.pending_reasoning.push((
                        text,
                        OccurrenceId::new(
                            turn_number,
                            dx_core::event::HistoryRole::Reasoning,
                            block,
                        ),
                    ));
                }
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
            JournalRecord::QueueAdded { id, text, skill } => self.queue.add(id, text, skill),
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
            JournalRecord::Dispatch {
                call,
                parent_call_id: Some(parent),
            } => {
                let parent_occurrence = self.audit_scope.parent_occurrence(turn_number, &parent);
                self.audit
                    .dispatched(parent, call, turn_number, parent_occurrence);
            }
            JournalRecord::Dispatch {
                call,
                parent_call_id: None,
            } => {
                self.audit_scope.top_dispatch(turn_number, &call.id);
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
            JournalRecord::ToolResult {
                result,
                parent_call_id: Some(parent),
                arguments,
            } => {
                let parent_occurrence = self.audit_scope.parent_occurrence(turn_number, &parent);
                self.audit
                    .answered(parent, result, arguments, turn_number, parent_occurrence);
            }
            JournalRecord::ToolResult {
                result,
                parent_call_id: None,
                ..
            } => {
                self.audit_scope.top_result(turn_number, &result.call_id);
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
                    checkpoint: record.checkpoint,
                    summary: record.summary,
                    covered_messages: record.covered_messages,
                });
            }
            JournalRecord::Rewind {
                user_index,
                keep_messages,
                keep_conversation,
                prompt,
            } => self.apply_rewind(user_index, keep_messages, keep_conversation, &prompt)?,
            JournalRecord::Attachment { attachment } => {
                if !self
                    .attachments
                    .iter()
                    .any(|item| item.path == attachment.path)
                {
                    self.attachments.push(attachment);
                }
            }
            JournalRecord::AttachmentRemoved { path } => {
                self.attachments
                    .retain(|attachment| attachment.path.display().to_string() != path.as_str());
            }
            JournalRecord::Header { .. } => {
                return Err(SessionError::Corrupt {
                    line: 1,
                    message: "a second session header was found".to_owned(),
                });
            }
            JournalRecord::ModelAttempt(_) => {}
            JournalRecord::Usage { record } => self.usage.push(record),
            // Tasks are rebuilt by the driver from the journal separately; a
            // task record never contributes a conversation message.
            JournalRecord::Task(record) => self.tasks.push(record),
            JournalRecord::MemberAdded { request } => {
                self.members.insert(
                    request.id.clone(),
                    MemberReplay {
                        request: *request,
                        status: ChildStatus::Sleeping,
                        report: None,
                        turns: 0,
                    },
                );
            }
            JournalRecord::MemberState { agent, status } => {
                let id = AgentId::new(agent);

                if let Some(member) = self.members.get_mut(&id)
                    && !member.status.is_removed()
                {
                    member.status = status;
                }
            }
            JournalRecord::MemberModel { agent, profile } => {
                let id = AgentId::new(agent);

                if let Some(member) = self.members.get_mut(&id) {
                    member.request.profile = profile;
                }
            }
            JournalRecord::MemberRemoved { agent } => {
                let id = AgentId::new(agent);

                if let Some(member) = self.members.get_mut(&id) {
                    member.status = ChildStatus::Removed;
                }
            }
            // One report per turn. It is the last turn's report that a resume
            // shows, and the number of them is how many turns the member ran.
            //
            // The report's status is the state the turn left the member in, and
            // the runtime writes it before the matching `MemberState` record. A
            // process that died between the two therefore still restores the
            // member where its turn ended, instead of calling a finished turn
            // interrupted. A removed member stays removed.
            JournalRecord::AgentFinished {
                agent,
                status,
                steps,
                elapsed_ms,
                worktree,
                summary,
            } => {
                let id = AgentId::new(agent);

                if let Some(member) = self.members.get_mut(&id) {
                    // A word this build does not name reads as interrupted: the
                    // member is described as not finished rather than silently
                    // relabelled as sleeping.
                    let finished =
                        serde_json::from_value::<ChildStatus>(serde_json::Value::String(status))
                            .unwrap_or(ChildStatus::Paused);

                    member.turns += 1;

                    if !member.status.is_removed() {
                        member.status = finished;
                    }

                    member.report = Some(dx_core::subagent::AgentReport {
                        agent: id.clone(),
                        role: member.request.role.clone(),
                        status: finished,
                        summary,
                        steps,
                        usage: dx_core::usage::Usage::default(),
                        worktree: worktree.map(|path| dx_core::subagent::Worktree {
                            path: std::path::PathBuf::from(path),
                            branch: None,
                            base_commit: None,
                            ignored_paths: Vec::new(),
                        }),
                        elapsed_ms: u128::from(elapsed_ms),
                    });
                }
            }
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
            JournalRecord::SwarmIntegration {
                name,
                branch,
                path,
                base_commit,
            } => {
                if let Some(current) = self.current_swarm(&name) {
                    current.set_integration(dx_core::subagent::Worktree {
                        path: std::path::PathBuf::from(path),
                        branch,
                        base_commit,
                        ignored_paths: Vec::new(),
                    });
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

    /// Truncate the active conversation at a durable rewind record.
    ///
    /// The explicit counts are authoritative so a later change to prompt
    /// classification cannot reinterpret an old journal. The ordinal, target
    /// text, and conversation count are still checked against the records the
    /// caller actually has, so a corrupt history is refused rather than
    /// resumed against the wrong prefix.
    fn apply_rewind(
        &mut self,
        user_index: usize,
        keep_messages: usize,
        keep_conversation: usize,
        prompt: &str,
    ) -> Result<(), SessionError> {
        let targets = self
            .messages
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                journal_read::is_ordinary_prompt(&entry.message).then_some(index)
            })
            .collect::<Vec<_>>();

        let Some(&target) = targets.get(user_index) else {
            return Err(SessionError::Corrupt {
                line: 0,
                message: format!(
                    "rewind names user prompt {user_index}, but the active conversation has {} prompts",
                    targets.len()
                ),
            });
        };

        if target != keep_messages {
            return Err(SessionError::Corrupt {
                line: 0,
                message: format!(
                    "rewind keeps {keep_messages} messages, but user prompt {user_index} is message {target}"
                ),
            });
        }

        if self.messages[keep_messages].message.text() != prompt {
            return Err(SessionError::Corrupt {
                line: 0,
                message: format!("rewind prompt text does not match user prompt {user_index}"),
            });
        }

        let kept_conversation: usize = self.messages[..keep_messages]
            .iter()
            .map(|entry| conversation_span(&entry.message))
            .sum();

        if kept_conversation != keep_conversation {
            return Err(SessionError::Corrupt {
                line: 0,
                message: format!(
                    "rewind keeps {keep_conversation} conversation messages, but {kept_conversation} precede user prompt {user_index}"
                ),
            });
        }

        self.pending_reasoning.clear();
        self.messages.truncate(keep_messages);
        self.audit.retain_parents(
            self.messages
                .iter()
                .map(|entry| (&entry.message, entry.turn)),
        );

        if let Some(projection) = &self.projection
            && projection.read_through() > keep_conversation
        {
            self.projection = None;
        }

        Ok(())
    }
}

/// The roster a resume restores.
///
/// A member whose last recorded status is `working` was running when the
/// process ended, so its turn died with the process: it becomes `paused` and
/// nothing is replayed. The registry applies the same rule; doing it here means
/// the caller is handed a roster it can restore as it stands.
fn restore_members(members: &BTreeMap<AgentId, MemberReplay>) -> Vec<RestoredMember> {
    members
        .values()
        .map(|member| RestoredMember {
            request: member.request.clone(),
            status: match member.status {
                ChildStatus::Working => ChildStatus::Paused,
                other => other,
            },
            report: member.report.clone(),
            turns: member.turns,
        })
        .collect()
}

/// A journaled dollar amount. Records are written from parsed amounts, so a
/// value that does not parse counts as zero, the same way an unknown cost does.
fn journaled_usd(value: &str) -> Decimal {
    Decimal::parse(value).unwrap_or_else(Decimal::zero)
}

/// How many conversation messages replaying one recorded message contributes.
///
/// An assistant message with tool calls is followed by one synthesized
/// `Role::Tool` message carrying their recovered results.
fn conversation_span(message: &Message) -> usize {
    1 + usize::from(message.role == Role::Assistant && message.tool_calls().next().is_some())
}

/// Rebuild a member's conversation and the summary projection it continues from.
///
/// A child journal uses the nested envelope, so its records are decoded here
/// rather than through [`scan_records`]; the replay and its no-replay rule are
/// the root journal's. A call with evidence but no unambiguous result becomes
/// `Indeterminate`, and a call with no evidence becomes `NotExecuted`, so a
/// member that resumes never silently repeats side-effecting work.
///
/// A torn tail is a crash artifact: the child journal appends one complete
/// record at a time, so a final record that does not decode is dropped. An
/// earlier record that does not decode is corruption and fails the load rather
/// than handing the member a conversation with a hole in it.
pub(crate) fn replay_child_resume(bytes: &[u8]) -> Result<ChildResume, String> {
    let mut scan = child_messages(bytes)?;
    let conversation = replay_messages(scan.messages, &mut scan.original_ids).conversation;
    let projection = restored_projection(scan.projections, &conversation);

    Ok(ChildResume {
        conversation,
        projection,
        last_turn: scan.last_turn,
    })
}

/// Rebuild a member's conversation for its transcript view.
///
/// The scan is the one [`replay_child_resume`] uses, so the view and a resume
/// read the journal the same way. The difference is the verdict on a call the
/// journal dispatched and never answered: that is not an unknown outcome while
/// the member is still inside the call, so a working member's unanswered call
/// stays a running row, and a member that is not working reports it as
/// interrupted. Nothing here reaches an agent loop; [`ToolEvidence::recover`]
/// stays the resume classifier.
#[cfg(test)]
pub(crate) fn replay_child_journal_for_view(
    bytes: &[u8],
    working: bool,
) -> Result<
    (
        Conversation,
        Vec<dx_core::codemode::AuditCall>,
        Vec<HistoryReasoning>,
    ),
    String,
> {
    let replay = replay_child_journal_for_view_with_failure(bytes, working)?;

    Ok((replay.conversation, replay.audit, replay.reasoning))
}

/// The full result of rebuilding one member view, including the display-only
/// terminal failure record the child journal carries outside its messages.
pub(crate) struct ChildJournalViewReplay {
    pub projection: Option<Projection>,
    pub usage: Vec<UsageRecord>,
    pub conversation: Conversation,
    pub audit: Vec<dx_core::codemode::AuditCall>,
    pub reasoning: Vec<HistoryReasoning>,
    pub failure: Option<MemberFailureRecord>,
    pub records: u64,
}

/// Rebuild one member view plus its terminal failure record.
pub(crate) fn replay_child_journal_for_view_with_failure(
    bytes: &[u8],
    working: bool,
) -> Result<ChildJournalViewReplay, String> {
    let mut scan = child_messages(bytes)?;
    let mut replayed = replay_with(
        scan.messages,
        &mut scan.original_ids,
        |evidence, call, repeated| evidence.recover_for_view(call, repeated, working),
    );
    append_trailing_reasoning(
        &mut replayed.reasoning,
        replayed.conversation.messages().len(),
        std::mem::take(&mut scan.pending_reasoning),
    );

    if !working {
        for call in &mut scan.audit.calls {
            call.pending = false;
        }
    }
    Ok(ChildJournalViewReplay {
        projection: restored_projection(scan.projections, &replayed.conversation),
        usage: scan.usage,
        conversation: replayed.conversation,
        audit: scan.audit.calls,
        reasoning: replayed.reasoning,
        failure: scan.failure,
        records: scan.records,
    })
}

#[derive(Default)]
struct ChildScan {
    usage: Vec<UsageRecord>,
    messages: Vec<RecordedMessage>,
    original_ids: HashSet<CallId>,
    audit: NestedReplay,
    /// Display-only reasoning recorded since the last message record, waiting
    /// to be attached to the message that follows it.
    pending_reasoning: Vec<(String, OccurrenceId)>,
    /// Every compaction the journal recorded, in journal order.
    projections: Vec<Projection>,
    /// The last display-only terminal failure record, when one was written.
    failure: Option<MemberFailureRecord>,
    records: u64,
    last_turn: u64,
}

/// The projection a resumed member continues from.
///
/// The journal is append-only, so the last compaction it holds is the one in
/// force. A record covering messages the replay does not have describes a
/// conversation the member cannot continue, so an older record that still fits
/// is used instead; a journal without one leaves the member uncompacted with
/// every message it does have. A projection never rewrites history either way:
/// it only marks how much of the front of the conversation the summary covers.
fn restored_projection(
    projections: Vec<Projection>,
    conversation: &Conversation,
) -> Option<Projection> {
    projections
        .into_iter()
        .rev()
        .find(|projection| projection.valid_for(conversation.messages()))
}

/// Decode a child journal into independent conversation and audit projections.
fn child_messages(bytes: &[u8]) -> Result<ChildScan, String> {
    let accepted = match journal_read::unterminated_record(bytes) {
        Some((start, tail)) if child_line(tail).is_err() => &bytes[..start],
        _ => bytes,
    };

    let mut messages: Vec<RecordedMessage> = Vec::new();
    let mut original_ids: HashSet<CallId> = HashSet::new();
    let mut audit = NestedReplay::default();
    let mut audit_scope = AuditScope::default();
    let mut projections = Vec::new();
    let mut pending_reasoning = Vec::new();
    let mut reasoning_blocks = BTreeMap::new();
    let mut failure = None;
    let mut usage = Vec::new();
    let mut records = 0;
    let mut last_turn = 0;

    for (number, raw) in journal_read::records(accepted) {
        let (line, line_turn) =
            child_line(raw).map_err(|error| format!("line {number}: {error}"))?;
        records += 1;
        let turn = line_turn.unwrap_or(0);
        last_turn = last_turn.max(turn);

        match line {
            ChildLine::Message(message) => {
                audit_scope.observe_message(&message, turn);
                original_ids.extend(message.tool_calls().map(|call| call.id.clone()));
                original_ids.extend(message.results().map(|result| result.call_id.clone()));
                let reasoning = std::mem::take(&mut pending_reasoning);
                messages.push(RecordedMessage {
                    message,
                    at: 0,
                    turn,
                    evidence: BTreeMap::new(),
                    reasoning,
                });
            }
            ChildLine::Reasoning(text, block) => {
                let block = reasoning_block(&mut reasoning_blocks, turn, block, &text);
                if !text.trim().is_empty() {
                    pending_reasoning.push((
                        text,
                        OccurrenceId::new(turn, dx_core::event::HistoryRole::Reasoning, block),
                    ));
                }
            }
            ChildLine::Dispatch(call, Some(parent)) => {
                let parent_occurrence = audit_scope.parent_occurrence(turn, &parent);
                audit.dispatched(parent, call, turn, parent_occurrence);
            }
            ChildLine::Dispatch(call, None) => {
                audit_scope.top_dispatch(turn, &call.id);
                original_ids.insert(call.id.clone());

                if let Some(batch) = messages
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
            ChildLine::ToolResult(result, Some(parent), arguments) => {
                let parent_occurrence = audit_scope.parent_occurrence(turn, &parent);
                audit.answered(parent, result, arguments, turn, parent_occurrence);
            }
            ChildLine::ToolResult(result, None, _) => {
                audit_scope.top_result(turn, &result.call_id);
                original_ids.insert(result.call_id.clone());

                if let Some(batch) = messages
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
            ChildLine::Compaction(projection) => projections.push(projection),
            ChildLine::MemberFailure(record) => failure = Some(record),
            ChildLine::Usage(record) => usage.push(record),
            // Every other record is history for the child's own inspection: it
            // contributes nothing to the conversation.
            ChildLine::Other => {}
        }
    }

    Ok(ChildScan {
        usage,
        messages,
        original_ids,
        audit,
        pending_reasoning,
        projections,
        failure,
        records,
        last_turn,
    })
}

/// Tracks top-level tool dispatch slots while replaying a journal so nested
/// audit records and their results can be scoped to the exact parent dispatch.
#[derive(Default)]
struct AuditScope {
    /// Next top-level Tool occurrence ordinal per turn.
    next_tool: BTreeMap<u64, u64>,
    /// Assistant call slots waiting for their dispatch/result, per turn and id.
    pending_slots: HashMap<(u64, CallId), VecDeque<u64>>,
    /// Top-level dispatch occurrence currently running, per turn and id.
    active_parents: HashMap<(u64, CallId), u64>,
    /// Most recent top-level dispatch occurrence per turn and id.
    last_parents: HashMap<(u64, CallId), u64>,
}

impl AuditScope {
    fn next_tool(&mut self, turn: u64) -> u64 {
        let next = self.next_tool.entry(turn).or_insert(0);
        *next += 1;
        *next
    }

    fn observe_message(&mut self, message: &Message, turn: u64) {
        if message.role == Role::Assistant {
            for call in message.tool_calls() {
                let occurrence = self.next_tool(turn);
                self.pending_slots
                    .entry((turn, call.id.clone()))
                    .or_default()
                    .push_back(occurrence);
            }
        }
    }

    fn top_dispatch(&mut self, turn: u64, call_id: &CallId) -> u64 {
        let occurrence = self
            .pending_slots
            .get_mut(&(turn, call_id.clone()))
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| self.next_tool(turn));
        self.active_parents
            .insert((turn, call_id.clone()), occurrence);
        self.last_parents
            .insert((turn, call_id.clone()), occurrence);
        occurrence
    }

    fn top_result(&mut self, turn: u64, call_id: &CallId) {
        if self
            .active_parents
            .remove(&(turn, call_id.clone()))
            .is_none()
        {
            let consumed = self
                .pending_slots
                .get_mut(&(turn, call_id.clone()))
                .and_then(VecDeque::pop_front);
            if consumed.is_none() {
                self.next_tool(turn);
            }
        }
    }

    fn parent_occurrence(&self, turn: u64, parent: &CallId) -> u64 {
        self.active_parents
            .get(&(turn, parent.clone()))
            .or_else(|| self.last_parents.get(&(turn, parent.clone())))
            .copied()
            .unwrap_or(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct NestedKey {
    turn: u64,
    parent_occurrence: u64,
    parent: CallId,
    call: CallId,
}

#[derive(Default)]
struct NestedReplay {
    calls: Vec<dx_core::codemode::AuditCall>,
    index: HashMap<NestedKey, VecDeque<usize>>,
}

impl NestedReplay {
    fn stopped(mut self) -> Vec<dx_core::codemode::AuditCall> {
        for call in &mut self.calls {
            call.pending = false;
        }
        self.calls
    }

    /// Keep only nested calls whose parent chain still exists in the kept
    /// conversation, rebuilding the lookup table for records that follow.
    fn retain_parents<'a>(&mut self, messages: impl Iterator<Item = (&'a Message, u64)>) {
        crate::driver::rewind::prune_audit(&mut self.calls, messages);
        self.index.clear();

        for (index, call) in self.calls.iter().enumerate() {
            let key = NestedKey {
                turn: call.turn,
                parent_occurrence: call.parent_occurrence,
                parent: call.parent_call_id.clone(),
                call: call.call.id.clone(),
            };
            self.index.entry(key).or_default().push_back(index);
        }
    }

    fn dispatched(&mut self, parent: CallId, call: ToolCall, turn: u64, parent_occurrence: u64) {
        let result = ToolResult::new(
            &call,
            ToolStatus::Indeterminate,
            "no durable nested result; the outcome is unknown and will not be replayed",
            false,
        );
        let key = NestedKey {
            turn,
            parent_occurrence,
            parent: parent.clone(),
            call: call.id.clone(),
        };
        let index = self.calls.len();
        self.calls.push(dx_core::codemode::AuditCall {
            parent_call_id: parent,
            turn,
            parent_occurrence,
            pending: true,
            call,
            result,
        });
        self.index.entry(key).or_default().push_back(index);
    }

    fn answered(
        &mut self,
        parent: CallId,
        mut result: ToolResult,
        arguments: Option<serde_json::Value>,
        turn: u64,
        parent_occurrence: u64,
    ) {
        result.images.clear();
        let key = NestedKey {
            turn,
            parent_occurrence,
            parent: parent.clone(),
            call: result.call_id.clone(),
        };
        if let Some(index) = self
            .index
            .get_mut(&key)
            .and_then(|pending| pending.pop_front())
        {
            self.calls[index].result = result;
            self.calls[index].pending = false;
        } else {
            let call = ToolCall::new(
                result.call_id.clone(),
                result.name.clone(),
                arguments.unwrap_or_default(),
            );
            let index = self.calls.len();
            self.calls.push(dx_core::codemode::AuditCall {
                parent_call_id: parent,
                turn,
                parent_occurrence,
                pending: false,
                call,
                result,
            });
            self.index.entry(key).or_default().push_back(index);
        }
    }
}

/// One record of a child journal, as far as resuming its conversation and audit needs it.
enum ChildLine {
    Usage(UsageRecord),
    Message(Message),
    Reasoning(String, u64),
    Dispatch(ToolCall, Option<CallId>),
    ToolResult(ToolResult, Option<CallId>, Option<serde_json::Value>),
    /// A committed compaction: the summary a resumed member continues from.
    Compaction(Projection),
    /// A display-only terminal member failure, kept outside conversation.
    MemberFailure(MemberFailureRecord),
    Other,
}

/// Decode one nested child-journal line and the optional turn it carries.
fn child_line(raw: &[u8]) -> Result<(ChildLine, Option<u64>), String> {
    #[derive(Deserialize)]
    struct Envelope {
        v: u64,
        kind: String,
        record: serde_json::Value,
        #[serde(default)]
        turn: Option<u64>,
    }

    let envelope = serde_json::from_slice::<Envelope>(raw).map_err(|error| error.to_string())?;

    if envelope.v != JOURNAL_VERSION {
        return Err(format!("unsupported child journal version {}", envelope.v));
    }

    #[derive(Deserialize)]
    struct MessageRecord {
        message: Message,
    }

    #[derive(Deserialize)]
    struct DispatchRecord {
        call: ToolCall,
        parent_call_id: Option<CallId>,
    }

    #[derive(Deserialize)]
    struct ResultRecord {
        result: ToolResult,
        parent_call_id: Option<CallId>,
        arguments: Option<serde_json::Value>,
    }

    /// The projection fields a member continues from. `model` and `chunks`
    /// describe the request that produced the summary, not the summary, so a
    /// record that carries extra fields still restores.
    #[derive(Deserialize)]
    struct SummaryRecord {
        summary: String,
        checkpoint: Option<dx_core::context::Checkpoint>,
        covered_messages: usize,
    }

    let decoded = match envelope.kind.as_str() {
        // Malformed accounting records must not hide the conversation.
        "usage" => Ok(serde_json::from_value(envelope.record)
            .map(ChildLine::Usage)
            .unwrap_or(ChildLine::Other)),
        "message" => serde_json::from_value::<MessageRecord>(envelope.record)
            .map(|record| ChildLine::Message(record.message)),
        "reasoning" => serde_json::from_value::<ReasoningRecord>(envelope.record)
            .map(|record| ChildLine::Reasoning(record.text, record.block)),
        "dispatch" => serde_json::from_value::<DispatchRecord>(envelope.record)
            .map(|record| ChildLine::Dispatch(record.call, record.parent_call_id)),
        "tool_result" => serde_json::from_value::<ResultRecord>(envelope.record).map(|record| {
            ChildLine::ToolResult(record.result, record.parent_call_id, record.arguments)
        }),
        "compaction" => serde_json::from_value::<SummaryRecord>(envelope.record).map(|record| {
            ChildLine::Compaction(Projection {
                checkpoint: record.checkpoint,
                summary: record.summary,
                covered_messages: record.covered_messages,
            })
        }),
        "member_failure" => serde_json::from_value::<MemberFailureRecord>(envelope.record)
            .map(ChildLine::MemberFailure),
        _ => return Ok((ChildLine::Other, envelope.turn)),
    };

    decoded
        .map(|line| (line, envelope.turn))
        .map_err(|error| error.to_string())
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
    fn add(&mut self, id: String, text: String, skill: Option<dx_core::event::SkillActivation>) {
        if !self.pending.iter().any(|item| item.id == id) {
            self.pending.push_back(QueuedInput { id, text, skill });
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
    /// Agent turn that recorded the message, or zero when unknown.
    turn: u64,
    evidence: BTreeMap<CallId, ToolEvidence>,
    /// Display-only reasoning blocks recorded immediately before this message.
    reasoning: Vec<(String, OccurrenceId)>,
}

/// Assign a stable block ordinal to a reasoning record, keeping stored ordinals
/// and filling a sequential fallback for records written before they existed.
/// A corrupted stored ordinal at `u64::MAX` saturates instead of overflowing
/// the fallback increment.
fn reasoning_block(seen: &mut BTreeMap<u64, u64>, turn: u64, stored: u64, _text: &str) -> u64 {
    let counter = seen.entry(turn).or_insert(0);
    if stored > 0 {
        *counter = (*counter).max(stored);

        stored
    } else {
        *counter = (*counter).saturating_add(1);

        *counter
    }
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

    /// The outcome a member view attributes to `call`.
    ///
    /// A dispatch the journal never answered is only an unknown outcome for a
    /// resume. A view knows whether the member is still inside the call: while it
    /// is, the call is reported as running (`None`), and the live result completes
    /// it; once it is not, the call is reported as interrupted in words a person
    /// reading a transcript understands. Every other call takes
    /// [`ToolEvidence::recover`]'s verdict unchanged.
    fn recover_for_view(
        &mut self,
        call: &ToolCall,
        repeated: bool,
        working: bool,
    ) -> Option<ToolResult> {
        let unanswered =
            self.results.is_empty() && self.dispatches.iter().any(|dispatch| dispatch == call);

        if unanswered && !repeated {
            if working {
                return None;
            }

            return Some(ToolResult::new(
                call,
                ToolStatus::Indeterminate,
                "interrupted while this call was running; its outcome is unknown",
                false,
            ));
        }

        Some(self.recover(call, repeated))
    }
}

/// The conversation a journal replays to, and the timestamp resume reports.
struct ReplayedConversation {
    conversation: Conversation,
    last_message_at: u64,
    /// Display-only reasoning blocks, ordered and anchored to the message they
    /// preceded. They are not part of `conversation`.
    reasoning: Vec<HistoryReasoning>,
}

/// Place reasoning recorded after the last message at the end of the replayed
/// conversation.
fn append_trailing_reasoning(
    reasoning: &mut Vec<HistoryReasoning>,
    before_message: usize,
    pending: Vec<(String, OccurrenceId)>,
) {
    for (text, occurrence) in pending {
        if !text.trim().is_empty() {
            reasoning.push(HistoryReasoning {
                before_message,
                text,
                occurrence,
            });
        }
    }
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
    replay_with(messages, original_ids, |evidence, call, repeated| {
        Some(evidence.recover(call, repeated))
    })
}

/// Rebuild the conversation, letting `classify` decide each call's outcome.
///
/// `None` leaves the call unanswered, which is how a view shows a call that is
/// still running: its dispatch message stays in the conversation without a
/// result, and the frontend draws it as running.
fn replay_with(
    messages: Vec<RecordedMessage>,
    original_ids: &mut HashSet<CallId>,
    mut classify: impl FnMut(&mut ToolEvidence, &ToolCall, bool) -> Option<ToolResult>,
) -> ReplayedConversation {
    let mut conversation = Conversation::new();
    let mut last_message_at = 0;
    let mut reasoning = Vec::new();

    let mut seen_ids = HashSet::new();
    let mut ordinal = 0;

    for RecordedMessage {
        mut message,
        at,
        turn,
        mut evidence,
        reasoning: blocks,
    } in messages
    {
        let before_message = conversation.messages().len();

        for (text, occurrence) in blocks {
            if !text.trim().is_empty() {
                reasoning.push(HistoryReasoning {
                    before_message,
                    text,
                    occurrence,
                });
            }
        }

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

                let result = classify(
                    evidence.entry(call.id.clone()).or_default(),
                    call,
                    counts[&call.id] > 1,
                );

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

                let Some(mut result) = result else {
                    continue;
                };

                result.call_id = call.id.clone();
                results.push(result);
            }
        }

        last_message_at = last_message_at.max(at);
        conversation.push_at_turn(message, turn);

        if !results.is_empty() {
            conversation.push_at_turn(Message::tool_results(results), turn);
        }
    }

    ReplayedConversation {
        conversation,
        last_message_at,
        reasoning,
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

    if !projection.valid_for(conversation.messages()) {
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
    use dx_core::subagent::ChildStatus;
    use dx_core::swarm::SwarmPhase;
    use dx_core::usage::Decimal;

    use super::load_from_bytes;
    use crate::session::SessionError;

    const HEADER: &str = r#"{"v":1,"at":1,"kind":"header","session_id":"s1","project_root":"/","created_at":1,"model":null,"mode":"coding"}"#;
    const SETTINGS: &str = r#"{"v":1,"at":1,"kind":"settings","model":null,"mode":"coding"}"#;
    const USER: &str = r#"{"v":1,"at":2,"kind":"message","message":{"role":"user","content":[{"kind":"text","text":"hi"}]}}"#;

    /// One child-journal record: the nested envelope a member writes.
    fn child_record(kind: &str, record: &str) -> String {
        format!(r#"{{"v":1,"at":2,"kind":"{kind}","record":{record}}}"#)
    }

    #[test]
    fn codemode_nested_audit_replays_separately_for_root_and_child() {
        use dx_core::tool::ToolStatus;

        const ASSISTANT: &str = r#"{"message":{"role":"assistant","content":[{"kind":"tool_call","id":"outer","name":"codemode","arguments":{"code":"return 1"}}]}}"#;
        const OUTER: &str =
            r#"{"call":{"id":"outer","name":"codemode","arguments":{"code":"return 1"}}}"#;
        const UNANSWERED: &str = r#"{"parent_call_id":"outer","call":{"id":"edit","name":"edit_file","arguments":{"path":"try.txt"}}}"#;
        const NESTED: &str = r#"{"parent_call_id":"outer","arguments":{"path":"nested.txt"},"result":{"call_id":"read","name":"read_file","status":"denied","content":"nested only","truncated":false}}"#;
        let records = [
            ("message", ASSISTANT),
            ("dispatch", OUTER),
            ("dispatch", UNANSWERED),
            ("tool_result", NESTED),
        ];

        let mut root = vec![HEADER.to_owned(), USER.to_owned()];
        let mut child = Vec::new();
        for (kind, record) in records {
            root.push(format!(
                r#"{{"v":1,"at":2,"kind":"{kind}",{}}}"#,
                &record[1..record.len() - 1]
            ));
            child.push(child_record(kind, record));
        }
        let root = super::load_from_bytes(root.join("\n").as_bytes(), None).unwrap();
        let child = child.join("\n");
        let (child_view, child_audit, _) =
            super::replay_child_journal_for_view(child.as_bytes(), false).unwrap();
        let (_, live_audit, _) =
            super::replay_child_journal_for_view(child.as_bytes(), true).unwrap();
        assert!(live_audit[0].pending);
        assert!(!live_audit[1].pending);
        let conversations = [
            (root.conversation, Some(root.nested_audit)),
            (child_view, Some(child_audit)),
            (
                super::replay_child_resume(child.as_bytes())
                    .unwrap()
                    .conversation,
                None,
            ),
        ];
        for (conversation, audit) in conversations {
            let results = conversation
                .messages()
                .iter()
                .flat_map(dx_core::Message::results)
                .collect::<Vec<_>>();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].call_id.as_str(), "outer");
            assert_eq!(results[0].status, ToolStatus::Indeterminate);
            if let Some(audit) = audit {
                assert_eq!(audit.len(), 2);
                assert!(
                    audit
                        .iter()
                        .all(|call| call.parent_call_id.as_str() == "outer")
                );
                assert!(audit.iter().all(|call| !call.pending));
                assert_eq!(audit[0].result.status, ToolStatus::Indeterminate);
                assert_eq!(audit[1].call.arguments["path"], "nested.txt");
                assert_eq!(audit[1].result.content, "nested only");
            }
        }
    }

    #[test]
    fn codemode_group_prefix_never_replays() {
        use dx_core::tool::ToolStatus;

        let assistant = r#"{"v":1,"at":3,"kind":"message","message":{"role":"assistant","content":[{"kind":"tool_call","id":"outer","name":"codemode","arguments":{"code":"return 1"}}]}}"#;
        let outer = r#"{"v":1,"at":4,"kind":"dispatch","call":{"id":"outer","name":"codemode","arguments":{"code":"return 1"}}}"#;
        let records = [
            r#"{"v":1,"at":5,"kind":"dispatch","parent_call_id":"outer","call":{"id":"a","name":"read_file","arguments":{"path":"a"}}}"#,
            r#"{"v":1,"at":6,"kind":"dispatch","parent_call_id":"outer","call":{"id":"b","name":"read_file","arguments":{"path":"b"}}}"#,
            r#"{"v":1,"at":7,"kind":"tool_result","parent_call_id":"outer","result":{"call_id":"a","name":"read_file","status":"ok","content":"contents a","truncated":false}}"#,
            r#"{"v":1,"at":8,"kind":"tool_result","parent_call_id":"outer","result":{"call_id":"b","name":"read_file","status":"ok","content":"contents b","truncated":false}}"#,
        ];

        for end in 0..=records.len() {
            let journal = [HEADER, USER, assistant, outer]
                .into_iter()
                .chain(records[..end].iter().copied())
                .collect::<Vec<_>>()
                .join("\n");
            let resumed = load_from_bytes(journal.as_bytes(), None).unwrap();
            let results = resumed
                .conversation
                .messages()
                .iter()
                .flat_map(dx_core::Message::results)
                .collect::<Vec<_>>();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0].call_id.as_str(), "outer");
            assert_eq!(results[0].status, ToolStatus::Indeterminate);
            let audits = resumed.nested_audit;
            assert_eq!(audits.len(), end.min(2));
            for (index, audit) in audits.iter().enumerate() {
                assert_eq!(audit.call.id.as_str(), ["a", "b"][index]);
                assert_eq!(audit.parent_call_id.as_str(), "outer");
                assert!(!audit.pending);
                if end > index + 2 {
                    assert_eq!(audit.result.status, ToolStatus::Ok);
                    assert_eq!(audit.result.content, ["contents a", "contents b"][index]);
                } else {
                    assert_eq!(audit.result.status, ToolStatus::Indeterminate);
                }
            }
        }
    }

    /// Opening a member replays its whole journal, so the cost of that replay is
    /// measured here on a journal of the size a long member run leaves behind
    /// (80 calls, roughly half a megabyte). The timing is printed, never
    /// asserted: a loaded machine must not fail the suite.
    #[test]
    fn a_long_member_journal_replays_for_its_view() {
        use dx_core::tool::ToolStatus;

        let mut lines = Vec::new();

        for index in 0..80 {
            let id = format!("call-{index}");

            lines.push(child_record(
                "message",
                &format!(
                    r#"{{"message":{{"role":"assistant","content":[{{"kind":"tool_call","id":"{id}","name":"bash","arguments":{{"command":"cargo test --package crate-{index} --all-features"}}}}]}}}}"#
                ),
            ));
            lines.push(child_record(
                "dispatch",
                &format!(
                    r#"{{"call":{{"id":"{id}","name":"bash","arguments":{{"command":"cargo test --package crate-{index} --all-features"}}}}}}"#
                ),
            ));
            lines.push(child_record(
                "tool_result",
                &format!(
                    r#"{{"result":{{"call_id":"{id}","name":"bash","status":"ok","content":"{}","truncated":false}}}}"#,
                    "running 12 tests ".repeat(320)
                ),
            ));
        }

        let bytes = lines.join("\n");
        let started = std::time::Instant::now();
        let (conversation, _, _) =
            super::replay_child_journal_for_view(bytes.as_bytes(), true).unwrap();
        let elapsed = started.elapsed();
        let results = conversation
            .messages()
            .iter()
            .flat_map(dx_core::Message::results)
            .collect::<Vec<_>>();

        eprintln!(
            "member view replay: {} bytes, {} calls, {elapsed:?}",
            bytes.len(),
            results.len()
        );

        assert_eq!(results.len(), 80);
        assert!(
            results.iter().all(|result| result.status == ToolStatus::Ok),
            "a fully answered journal has no unresolved calls"
        );
        assert!(
            bytes.len() > 400_000,
            "the fixture is {} bytes",
            bytes.len()
        );
    }

    /// A member view reports a call the journal dispatched and never answered by
    /// whether the member is still inside it: running while it works, interrupted
    /// once it is not, and never in the resume classifier's words. The resume
    /// classifier itself keeps reporting the same journal as indeterminate.
    #[test]
    fn a_member_view_shows_an_unanswered_call_as_running_or_interrupted() {
        use dx_core::tool::ToolStatus;

        let assistant = child_record(
            "message",
            r#"{"message":{"role":"assistant","content":[{"kind":"tool_call","id":"c","name":"write_file","arguments":{"path":"a"}}]}}"#,
        );
        let dispatch = child_record(
            "dispatch",
            r#"{"call":{"id":"c","name":"write_file","arguments":{"path":"a"}}}"#,
        );
        let result = child_record(
            "tool_result",
            r#"{"result":{"call_id":"c","name":"write_file","status":"ok","content":"done","truncated":false}}"#,
        );
        let unanswered = [assistant.clone(), dispatch.clone()].join("\n");

        let calls = |conversation: &dx_core::message::Conversation| {
            conversation
                .messages()
                .iter()
                .flat_map(dx_core::Message::results)
                .cloned()
                .collect::<Vec<_>>()
        };

        let (working, _, _) =
            super::replay_child_journal_for_view(unanswered.as_bytes(), true).unwrap();
        assert!(
            calls(&working).is_empty(),
            "a working member's unanswered call is running, not an outcome: {:?}",
            calls(&working)
        );

        let (stopped, _, _) =
            super::replay_child_journal_for_view(unanswered.as_bytes(), false).unwrap();
        let results = calls(&stopped);
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].status, ToolStatus::Indeterminate);
        assert!(
            results[0].content.contains("interrupted"),
            "the row says what happened without journal jargon: {}",
            results[0].content
        );

        // An answered call keeps its result in a view.
        let answered = [assistant, dispatch, result].join("\n");
        let (view, _, _) = super::replay_child_journal_for_view(answered.as_bytes(), true).unwrap();
        let results = calls(&view);
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].status, ToolStatus::Ok);
        assert_eq!(results[0].content, "done");

        // Resume is untouched: the same unanswered journal stays indeterminate.
        let resumed = super::replay_child_resume(unanswered.as_bytes()).unwrap();
        let results = calls(&resumed.conversation);
        assert_eq!(results.len(), 1, "{results:?}");
        assert_eq!(results[0].status, ToolStatus::Indeterminate);
        assert!(
            results[0].content.contains("no unambiguous result"),
            "{}",
            results[0].content
        );
    }

    #[test]
    fn root_replay_keeps_reasoning_for_every_message_in_order() {
        let reasoning = |at: u64, text: &str| {
            format!(r#"{{"v":1,"at":{at},"kind":"reasoning","text":"{text}"}}"#)
        };
        let body = [
            line(HEADER),
            line(USER),
            line(&reasoning(3, "first thought")),
            line(
                r#"{"v":1,"at":4,"kind":"message","message":{"role":"assistant","content":[{"kind":"text","text":"first answer"}]}}"#,
            ),
            line(&reasoning(5, "second thought")),
            line(
                r#"{"v":1,"at":6,"kind":"message","message":{"role":"assistant","content":[{"kind":"text","text":"second answer"}]}}"#,
            ),
            line(&reasoning(7, "trailing thought")),
        ]
        .concat();

        let loaded = load_from_bytes(body.as_bytes(), None).expect("a journal with reasoning");

        assert_eq!(loaded.conversation.messages().len(), 3);
        assert_eq!(
            loaded.reasoning_history,
            vec![
                dx_core::event::HistoryReasoning {
                    before_message: 1,
                    text: "first thought".to_owned(),
                    occurrence: dx_core::event::OccurrenceId::new(
                        0,
                        dx_core::event::HistoryRole::Reasoning,
                        1
                    ),
                },
                dx_core::event::HistoryReasoning {
                    before_message: 2,
                    text: "second thought".to_owned(),
                    occurrence: dx_core::event::OccurrenceId::new(
                        0,
                        dx_core::event::HistoryRole::Reasoning,
                        2
                    ),
                },
                dx_core::event::HistoryReasoning {
                    before_message: 3,
                    text: "trailing thought".to_owned(),
                    occurrence: dx_core::event::OccurrenceId::new(
                        0,
                        dx_core::event::HistoryRole::Reasoning,
                        3
                    ),
                },
            ]
        );
        assert!(
            loaded
                .conversation
                .messages()
                .iter()
                .all(|message| !message.text().contains("thought")),
            "reasoning must never enter the replayed conversation"
        );
    }

    #[test]
    fn child_replay_keeps_reasoning_for_every_message_in_order() {
        let bytes = [
            child_record(
                "message",
                r#"{"message":{"role":"user","content":[{"kind":"text","text":"hi"}]}}"#,
            ),
            child_record("reasoning", r#"{"text":"first thought"}"#),
            child_record(
                "message",
                r#"{"message":{"role":"assistant","content":[{"kind":"text","text":"first answer"}]}}"#,
            ),
            child_record("reasoning", r#"{"text":"second thought"}"#),
            child_record(
                "message",
                r#"{"message":{"role":"assistant","content":[{"kind":"text","text":"second answer"}]}}"#,
            ),
            child_record("reasoning", r#"{"text":"trailing thought"}"#),
        ]
        .join("\n");

        let (conversation, _audit, reasoning) =
            super::replay_child_journal_for_view(bytes.as_bytes(), false)
                .expect("a child journal with reasoning replays");

        assert_eq!(conversation.messages().len(), 3);
        assert_eq!(
            reasoning,
            vec![
                dx_core::event::HistoryReasoning {
                    before_message: 1,
                    text: "first thought".to_owned(),
                    occurrence: dx_core::event::OccurrenceId::new(
                        0,
                        dx_core::event::HistoryRole::Reasoning,
                        1
                    ),
                },
                dx_core::event::HistoryReasoning {
                    before_message: 2,
                    text: "second thought".to_owned(),
                    occurrence: dx_core::event::OccurrenceId::new(
                        0,
                        dx_core::event::HistoryRole::Reasoning,
                        2
                    ),
                },
                dx_core::event::HistoryReasoning {
                    before_message: 3,
                    text: "trailing thought".to_owned(),
                    occurrence: dx_core::event::OccurrenceId::new(
                        0,
                        dx_core::event::HistoryRole::Reasoning,
                        3
                    ),
                },
            ]
        );
        assert!(
            conversation
                .messages()
                .iter()
                .all(|message| !message.text().contains("thought")),
            "reasoning must never enter the child conversation"
        );
    }

    #[test]
    fn a_malformed_reasoning_block_ordinal_saturates_instead_of_overflowing() {
        let with_block = |at: u64, text: &str, block: Option<u64>| {
            let mut value = serde_json::json!({
                "v": 1,
                "at": at,
                "kind": "reasoning",
                "text": text,
            });
            if let Some(block) = block {
                value["block"] = serde_json::json!(block);
            }
            value.to_string()
        };
        let body = journal(&[
            HEADER.to_owned(),
            user_json(2, "hi"),
            with_block(3, "first thought", Some(u64::MAX)),
            with_block(4, "second thought", None),
            assistant_json(5, "", "answer"),
        ]);

        let loaded = load_from_bytes(body.as_bytes(), None)
            .expect("a malformed block ordinal must not abort session load");
        assert_eq!(loaded.reasoning_history.len(), 2);
        assert_eq!(loaded.reasoning_history[0].text, "first thought");
        assert_eq!(loaded.reasoning_history[0].occurrence.ordinal, u64::MAX);
        assert_eq!(loaded.reasoning_history[1].text, "second thought");
        assert_eq!(
            loaded.reasoning_history[1].occurrence.ordinal,
            u64::MAX,
            "a legacy record after a max stored block saturates instead of wrapping to zero"
        );

        let child = [
            child_record(
                "message",
                r#"{"message":{"role":"user","content":[{"kind":"text","text":"hi"}]}}"#,
            ),
            child_record(
                "reasoning",
                &serde_json::json!({ "text": "first thought", "block": u64::MAX }).to_string(),
            ),
            child_record("reasoning", r#"{"text":"second thought"}"#),
            child_record(
                "message",
                r#"{"message":{"role":"assistant","content":[{"kind":"text","text":"answer"}]}}"#,
            ),
        ]
        .join("\n");
        let (_conversation, _audit, reasoning) =
            super::replay_child_journal_for_view(child.as_bytes(), false)
                .expect("a malformed child block ordinal must not abort replay");
        assert_eq!(reasoning.len(), 2);
        assert_eq!(reasoning[1].occurrence.ordinal, u64::MAX);
    }

    #[test]
    fn journal_roundtrip_preserves_reasoning_trace_anchors() {
        let quoted_space = "\" \"";
        let body = journal(&[
            HEADER.to_owned(),
            user_json(2, "hi"),
            reasoning_json(3, quoted_space),
            assistant_json(4, "", "first answer"),
            reasoning_json(5, quoted_space),
            assistant_json(6, "", "second answer"),
        ]);

        let loaded = load_from_bytes(body.as_bytes(), None)
            .expect("a journal with literal quoted reasoning");

        assert_eq!(
            loaded.reasoning_history,
            vec![
                dx_core::event::HistoryReasoning {
                    before_message: 1,
                    text: quoted_space.to_owned(),
                    occurrence: dx_core::event::OccurrenceId::new(
                        0,
                        dx_core::event::HistoryRole::Reasoning,
                        1
                    ),
                },
                dx_core::event::HistoryReasoning {
                    before_message: 2,
                    text: quoted_space.to_owned(),
                    occurrence: dx_core::event::OccurrenceId::new(
                        0,
                        dx_core::event::HistoryRole::Reasoning,
                        2
                    ),
                },
            ],
            "equal literal thoughts must keep their message anchors"
        );
        assert_eq!(loaded.conversation.messages().len(), 3);
        assert!(
            loaded
                .conversation
                .messages()
                .iter()
                .all(|message| !message.text().contains('"')),
            "quoted reasoning entered the restored conversation"
        );

        let bytes = [
            child_record(
                "message",
                r#"{"message":{"role":"user","content":[{"kind":"text","text":"hi"}]}}"#,
            ),
            child_record(
                "reasoning",
                &serde_json::json!({ "text": quoted_space }).to_string(),
            ),
            child_record(
                "message",
                r#"{"message":{"role":"assistant","content":[{"kind":"text","text":"first answer"}]}}"#,
            ),
            child_record(
                "reasoning",
                &serde_json::json!({ "text": quoted_space }).to_string(),
            ),
            child_record(
                "message",
                r#"{"message":{"role":"assistant","content":[{"kind":"text","text":"second answer"}]}}"#,
            ),
        ]
        .join("\n");

        let (conversation, _audit, reasoning) =
            super::replay_child_journal_for_view(bytes.as_bytes(), false)
                .expect("a child journal with literal quoted reasoning replays");

        assert_eq!(
            reasoning,
            vec![
                dx_core::event::HistoryReasoning {
                    before_message: 1,
                    text: quoted_space.to_owned(),
                    occurrence: dx_core::event::OccurrenceId::new(
                        0,
                        dx_core::event::HistoryRole::Reasoning,
                        1
                    ),
                },
                dx_core::event::HistoryReasoning {
                    before_message: 2,
                    text: quoted_space.to_owned(),
                    occurrence: dx_core::event::OccurrenceId::new(
                        0,
                        dx_core::event::HistoryRole::Reasoning,
                        2
                    ),
                },
            ]
        );
        assert_eq!(conversation.messages().len(), 3);
    }

    /// A compaction record is not conversation: a member's transcript view still
    /// shows every message the journal holds, and the resume alone turns the
    /// record into the projection the next request is built from.
    #[test]
    fn a_child_compaction_leaves_the_member_view_and_the_history_whole() {
        let bytes = [
            child_record(
                "message",
                r#"{"message":{"role":"user","content":[{"kind":"text","text":"first"}]}}"#,
            ),
            child_record(
                "message",
                r#"{"message":{"role":"assistant","content":[{"kind":"text","text":"second"}]}}"#,
            ),
            child_record(
                "compaction",
                r#"{"summary":"the first is summarized","covered_messages":1,"model":"vendor/model","chunks":1}"#,
            ),
        ]
        .join("\n");

        let (view, _audit, _reasoning) =
            super::replay_child_journal_for_view(bytes.as_bytes(), false)
                .expect("a compaction record does not break the view");

        assert_eq!(view.messages().len(), 2, "the view shows every message");

        let resume = super::replay_child_resume(bytes.as_bytes()).expect("the resume replays");

        assert_eq!(resume.conversation.messages().len(), 2);
        assert_eq!(
            resume
                .projection
                .expect("the summary restores")
                .covered_messages,
            1
        );
    }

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
        // A journal written when posts were addressed still says who they woke:
        // `to` is the mention list, so the board's delivery is unchanged.
        assert_eq!(
            swarm.board().posts()[1].to,
            vec!["coordinator".to_owned()],
            "an old record's recipients are its mentions"
        );
        assert_eq!(
            swarm
                .board()
                .unread_for("coordinator", &["coordinator"])
                .iter()
                .map(|post| post.id)
                .collect::<Vec<_>>(),
            vec![2],
            "the restored mention list still wakes the reader it names"
        );
        assert_eq!(loaded.conversation.messages().len(), 0);
    }

    /// Two requests that finish together record their spend totals in whatever
    /// order the journal writer sees them, so a replay must not let the smaller
    /// total win: that would resume the swarm with headroom it already spent.
    #[test]
    fn out_of_order_spend_records_leave_the_larger_total() {
        let larger = r#"{"v":1,"at":15,"kind":"swarm_spend","name":"auth-fix","spent_usd":"1.50"}"#;
        let smaller =
            r#"{"v":1,"at":16,"kind":"swarm_spend","name":"auth-fix","spent_usd":"1.00"}"#;
        let body = [
            line(HEADER),
            line(SWARM_STARTED),
            line(larger),
            line(smaller),
        ]
        .concat();

        let loaded = load_from_bytes(body.as_bytes(), None).expect("an accepted journal");
        let swarm = loaded.swarm.expect("the swarm replays");

        assert_eq!(
            swarm.spent(),
            Decimal::parse("1.5").expect("a spend"),
            "the record written second was the smaller total"
        );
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

    /// One member's roster record, serialized by the writer that produces it so
    /// a new field on the request cannot make this fixture lie.
    fn member_added(id: &str, name: Option<&str>) -> String {
        let request = dx_core::subagent::SpawnRequest {
            id: dx_core::subagent::AgentId::new(id),
            name: name.map(str::to_owned),
            group: None,
            swarm: None,
            brief: None,
            role: "general".to_owned(),
            prompt: "count the files".to_owned(),
            system_prompt: None,
            isolation: dx_core::subagent::Isolation::Shared,
            tools: None,
            profile: child_profile("vendor/model", None),
            mode: dx_core::policy::Mode::Coding,
            session_id: "s1".to_owned(),
            worktree: None,
        };
        let record = crate::session::JournalRecord::MemberAdded {
            request: Box::new(request),
        };

        line(&envelope(record))
    }

    /// A member profile in the shape the roster records carry.
    fn child_profile(model: &str, route: Option<&str>) -> dx_core::subagent::ChildProfile {
        dx_core::subagent::ChildProfile {
            route: route.map(str::to_owned),
            model: model.to_owned(),
            context_limit: 128_000,
            max_output_tokens: Some(8_192),
            supports_images: None,
            supports_reasoning: None,
            supports_parallel_tool_calls: None,
            reasoning_effort: dx_core::provider::ReasoningEffort::Default,
            reasoning_profile: dx_core::provider::ReasoningProfile::unknown(),
        }
    }

    fn envelope(record: crate::session::JournalRecord) -> String {
        let mut value = serde_json::to_value(&record).expect("a journal record");

        value["v"] = serde_json::json!(1);
        value["at"] = serde_json::json!(2);

        value.to_string()
    }

    fn member_state(id: &str, status: dx_core::subagent::ChildStatus) -> String {
        line(&envelope(crate::session::JournalRecord::MemberState {
            agent: id.to_owned(),
            status,
        }))
    }

    fn member_model(id: &str, model: &str, route: Option<&str>) -> String {
        line(&envelope(crate::session::JournalRecord::MemberModel {
            agent: id.to_owned(),
            profile: child_profile(model, route),
        }))
    }

    fn agent_finished(id: &str, status: &str, summary: &str) -> String {
        line(&envelope(crate::session::JournalRecord::AgentFinished {
            agent: id.to_owned(),
            status: status.to_owned(),
            steps: 3,
            elapsed_ms: 40,
            worktree: None,
            summary: summary.to_owned(),
        }))
    }

    fn member_removed(id: &str) -> String {
        line(&envelope(crate::session::JournalRecord::MemberRemoved {
            agent: id.to_owned(),
        }))
    }

    #[test]
    fn a_resume_restores_the_member_roster_from_its_records() {
        let body = format!(
            "{}{}{}{}{}{}{}{}",
            line(HEADER),
            member_added("a1", Some("worker-1")),
            member_state("a1", ChildStatus::Working),
            agent_finished("a1", "sleeping", "three files"),
            member_state("a1", ChildStatus::Sleeping),
            member_added("a2", None),
            member_state("a2", ChildStatus::Working),
            member_removed("a2"),
        );

        let loaded = load_from_bytes(body.as_bytes(), None).expect("a swarm journal");

        assert_eq!(loaded.members.len(), 2, "{:?}", loaded.members);

        let first = &loaded.members[0];

        assert_eq!(first.request.id.as_str(), "a1");
        assert_eq!(first.request.name.as_deref(), Some("worker-1"));
        assert_eq!(first.status, ChildStatus::Sleeping);
        assert_eq!(first.turns, 1, "one AgentFinished is one turn");
        assert_eq!(
            first.report.as_ref().map(|report| report.summary.as_str()),
            Some("three files"),
            "the last report survives a resume"
        );

        let second = &loaded.members[1];

        assert_eq!(second.request.id.as_str(), "a2");
        assert_eq!(second.status, ChildStatus::Removed);
        assert_eq!(second.turns, 0);
    }

    /// A roster record written before spawns stopped carrying a task id still
    /// restores: the removed `task` field is ignored, not a corrupt line.
    #[test]
    fn an_old_member_added_record_with_a_task_still_restores() {
        let record: serde_json::Value =
            serde_json::from_str(member_added("a1", Some("worker-1")).trim())
                .expect("a serialized member record");
        let mut old = record;

        old["request"]["task"] = serde_json::json!("t1");

        let body = format!("{}{}{}", line(HEADER), line(&old.to_string()), line(USER));
        let loaded = load_from_bytes(body.as_bytes(), None).expect("an old-shape journal");

        assert_eq!(loaded.members.len(), 1, "{:?}", loaded.members);
        assert_eq!(loaded.members[0].request.id.as_str(), "a1");
        assert_eq!(loaded.members[0].request.name.as_deref(), Some("worker-1"));
    }

    #[test]
    fn a_member_that_was_working_becomes_paused_and_is_never_replayed() {
        let body = format!(
            "{}{}{}",
            line(HEADER),
            member_added("a1", None),
            member_state("a1", ChildStatus::Working),
        );

        let loaded = load_from_bytes(body.as_bytes(), None).expect("a crash journal");

        assert_eq!(
            loaded.members[0].status,
            ChildStatus::Paused,
            "a turn that died with the process is interrupted, not resumed"
        );
        assert_eq!(loaded.members[0].turns, 0);
    }

    #[test]
    fn a_turn_that_ended_before_its_state_record_still_restores_its_status() {
        // The runtime writes the report first and the state record second. A
        // process that died between them must restore the member where its turn
        // ended, not call the finished turn interrupted.
        let body = format!(
            "{}{}{}{}",
            line(HEADER),
            member_added("a1", None),
            member_state("a1", ChildStatus::Working),
            agent_finished("a1", "sleeping", "three files"),
        );

        let loaded = load_from_bytes(body.as_bytes(), None).expect("a crash journal");

        assert_eq!(loaded.members[0].status, ChildStatus::Sleeping);
        assert_eq!(
            loaded.members[0]
                .report
                .as_ref()
                .map(|report| report.status),
            Some(ChildStatus::Sleeping),
            "the report and the state a resume restores agree"
        );
    }

    #[test]
    fn a_removed_member_stays_removed_whatever_its_last_report_says() {
        let body = format!(
            "{}{}{}{}{}",
            line(HEADER),
            member_added("a1", None),
            member_removed("a1"),
            agent_finished("a1", "paused", "interrupted"),
            member_state("a1", ChildStatus::Paused),
        );

        let loaded = load_from_bytes(body.as_bytes(), None).expect("a removal journal");

        assert_eq!(loaded.members[0].status, ChildStatus::Removed);
        assert_eq!(
            loaded.members[0].turns, 1,
            "the late report is still a turn"
        );
    }

    #[test]
    fn a_model_change_is_restored_with_the_member() {
        let body = format!(
            "{}{}{}{}",
            line(HEADER),
            member_added("a1", None),
            member_state("a1", ChildStatus::Sleeping),
            member_model("a1", "vendor/other", Some("opencode-go")),
        );

        let loaded = load_from_bytes(body.as_bytes(), None).expect("a model change journal");
        let profile = &loaded.members[0].request.profile;

        assert_eq!(profile.model, "vendor/other");
        assert_eq!(
            profile.route.as_deref(),
            Some("opencode-go"),
            "a resume keeps the route the model change pinned"
        );
        assert_eq!(loaded.members[0].status, ChildStatus::Sleeping);
    }

    #[test]
    fn a_journal_without_member_records_restores_no_roster() {
        let body = format!("{}{}", line(HEADER), line(USER));

        let loaded = load_from_bytes(body.as_bytes(), None).expect("an old journal");

        assert!(loaded.members.is_empty());
    }

    #[test]
    fn a_torn_child_tail_never_replays_evidence() {
        use dx_core::tool::ToolStatus;

        let assistant = child_record(
            "message",
            r#"{"message":{"role":"assistant","content":[{"kind":"tool_call","id":"c","name":"write_file","arguments":{"path":"a"}}]}}"#,
        );
        let dispatch = child_record(
            "dispatch",
            r#"{"call":{"id":"c","name":"write_file","arguments":{"path":"a"}}}"#,
        );
        let result = child_record(
            "tool_result",
            r#"{"result":{"call_id":"c","name":"write_file","status":"ok","content":"done","truncated":false}}"#,
        );

        let statuses = |bytes: &[u8]| {
            let resumed = super::replay_child_resume(bytes).expect("replay");
            resumed
                .conversation
                .messages()
                .iter()
                .flat_map(dx_core::Message::results)
                .map(|result| result.status)
                .collect::<Vec<_>>()
        };

        // A torn result leaves the durable dispatch intent as the only evidence.
        let torn_result = format!(
            "{}\n{}\n{}",
            assistant,
            dispatch,
            &result[..result.len() / 2]
        );
        assert_eq!(
            statuses(torn_result.as_bytes()),
            [ToolStatus::Indeterminate]
        );

        // A torn dispatch means the intent was never durable, so nothing ran.
        let torn_dispatch = format!("{}\n{}", assistant, &dispatch[..dispatch.len() / 2]);
        assert_eq!(
            statuses(torn_dispatch.as_bytes()),
            [ToolStatus::NotExecuted]
        );
    }

    #[test]
    fn only_malformed_bytes_are_classified_as_a_torn_child_tail() {
        use super::{ChildTailRepair, child_tail_repair};

        let complete = child_record(
            "message",
            r#"{"message":{"role":"user","content":[{"kind":"text","text":"hi"}]}}"#,
        );

        assert_eq!(child_tail_repair(&[]), ChildTailRepair::Clean);
        assert_eq!(child_tail_repair(b"{}\n"), ChildTailRepair::Clean);
        assert_eq!(
            child_tail_repair(complete.as_bytes()),
            ChildTailRepair::Terminate
        );
        assert_eq!(
            child_tail_repair(&complete.as_bytes()[..complete.len() / 2]),
            ChildTailRepair::Truncate(0)
        );

        let future = complete.replace(r#""v":1"#, r#""v":9"#);
        assert_eq!(
            child_tail_repair(future.as_bytes()),
            ChildTailRepair::Clean,
            "a complete record from another version is reported, not silently cut"
        );
    }

    fn user_json(at: u64, text: &str) -> String {
        serde_json::json!({
            "v": 1,
            "at": at,
            "kind": "message",
            "message": {
                "role": "user",
                "content": [{ "kind": "text", "text": text }],
            }
        })
        .to_string()
    }

    fn assistant_json(at: u64, id: &str, text: &str) -> String {
        let mut content = vec![serde_json::json!({ "kind": "text", "text": text })];

        if !id.is_empty() {
            content.push(serde_json::json!({
                "kind": "tool_call",
                "id": id,
                "name": "codemode",
                "arguments": { "code": "return 1" }
            }));
        }

        serde_json::json!({
            "v": 1,
            "at": at,
            "kind": "message",
            "message": { "role": "assistant", "content": content },
        })
        .to_string()
    }

    fn reasoning_json(at: u64, text: &str) -> String {
        serde_json::json!({
            "v": 1,
            "at": at,
            "kind": "reasoning",
            "text": text,
        })
        .to_string()
    }

    fn rewind_json(
        user_index: usize,
        keep_messages: usize,
        keep_conversation: usize,
        prompt: &str,
    ) -> String {
        serde_json::json!({
            "v": 1,
            "at": 30,
            "kind": "rewind",
            "user_index": user_index,
            "keep_messages": keep_messages,
            "keep_conversation": keep_conversation,
            "prompt": prompt,
        })
        .to_string()
    }

    fn journal(records: &[String]) -> String {
        records.iter().map(|record| line(record)).collect()
    }

    #[test]
    fn a_rewind_drops_the_selected_prompt_and_everything_after_it() {
        let body = journal(&[
            HEADER.to_owned(),
            user_json(2, "first"),
            assistant_json(3, "", "one"),
            user_json(4, "second"),
            assistant_json(5, "", "two"),
            rewind_json(1, 2, 2, "second"),
        ]);

        let loaded = load_from_bytes(body.as_bytes(), None).expect("a rewound journal");
        let texts = loaded
            .conversation
            .messages()
            .iter()
            .map(dx_core::Message::text)
            .collect::<Vec<_>>();

        assert_eq!(texts, vec!["first", "one"]);
    }

    #[test]
    fn several_rewinds_apply_in_order_and_after_new_turns() {
        let body = journal(&[
            HEADER.to_owned(),
            user_json(2, "first"),
            assistant_json(3, "", "one"),
            user_json(4, "second"),
            assistant_json(5, "", "two"),
            user_json(6, "third"),
            assistant_json(7, "", "three"),
            rewind_json(2, 4, 4, "third"),
            user_json(8, "fourth"),
            assistant_json(9, "", "four"),
            rewind_json(1, 2, 2, "second"),
        ]);

        let loaded = load_from_bytes(body.as_bytes(), None).expect("two rewinds");
        let texts = loaded
            .conversation
            .messages()
            .iter()
            .map(dx_core::Message::text)
            .collect::<Vec<_>>();

        assert_eq!(texts, vec!["first", "one"]);
    }

    #[test]
    fn a_rewind_clears_or_keeps_the_compaction_projection_by_coverage() {
        let compaction = |covered: usize| {
            serde_json::json!({
                "v": 1,
                "at": 3,
                "kind": "compaction",
                "summary": "summary",
                "covered_messages": covered,
                "model": "m",
                "chunks": 1,
            })
            .to_string()
        };
        let base = [
            HEADER.to_owned(),
            user_json(2, "first"),
            assistant_json(3, "", "one"),
            user_json(4, "second"),
            assistant_json(5, "", "two"),
        ];

        let mut clearing = base.to_vec();
        clearing.push(compaction(3));
        clearing.push(rewind_json(1, 2, 2, "second"));
        let loaded = load_from_bytes(journal(&clearing).as_bytes(), None).expect("cleared");

        assert!(loaded.projection.is_none());

        let mut keeping = base.to_vec();
        keeping.push(compaction(2));
        keeping.push(rewind_json(1, 2, 2, "second"));
        let loaded = load_from_bytes(journal(&keeping).as_bytes(), None).expect("kept");

        assert_eq!(
            loaded
                .projection
                .map(|projection| projection.covered_messages),
            Some(2)
        );
    }

    #[test]
    fn a_rewind_drops_reasoning_of_dropped_messages_and_keeps_retained_reasoning() {
        let body = journal(&[
            HEADER.to_owned(),
            user_json(2, "first"),
            reasoning_json(3, "kept thought"),
            assistant_json(4, "", "one"),
            user_json(5, "second"),
            reasoning_json(6, "dropped thought"),
            assistant_json(7, "", "two"),
            reasoning_json(8, "trailing thought"),
            rewind_json(1, 2, 2, "second"),
        ]);

        let loaded = load_from_bytes(body.as_bytes(), None).expect("rewound reasoning");

        assert_eq!(
            loaded.reasoning_history,
            vec![dx_core::event::HistoryReasoning {
                before_message: 1,
                text: "kept thought".to_owned(),
                occurrence: dx_core::event::OccurrenceId::new(
                    0,
                    dx_core::event::HistoryRole::Reasoning,
                    1
                ),
            }]
        );
        assert_eq!(loaded.conversation.messages().len(), 2);
    }

    #[test]
    fn a_rewind_prunes_nested_audit_of_dropped_calls_and_keeps_retained_ones() {
        let dispatch = |parent: Option<&str>, id: &str| {
            let mut value = serde_json::json!({
                "v": 1,
                "at": 6,
                "kind": "dispatch",
                "call": {
                    "id": id,
                    "name": if parent.is_some() { "read_file" } else { "codemode" },
                    "arguments": { "path": "a" }
                }
            });

            if let Some(parent) = parent {
                value["parent_call_id"] = serde_json::json!(parent);
            }

            value.to_string()
        };
        let result = |parent: &str, id: &str| {
            serde_json::json!({
                "v": 1,
                "at": 7,
                "kind": "tool_result",
                "parent_call_id": parent,
                "result": {
                    "call_id": id,
                    "name": "read_file",
                    "status": "ok",
                    "content": "ok",
                    "truncated": false
                }
            })
            .to_string()
        };
        let body = journal(&[
            HEADER.to_owned(),
            user_json(2, "first"),
            assistant_json(3, "outer-one", "one"),
            dispatch(None, "outer-one"),
            dispatch(Some("outer-one"), "nested-kept"),
            result("outer-one", "nested-kept"),
            user_json(4, "second"),
            assistant_json(5, "outer-two", "two"),
            dispatch(None, "outer-two"),
            dispatch(Some("outer-two"), "nested-dropped"),
            result("outer-two", "nested-dropped"),
            rewind_json(1, 2, 3, "second"),
        ]);

        let loaded = load_from_bytes(body.as_bytes(), None).expect("rewound audit");
        let audit_ids = loaded
            .nested_audit
            .iter()
            .map(|call| call.call.id.as_str().to_owned())
            .collect::<Vec<_>>();

        assert_eq!(audit_ids, vec!["nested-kept"]);
        assert_eq!(loaded.conversation.messages().len(), 3);

        let at_turn = |record: String, turn: u64| {
            let mut value: serde_json::Value = serde_json::from_str(&record).unwrap();
            value["turn"] = serde_json::json!(turn);
            value.to_string()
        };
        let reused = journal(&[
            HEADER.to_owned(),
            at_turn(user_json(2, "first"), 1),
            at_turn(assistant_json(3, "shared", "one"), 1),
            at_turn(dispatch(None, "shared"), 1),
            at_turn(dispatch(Some("shared"), "nested-one"), 1),
            at_turn(result("shared", "nested-one"), 1),
            at_turn(user_json(4, "second"), 2),
            at_turn(assistant_json(5, "shared", "two"), 2),
            at_turn(dispatch(None, "shared"), 2),
            at_turn(dispatch(Some("shared"), "nested-two"), 2),
            at_turn(result("shared", "nested-two"), 2),
            rewind_json(1, 2, 3, "second"),
        ]);

        let loaded = load_from_bytes(reused.as_bytes(), None).expect("reused ids rewound");
        let audit_ids = loaded
            .nested_audit
            .iter()
            .map(|call| call.call.id.as_str().to_owned())
            .collect::<Vec<_>>();

        assert_eq!(
            audit_ids,
            vec!["nested-one"],
            "a reused parent id in a dropped turn must not retain its nested audit"
        );
        assert_eq!(loaded.nested_audit[0].turn, 1);
        assert_eq!(loaded.nested_audit[0].parent_occurrence, 1);
        assert_eq!(loaded.nested_audit[0].parent_call_id.as_str(), "shared");
    }

    #[test]
    fn a_rewind_record_that_disagrees_with_the_journal_is_refused() {
        let base = [
            HEADER.to_owned(),
            user_json(2, "first"),
            assistant_json(3, "", "one"),
            user_json(4, "second"),
            assistant_json(5, "", "two"),
        ];
        let cases = [
            ("ordinal out of range", rewind_json(4, 2, 2, "second")),
            ("keep_messages mismatch", rewind_json(1, 1, 2, "second")),
            ("prompt mismatch", rewind_json(1, 2, 2, "other")),
            ("keep_conversation mismatch", rewind_json(1, 2, 3, "second")),
        ];

        for (name, record) in cases {
            let mut records = base.to_vec();

            records.push(record);

            let error = load_from_bytes(journal(&records).as_bytes(), None).expect_err(name);

            assert!(
                matches!(error, SessionError::Corrupt { .. }),
                "{name}: {error}"
            );
        }
    }
}
