//! Opening and restoring sessions.
//!
//! `/new` and `/resume` decide *which* session to open and validate it — the
//! plan boundary, the recovered journal, and the restored model all belong
//! here. Installing and publishing it is [`super::lifecycle`]'s job, so both
//! paths end with the same handles and the same events.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use dx_core::codemode::AuditCall;
use dx_core::content::{Content, ImageInput};
use dx_core::context::Projection;
use dx_core::message::{Conversation, Message};
use dx_core::policy::Mode;

use super::mode;
use crate::compose::Session;
use crate::session::{LoadedSession, SessionId};
use crate::state::StatePaths;

/// Why a resume candidate cannot be adopted, preserving the legacy warning/error split.
pub(crate) enum ResumePolicyError {
    Model(String),
    Mode(String),
}

/// The model, reasoning mode, and lock check a resumed journal must pass.
pub(crate) struct ResumePolicy {
    pub pin: crate::model_select::ModelPin,
    pub mode: Mode,
}

/// Validate a loaded journal against the session that would adopt it.
///
/// The actor and the legacy driver both use this one policy check, so a lock,
/// plan ceiling, or saved-pin refusal cannot drift between them.
pub(crate) fn resume_policy(
    session: &Session,
    loaded: &LoadedSession,
) -> Result<ResumePolicy, ResumePolicyError> {
    let id = loaded.header.id.as_str();
    let pin =
        crate::model_select::ModelPin::saved(loaded.provider.as_deref(), loaded.model.as_deref())
            .map_err(|error| {
            ResumePolicyError::Model(format!("cannot resume session {id}: {error}"))
        })?;
    let mode = mode::resume_target(
        loaded.mode,
        loaded.swarm.as_ref(),
        &loaded.members,
        session.mode,
    )
    .map_err(ResumePolicyError::Mode)?;

    if let Some(message) = mode::switch_refusal(session, mode, false) {
        return Err(ResumePolicyError::Mode(message));
    }

    Ok(ResumePolicy { pin, mode })
}

/// Why the active session cannot be forked right now, if it cannot.
///
/// The caller handles a missing or failed journal separately, because that is
/// an I/O condition rather than a session shape. Every condition here leaves
/// the source session active and untouched.
pub(crate) fn fork_refusal(session: &Session, queued: bool) -> Option<String> {
    if let Some(swarm) = mode::active_swarm(session) {
        return Some(format!(
            "cannot fork while swarm `{swarm}` is active; finish it with /swarm finish"
        ));
    }

    if session
        .agents
        .as_ref()
        .is_some_and(|state| state.registry.working() != 0)
    {
        return Some(
            "wait for the working child agents to end their turns (or pause them), then retry \
             /fork"
                .to_owned(),
        );
    }

    if queued {
        return Some(
            "cannot fork while follow-up messages are queued; dequeue them first".to_owned(),
        );
    }

    if session.agent.has_pending_steering() {
        return Some("wait for pending steering messages before forking".to_owned());
    }

    if session.conversation.is_empty() {
        return Some("nothing to fork: this session has no messages yet".to_owned());
    }

    None
}

pub(crate) struct ForkedSession {
    pub(crate) conversation: Conversation,
    pub(crate) nested_audit: Vec<AuditCall>,
    pub(crate) reasoning_history: Vec<dx_core::event::HistoryReasoning>,
    pub(crate) projection: Option<Projection>,
    pub(crate) records: Vec<crate::session::JournalRecord>,
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn prepare_fork(
    source: &Conversation,
    mut projection: Option<Projection>,
    model: &str,
    source_audit: &[AuditCall],
    source_reasoning: &[dx_core::event::HistoryReasoning],
    paths: &StatePaths,
    target_id: &SessionId,
    max_encoded_bytes: usize,
) -> Result<ForkedSession, String> {
    let mut copied = HashMap::new();
    let mut conversation = Conversation::new();

    for message in source.messages() {
        let mut message = message.clone();
        rewrite_message_images(
            &mut message,
            paths,
            target_id,
            max_encoded_bytes,
            &mut copied,
        )?;
        conversation.push(message);
    }

    let active_parents: HashSet<_> = conversation
        .messages()
        .iter()
        .flat_map(Message::tool_calls)
        .map(|call| call.id.clone())
        .collect();
    let mut nested_audit: Vec<AuditCall> = source_audit
        .iter()
        .filter(|call| active_parents.contains(&call.parent_call_id))
        .cloned()
        .collect();

    for call in &mut nested_audit {
        for image in &mut call.result.images {
            *image = copy_rewritten_image(image, paths, target_id, max_encoded_bytes, &mut copied)?;
        }
    }

    if projection
        .as_ref()
        .is_some_and(|projection| projection.covered_messages > conversation.len())
    {
        projection = None;
    }

    let reasoning_history: Vec<dx_core::event::HistoryReasoning> = source_reasoning
        .iter()
        .filter(|block| block.before_message <= conversation.len())
        .cloned()
        .collect();
    let records = crate::session::fork_records(
        &conversation,
        &nested_audit,
        &reasoning_history,
        projection.as_ref(),
        model,
    );

    Ok(ForkedSession {
        conversation,
        nested_audit,
        reasoning_history,
        projection,
        records,
    })
}

fn rewrite_message_images(
    message: &mut Message,
    paths: &StatePaths,
    target_id: &SessionId,
    max_encoded_bytes: usize,
    copied: &mut HashMap<PathBuf, ImageInput>,
) -> Result<(), String> {
    for content in &mut message.content {
        match content {
            Content::Image(image) => {
                *image = copy_rewritten_image(image, paths, target_id, max_encoded_bytes, copied)?;
            }
            Content::ToolResult(result) => {
                for image in &mut result.images {
                    *image =
                        copy_rewritten_image(image, paths, target_id, max_encoded_bytes, copied)?;
                }
            }
            Content::Text { .. } | Content::ToolCall(_) | Content::Continuation(_) => {}
        }
    }

    Ok(())
}

fn copy_rewritten_image(
    image: &ImageInput,
    paths: &StatePaths,
    target_id: &SessionId,
    max_encoded_bytes: usize,
    copied: &mut HashMap<PathBuf, ImageInput>,
) -> Result<ImageInput, String> {
    if let Some(rewritten) = copied.get(&image.path) {
        return Ok(rewritten.clone());
    }

    let rewritten = crate::images::copy_for_session(paths, target_id, image, max_encoded_bytes)?;
    copied.insert(image.path.clone(), rewritten.clone());

    Ok(rewritten)
}
