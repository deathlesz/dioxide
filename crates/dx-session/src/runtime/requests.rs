//! Neutral requests and replies exchanged across the session runtime boundary.
//!
//! These types carry domain data and identities only. Terminal wording,
//! rendering, panel generations, and other frontend-only state stay in the
//! frontend adapter until the session runtime moves into its own crate.

use std::collections::{HashMap, VecDeque};

use dx_core::event::{
    AgentEvent, HistoryEntry, HistoryIdentity, HistoryReasoning, HistoryRole, OccurrenceId,
    ScopedCallId, SnapshotBoundary, UsageKind,
};
use dx_core::journal::UsageRecord;
use dx_core::metrics::UsageScope;

/// One image the composer wants the session to accept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentInput {
    Path(std::path::PathBuf),
    Bytes {
        bytes: Vec<u8>,
        media_type: Option<String>,
    },
}

/// A process's collected output for its detail panel.
///
/// The epoch is stamped where the reply is produced, so a delayed answer from
/// a session the frontend has left can be rejected at consumption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessDetail {
    pub epoch: u64,
    pub id: String,
    pub text: String,
}

/// One managed process's bounded output returned by an internal output
/// request, not by the terminal detail view (`ProcessDetail`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutput {
    pub process_id: String,
    pub chunk: String,
    pub truncated: bool,
}

/// Runtime context that binds a member history reply to its open request and
/// identifies the journal records it actually covered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemberHistoryContext {
    pub epoch: u64,
    pub open_generation: u64,
    pub boundary: SnapshotBoundary,
    /// Safe root reason for a history request that failed before a journal
    /// read; carried on the accepted control so stale errors stay in their view.
    pub root_reason: Option<String>,
}

/// One member's conversation rebuilt from its own journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberHistory {
    pub session_id: String,
    pub agent: String,
    pub entries: Vec<HistoryEntry>,
    pub usage: Vec<UsageRecord>,
    pub context: MemberHistoryContext,
}

/// One offline usage snapshot read, with the scope it was actually read for.
#[derive(Debug, Clone, PartialEq)]
pub struct UsageSnapshotReply {
    pub scope: UsageScope,
    pub result: Result<Box<dx_core::metrics::UsageSnapshotV1>, String>,
}

/// One update from a `/btw` side request.
///
/// Deliberately not an [`dx_core::event::AgentEvent`]: a side answer is session
/// UI state, never a message, and must not reach the journal or a headless
/// renderer. `Delta` carries the whole answer so far, so a latest-value
/// subscription never truncates the panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SideAnswerUpdate {
    Delta { id: u64, answer: String },
    Finished { id: u64, answer: String },
    Failed { id: u64, message: String },
}

impl SideAnswerUpdate {
    pub fn id(&self) -> u64 {
        match self {
            Self::Delta { id, .. } | Self::Finished { id, .. } | Self::Failed { id, .. } => *id,
        }
    }
}

/// One row of the saved-session list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub id: String,
    pub title: String,
    /// Unix seconds of the newest message in the session.
    pub last_message_at: u64,
    /// File name of the project root, or its full path when it has none.
    pub project: String,
    /// Whether the session belongs to the current project root.
    pub resumable: bool,
}

/// One discovered skill, as a frontend lists or activates it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    /// `project`, `user`, `system`, or `extra`.
    pub source: String,
    /// Resolved commit when dx installed the skill.
    pub commit: Option<String>,
    /// Whether the skill body has a `$ARGUMENTS` placeholder for a value.
    pub accepts_value: bool,
}

/// One target's skill catalog reply, scoped to the request generation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillCatalogSnapshot {
    /// The agent id whose catalog was requested; `None` is the root session.
    pub target: Option<String>,
    pub generation: u64,
    pub skills: Vec<SkillSummary>,
}

/// One model in the merged catalog, with the provider that serves it.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct CatalogModel {
    pub id: String,
    pub name: Option<String>,
    pub provider: Option<String>,
}

impl CatalogModel {
    pub fn new(id: impl Into<String>, provider: Option<String>) -> Self {
        Self {
            id: id.into(),
            name: None,
            provider,
        }
    }

    /// Attach the provider's friendly model name, ignoring blank values.
    pub fn with_name(mut self, name: Option<String>) -> Self {
        self.name = name
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty());
        self
    }

    /// The friendly model name, falling back to the id when none was supplied.
    pub fn display_name(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.id)
    }
}

/// One board post in a restored swarm view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmPost {
    pub id: u64,
    pub from: String,
    pub to: Vec<String>,
    pub text: String,
    pub at_ms: u64,
    pub done: bool,
}

/// The whole swarm as a restored session shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmView {
    pub name: String,
    pub phase: dx_core::swarm::SwarmPhase,
    pub budget_usd: String,
    pub spent_usd: String,
    pub posts: Vec<SwarmPost>,
    pub integration_branch: Option<String>,
}

/// Render the persisted conversation for a frontend that has no transcript yet.
pub(crate) fn history_entries_with_audit(
    conversation: &dx_core::message::Conversation,
    audit: Vec<dx_core::codemode::AuditCall>,
    reasoning: &[HistoryReasoning],
) -> Vec<HistoryEntry> {
    let mut by_scope = HashMap::<(u64, u64), Vec<_>>::new();
    let mut by_parent = HashMap::<_, Vec<_>>::new();
    for call in audit {
        if call.parent_occurrence > 0 {
            by_scope
                .entry((call.turn, call.parent_occurrence))
                .or_default()
                .push(call);
        } else {
            by_parent
                .entry(call.parent_call_id.as_str().to_owned())
                .or_default()
                .push(call);
        }
    }

    let mut entries = history_entries_with_reasoning(conversation, reasoning);
    for entry in &mut entries {
        if entry.tool.as_deref() != Some(dx_core::codemode::NAME) {
            continue;
        }
        if let Some(scope) = &entry.identity.call
            && let Some(children) = by_scope.remove(&(scope.turn, scope.occurrence))
        {
            entry.nested_audit = children;
            continue;
        }
        if let Some(id) = &entry.call_id
            && let Some(children) = by_parent.remove(id)
        {
            entry.nested_audit = children;
        }
    }

    entries
}

/// Project one member's conversation plus its optional terminal failure row.
///
/// The failure is display-only and is placed after the conversation entries
/// because a failed member is terminal; it never enters the model messages.
pub(crate) fn member_history_entries(
    conversation: &dx_core::message::Conversation,
    audit: Vec<dx_core::codemode::AuditCall>,
    reasoning: &[HistoryReasoning],
    failure: Option<&str>,
) -> Vec<HistoryEntry> {
    let mut entries = history_entries_with_audit(conversation, audit, reasoning);

    if let Some(message) = failure {
        entries.push(HistoryEntry::member_failure(message));
    }

    entries
}

#[cfg(test)]
pub(crate) fn history_entries(conversation: &dx_core::message::Conversation) -> Vec<HistoryEntry> {
    history_entries_with_reasoning(conversation, &[])
}

fn history_entries_with_reasoning(
    conversation: &dx_core::message::Conversation,
    reasoning: &[HistoryReasoning],
) -> Vec<HistoryEntry> {
    /// One result record waiting to occupy the dispatch slot it answers.
    struct PendingResult<'a> {
        message_index: usize,
        result: &'a dx_core::tool::ToolResult,
        consumed: bool,
    }

    let mut entries = Vec::new();
    let messages = conversation.messages();
    let mut reasoning_cursor = 0;
    let mut ordinals: HashMap<(u64, HistoryRole), u64> = HashMap::new();
    let mut next_ordinal = |turn: u64, role: HistoryRole| {
        let ordinal = ordinals.entry((turn, role)).or_insert(0);
        *ordinal += 1;

        OccurrenceId::new(turn, role, *ordinal)
    };

    let mut index = 0;
    while index < messages.len() {
        let turn = conversation.turn_at(index);
        emit_reasoning_entries(&mut entries, reasoning, &mut reasoning_cursor, index);
        let message = &messages[index];

        match message.role {
            dx_core::message::Role::User => {
                let text = message.text();

                if message.source() == Some(dx_core::message::MessageSource::Swarm) {
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Swarm,
                        text: HistoryRole::SWARM_STARTED.to_owned(),
                        images: Vec::new(),
                        tool: None,
                        arguments: None,
                        status: None,
                        truncated: false,
                        call_id: None,
                        running: false,
                        delivery_id: None,
                        identity: HistoryIdentity {
                            occurrence: next_ordinal(turn, HistoryRole::Swarm),
                            call: None,
                        },
                        facts: None,
                        skill: None,
                    });
                } else if dx_core::notice::is_notice(&text) {
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Info,
                        text,
                        images: Vec::new(),
                        tool: None,
                        arguments: None,
                        status: None,
                        truncated: false,
                        call_id: None,
                        running: false,
                        delivery_id: None,
                        identity: HistoryIdentity {
                            occurrence: next_ordinal(turn, HistoryRole::Info),
                            call: None,
                        },
                        facts: None,
                        skill: None,
                    });
                } else if let Some(invocation) = message.skill_invocation() {
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Skill,
                        text,
                        images: Vec::new(),
                        tool: None,
                        arguments: None,
                        status: None,
                        truncated: message.skill_truncated(),
                        call_id: None,
                        running: false,
                        delivery_id: None,
                        identity: HistoryIdentity {
                            occurrence: skill_invocation_occurrence(conversation, index),
                            call: None,
                        },
                        facts: None,
                        skill: Some(invocation.clone()),
                    });
                } else if message.source() == Some(dx_core::message::MessageSource::Delivered) {
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Message,
                        text,
                        images: Vec::new(),
                        tool: None,
                        arguments: None,
                        status: None,
                        truncated: false,
                        call_id: None,
                        running: false,
                        delivery_id: message.delivery_id().map(str::to_owned),
                        identity: HistoryIdentity {
                            occurrence: next_ordinal(turn, HistoryRole::Message),
                            call: None,
                        },
                        facts: None,
                        skill: None,
                    });
                } else if !text.trim().is_empty() || message.has_images() {
                    let images = message.images().cloned().collect::<Vec<_>>();
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::User,
                        text: if text.trim().is_empty() {
                            String::new()
                        } else {
                            text
                        },
                        images,
                        tool: None,
                        arguments: None,
                        status: None,
                        truncated: false,
                        call_id: None,
                        running: false,
                        delivery_id: None,
                        identity: HistoryIdentity {
                            occurrence: next_ordinal(turn, HistoryRole::User),
                            call: None,
                        },
                        facts: None,
                        skill: None,
                    });
                }
                index += 1;
            }
            dx_core::message::Role::Assistant => {
                let text = message.text();

                if !text.is_empty() {
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Assistant,
                        text,
                        images: Vec::new(),
                        tool: None,
                        arguments: None,
                        status: None,
                        truncated: false,
                        call_id: None,
                        running: false,
                        delivery_id: None,
                        identity: HistoryIdentity {
                            occurrence: next_ordinal(turn, HistoryRole::Assistant),
                            call: None,
                        },
                        facts: None,
                        skill: None,
                    });
                }

                // Results immediately following this assistant step belong to
                // its dispatch slots. Pairing stays inside the step, so a reused
                // call id in another turn or step cannot borrow this result.
                let mut following = index + 1;
                let mut step_results = Vec::<PendingResult<'_>>::new();
                let mut result_queues: HashMap<&str, VecDeque<usize>> = HashMap::new();
                while following < messages.len()
                    && messages[following].role == dx_core::message::Role::Tool
                {
                    for result in messages[following].results() {
                        let slot = step_results.len();
                        step_results.push(PendingResult {
                            message_index: following,
                            result,
                            consumed: false,
                        });
                        result_queues
                            .entry(result.call_id.as_str())
                            .or_default()
                            .push_back(slot);
                    }
                    following += 1;
                }

                let mut batch_arguments = HashMap::<&str, &serde_json::Value>::new();
                for call in message.tool_calls() {
                    batch_arguments.insert(call.id.as_str(), &call.arguments);
                    let occurrence = next_ordinal(turn, HistoryRole::Tool);
                    let scoped =
                        ScopedCallId::top_level(turn, call.id.as_str(), occurrence.ordinal);
                    let matching = result_queues
                        .get_mut(call.id.as_str())
                        .and_then(VecDeque::pop_front);
                    let identity = HistoryIdentity {
                        occurrence,
                        call: Some(scoped),
                    };

                    if let Some(slot) = matching {
                        step_results[slot].consumed = true;
                        let result = step_results[slot].result;
                        entries.push(HistoryEntry {
                            nested_audit: Vec::new(),
                            role: HistoryRole::Tool,
                            text: result.content.clone(),
                            images: result.images.clone(),
                            tool: Some(result.name.clone()),
                            arguments: Some(call.arguments.clone()),
                            status: Some(result.status),
                            truncated: result.truncated,
                            call_id: Some(call.id.as_str().to_owned()),
                            running: false,
                            delivery_id: None,
                            identity,
                            facts: result.facts.clone(),
                            skill: None,
                        });
                    } else {
                        entries.push(HistoryEntry {
                            nested_audit: Vec::new(),
                            role: HistoryRole::Tool,
                            text: String::new(),
                            images: Vec::new(),
                            tool: Some(call.name.clone()),
                            arguments: Some(call.arguments.clone()),
                            status: None,
                            truncated: false,
                            call_id: Some(call.id.as_str().to_owned()),
                            running: true,
                            delivery_id: None,
                            identity,
                            facts: None,
                            skill: None,
                        });
                    }
                }

                for tool_index in index + 1..following {
                    emit_reasoning_entries(
                        &mut entries,
                        reasoning,
                        &mut reasoning_cursor,
                        tool_index,
                    );
                    let tool_turn = conversation.turn_at(tool_index);
                    for pending in step_results
                        .iter()
                        .filter(|pending| pending.message_index == tool_index && !pending.consumed)
                    {
                        let result = pending.result;
                        let occurrence = next_ordinal(tool_turn, HistoryRole::Tool);
                        let scoped = ScopedCallId::top_level(
                            tool_turn,
                            result.call_id.as_str(),
                            occurrence.ordinal,
                        );

                        entries.push(HistoryEntry {
                            nested_audit: Vec::new(),
                            role: HistoryRole::Tool,
                            text: result.content.clone(),
                            images: result.images.clone(),
                            tool: Some(result.name.clone()),
                            arguments: batch_arguments
                                .get(result.call_id.as_str())
                                .map(|arguments| (*arguments).clone()),
                            status: Some(result.status),
                            truncated: result.truncated,
                            call_id: Some(result.call_id.as_str().to_owned()),
                            running: false,
                            delivery_id: None,
                            identity: HistoryIdentity {
                                occurrence,
                                call: Some(scoped),
                            },
                            facts: result.facts.clone(),
                            skill: None,
                        });
                    }
                }
                index = following;
            }
            dx_core::message::Role::Tool => {
                for result in message.results() {
                    let occurrence = next_ordinal(turn, HistoryRole::Tool);
                    let scoped =
                        ScopedCallId::top_level(turn, result.call_id.as_str(), occurrence.ordinal);

                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Tool,
                        text: result.content.clone(),
                        images: result.images.clone(),
                        tool: Some(result.name.clone()),
                        arguments: None,
                        status: Some(result.status),
                        truncated: result.truncated,
                        call_id: Some(result.call_id.as_str().to_owned()),
                        running: false,
                        delivery_id: None,
                        identity: HistoryIdentity {
                            occurrence,
                            call: Some(scoped),
                        },
                        facts: result.facts.clone(),
                        skill: None,
                    });
                }
                index += 1;
            }
            dx_core::message::Role::System => {
                index += 1;
            }
        }
    }

    emit_reasoning_entries(&mut entries, reasoning, &mut reasoning_cursor, usize::MAX);

    entries
}

/// Emit the restored reasoning blocks anchored before `before_message`.
fn emit_reasoning_entries(
    entries: &mut Vec<HistoryEntry>,
    reasoning: &[HistoryReasoning],
    cursor: &mut usize,
    before_message: usize,
) {
    while let Some(item) = reasoning.get(*cursor) {
        if item.before_message > before_message {
            break;
        }

        if !item.text.trim().is_empty() {
            entries.push(HistoryEntry {
                nested_audit: Vec::new(),
                role: HistoryRole::Reasoning,
                text: item.text.clone(),
                images: Vec::new(),
                tool: None,
                arguments: None,
                status: None,
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
                identity: HistoryIdentity {
                    occurrence: item.occurrence,
                    call: None,
                },
                facts: None,
                skill: None,
            });
        }

        *cursor += 1;
    }
}

/// The stable occurrence of one journaled user skill invocation.
///
/// The live transition and restored history both count skill messages within
/// the same turn, so the row keeps one identity across resume.
pub(crate) fn skill_invocation_occurrence(
    conversation: &dx_core::message::Conversation,
    index: usize,
) -> OccurrenceId {
    let turn = conversation.turn_at(index);
    let ordinal = conversation
        .messages()
        .iter()
        .enumerate()
        .take(index + 1)
        .filter(|(message_index, message)| {
            conversation.turn_at(*message_index) == turn
                && message.role == dx_core::message::Role::User
                && message.skill_invocation().is_some()
        })
        .count() as u64;

    OccurrenceId::new(turn, HistoryRole::Skill, ordinal.max(1))
}

/// One journaled usage record as the event the footer already understands.
pub(crate) fn usage_event(record: &UsageRecord) -> AgentEvent {
    AgentEvent::UsageRecorded {
        request_id: record.request_id.clone(),
        model: record.model.clone(),
        agent: record.agent.clone(),
        kind: UsageKind::parse(&record.kind),
        input_tokens: record.usage.input_tokens,
        output_tokens: record.usage.output_tokens,
        cost_usd: record.usage.cost_usd.clone(),
        generation_id: record
            .usage
            .generation_id
            .as_ref()
            .map(|id| id.as_str().to_owned()),
        cache_read_tokens: record.usage.cache_read_tokens,
        cache_write_tokens: record.usage.cache_write_tokens,
        reasoning_tokens: record.usage.reasoning_tokens,
    }
}

#[cfg(test)]
mod tests {
    use dx_core::content::Content;
    use dx_core::event::{HistoryReasoning, HistoryRole};
    use dx_core::message::{Conversation, Message};
    use dx_core::tool::ToolStatus;

    use super::{history_entries, history_entries_with_reasoning};

    fn skill_message() -> Message {
        let document = dx_tools::SkillDocument {
            name: "review".to_owned(),
            directory: std::path::PathBuf::from("/skills/review"),
            body: "SKILL-BODY-SENTINEL".to_owned(),
            files: Vec::new(),
            truncated: false,
        };
        let (text, truncated) =
            dx_tools::skill::format_skill(&document, dx_tools::SkillLoadSource::User, None, 4096)
                .expect("a skill without a value formats");

        Message::user_text(text).with_skill_invocation(
            dx_core::event::SkillInvocation::new("review", None),
            truncated,
        )
    }

    #[test]
    fn file_facts_survive_history_projection_and_legacy_defaults() {
        use dx_core::tool::{FileFacts, LineRange, ToolCall, ToolDisplayFacts, ToolResult};

        let call = ToolCall::new(
            "call-1",
            "read_file",
            serde_json::json!({ "path": "src/x.rs" }),
        );
        let facts = ToolDisplayFacts {
            workdir: Some("wd-a".to_owned()),
            files: vec![FileFacts {
                path: "src/x.rs".to_owned(),
                identity: "wd-a:src/x.rs".to_owned(),
                read_range: Some(LineRange {
                    first_line: 120,
                    last_line: 184,
                }),
                written_lines: None,
                additions: None,
                deletions: None,
            }],
            agent_names: vec!["worker-1".to_owned()].into_boxed_slice(),
            shell: Some(Box::new(dx_core::tool::ShellFacts {
                exit_code: Some(7),
                signal: None,
                timed_out: false,
                cancelled: false,
            })),
            ..ToolDisplayFacts::default()
        };
        let result =
            ToolResult::new(&call, ToolStatus::Ok, "body", false).with_facts(Some(facts.clone()));

        let mut encoded = serde_json::to_value(&result).expect("encode result");
        assert_eq!(encoded["facts"]["workdir"], "wd-a");
        let restored: ToolResult =
            serde_json::from_value(encoded.clone()).expect("decode round-tripped result");
        assert_eq!(
            restored.facts,
            Some(facts.clone()),
            "facts survive result serialization with path identity intact"
        );
        encoded.as_object_mut().expect("object").remove("facts");
        let legacy: ToolResult = serde_json::from_value(encoded).expect("decode legacy result");
        assert_eq!(legacy.facts, None, "old records default to no facts");

        let mut conversation = Conversation::new();
        conversation.push(Message::assistant(vec![Content::ToolCall(call)]));
        conversation.push(Message::tool_results([restored]));
        let entries = history_entries(&conversation);
        let tool = entries
            .iter()
            .find(|entry| entry.role == HistoryRole::Tool)
            .expect("tool entry");
        assert_eq!(tool.facts, Some(facts.clone()));
        assert_eq!(tool.call_id.as_deref(), Some("call-1"));
        assert!(
            tool.identity.call.is_some(),
            "facts pair with the scoped call identity"
        );
        let replayed = tool.facts.as_ref().expect("replayed facts");
        assert_eq!(replayed.workdir.as_deref(), Some("wd-a"));
        assert_eq!(replayed.files[0].path, "src/x.rs");
        assert_eq!(replayed.files[0].identity, "wd-a:src/x.rs");
        let range = replayed.files[0].read_range.expect("range");
        assert_eq!((range.first_line, range.last_line), (120, 184));
        assert_eq!(replayed.agent_names.as_ref(), ["worker-1"]);
        assert_eq!(
            replayed.shell.as_deref().expect("shell facts").exit_code,
            Some(7)
        );

        // Member history projection preserves the same facts and identity.
        let member_entries = super::member_history_entries(&conversation, Vec::new(), &[], None);
        let member_tool = member_entries
            .iter()
            .find(|entry| entry.role == HistoryRole::Tool)
            .expect("member tool entry");
        assert_eq!(member_tool.facts, tool.facts);

        // A live member result wrapped on its scoped event keeps facts through
        // serialization, including the distinct view identity.
        let member_event = dx_core::event::AgentEvent::AgentEvent {
            agent: "a2".to_owned(),
            event: Box::new(dx_core::event::AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: "read_file".to_owned(),
                status: ToolStatus::Ok,
                content: "body".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: Some(facts.clone()),
            }),
        };
        let live_event: dx_core::event::AgentEvent = serde_json::from_value(
            serde_json::to_value(&member_event).expect("encode member event"),
        )
        .expect("decode member event");
        match live_event {
            dx_core::event::AgentEvent::AgentEvent { agent, event } => {
                assert_eq!(agent, "a2");
                match *event {
                    dx_core::event::AgentEvent::ToolResult {
                        facts: Some(live), ..
                    } => {
                        assert_eq!(live, facts);
                        assert_eq!(live.files[0].identity, "wd-a:src/x.rs");
                    }
                    other => panic!("live member result lost facts: {other:?}"),
                }
            }
            other => panic!("unexpected wrapped event: {other:?}"),
        }

        let failed = ToolResult::new(
            &ToolCall::new("call-2", "read_file", serde_json::json!({})),
            ToolStatus::Error,
            "missing",
            false,
        );
        assert_eq!(failed.facts, None, "failures keep missing facts optional");
    }

    #[test]
    fn a_journaled_skill_message_projects_its_typed_invocation() {
        let mut conversation = Conversation::new();

        conversation.push(skill_message());
        conversation.push(Message::user_text("hello"));

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].role, HistoryRole::Skill);
        assert_eq!(
            entries[0].skill,
            Some(dx_core::event::SkillInvocation::new("review", None))
        );
        assert_eq!(entries[0].identity.occurrence.role, HistoryRole::Skill);
        assert_eq!(entries[0].identity.occurrence.ordinal, 1);
        assert!(entries[0].text.contains("SKILL-BODY-SENTINEL"));
        assert!(!entries[0].truncated);
        assert_eq!(entries[1].role, HistoryRole::User);
        assert_eq!(entries[1].text, "hello");
    }

    #[test]
    fn fake_skill_text_is_never_inferred_as_an_invocation() {
        let mut conversation = Conversation::new();
        conversation
            .push_user_text("<skill name=\"review\" root=\"/skills/review\">\nbody\n</skill>");

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].role, HistoryRole::User);
        assert_eq!(entries[0].skill, None);
        assert_eq!(
            entries[0].text,
            "<skill name=\"review\" root=\"/skills/review\">\nbody\n</skill>"
        );
    }

    #[test]
    fn journaled_notices_render_as_information_not_user_prompts() {
        let mut conversation = Conversation::new();

        conversation.push(Message::user_text(
            "<agent_notice agent=\"a1\" status=\"completed\">\nreport\n</agent_notice>\n",
        ));
        conversation.push(Message::user_text(
            "<process_notice id=\"process-1\" state=\"exited\">\noutput\n</process_notice>",
        ));
        conversation.push(Message::user_text("hello"));
        conversation.push(Message::user_text(
            "<board_notice swarm=\"calc\">\n<post id=\"1\" from=\"coordinator\" mentions=\"lexer\" at=\"1\">a &quot;b&quot;</post>\nReply with board_post. Posts are shared with the whole swarm.\n</board_notice>",
        ));

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].role, HistoryRole::Info);
        assert_eq!(entries[1].role, HistoryRole::Info);
        assert_eq!(entries[2].role, HistoryRole::User);
        assert_eq!(entries[3].role, HistoryRole::Info);
        assert!(entries[0].text.starts_with("<agent_notice agent=\"a1\""));
        assert!(
            entries[1]
                .text
                .starts_with("<process_notice id=\"process-1\"")
        );
        assert!(entries[1].text.contains("</process_notice>"));
    }

    #[test]
    fn a_delivered_message_renders_as_a_received_block_not_a_user_prompt() {
        let mut conversation = Conversation::new();

        conversation.push(Message::delivered_user_text("also check the lexer"));
        conversation.push(Message::user_text("a legacy steer"));

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].role, HistoryRole::Message);
        assert_eq!(entries[0].text, "also check the lexer");
        assert_eq!(entries[1].role, HistoryRole::User);
        assert_eq!(entries[1].text, "a legacy steer");
    }

    #[test]
    fn swarm_instructions_project_a_safe_label_not_a_user_prompt() {
        let mut conversation = Conversation::new();
        let prompt = "Start swarm \"audit-the-parser\" for: check the parser\n\n\
                      <swarm_start name=\"audit-the-parser\">\n\
                      You coordinate swarm `audit-the-parser`.\n\
                      </swarm_start>";

        conversation
            .push(Message::user_text(prompt).with_source(dx_core::message::MessageSource::Swarm));
        conversation.push(Message::user_text("actual prompt"));

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].role, HistoryRole::Swarm);
        assert_eq!(entries[0].text, HistoryRole::SWARM_STARTED);
        assert!(!entries[0].text.contains("audit-the-parser"));
        assert_eq!(
            entries[0].identity.occurrence.role,
            HistoryRole::Swarm,
            "the display role and occurrence identity agree"
        );
        assert_eq!(entries[1].role, HistoryRole::User);
        assert_eq!(entries[1].text, "actual prompt");

        // The model-facing conversation keeps the full coordinator prompt.
        assert_eq!(conversation.messages()[0].text(), prompt);
        assert_eq!(
            conversation.messages()[0].source(),
            Some(dx_core::message::MessageSource::Swarm)
        );
    }

    #[test]
    fn a_resumed_continuation_renders_only_its_assistant_text() {
        let state = || {
            dx_core::Continuation::new(
                "signed-provider",
                "signed-model",
                serde_json::json!({ "opaque": "CONTINUATION-SENTINEL" }),
            )
        };
        let mut conversation = Conversation::new();

        conversation.push(Message::assistant(vec![
            Content::text("answer"),
            Content::continuation(state()),
        ]));
        conversation.push(Message::assistant(vec![Content::continuation(state())]));

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].role, HistoryRole::Assistant);
        assert_eq!(entries[0].text, "answer");
        assert!(!entries[0].text.contains("CONTINUATION-SENTINEL"));
    }

    #[test]
    fn a_resumed_root_transcript_shows_reasoning_before_each_message() {
        let mut conversation = Conversation::new();

        conversation.push(Message::user_text("hi"));
        conversation.push(Message::assistant(vec![Content::text("one")]));
        conversation.push(Message::assistant(vec![Content::text("two")]));

        let reasoning = vec![
            HistoryReasoning {
                before_message: 1,
                text: "first thought".to_owned(),
                occurrence: dx_core::event::OccurrenceId::new(
                    0,
                    dx_core::event::HistoryRole::Reasoning,
                    1,
                ),
            },
            HistoryReasoning {
                before_message: 2,
                text: "second thought".to_owned(),
                occurrence: dx_core::event::OccurrenceId::new(
                    0,
                    dx_core::event::HistoryRole::Reasoning,
                    2,
                ),
            },
            HistoryReasoning {
                before_message: 3,
                text: "trailing thought".to_owned(),
                occurrence: dx_core::event::OccurrenceId::new(
                    0,
                    dx_core::event::HistoryRole::Reasoning,
                    3,
                ),
            },
        ];
        let entries = history_entries_with_reasoning(&conversation, &reasoning);
        let rows: Vec<_> = entries
            .iter()
            .map(|entry| (entry.role, entry.text.as_str()))
            .collect();

        assert_eq!(
            rows,
            vec![
                (HistoryRole::User, "hi"),
                (HistoryRole::Reasoning, "first thought"),
                (HistoryRole::Assistant, "one"),
                (HistoryRole::Reasoning, "second thought"),
                (HistoryRole::Assistant, "two"),
                (HistoryRole::Reasoning, "trailing thought"),
            ],
            "the resumed root transcript lost or reordered reasoning: {entries:?}"
        );
        assert!(
            conversation
                .messages()
                .iter()
                .all(|message| !message.text().contains("thought")),
            "reasoning entered the restored conversation"
        );
    }

    #[test]
    fn history_projection_preserves_reasoning_trace_entries() {
        let quoted_space = "\" \"";
        let split_text = "first h\u{00e9}llo\u{2192} w\u{00f6}rld\nsecond";
        let mut conversation = Conversation::new();

        conversation.push(Message::user_text("ask"));
        conversation.push(Message::assistant(vec![Content::text("first answer")]));
        conversation.push(Message::assistant(vec![Content::text("second answer")]));

        let reasoning = vec![
            HistoryReasoning {
                before_message: 1,
                text: quoted_space.to_owned(),
                occurrence: dx_core::event::OccurrenceId::new(
                    0,
                    dx_core::event::HistoryRole::Reasoning,
                    1,
                ),
            },
            HistoryReasoning {
                before_message: 2,
                text: split_text.to_owned(),
                occurrence: dx_core::event::OccurrenceId::new(
                    0,
                    dx_core::event::HistoryRole::Reasoning,
                    2,
                ),
            },
            HistoryReasoning {
                before_message: 3,
                text: quoted_space.to_owned(),
                occurrence: dx_core::event::OccurrenceId::new(
                    0,
                    dx_core::event::HistoryRole::Reasoning,
                    3,
                ),
            },
        ];
        let entries = history_entries_with_reasoning(&conversation, &reasoning);
        let rows: Vec<_> = entries
            .iter()
            .map(|entry| (entry.role, entry.text.as_str()))
            .collect();

        assert_eq!(
            rows,
            vec![
                (HistoryRole::User, "ask"),
                (HistoryRole::Reasoning, quoted_space),
                (HistoryRole::Assistant, "first answer"),
                (HistoryRole::Reasoning, split_text),
                (HistoryRole::Assistant, "second answer"),
                (HistoryRole::Reasoning, quoted_space),
            ],
            "reasoning entries lost text or anchors: {entries:?}"
        );
    }

    #[test]
    fn member_history_entries_appends_failure_at_tail() {
        let mut conversation = Conversation::new();
        conversation.push_user_text("check");
        conversation.push(Message::assistant(vec![Content::text("on it")]));

        let entries = super::member_history_entries(
            &conversation,
            Vec::new(),
            &[],
            Some("provider request failed"),
        );

        assert!(
            matches!(
                entries.last(),
                Some(entry)
                    if entry.role == HistoryRole::Error
                        && entry.text == "provider request failed"
            ),
            "{entries:?}"
        );
        assert_eq!(
            entries
                .iter()
                .filter(|entry| entry.role == HistoryRole::Error)
                .count(),
            1
        );
    }
    #[test]
    fn large_member_history_preserves_paired_payloads_and_running_call() {
        use dx_core::content::ImageInput;
        use dx_core::tool::{ToolCall, ToolResult};

        const COUNT: usize = 120;
        let mut conversation = Conversation::new();
        conversation.push_user_text("start");
        let image = ImageInput::new(
            "image/png",
            std::path::PathBuf::from("/state/shot.png"),
            40,
            30,
            64,
        );
        for index in 1..=COUNT {
            let call = ToolCall::new(
                format!("call-{index}"),
                "bash",
                serde_json::json!({ "command": format!("command {index}") }),
            );
            conversation.push(Message::assistant(vec![
                Content::text(format!("thinking {index}")),
                Content::ToolCall(call.clone()),
            ]));
            let mut result = ToolResult::new(
                &call,
                ToolStatus::Ok,
                format!("result {index}: {}", "payload ".repeat(16)),
                false,
            );
            if index == COUNT {
                result = result.with_images(vec![image.clone()]);
            }
            conversation.push(Message::tool_results([result]));
        }

        let extra = ToolCall::new(
            "extra",
            "bash",
            serde_json::json!({ "command": "command extra" }),
        );
        let running = ToolCall::new(
            "running",
            "bash",
            serde_json::json!({ "command": "command running" }),
        );
        conversation.push(Message::assistant(vec![
            Content::ToolCall(extra.clone()),
            Content::ToolCall(running),
        ]));
        conversation.push(Message::tool_results([
            ToolResult::new(&extra, ToolStatus::Ok, "first extra", false),
            ToolResult::new(&extra, ToolStatus::Ok, "second extra", false),
        ]));

        let entries =
            super::member_history_entries(&conversation, Vec::new(), &[], Some("terminal failure"));

        let assistants = entries
            .iter()
            .filter(|entry| entry.role == HistoryRole::Assistant)
            .collect::<Vec<_>>();
        assert_eq!(assistants.len(), COUNT);
        assert_eq!(assistants[0].text, "thinking 1");
        assert_eq!(assistants[COUNT - 1].text, format!("thinking {COUNT}"));

        let tools = entries
            .iter()
            .filter(|entry| entry.role == HistoryRole::Tool)
            .collect::<Vec<_>>();
        assert_eq!(tools.len(), COUNT + 3);
        let last_paired = tools[COUNT - 1];
        assert_eq!(last_paired.call_id.as_deref(), Some("call-120"));
        assert!(last_paired.text.starts_with("result 120: payload "));
        assert_eq!(
            last_paired
                .arguments
                .as_ref()
                .and_then(|value| value["command"].as_str()),
            Some("command 120")
        );
        assert_eq!(last_paired.images, vec![image]);
        assert!(!last_paired.running);

        let extras = tools
            .iter()
            .filter(|entry| entry.call_id.as_deref() == Some("extra"))
            .collect::<Vec<_>>();
        assert_eq!(extras.len(), 2);
        assert_eq!(extras[0].text, "first extra");
        assert_eq!(extras[1].text, "second extra");
        assert_eq!(
            extras[1]
                .arguments
                .as_ref()
                .and_then(|value| value["command"].as_str()),
            Some("command extra"),
            "unconsumed result lost its paired call arguments"
        );
        let running = tools
            .iter()
            .find(|entry| entry.call_id.as_deref() == Some("running"))
            .expect("running tool call");
        assert!(running.running);
        assert!(running.status.is_none());
        assert_eq!(
            running
                .arguments
                .as_ref()
                .and_then(|value| value["command"].as_str()),
            Some("command running")
        );
        assert!(matches!(
            entries.last(),
            Some(entry) if entry.role == HistoryRole::Error && entry.text == "terminal failure"
        ));
    }

    #[test]
    fn history_projection_orders_calls_by_dispatch_not_completion() {
        use dx_core::content::Content;
        use dx_core::event::{
            HistoryReasoning, HistoryRole, OccurrenceId, ScopedCallId, SnapshotBoundary,
        };
        use dx_core::message::{Conversation, Message};
        use dx_core::tool::{ToolCall, ToolResult, ToolStatus};

        let call = |id: &str, command: &str| {
            ToolCall::new(id, "bash", serde_json::json!({ "command": command }))
        };
        let result =
            |call: &ToolCall, content: &str| ToolResult::new(call, ToolStatus::Ok, content, false);
        let nested_call = ToolCall::new("nested", "read_file", serde_json::json!({ "path": "a" }));
        let nested_result = ToolResult::new(&nested_call, ToolStatus::Ok, "nested result", false);
        let audit_call = dx_core::codemode::AuditCall {
            pending: false,
            parent_call_id: dx_core::CallId::new("C"),
            turn: 0,
            parent_occurrence: 0,
            call: nested_call,
            result: nested_result,
        };
        let call_a = call("A", "A-result");
        let call_b = call("B", "B-result");
        let call_c = ToolCall::new(
            "C",
            dx_core::codemode::NAME,
            serde_json::json!({ "code": "return 1" }),
        );
        let reasoning = vec![HistoryReasoning {
            before_message: 1,
            text: "visible thought".to_owned(),
            occurrence: OccurrenceId::new(1, HistoryRole::Reasoning, 1),
        }];

        let mut conversation = Conversation::new();
        conversation.push_at_turn(Message::user_text("task"), 1);
        conversation.push_at_turn(
            Message::assistant(vec![
                Content::text("working"),
                Content::ToolCall(call_a.clone()),
                Content::ToolCall(call_b.clone()),
            ]),
            1,
        );
        // The journal recorded B's completion before A's; the projection must
        // still keep A's slot ahead of B's.
        conversation.push_at_turn(
            Message::tool_results(vec![
                result(&call_b, "B-result"),
                result(&call_a, "A-result"),
            ]),
            1,
        );
        conversation.push_at_turn(Message::delivered_user_text("ping"), 1);
        conversation.push_at_turn(
            Message::assistant(vec![Content::ToolCall(call_c.clone())]),
            1,
        );
        conversation.push_at_turn(Message::tool_results(vec![result(&call_c, "C-result")]), 1);

        let entries =
            super::history_entries_with_audit(&conversation, vec![audit_call], &reasoning);

        let rows: Vec<_> = entries
            .iter()
            .map(|entry| {
                (
                    entry.role,
                    entry.call_id.as_deref(),
                    entry.text.as_str(),
                    entry.running,
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                (HistoryRole::User, None, "task", false),
                (HistoryRole::Reasoning, None, "visible thought", false),
                (HistoryRole::Assistant, None, "working", false),
                (HistoryRole::Tool, Some("A"), "A-result", false),
                (HistoryRole::Tool, Some("B"), "B-result", false),
                (HistoryRole::Message, None, "ping", false),
                (HistoryRole::Tool, Some("C"), "C-result", false),
            ],
            "completed calls were ordered by finish time or lost: {entries:?}"
        );

        let call_ids: Vec<_> = entries
            .iter()
            .filter_map(|entry| entry.call_id.clone())
            .collect();
        assert_eq!(call_ids, vec!["A", "B", "C"]);
        let a = entries[3].identity.clone();
        let b = entries[4].identity.clone();
        let c = entries[6].identity.clone();
        assert!(entries[6].nested_audit.len() == 1);
        assert_eq!(
            a.call,
            Some(ScopedCallId::top_level(1, "A", a.occurrence.ordinal))
        );
        assert_eq!(a.occurrence.ordinal, 1);
        assert_eq!(b.occurrence.ordinal, 2);
        assert_eq!(c.occurrence.ordinal, 3);
        assert_ne!(a.occurrence, b.occurrence);
        assert_ne!(b.occurrence, c.occurrence);

        let boundary = SnapshotBoundary::from_entries(7, &entries);
        assert_eq!(boundary.records, 7);
        assert!(boundary.covers_call(&ScopedCallId::top_level(1, "A", 1)));
        assert!(boundary.covers_call(&ScopedCallId::top_level(1, "B", 2)));
        assert!(boundary.covers_call(&ScopedCallId::top_level(1, "C", 3)));
        assert_eq!(
            boundary.reasoning_bytes(OccurrenceId::new(1, HistoryRole::Reasoning, 1)),
            Some("visible thought".len() as u64)
        );

        // A snapshot taken while A is still running keeps its dispatch slot
        // before B's answered slot.
        let mut running = Conversation::new();
        running.push_at_turn(Message::user_text("task"), 1);
        running.push_at_turn(
            Message::assistant(vec![
                Content::ToolCall(call_a.clone()),
                Content::ToolCall(call_b.clone()),
            ]),
            1,
        );
        running.push_at_turn(Message::tool_results(vec![result(&call_b, "B-result")]), 1);
        let snapshot = super::history_entries_with_audit(&running, Vec::new(), &[]);
        let snapshot_rows: Vec<_> = snapshot
            .iter()
            .map(|entry| (entry.call_id.as_deref(), entry.running, entry.status))
            .collect();
        assert_eq!(
            snapshot_rows,
            vec![
                (None, false, None),
                (Some("A"), true, None),
                (Some("B"), false, Some(ToolStatus::Ok)),
            ],
            "a running call moved behind an answered one: {snapshot:?}"
        );
        let boundary = SnapshotBoundary::from_entries(3, &snapshot);
        assert!(boundary.covers_call(&ScopedCallId::top_level(1, "A", 1)));
        assert!(boundary.covers_entry(snapshot[1].identity.occurrence));
    }

    #[tokio::test]
    async fn history_projection_overlap_isolates_member_scopes() {
        use dx_core::AgentJournal;
        use dx_core::content::Content;
        use dx_core::event::{HistoryRole, ScopedCallId, SnapshotBoundary};
        use dx_core::journal::ReasoningRecord;
        use dx_core::message::Message;
        use dx_core::tool::{ToolCall, ToolResult, ToolStatus};

        let temp = tempfile::tempdir().unwrap();
        let session = temp.path();
        let call = |id: &str, command: &str| {
            ToolCall::new(id, "bash", serde_json::json!({ "command": command }))
        };
        let result =
            |call: &ToolCall, content: &str| ToolResult::new(call, ToolStatus::Ok, content, false);

        // View A: turn 1 dispatches A, B, C; turn 2 reuses provider call id A
        // with distinct output. Identical summaries and a whitespace reasoning
        // block keep distinct occurrences, and the failure stays terminal.
        let journal_a = crate::child_journal::ChildJournal::new(session, "session-1", "A", None);
        journal_a.begin_turn(1);
        journal_a
            .record_message(&Message::user_text("start"))
            .await
            .unwrap();
        journal_a
            .record_reasoning(&ReasoningRecord {
                text: "partial prefix ".to_owned(),
                block: 1,
            })
            .await
            .unwrap();
        let a = call("A", "A-old");
        let b = call("B", "B-old");
        let c = call("C", "C-old");
        journal_a
            .record_message(&Message::assistant(vec![
                Content::text("same summary"),
                Content::ToolCall(a.clone()),
                Content::ToolCall(b.clone()),
                Content::ToolCall(c.clone()),
            ]))
            .await
            .unwrap();
        for call in [&a, &b, &c] {
            journal_a.record_dispatch(call).await.unwrap();
        }
        journal_a
            .record_tool_result(&result(&b, "B-old"))
            .await
            .unwrap();
        journal_a
            .record_tool_result(&result(&c, "C-old"))
            .await
            .unwrap();
        journal_a
            .record_tool_result(&result(&a, "A-old"))
            .await
            .unwrap();
        journal_a
            .record_reasoning(&ReasoningRecord {
                text: "   ".to_owned(),
                block: 2,
            })
            .await
            .unwrap();
        journal_a
            .record_reasoning(&ReasoningRecord {
                text: "final thought".to_owned(),
                block: 3,
            })
            .await
            .unwrap();
        journal_a
            .record_message(&Message::assistant(vec![Content::text("same summary")]))
            .await
            .unwrap();
        journal_a.begin_turn(2);
        let a_again = call("A", "A-new");
        journal_a
            .record_message(&Message::assistant(vec![Content::ToolCall(
                a_again.clone(),
            )]))
            .await
            .unwrap();
        journal_a.record_dispatch(&a_again).await.unwrap();
        journal_a
            .record_tool_result(&result(&a_again, "A-new output"))
            .await
            .unwrap();
        journal_a
            .record_member_failure(&dx_core::event::MemberFailureRecord {
                agent: "A".to_owned(),
                turn: 2,
                message: "provider request failed".to_owned(),
                position: 9,
                launch: false,
            })
            .await
            .unwrap();

        let view_a = crate::child_journal::ChildJournal::load_view(session, "A", false).unwrap();
        let entries_a = super::member_history_entries(
            &view_a.conversation,
            view_a.nested_audit,
            &view_a.reasoning_history,
            view_a
                .failure
                .as_ref()
                .map(|failure| failure.message.as_str()),
        );
        let summaries = entries_a
            .iter()
            .filter(|entry| entry.role == HistoryRole::Assistant && entry.text == "same summary")
            .collect::<Vec<_>>();
        assert_eq!(
            summaries.len(),
            2,
            "identical summaries collapsed: {entries_a:?}"
        );
        assert_ne!(
            summaries[0].identity.occurrence, summaries[1].identity.occurrence,
            "identical summaries shared one occurrence"
        );
        let reasoning: Vec<_> = entries_a
            .iter()
            .filter(|entry| entry.role == HistoryRole::Reasoning)
            .map(|entry| (entry.text.as_str(), entry.identity.occurrence))
            .collect();
        assert_eq!(reasoning.len(), 2, "{reasoning:?}");
        assert_eq!(reasoning[0].0, "partial prefix ");
        assert_eq!(reasoning[1].0, "final thought");
        assert_eq!(reasoning[0].1.ordinal, 1);
        assert_eq!(
            reasoning[1].1.ordinal, 3,
            "whitespace block kept its ordinal gap"
        );

        let tools: Vec<_> = entries_a
            .iter()
            .filter(|entry| entry.role == HistoryRole::Tool)
            .collect();
        let replayed_call_ids: Vec<_> = tools
            .iter()
            .take(3)
            .map(|entry| entry.call_id.clone().unwrap())
            .collect();
        assert_eq!(replayed_call_ids, vec!["A", "B", "C"]);
        assert_eq!(tools[0].text, "A-old");
        assert_eq!(tools[1].text, "B-old");
        assert_eq!(tools[2].text, "C-old");
        assert_eq!(tools[3].text, "A-new output");
        assert_ne!(
            tools[0].identity.call, tools[3].identity.call,
            "reused provider call id in a new turn shared one scoped identity"
        );
        assert_eq!(
            tools[3].identity.call,
            Some(ScopedCallId::top_level(
                2,
                "A",
                tools[3].identity.occurrence.ordinal
            )),
            "the replayed scoped identity must bind the live turn-2 call slot"
        );
        assert!(matches!(
            entries_a.last(),
            Some(entry) if entry.role == HistoryRole::Error && entry.text == "provider request failed"
        ));
        assert_eq!(
            entries_a
                .iter()
                .filter(|entry| entry.role == HistoryRole::Error)
                .count(),
            1
        );

        let boundary = SnapshotBoundary::from_entries(view_a.records, &entries_a);
        assert_eq!(boundary.records, view_a.records);
        assert!(boundary.records >= 10, "{}", boundary.records);
        assert!(boundary.covers_call(&ScopedCallId::top_level(1, "A", 1)));
        assert!(boundary.covers_call(&ScopedCallId::top_level(2, "A", 1)));
        assert_eq!(
            boundary.reasoning_bytes(reasoning[0].1),
            Some("partial prefix ".len() as u64)
        );

        // View B reuses the same provider call id in its own view scope; its
        // output does not merge into view A's occurrences.
        let journal_b = crate::child_journal::ChildJournal::new(session, "session-1", "B", None);
        journal_b.begin_turn(1);
        let shared = call("A", "B-view");
        journal_b
            .record_message(&Message::assistant(vec![Content::ToolCall(shared.clone())]))
            .await
            .unwrap();
        journal_b.record_dispatch(&shared).await.unwrap();
        journal_b
            .record_tool_result(&result(&shared, "B-view output"))
            .await
            .unwrap();
        let view_b = crate::child_journal::ChildJournal::load_view(session, "B", false).unwrap();
        let entries_b = super::member_history_entries(
            &view_b.conversation,
            view_b.nested_audit,
            &view_b.reasoning_history,
            None,
        );
        let tool_b = entries_b
            .iter()
            .find(|entry| entry.role == HistoryRole::Tool)
            .expect("view B tool");
        assert_eq!(tool_b.call_id.as_deref(), Some("A"));
        assert_eq!(tool_b.text, "B-view output");
        assert!(entries_a.iter().all(|entry| entry.text != "B-view output"));
    }
    #[tokio::test]
    async fn nested_audit_entries_stay_scoped() {
        use dx_core::AgentJournal;
        use dx_core::codemode::AuditCall;
        use dx_core::content::Content;
        use dx_core::event::HistoryRole;
        use dx_core::message::Message;
        use dx_core::tool::{ToolCall, ToolResult, ToolStatus};

        let temp = tempfile::tempdir().unwrap();
        let session = temp.path();
        let journal = crate::child_journal::ChildJournal::new(session, "session-1", "A", None);
        let parent = |code: &str| {
            ToolCall::new(
                "p",
                dx_core::codemode::NAME,
                serde_json::json!({ "code": code }),
            )
        };
        let child =
            |path: &str| ToolCall::new("same", "read_file", serde_json::json!({ "path": path }));

        async fn emit(
            journal: &crate::child_journal::ChildJournal,
            parent: &ToolCall,
            child: &ToolCall,
            child_result: &str,
            parent_result: &str,
        ) {
            journal
                .record_message(&Message::assistant(vec![Content::ToolCall(parent.clone())]))
                .await
                .unwrap();
            journal.record_dispatch(parent).await.unwrap();
            journal
                .record_nested_dispatch(&parent.id, child)
                .await
                .unwrap();
            let result = ToolResult::new(child, ToolStatus::Ok, child_result, false);
            journal
                .record_nested_result(&AuditCall {
                    pending: false,
                    parent_call_id: parent.id.clone(),
                    turn: 0,
                    parent_occurrence: 0,
                    call: child.clone(),
                    result,
                })
                .await
                .unwrap();
            journal
                .record_tool_result(&ToolResult::new(
                    parent,
                    ToolStatus::Ok,
                    parent_result,
                    false,
                ))
                .await
                .unwrap();
        }

        journal.begin_turn(1);
        journal
            .record_message(&Message::user_text("start"))
            .await
            .unwrap();
        let first = parent("one");
        let second = parent("two");
        let third = parent("three");
        emit(&journal, &first, &child("a.txt"), "child-one", "parent-one").await;
        emit(
            &journal,
            &second,
            &child("b.txt"),
            "child-two",
            "parent-two",
        )
        .await;
        journal.begin_turn(2);
        journal
            .record_message(&Message::user_text("next"))
            .await
            .unwrap();
        emit(
            &journal,
            &third,
            &child("c.txt"),
            "child-three",
            "parent-three",
        )
        .await;

        let view = crate::child_journal::ChildJournal::load_view(session, "A", false).unwrap();
        let entries = super::member_history_entries(
            &view.conversation,
            view.nested_audit,
            &view.reasoning_history,
            None,
        );
        let tools: Vec<_> = entries
            .iter()
            .filter(|entry| {
                entry.role == HistoryRole::Tool
                    && entry.tool.as_deref() == Some(dx_core::codemode::NAME)
            })
            .collect();
        assert_eq!(tools.len(), 3, "{entries:?}");
        let children: Vec<_> = tools
            .iter()
            .map(|entry| {
                assert_eq!(
                    entry.nested_audit.len(),
                    1,
                    "nested children were lost or misattached: {entry:?}"
                );
                let audit = &entry.nested_audit[0];
                assert_eq!(
                    Some(audit.parent_occurrence),
                    entry.identity.call.as_ref().map(|call| call.occurrence),
                    "nested child bound to the wrong parent slot"
                );
                audit.result.content.clone()
            })
            .collect();
        assert_eq!(children, vec!["child-one", "child-two", "child-three"]);

        // A legacy journal with no turn metadata still gets unique parent
        // occurrences from the global turn-zero dispatch counter; reusing a
        // parent id there must not fall back to raw-id grouping.
        let legacy_dir = tempfile::tempdir().unwrap();
        let legacy_session = legacy_dir.path();
        let legacy =
            crate::child_journal::ChildJournal::new(legacy_session, "session-1", "L", None);
        legacy
            .record_message(&Message::user_text("legacy"))
            .await
            .unwrap();
        let legacy_parent = ToolCall::new(
            "legacy-p",
            dx_core::codemode::NAME,
            serde_json::json!({ "code": "legacy" }),
        );
        let legacy_child = ToolCall::new(
            "legacy-child",
            "read_file",
            serde_json::json!({ "path": "l" }),
        );
        emit(
            &legacy,
            &legacy_parent,
            &legacy_child,
            "legacy-one",
            "legacy-parent-one",
        )
        .await;
        emit(
            &legacy,
            &legacy_parent,
            &legacy_child,
            "legacy-two",
            "legacy-parent-two",
        )
        .await;
        let legacy_view =
            crate::child_journal::ChildJournal::load_view(legacy_session, "L", false).unwrap();
        let legacy_entries = super::member_history_entries(
            &legacy_view.conversation,
            legacy_view.nested_audit,
            &legacy_view.reasoning_history,
            None,
        );
        let legacy_tools: Vec<_> = legacy_entries
            .iter()
            .filter(|entry| {
                entry.role == HistoryRole::Tool
                    && entry.tool.as_deref() == Some(dx_core::codemode::NAME)
            })
            .collect();
        assert_eq!(legacy_tools.len(), 2, "{legacy_entries:?}");
        assert_eq!(
            legacy_tools
                .iter()
                .map(|entry| {
                    assert_eq!(
                        entry.nested_audit.len(),
                        1,
                        "legacy nested audit misattached: {entry:?}"
                    );
                    entry.nested_audit[0].result.content.as_str()
                })
                .collect::<Vec<_>>(),
            vec!["legacy-one", "legacy-two"],
            "legacy reused parent id attached to the wrong slot"
        );
        assert_eq!(
            legacy_tools
                .iter()
                .map(|entry| entry.identity.call.as_ref().map(|call| call.occurrence))
                .collect::<Vec<_>>(),
            vec![Some(1), Some(2)]
        );

        // Results and arguments pair with their enclosing assistant step, not a
        // turn-global queue or last-argument map, even when a call id repeats.
        let one = ToolCall::new("dup", "bash", serde_json::json!({ "command": "one" }));
        let two = ToolCall::new("dup", "bash", serde_json::json!({ "command": "two" }));
        let three = ToolCall::new("dup", "bash", serde_json::json!({ "command": "three" }));
        let mut conversation = dx_core::message::Conversation::new();
        conversation.push_at_turn(Message::user_text("start"), 1);
        conversation.push_at_turn(Message::assistant(vec![Content::ToolCall(one.clone())]), 1);
        conversation.push_at_turn(
            Message::tool_results([ToolResult::new(&one, ToolStatus::Ok, "one-result", false)]),
            1,
        );
        conversation.push_at_turn(Message::assistant(vec![Content::ToolCall(two.clone())]), 1);
        conversation.push_at_turn(
            Message::tool_results([ToolResult::new(&two, ToolStatus::Ok, "two-result", false)]),
            1,
        );
        conversation.push_at_turn(Message::user_text("next"), 2);
        conversation.push_at_turn(
            Message::assistant(vec![Content::ToolCall(three.clone())]),
            2,
        );
        conversation.push_at_turn(
            Message::tool_results([ToolResult::new(
                &three,
                ToolStatus::Ok,
                "three-result",
                false,
            )]),
            2,
        );
        let projected = super::history_entries_with_audit(&conversation, Vec::new(), &[]);
        let rows: Vec<_> = projected
            .iter()
            .filter(|entry| entry.role == HistoryRole::Tool)
            .map(|entry| {
                (
                    entry
                        .arguments
                        .as_ref()
                        .and_then(|arguments| arguments.get("command"))
                        .and_then(serde_json::Value::as_str)
                        .map(str::to_owned),
                    entry.text.clone(),
                    entry
                        .identity
                        .call
                        .clone()
                        .map(|call| (call.turn, call.occurrence)),
                )
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    Some("one".to_owned()),
                    "one-result".to_owned(),
                    Some((1, 1))
                ),
                (
                    Some("two".to_owned()),
                    "two-result".to_owned(),
                    Some((1, 2))
                ),
                (
                    Some("three".to_owned()),
                    "three-result".to_owned(),
                    Some((2, 1))
                ),
            ]
        );
    }

    #[test]
    fn prompt_after_turn_keeps_distinct_occurrence_ids() {
        use dx_core::content::Content;
        use dx_core::event::HistoryRole;
        use dx_core::message::{Conversation, Message};

        let mut conversation = Conversation::new();
        conversation.push_at_turn(Message::user_text("first prompt"), 0);
        conversation.push_at_turn(Message::assistant(vec![Content::text("first answer")]), 1);
        // A new prompt submitted after turn 1 is journaled without a turn; the
        // in-memory conversation must carry turn zero as well, not inherit 1.
        conversation.push(Message::user_text("second prompt"));
        conversation.push_at_turn(Message::assistant(vec![Content::text("second answer")]), 2);

        assert_eq!(conversation.turn_at(2), 0);
        let entries = super::history_entries_with_audit(&conversation, Vec::new(), &[]);
        let rows: Vec<_> = entries
            .iter()
            .filter_map(|entry| match entry.role {
                HistoryRole::User | HistoryRole::Assistant => {
                    Some((entry.role, entry.text.as_str(), entry.identity.occurrence))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            rows,
            vec![
                (
                    HistoryRole::User,
                    "first prompt",
                    dx_core::event::OccurrenceId::new(0, HistoryRole::User, 1)
                ),
                (
                    HistoryRole::Assistant,
                    "first answer",
                    dx_core::event::OccurrenceId::new(1, HistoryRole::Assistant, 1)
                ),
                (
                    HistoryRole::User,
                    "second prompt",
                    dx_core::event::OccurrenceId::new(0, HistoryRole::User, 2)
                ),
                (
                    HistoryRole::Assistant,
                    "second answer",
                    dx_core::event::OccurrenceId::new(2, HistoryRole::Assistant, 1)
                ),
            ]
        );
    }
}
