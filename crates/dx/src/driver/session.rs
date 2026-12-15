//! Opening and restoring sessions.
//!
//! `/new` and `/resume` decide *which* session to open and validate it — the
//! plan boundary, the recovered journal, and the restored model all belong
//! here. Installing and publishing it is [`super::lifecycle`]'s job, so both
//! paths end with the same handles and the same events.

use std::sync::Arc;

use dx_core::event::AgentEvent;
use dx_core::policy::Mode;

use super::events::Events;
use super::lifecycle::{self, Adoption};
use super::{Discovery, Runtime, mode};
use crate::compose::Session;
use crate::session::{SessionId, SessionJournal};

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
    if mode != session.mode && mode::blocked_for_session(session, mode, false, events) {
        return;
    }

    // A side answer and any active warming request belong to the session being
    // left behind, and their tasks hold that session's journal.
    runtime.btw.stop().await;
    runtime.warming.reset().await;
    runtime.report.stop().await;
    crate::metrics::flush_journal(session.journal.as_ref()).await;

    // A session switch abandons the previous session's MCP servers: a startup
    // still pending is aborted, the started ones are stopped, and the registry
    // and prompts are rebuilt from the pre-MCP tools, so the new session never
    // advertises a tool whose server is gone. Leaving the processes running
    // would outlive the work they were started for.
    discovery.mcp.stop_for_session_switch(session, events).await;
    if mode == Mode::Plan && mode != session.mode && discovery.mcp.report_retirement_failure(events)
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

            lifecycle::warn_interrupted_members(session, events);

            if let Some(seed) = seed {
                runtime.queue.add(seed, &session.journal, events).await;
            }
        }
        Err(error) => {
            events.send(AgentEvent::Error {
                message: format!("cannot create a new session: {error}"),
            });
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
    runtime.report.stop().await;
    crate::metrics::flush_journal(session.journal.as_ref()).await;
    let id = match SessionId::parse(raw) {
        Ok(id) => id,
        Err(error) => {
            events.send(AgentEvent::Warning {
                message: error.to_string(),
            });

            return;
        }
    };

    let recovering = if let Some(journal) = session
        .journal
        .as_ref()
        .filter(|journal| journal.id() == &id)
    {
        if journal.failure().is_none() {
            events.send(AgentEvent::Warning {
                message: format!("session {id} is already open"),
            });
            return;
        }

        if let Some(state) = &session.agents {
            if state.registry.working() != 0 {
                events.send(AgentEvent::Warning {
                    message:
                        "wait for the working child agents to end their turns (or pause them), \
                         then retry /resume"
                            .to_owned(),
                });
                return;
            }

            // Child completion enqueues its task update before marking itself
            // settled. Drain those updates against the old, sealed binding.
            if let Err(error) = state.flush_task_writer().await {
                events.send(AgentEvent::Error {
                    message: format!("cannot recover session {id}: {error}"),
                });
                return;
            }
        }

        if let Err(error) = journal.release_failed().await {
            events.send(AgentEvent::Error {
                message: format!("cannot release failed session {id}: {error}"),
            });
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
            let pin = match crate::model_select::ModelPin::saved(
                loaded.provider.as_deref(),
                loaded.model.as_deref(),
            ) {
                Ok(pin) => pin,
                Err(error) => {
                    events.send(AgentEvent::Error {
                        message: format!("cannot resume session {id}: {error}"),
                    });
                    return;
                }
            };
            // Resume may tighten the mode, but cannot bypass the Plan boundary
            // or a live swarm recorded in the journal it is opening.
            let mode = match mode::resume_target(
                loaded.mode,
                loaded.swarm.as_ref(),
                &loaded.members,
                session.mode,
            ) {
                Ok(mode) => mode,
                Err(message) => {
                    events.send(AgentEvent::Warning { message });
                    return;
                }
            };
            if mode::blocked_for_session(session, mode, false, events) {
                return;
            }

            // The resumed session starts without the old session's MCP tools.
            discovery.mcp.stop_for_session_switch(session, events).await;
            if mode != session.mode && discovery.mcp.report_retirement_failure(events) {
                return;
            }
            if let Err(error) = session.select_model_from_row(&pin.model, Some(pin.route.id())) {
                events.send(AgentEvent::Error {
                    message: format!("cannot select resumed model: {error}"),
                });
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
                events.send(AgentEvent::Warning { message });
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

            lifecycle::warn_interrupted_members(session, events);
        }
        Err(error) => {
            events.send(AgentEvent::Error {
                message: if recovering && matches!(error, crate::session::SessionError::Empty | crate::session::SessionError::NotFound(_) | crate::session::SessionError::Corrupt { line: 1, .. }) {
                    format!("cannot resume session {id}: {error}; start a fresh journal with /new-session")
                } else {
                    format!("cannot resume session {id}: {error}")
                },
            });
        }
    }
}
