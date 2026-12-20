//! Neutral requests and replies exchanged across the session runtime boundary.
//!
//! These types carry domain data and identities only. Terminal wording,
//! rendering, panel generations, and other frontend-only state stay in the
//! frontend adapter until the session runtime moves into its own crate.

use std::collections::{HashMap, HashSet};

use dx_core::event::{AgentEvent, HistoryEntry, HistoryReasoning, HistoryRole, UsageKind};
use dx_core::journal::UsageRecord;
use dx_core::metrics::UsageScope;
use dx_core::tool::ToolStatus;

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

/// One managed process's bounded output for the `/process view` report.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessOutput {
    pub process_id: String,
    pub chunk: String,
    pub truncated: bool,
}

/// One member's conversation rebuilt from its own journal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberHistory {
    pub session_id: String,
    pub agent: String,
    pub entries: Vec<HistoryEntry>,
    pub usage: Vec<UsageRecord>,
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
    let mut by_parent = HashMap::<_, Vec<_>>::new();
    for call in audit {
        by_parent
            .entry(call.parent_call_id.as_str().to_owned())
            .or_default()
            .push(call);
    }

    let mut entries = history_entries_with_reasoning(conversation, reasoning);
    for entry in &mut entries {
        if entry.tool.as_deref() == Some(dx_core::codemode::NAME)
            && let Some(id) = &entry.call_id
            && let Some(children) = by_parent.remove(id)
        {
            entry.nested_audit = children;
        }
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
    let mut entries = Vec::new();
    let mut reasoning_cursor = 0;
    let mut arguments = HashMap::new();
    // A call the conversation holds no result for was still running when the
    // journal was read, which is how a member view opens mid-call. It renders
    // as a running row, and the live result for that id completes it.
    let answered = conversation
        .messages()
        .iter()
        .flat_map(|message| message.results())
        .map(|result| result.call_id.as_str().to_owned())
        .collect::<HashSet<_>>();

    for (index, message) in conversation.messages().iter().enumerate() {
        emit_reasoning_entries(&mut entries, reasoning, &mut reasoning_cursor, index);

        match message.role {
            dx_core::message::Role::User => {
                let text = message.text();
                let images = message.images().cloned().collect::<Vec<_>>();

                // A child report, process notice, or board notice is an
                // informational injection, not something the user typed.
                // Resume and the member view must not present it as a prompt.
                if dx_core::notice::is_notice(&text) {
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
                    });
                } else if message.source() == Some(dx_core::message::MessageSource::Delivered) {
                    // A message another agent or the user delivered to this
                    // member. The journal recorded the provenance, so a rebuilt
                    // view draws a received block instead of a prompt the member
                    // typed; input recorded before that stays a user row.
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
                    });
                } else if message.source() == Some(dx_core::message::MessageSource::Swarm) {
                    // Instructions dx wrote for a coordinator swarm are not a
                    // prompt the user typed, so a resumed transcript must not
                    // echo them as one.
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
                    });
                } else if let Some(name) = skill_name(&text) {
                    let name = name.to_owned();

                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Tool,
                        text,
                        images: Vec::new(),
                        tool: Some("skill".to_owned()),
                        arguments: Some(serde_json::json!({ "name": name })),
                        status: Some(ToolStatus::Ok),
                        truncated: false,
                        call_id: None,
                        running: false,
                        delivery_id: None,
                    });
                } else if !text.trim().is_empty() || !images.is_empty() {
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
                    });
                }
            }
            dx_core::message::Role::Assistant => {
                let mut running = Vec::new();

                for call in message.tool_calls() {
                    arguments.insert(call.id.as_str().to_owned(), call.arguments.clone());

                    if !answered.contains(call.id.as_str()) {
                        running.push(call);
                    }
                }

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
                    });
                }

                // A call with no result follows the message that dispatched it,
                // which is where its card belongs.
                for call in running {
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
                    });
                }
            }
            dx_core::message::Role::Tool => {
                for result in message.results() {
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Tool,
                        text: result.content.clone(),
                        images: result.images.clone(),
                        tool: Some(result.name.clone()),
                        arguments: arguments.get(result.call_id.as_str()).cloned(),
                        status: Some(result.status),
                        truncated: result.truncated,
                        call_id: Some(result.call_id.as_str().to_owned()),
                        running: false,
                        delivery_id: None,
                    });
                }
            }
            dx_core::message::Role::System => {}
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
            });
        }

        *cursor += 1;
    }
}

/// The skill name at the start of a journaled skill message.
pub(crate) fn skill_name(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("<skill name=\"")?;
    let end = rest.find('"')?;

    Some(&rest[..end])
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

    use super::{history_entries, history_entries_with_reasoning, skill_name};

    fn skill_message() -> Message {
        let document = dx_tools::SkillDocument {
            name: "review".to_owned(),
            directory: std::path::PathBuf::from("/skills/review"),
            body: "SKILL-BODY-SENTINEL".to_owned(),
            files: Vec::new(),
            truncated: false,
        };
        let (text, _) =
            dx_tools::skill::format_skill(&document, dx_tools::SkillLoadSource::User, None, 4096)
                .expect("a skill without a value formats");

        Message::user_text(text)
    }

    #[test]
    fn a_journaled_skill_message_renders_as_a_skill_tool_card() {
        let mut conversation = Conversation::new();

        conversation.push(skill_message());
        conversation.push(Message::user_text("hello"));

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].role, HistoryRole::Tool);
        assert_eq!(entries[0].tool.as_deref(), Some("skill"));
        assert_eq!(
            entries[0]
                .arguments
                .as_ref()
                .and_then(|arguments| arguments.get("name"))
                .and_then(serde_json::Value::as_str),
            Some("review")
        );
        assert_eq!(entries[0].status, Some(ToolStatus::Ok));
        assert!(entries[0].text.contains("SKILL-BODY-SENTINEL"));
        assert!(!entries[0].truncated);
        assert_eq!(entries[1].role, HistoryRole::User);
        assert_eq!(entries[1].text, "hello");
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
    fn swarm_instructions_render_as_information_not_a_user_prompt() {
        let mut conversation = Conversation::new();

        conversation.push(
            Message::user_text("Start swarm \"audit\" for: check the parser")
                .with_source(dx_core::message::MessageSource::Swarm),
        );
        conversation.push(Message::user_text("actual prompt"));

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].role, HistoryRole::Info);
        assert!(entries[0].text.starts_with("Start swarm"));
        assert_eq!(entries[1].role, HistoryRole::User);
        assert_eq!(entries[1].text, "actual prompt");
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
            },
            HistoryReasoning {
                before_message: 2,
                text: "second thought".to_owned(),
            },
            HistoryReasoning {
                before_message: 3,
                text: "trailing thought".to_owned(),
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
    fn skill_name_requires_the_exact_wrapper_prefix() {
        assert_eq!(
            skill_name("<skill name=\"review\" root=\"/skills/review\">\nbody"),
            Some("review")
        );
        assert_eq!(skill_name("earlier text <skill name=\"review\">"), None);
        assert_eq!(skill_name("plain prompt"), None);
    }
}
