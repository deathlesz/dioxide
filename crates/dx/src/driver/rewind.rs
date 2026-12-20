//! Rewinding the active conversation to an earlier user prompt.
//!
//! The journal is append-only, so a rewind records the kept counts and prompt
//! and truncates the in-memory conversation; replay applies the same truncation
//! when the session is resumed. Usage and audit history stay in the journal.

use std::collections::HashSet;

use dx_core::CallId;
use dx_core::event::AgentEvent;
use dx_core::message::{Message, Role};
use dx_tui::bridge::UiControl;

use super::events::Events;
use super::frontend;
use super::{Discovery, Runtime};
use crate::compose::Session;
use crate::session::journal_read;

/// `TuiCommand::Rewind`: drop the selected ordinary prompt and everything after
/// it, refilling the composer with its text.
pub(super) async fn command(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &Discovery,
    user_index: usize,
    events: &Events,
) {
    if let Some(pending) = discovery.pending() {
        events
            .send(AgentEvent::Warning {
                message: format!("cannot rewind: {}", pending.message()),
            })
            .await;

        return;
    }

    if !runtime.queue.is_empty() {
        events
            .send(AgentEvent::Warning {
                message: "cannot rewind while follow-up messages are queued; dequeue them first"
                    .to_owned(),
            })
            .await;

        return;
    }

    let messages = session.conversation.messages();
    let targets = messages
        .iter()
        .enumerate()
        .filter_map(|(index, message)| journal_read::is_ordinary_prompt(message).then_some(index))
        .collect::<Vec<_>>();

    let Some(&target_index) = targets.get(user_index) else {
        events
            .send(AgentEvent::Warning {
                message: format!("cannot rewind: no user message at index {user_index}"),
            })
            .await;

        return;
    };

    let prompt = messages[target_index].text();
    let keep_conversation = target_index;
    let keep_messages = messages[..target_index]
        .iter()
        .filter(|message| message.role != Role::Tool)
        .count();
    let removed_attachments = dropped_attachment_paths(&messages[target_index..]);

    if let Some(journal) = &session.journal
        && let Err(error) = journal
            .record_rewind(
                user_index,
                keep_messages,
                keep_conversation,
                prompt.clone(),
                removed_attachments,
            )
            .await
    {
        events
            .send(AgentEvent::Warning {
                message: format!("cannot rewind: {error}"),
            })
            .await;

        return;
    }

    runtime.btw.stop().await;
    runtime.warming.reset().await;
    runtime.snapshot.clear();

    session.conversation.truncate(keep_conversation);

    let projection = retained_projection(session.agent.projection(), keep_conversation);
    session.agent.set_projection(projection);

    let kept_calls = kept_call_ids(session.conversation.messages().iter());
    prune_audit(&mut session.nested_audit, &kept_calls);
    session
        .reasoning_history
        .retain(|reasoning| reasoning.before_message < keep_conversation);

    let entries = frontend::history_entries_with_audit(
        &session.conversation,
        session.nested_audit.clone(),
        &session.reasoning_history,
    );
    events.control(UiControl::Rewound { entries, prompt });
}

/// Image paths carried by user messages that the rewind drops.
fn dropped_attachment_paths(messages: &[Message]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut paths = Vec::new();

    for message in messages {
        if message.role != Role::User {
            continue;
        }

        for image in message.images() {
            let path = image.path.display().to_string();

            if seen.insert(path.clone()) {
                paths.push(path);
            }
        }
    }

    paths
}

/// The projection that still applies after keeping `kept` conversation
/// messages: one covering dropped messages is discarded.
fn retained_projection(
    projection: Option<dx_core::context::Projection>,
    kept: usize,
) -> Option<dx_core::context::Projection> {
    projection.filter(|projection| projection.covered_messages <= kept)
}

/// Every tool-call id a conversation message mentions.
fn kept_call_ids<'a>(messages: impl Iterator<Item = &'a Message>) -> HashSet<CallId> {
    let mut ids = HashSet::new();

    for message in messages {
        ids.extend(message.tool_calls().map(|call| call.id.clone()));
        ids.extend(message.results().map(|result| result.call_id.clone()));
    }

    ids
}

/// Drop nested audit calls whose parent tool call no longer exists in the kept
/// conversation.
fn prune_audit(audit: &mut Vec<dx_core::codemode::AuditCall>, kept: &HashSet<CallId>) {
    let mut alive = kept.clone();

    loop {
        let before = alive.len();

        for call in audit.iter() {
            if alive.contains(&call.parent_call_id) {
                alive.insert(call.call.id.clone());
            }
        }

        if alive.len() == before {
            break;
        }
    }

    audit.retain(|call| alive.contains(&call.parent_call_id));
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dx_core::content::{Content, ImageInput};
    use dx_core::message::{Message, MessageSource};
    use dx_core::tool::{ToolCall, ToolResult, ToolStatus};

    use super::{dropped_attachment_paths, kept_call_ids, prune_audit, retained_projection};
    use crate::session::journal_read::{PromptClass, is_ordinary_prompt, prompt_class};
    use dx_core::context::Projection;

    #[test]
    fn dropped_image_paths_come_only_from_user_messages() {
        let first = ImageInput::new("image/png", PathBuf::from("/state/one.png"), 1, 1, 2);
        let second = ImageInput::new("image/png", PathBuf::from("/state/two.png"), 1, 1, 3);
        let messages = vec![
            Message::user_with_images(Some("first".to_owned()), vec![first.clone()]),
            Message::assistant(vec![Content::text("reply")]),
            Message::user_with_images(Some("second".to_owned()), vec![second.clone()]),
            Message::user_with_images(Some("again".to_owned()), vec![first]),
        ];

        assert_eq!(
            dropped_attachment_paths(&messages),
            ["/state/one.png".to_owned(), "/state/two.png".to_owned()]
        );
    }

    #[test]
    fn pruning_audit_keeps_nested_calls_under_retained_parents() {
        let messages = [
            Message::assistant(vec![Content::ToolCall(ToolCall::new(
                "kept-parent",
                "codemode",
                serde_json::json!({}),
            ))]),
            Message::assistant(vec![Content::ToolCall(ToolCall::new(
                "dropped-parent",
                "codemode",
                serde_json::json!({}),
            ))]),
        ];

        let call = |parent: &str, id: &str| dx_core::codemode::AuditCall {
            pending: false,
            parent_call_id: dx_core::CallId::from(parent.to_owned()),
            call: ToolCall::new(id, "read_file", serde_json::json!({})),
            result: ToolResult::new(
                &ToolCall::new(id, "read_file", serde_json::json!({})),
                ToolStatus::Ok,
                "ok",
                false,
            ),
        };
        let mut audit = vec![
            call("kept-parent", "nested-kept"),
            call("dropped-parent", "nested-dropped"),
            call("nested-kept", "grandchild-kept"),
        ];

        let kept = kept_call_ids(messages[..1].iter());

        prune_audit(&mut audit, &kept);

        assert_eq!(
            audit
                .iter()
                .map(|call| call.call.id.as_str().to_owned())
                .collect::<Vec<_>>(),
            vec!["nested-kept", "grandchild-kept"]
        );
    }

    #[test]
    fn a_projection_covering_dropped_messages_is_discarded() {
        let projection = Some(Projection {
            summary: "summary".to_owned(),
            covered_messages: 3,
        });

        assert!(retained_projection(projection.clone(), 2).is_none());
        assert_eq!(
            retained_projection(projection, 3).unwrap().covered_messages,
            3
        );
    }

    #[test]
    fn swarm_instructions_are_not_ordinary_prompts() {
        let swarm = Message::user_text("Start swarm \"audit\"").with_source(MessageSource::Swarm);
        let typed = Message::user_text("fix the parser");

        assert_eq!(prompt_class(&swarm), Some(PromptClass::Swarm));
        assert!(!is_ordinary_prompt(&swarm));
        assert!(is_ordinary_prompt(&typed));
    }
}
