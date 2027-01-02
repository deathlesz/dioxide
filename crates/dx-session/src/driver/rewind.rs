//! Rewinding the active conversation to an earlier user prompt.
//!
//! The journal is append-only, so a rewind records the kept counts and prompt
//! and truncates the in-memory conversation; replay applies the same truncation
//! when the session is resumed. Usage and audit history stay in the journal.

use std::collections::{HashMap, HashSet};

use dx_core::CallId;
use dx_core::codemode::AuditCall;
use dx_core::message::{Message, Role};

/// Image paths carried by user messages that the rewind drops.
pub(crate) fn dropped_attachment_paths(messages: &[Message]) -> Vec<String> {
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
pub(crate) fn retained_projection(
    projection: Option<dx_core::context::Projection>,
    kept: usize,
) -> Option<dx_core::context::Projection> {
    projection.filter(|projection| projection.read_through() <= kept)
}

/// Parent tool calls a kept conversation still contains, keyed both by raw
/// call id (for legacy unscoped audit records) and by dispatch occurrence.
pub(crate) struct RetainedCalls {
    ids: HashSet<CallId>,
    scopes: HashSet<(u64, u64)>,
}

impl RetainedCalls {
    pub(crate) fn new<'a>(messages: impl Iterator<Item = (&'a Message, u64)>) -> Self {
        let mut ids = HashSet::new();
        let mut scopes = HashSet::new();
        let mut next_tool: HashMap<u64, u64> = HashMap::new();

        for (message, turn) in messages {
            ids.extend(message.tool_calls().map(|call| call.id.clone()));
            ids.extend(message.results().map(|result| result.call_id.clone()));

            if message.role != Role::Assistant {
                continue;
            }

            for _ in message.tool_calls() {
                let occurrence = next_tool.entry(turn).or_insert(0);
                *occurrence += 1;
                scopes.insert((turn, *occurrence));
            }
        }

        Self { ids, scopes }
    }

    fn retains(&self, call: &AuditCall, alive_ids: &HashSet<CallId>) -> bool {
        if call.parent_occurrence > 0 {
            self.scopes.contains(&(call.turn, call.parent_occurrence))
        } else {
            alive_ids.contains(&call.parent_call_id)
        }
    }
}

/// Drop nested audit calls whose parent tool call no longer exists in the kept
/// conversation. Scoped records are matched by turn and dispatch occurrence so
/// a reused provider call id in a dropped turn cannot keep them alive.
pub(crate) fn prune_audit<'a>(
    audit: &mut Vec<AuditCall>,
    messages: impl Iterator<Item = (&'a Message, u64)>,
) {
    let kept = RetainedCalls::new(messages);
    let mut alive_ids = kept.ids.clone();

    loop {
        let before = alive_ids.len();

        for call in audit.iter() {
            if kept.retains(call, &alive_ids) {
                alive_ids.insert(call.call.id.clone());
            }
        }

        if alive_ids.len() == before {
            break;
        }
    }

    audit.retain(|call| kept.retains(call, &alive_ids));
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dx_core::content::{Content, ImageInput};
    use dx_core::message::{Message, MessageSource};
    use dx_core::tool::{ToolCall, ToolResult, ToolStatus};

    use super::{dropped_attachment_paths, prune_audit, retained_projection};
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
            turn: 0,
            parent_occurrence: 0,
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

        prune_audit(&mut audit, messages[..1].iter().map(|message| (message, 0)));

        assert_eq!(
            audit
                .iter()
                .map(|call| call.call.id.as_str().to_owned())
                .collect::<Vec<_>>(),
            vec!["nested-kept", "grandchild-kept"]
        );
    }

    #[test]
    fn pruning_audit_scopes_reused_parent_ids_by_turn_and_occurrence() {
        let messages = [Message::assistant(vec![Content::ToolCall(ToolCall::new(
            "shared",
            "codemode",
            serde_json::json!({}),
        ))])];
        let call = |turn: u64, id: &str| dx_core::codemode::AuditCall {
            pending: false,
            parent_call_id: dx_core::CallId::from("shared".to_owned()),
            turn,
            parent_occurrence: 1,
            call: ToolCall::new(id, "read_file", serde_json::json!({})),
            result: ToolResult::new(
                &ToolCall::new(id, "read_file", serde_json::json!({})),
                ToolStatus::Ok,
                id,
                false,
            ),
        };
        let mut audit = vec![call(1, "nested-one"), call(2, "nested-two")];

        prune_audit(&mut audit, messages.iter().map(|message| (message, 1)));

        assert_eq!(
            audit
                .iter()
                .map(|call| call.call.id.as_str().to_owned())
                .collect::<Vec<_>>(),
            vec!["nested-one"]
        );
    }

    #[test]
    fn a_projection_covering_dropped_messages_is_discarded() {
        let projection = Some(Projection {
            checkpoint: None,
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
