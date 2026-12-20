//! Opening and restoring sessions.
//!
//! `/new` and `/resume` decide *which* session to open and validate it — the
//! plan boundary, the recovered journal, and the restored model all belong
//! here. Installing and publishing it is [`super::lifecycle`]'s job, so both
//! paths end with the same handles and the same events.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use dx_core::codemode::AuditCall;
use dx_core::content::{Content, ImageInput};
use dx_core::context::Projection;
use dx_core::event::AgentEvent;
use dx_core::message::{Conversation, Message};
use dx_core::policy::Mode;

use super::events::Events;
use super::lifecycle::{self, Adoption};
use super::{Discovery, Runtime, mode};
use crate::compose::Session;
use crate::session::{LoadedSession, SessionError, SessionId, SessionJournal};
use crate::state::StatePaths;

/// `TuiCommand::NewSession`: start a fresh journal, keeping the current model.
pub(super) async fn new_command(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    events: &Events,
    mode: Option<Mode>,
    seed: Option<String>,
) {
    new_session(session, runtime, discovery, events, mode, seed).await;
}

/// `TuiCommand::ResumeSession`: open a saved journal and make the TUI show it.
pub(super) async fn resume_command(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    raw: &str,
    events: &Events,
) {
    resume_session(session, runtime, discovery, raw, events).await;
}

/// `TuiCommand::Fork`: copy the active conversation into a new independent
/// session and switch to it.
pub(super) async fn fork_command(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    events: &Events,
) {
    fork_session(session, runtime, discovery, events).await;
}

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
pub(super) fn fork_refusal(session: &Session, queued: bool) -> Option<String> {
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

struct ForkedSession {
    conversation: Conversation,
    nested_audit: Vec<AuditCall>,
    reasoning_history: Vec<dx_core::event::HistoryReasoning>,
    projection: Option<Projection>,
    records: Vec<crate::session::JournalRecord>,
}

async fn fork_session(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    events: &Events,
) {
    let Some(source_journal) = session.journal.clone() else {
        events
            .send(AgentEvent::Warning {
                message: "cannot fork: this session has no journal".to_owned(),
            })
            .await;
        return;
    };

    if let Some(cause) = source_journal.failure() {
        events
            .send(AgentEvent::Warning {
                message: format!("Session writes are blocked: {cause}"),
            })
            .await;
        return;
    }

    if let Some(message) = fork_refusal(session, !runtime.queue.is_empty()) {
        events.send(AgentEvent::Warning { message }).await;
        return;
    }

    // Flush the source before reading its nested audit so the fork copies what
    // the active conversation already recorded.
    if let Err(error) = source_journal.sync().await {
        events
            .send(AgentEvent::Warning {
                message: format!("cannot fork: the session journal could not be synced: {error}"),
            })
            .await;
        return;
    }

    let source_id = source_journal.id().clone();
    let (source_audit, source_reasoning) =
        match crate::session::load_read_only(&runtime.paths, &source_id) {
            Ok(loaded) => (loaded.nested_audit, loaded.reasoning_history),
            Err(SessionError::NotFound(_)) => (
                session.nested_audit.clone(),
                session.reasoning_history.clone(),
            ),
            Err(error) => {
                events
                    .send(AgentEvent::Warning {
                        message: format!("cannot fork: cannot read the session journal: {error}"),
                    })
                    .await;
                return;
            }
        };

    let model = session.agent.model().to_owned();
    let effort = session.agent.reasoning_effort();
    let pending = match SessionJournal::pending(
        &runtime.paths,
        &runtime.project_root,
        Some(format!("{}:{model}", session.selected_route().id())),
        session.mode,
        effort,
        None,
        Some(Arc::clone(&runtime.ledger)),
    ) {
        Ok(journal) => journal,
        Err(error) => {
            events
                .send(AgentEvent::Error {
                    message: format!("cannot fork session: {error}"),
                })
                .await;
            return;
        }
    };
    let target_id = pending.id().clone();

    let prepared = prepare_fork(
        session,
        &source_audit,
        &source_reasoning,
        &runtime.paths,
        &target_id,
        runtime.attachments.max_encoded_bytes(),
    );

    let prepared = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            drop(pending);
            let _ = std::fs::remove_dir_all(runtime.paths.session_dir(target_id.as_str()));
            events
                .send(AgentEvent::Error {
                    message: format!("cannot fork session: {error}"),
                })
                .await;
            return;
        }
    };

    if let Err(error) = pending.append_records_durable(prepared.records).await {
        drop(pending);
        let _ = std::fs::remove_dir_all(runtime.paths.session_dir(target_id.as_str()));
        events
            .send(AgentEvent::Error {
                message: format!("cannot fork session: {error}"),
            })
            .await;
        return;
    }

    runtime.btw.stop().await;
    runtime.warming.reset().await;
    crate::metrics::flush_journal(session.journal.as_ref()).await;
    discovery.mcp.stop_for_session_switch(session, events).await;

    drop(source_journal);
    session.journal = None;
    runtime.snapshot.clear();

    let journal = Arc::new(pending);

    lifecycle::adopt(
        runtime,
        session,
        Adoption {
            id: target_id.to_string(),
            journal,
            projection: prepared.projection,
            conversation: prepared.conversation,
            nested_audit: prepared.nested_audit,
            reasoning_history: prepared.reasoning_history,
            // A fork starts a clean branch: the task graph, pending input,
            // roster, swarm, and spend belong to the session it left behind.
            tasks: Vec::new(),
            queued: Vec::new(),
            queue_paused: false,
            attachments: Vec::new(),
            usage: Vec::new(),
            members: Vec::new(),
            swarm: None,
            // The fork keeps the current model, mode, and effort.
            reasoning: false,
        },
        events,
    )
    .await;
}

fn prepare_fork(
    session: &Session,
    source_audit: &[AuditCall],
    source_reasoning: &[dx_core::event::HistoryReasoning],
    paths: &StatePaths,
    target_id: &SessionId,
    max_encoded_bytes: usize,
) -> Result<ForkedSession, String> {
    let mut copied = HashMap::new();
    let mut conversation = Conversation::new();

    for message in session.conversation.messages() {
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

    let mut projection = session.agent.projection();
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
        session.agent.model(),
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

pub(super) async fn new_session(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    events: &Events,
    mode: Option<Mode>,
    seed: Option<String>,
) {
    let mode = mode.unwrap_or(session.mode);

    // The target mode may differ for any reason (`/plan`'s hand-off, a future
    // caller), and a live swarm locks it in both directions.
    if mode != session.mode && mode::blocked_for_session(session, mode, false, events).await {
        return;
    }

    // A side answer and any active warming request belong to the session being
    // left behind, and their tasks hold that session's journal.
    runtime.btw.stop().await;
    runtime.warming.reset().await;
    crate::metrics::flush_journal(session.journal.as_ref()).await;

    // A session switch abandons the previous session's MCP servers: a startup
    // still pending is aborted, the started ones are stopped, and the registry
    // and prompts are rebuilt from the pre-MCP tools, so the new session never
    // advertises a tool whose server is gone. Leaving the processes running
    // would outlive the work they were started for.
    discovery.mcp.stop_for_session_switch(session, events).await;
    if mode == Mode::Plan
        && mode != session.mode
        && discovery.mcp.report_retirement_failure(events).await
    {
        return;
    }
    session.agent.set_mode(mode);
    session.mode = mode;

    let model = session.agent.model().to_owned();
    let effort = session.agent.reasoning_effort();

    match SessionJournal::pending(
        &runtime.paths,
        &runtime.project_root,
        Some(format!("{}:{model}", session.selected_route().id())),
        mode,
        effort,
        None,
        Some(Arc::clone(&runtime.ledger)),
    ) {
        Ok(journal) => {
            let journal = Arc::new(journal);
            let id = journal.id().to_string();

            lifecycle::adopt(
                runtime,
                session,
                Adoption {
                    id,
                    journal,
                    projection: None,
                    conversation: dx_core::message::Conversation::new(),
                    nested_audit: Vec::new(),
                    reasoning_history: Vec::new(),
                    // Nothing in a fresh session has happened yet, so the
                    // spawner and the task tools move to an empty graph.
                    tasks: Vec::new(),
                    queued: Vec::new(),
                    queue_paused: false,
                    attachments: Vec::new(),
                    usage: Vec::new(),
                    // A fresh session has no roster and no swarm yet.
                    members: Vec::new(),
                    swarm: None,
                    // `/new` deliberately keeps the current model and its
                    // profile: only the conversation changes. `/resume` is the
                    // path that restores a different model and must republish
                    // its levels.
                    reasoning: false,
                },
                events,
            )
            .await;

            lifecycle::warn_interrupted_members(session, events).await;

            if let Some(seed) = seed {
                runtime.queue.add(seed, &session.journal, events).await;
            }
        }
        Err(error) => {
            events
                .send(AgentEvent::Error {
                    message: format!("cannot create a new session: {error}"),
                })
                .await;
        }
    }
}

async fn resume_session(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    raw: &str,
    events: &Events,
) {
    // The panel shows this session's state, and the tasks hold its journal.
    runtime.btw.stop().await;
    runtime.warming.reset().await;
    crate::metrics::flush_journal(session.journal.as_ref()).await;
    let id = match SessionId::parse(raw) {
        Ok(id) => id,
        Err(error) => {
            events
                .send(AgentEvent::Warning {
                    message: error.to_string(),
                })
                .await;

            return;
        }
    };

    let recovering =
        if let Some(journal) = session
            .journal
            .as_ref()
            .filter(|journal| journal.id() == &id)
        {
            if journal.failure().is_none() {
                events
                    .send(AgentEvent::Warning {
                        message: format!("session {id} is already open"),
                    })
                    .await;
                return;
            }

            if let Some(state) = &session.agents {
                if state.registry.working() != 0 {
                    events.send(AgentEvent::Warning {
                    message:
                        "wait for the working child agents to end their turns (or pause them), \
                         then retry /resume"
                            .to_owned(),
                }).await;
                    return;
                }

                // Child completion enqueues its task update before marking itself
                // settled. Drain those updates against the old, sealed binding.
                if let Err(error) = state.flush_task_writer().await {
                    events
                        .send(AgentEvent::Error {
                            message: format!("cannot recover session {id}: {error}"),
                        })
                        .await;
                    return;
                }
            }

            if let Err(error) = journal.release_failed().await {
                events
                    .send(AgentEvent::Error {
                        message: format!("cannot release failed session {id}: {error}"),
                    })
                    .await;
                return;
            }

            true
        } else {
            false
        };

    match SessionJournal::open(
        &runtime.paths,
        &id,
        &runtime.project_root,
        Arc::clone(&runtime.ledger),
    )
    .await
    {
        Ok((journal, loaded)) => {
            // Resume may tighten the mode, but cannot bypass the Plan boundary
            // or a live swarm recorded in the journal it is opening.
            let ResumePolicy { pin, mode } = match resume_policy(session, &loaded) {
                Ok(policy) => policy,
                Err(ResumePolicyError::Model(message)) => {
                    events.send(AgentEvent::Error { message }).await;
                    return;
                }
                Err(ResumePolicyError::Mode(message)) => {
                    events.send(AgentEvent::Warning { message }).await;
                    return;
                }
            };

            // The resumed session starts without the old session's MCP tools.
            discovery.mcp.stop_for_session_switch(session, events).await;
            if mode != session.mode && discovery.mcp.report_retirement_failure(events).await {
                return;
            }
            if let Err(error) = session.select_model_from_row(&pin.model, Some(pin.route.id())) {
                events
                    .send(AgentEvent::Error {
                        message: format!("cannot select resumed model: {error}"),
                    })
                    .await;
                return;
            }

            session.agent.set_mode(mode);
            session.agent.set_reasoning_effort(loaded.reasoning_effort);
            // The saved effort was chosen for the model that wrote the journal.
            // Re-install the restored model's profile so a level it does not
            // offer is clamped by the same path an ordinary model switch uses.
            let profile = session.agent.reasoning_profile().clone();
            let clamp_warning = session.agent.set_reasoning_profile(profile);
            session.mode = mode;

            for message in [session.take_selection_warning(), clamp_warning]
                .into_iter()
                .flatten()
            {
                events.send(AgentEvent::Warning { message }).await;
            }

            let journal = Arc::new(journal);

            // A recovered session starts from a clean steering slate and cannot
            // wake itself: the turn that failed is over, not pending.
            if recovering {
                let _ = session.agent.take_pending_steering();
                runtime.snapshot.clear();
                runtime.cancelled_by_user = true;
            }

            lifecycle::adopt(
                runtime,
                session,
                Adoption {
                    id: id.to_string(),
                    journal,
                    projection: loaded.projection.clone(),
                    conversation: loaded.conversation,
                    nested_audit: loaded.nested_audit,
                    reasoning_history: loaded.reasoning_history,
                    tasks: loaded.tasks,
                    queued: loaded.queued,
                    queue_paused: loaded.queue_paused,
                    attachments: loaded.attachments,
                    usage: loaded.usage,
                    members: loaded.members,
                    swarm: loaded.swarm,
                    // The picker's levels belong to the model, and this session
                    // restored a different one.
                    reasoning: true,
                },
                events,
            )
            .await;

            lifecycle::warn_interrupted_members(session, events).await;
        }
        Err(error) => {
            events.send(AgentEvent::Error {
                message: if recovering && matches!(error, crate::session::SessionError::Empty | crate::session::SessionError::NotFound(_) | crate::session::SessionError::Corrupt { line: 1, .. }) {
                    format!("cannot resume session {id}: {error}; start a fresh journal with /new-session")
                } else {
                    format!("cannot resume session {id}: {error}")
                },
            }).await;
        }
    }
}
