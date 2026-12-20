//! Binding an adopted session to the runtime's session-scoped handles.
//!
//! Every session transition calls this one installation so a switch cannot
//! leave one handle pointing at the previous journal.

use std::sync::Arc;

use dx_core::content::ImageInput;
use dx_core::journal::{AgentJournal, UsageRecord};
use dx_core::subagent::RestoredMember;

use crate::compose::Session;
use crate::session::{QueuedInput, SessionJournal};

/// The state a transition installs, resolved by the caller.
pub(crate) struct Adoption {
    pub(crate) id: String,
    pub(crate) journal: Arc<SessionJournal>,
    pub(crate) projection: Option<dx_core::context::Projection>,
    pub(crate) conversation: dx_core::message::Conversation,
    pub(crate) nested_audit: Vec<dx_core::codemode::AuditCall>,
    pub(crate) reasoning_history: Vec<dx_core::event::HistoryReasoning>,
    pub(crate) tasks: Vec<dx_core::task::TaskRecord>,
    pub(crate) queued: Vec<QueuedInput>,
    pub(crate) queue_paused: bool,
    pub(crate) attachments: Vec<ImageInput>,
    /// Usage the restored journal already recorded.
    pub(crate) usage: Vec<UsageRecord>,
    /// The roster the session left behind. Nothing in it is running: a restored
    /// member continues only when something wakes it.
    pub(crate) members: Vec<RestoredMember>,
    /// The swarm the session left behind, rebuilt from its journal.
    pub(crate) swarm: Option<dx_core::swarm::Swarm>,
    /// Republish the restored model's reasoning levels. `/new` keeps the model
    /// and its profile, so only a restore asks for this.
    pub(crate) reasoning: bool,
}

/// The neutral part of an adoption: session data for the caller to publish.
pub(crate) struct BoundSession {
    pub(crate) id: String,
    pub(crate) queued: Vec<QueuedInput>,
    pub(crate) queue_paused: bool,
    pub(crate) attachments: Vec<ImageInput>,
    pub(crate) usage: Vec<UsageRecord>,
    pub(crate) reasoning: bool,
    pub(crate) paused: crate::spawner::PausedMembers,
}

/// Rebind every session-scoped handle and return the data the caller publishes.
///
/// The session actor calls this one installation so a switch cannot leave one
/// handle pointing at the previous journal.
pub(crate) async fn bind(session: &mut Session, adoption: Adoption) -> BoundSession {
    bind_with(session, adoption, false).await
}

/// Bind an adopted session whose previous producers the runtime already
/// quiesced and live-retired. The shared spawner does not repeat pause, sync,
/// or abandon work the runtime owns at that boundary.
pub(crate) async fn bind_prepared(session: &mut Session, adoption: Adoption) -> BoundSession {
    bind_with(session, adoption, true).await
}

async fn bind_with(
    session: &mut Session,
    adoption: Adoption,
    producers_quiesced: bool,
) -> BoundSession {
    let Adoption {
        id,
        journal,
        projection,
        conversation,
        nested_audit,
        reasoning_history,
        tasks,
        queued,
        queue_paused,
        attachments,
        usage,
        members,
        swarm,
        reasoning,
    } = adoption;

    session
        .agent
        .set_journal(Arc::clone(&journal) as Arc<dyn AgentJournal>);
    session.agent.set_metrics_sink(Some(journal.metrics_sink()));
    session.agent.set_owning_session_id(id.clone());
    session.agent.set_projection(projection);
    session.agent.set_session_id(id.clone());
    session
        .agent
        .set_request_namespace(format!("{id}-{}", uuid::Uuid::new_v4()));
    let paused = if let Some(state) = &session.agents {
        if producers_quiesced {
            state.rebind_prepared(Some(Arc::clone(&journal)), &tasks, members, swarm);
            Default::default()
        } else {
            state
                .rebind_collecting(Some(Arc::clone(&journal)), &tasks, members, swarm)
                .await
        }
    } else {
        Default::default()
    };

    session.conversation = conversation;
    session.nested_audit = nested_audit;
    session.reasoning_history = reasoning_history;
    session.journal = Some(journal);
    // Re-points recall, the image directory, and the process generation at the
    // session every later record belongs to.
    session.set_current_session(Some(id.clone()));

    BoundSession {
        id,
        queued,
        queue_paused,
        attachments,
        usage,
        reasoning,
        paused,
    }
}

/// Whether the session has a model the next request can use.
///
/// The TUI may start without one so `/model` and `/login` remain reachable;
/// prompts are held in the queue until a model is applied.
pub(crate) fn session_has_model(session: &Session) -> bool {
    !session.agent.model().trim().is_empty()
}
