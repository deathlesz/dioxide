use crate::bridge::{
    AgentsSnapshot, ContextSnapshot, EpochGate, ProcessSnapshot, ReasoningSnapshot, TasksSnapshot,
};

use super::AppState;

/// One [`EpochGate`] per session-scoped watch channel in [`crate::bridge::TuiBridge`].
///
/// The driver stamps each of those snapshots with the epoch of the session it
/// was computed for and advances the epoch in step with the `SessionChanged`
/// events it publishes, so a gate drops a snapshot from a session the UI has
/// left and holds one that arrived before its event.
#[derive(Debug, Clone, Default)]
pub(super) struct SessionGates {
    pub(super) reasoning: EpochGate<ReasoningSnapshot>,
    pub(super) context: EpochGate<ContextSnapshot>,
    pub(super) processes: EpochGate<ProcessSnapshot>,
    pub(super) agents: EpochGate<AgentsSnapshot>,
    pub(super) tasks: EpochGate<TasksSnapshot>,
}

impl SessionGates {
    fn applied(&self) -> u64 {
        self.reasoning.applied()
    }
}

impl AppState {
    /// The epoch count of the `SessionChanged` events already applied.
    pub(super) fn applied_session_epochs(&self) -> u64 {
        self.session_gates.applied()
    }

    /// Adopt the epoch of the `SessionChanged` just applied, then apply the
    /// session-scoped snapshots that were held for it.
    pub(super) fn advance_session_epoch(&mut self) -> u64 {
        if let Some(snapshot) = self.session_gates.reasoning.advance() {
            self.set_reasoning(&snapshot);
        }

        if let Some(snapshot) = self.session_gates.context.advance() {
            self.set_context(snapshot);
        }

        if let Some(snapshot) = self.session_gates.processes.advance() {
            self.set_processes(snapshot);
        }

        if let Some(snapshot) = self.session_gates.agents.advance() {
            self.set_agents(snapshot);
        }

        if let Some(snapshot) = self.session_gates.tasks.advance() {
            self.set_tasks(snapshot);
        }

        self.session_gates.applied()
    }
}
