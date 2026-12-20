//! Shared session helpers used by the runtime.
//!
//! Both frontends now drive sessions through [`crate::runtime`]. What remains
//! here are the turn, queue, lifecycle, rewind, fork, swarm and MCP helpers the
//! actor still shares. Task 8 owns the final move and deletion of legacy
//! helpers.

pub(crate) mod handoff;
pub(crate) mod mcp;
pub(crate) mod mode;
pub(crate) mod notices;
pub(crate) mod queue;
pub(crate) mod rewind;
pub(crate) mod session;
pub(crate) mod swarm;
pub(crate) mod turn;
mod warming;

pub(crate) use lifecycle::{
    Adoption, bind as bind_session, bind_prepared as bind_prepared_session, session_has_model,
};
mod lifecycle;
pub(crate) use queue::{Attachments, Queue};
pub(crate) use session::{ResumePolicyError, resume_policy};
pub(crate) use turn::{TurnContext, commit_prompt_message, journal_failure, prepare_turn};
pub(crate) use warming::{Warming, WarmingOutcome};

/// Register the notifier that wakes an idle agent when a background process
/// or member finishes.
pub(crate) fn attach_idle_wake(
    state: &std::sync::Arc<crate::spawner::SpawnerState>,
    wake: std::sync::Arc<tokio::sync::Notify>,
) {
    state.set_idle_wake(wake);
}
