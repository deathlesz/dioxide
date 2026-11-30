use dx_core::subagent::ChildStatus;

use crate::bridge::{AgentsSnapshot, TaskView, TasksSnapshot, Versioned};

use super::{AppState, Entry, friendly_tool_name};

/// Child agents and the task graph, as the driver last published them.
#[derive(Debug, Clone, Default)]
pub struct Agents {
    /// Child agents, in start order. Running ones drive the footer count; a
    /// finished one keeps its report so `/agents` can show it.
    pub views: Vec<crate::bridge::AgentView>,
    /// The task graph.
    pub tasks: Vec<TaskView>,
    /// The tool each working member is running right now, from its own events.
    /// It is display detail for the status rows, never a transcript entry.
    pub(crate) current: std::collections::BTreeMap<String, String>,
}

/// What a finished child agent reports about itself.
pub(super) struct AgentReport {
    pub(super) agent: String,
    pub(super) role: String,
    pub(super) status: ChildStatus,
    pub(super) summary: String,
    pub(super) steps: u32,
    pub(super) worktree: Option<String>,
    pub(super) branch: Option<String>,
    pub(super) elapsed_ms: u64,
}

impl AppState {
    /// Replace the agent rows from the driver.
    pub fn apply_agents(&mut self, snapshot: Versioned<AgentsSnapshot>) {
        if let Some(snapshot) = self.session_gates.agents.offer(snapshot) {
            self.set_agents(snapshot);
        }
    }

    pub(super) fn set_agents(&mut self, snapshot: AgentsSnapshot) {
        self.agents.views = snapshot.agents;
    }

    /// Replace the task rows from the driver.
    pub fn apply_tasks(&mut self, snapshot: Versioned<TasksSnapshot>) {
        if let Some(snapshot) = self.session_gates.tasks.offer(snapshot) {
            self.set_tasks(snapshot);
        }
    }

    pub(super) fn set_tasks(&mut self, snapshot: TasksSnapshot) {
        self.agents.tasks = snapshot.tasks;
    }

    /// A child agent started: one footer row and one transcript card.
    pub(super) fn agent_spawned(
        &mut self,
        agent: String,
        role: String,
        task: Option<String>,
        isolation: String,
        worktree: Option<String>,
    ) {
        self.set_status(format!("{agent} started ({role})"));
        self.agents.views.push(crate::bridge::AgentView {
            id: agent.clone(),
            name: None,
            group: None,
            role: role.clone(),
            model: self.header.model.clone(),
            turns: 0,
            queued: false,
            status: ChildStatus::Working,
            elapsed_ms: 0,
            steps: 0,
            task: task.clone(),
            swarm: false,
            worktree: worktree.clone(),
            branch: None,
            report: None,
        });
        self.transcript.entries.push(Entry::Agent {
            id: agent,
            role,
            status: ChildStatus::Working,
            isolation,
            task,
            worktree,
            branch: None,
            prompt: String::new(),
            report: None,
        });
        self.transcript.generation = self.transcript.generation.wrapping_add(1);
    }

    /// A child agent finished: its row and its card both carry the report.
    pub(super) fn agent_finished(&mut self, finished: AgentReport) {
        let AgentReport {
            agent,
            role,
            status,
            summary,
            steps,
            worktree,
            branch,
            elapsed_ms,
        } = finished;
        let detail = format!(
            "{} after {steps} step{} in {} ms",
            status.as_str(),
            if steps == 1 { "" } else { "s" },
            elapsed_ms
        );
        let report = if summary.trim().is_empty() {
            detail
        } else {
            format!("{detail}\n\n{summary}")
        };

        if let Some(view) = self.agents.views.iter_mut().find(|view| view.id == agent) {
            view.status = status;
            view.elapsed_ms = u128::from(elapsed_ms);
            view.steps = steps;
            view.worktree.clone_from(&worktree);
            view.branch.clone_from(&branch);
            view.report = Some(report.clone());
        } else {
            self.agents.views.push(crate::bridge::AgentView {
                id: agent.clone(),
                name: None,
                group: None,
                role: role.clone(),
                model: self.header.model.clone(),
                turns: 1,
                queued: false,
                status,
                elapsed_ms: u128::from(elapsed_ms),
                steps,
                task: None,
                swarm: false,
                worktree: worktree.clone(),
                branch: branch.clone(),
                report: Some(report.clone()),
            });
        }

        if let Some(Entry::Agent {
            status: entry_status,
            report: entry_report,
            worktree: entry_worktree,
            branch: entry_branch,
            ..
        }) = self
            .transcript
            .entries
            .iter_mut()
            .find(|entry| matches!(entry, Entry::Agent { id, .. } if id == &agent))
        {
            *entry_status = status;
            *entry_report = Some(report);
            entry_worktree.clone_from(&worktree);
            entry_branch.clone_from(&branch);
        }

        self.agents.current.remove(&agent);
        self.set_status(format!("{agent} {}", status.as_str()));
        self.transcript.generation = self.transcript.generation.wrapping_add(1);
    }

    /// A child's own stream is display detail; the parent card is the
    /// transcript. Keeping the latest tool name is enough for a status line
    /// without pulling the child's output across.
    pub(super) fn agent_event(&mut self, agent: String, event: dx_core::event::AgentEvent) {
        if let dx_core::event::AgentEvent::ToolCallStarted { tool, .. } = event {
            let label = friendly_tool_name(&tool).into_owned();

            self.agents.current.insert(agent.clone(), label.clone());
            self.set_status(format!("{agent} running {label}"));
        }
    }

    /// A member's state changed. The row is the whole display for now: the
    /// agent drawer owns the detail a later screen adds.
    pub(super) fn member_state(&mut self, agent: String, status: ChildStatus, queued: bool) {
        // The view owns the label ("sleeping (queued)"), so the status line and
        // the row it describes cannot disagree.
        let label = {
            let view = self.agents.views.iter_mut().find(|view| view.id == agent);

            match view {
                Some(view) => {
                    view.status = status;
                    view.queued = queued;

                    view.status_label().to_owned()
                }
                None => status.as_str().to_owned(),
            }
        };

        if !status.is_working() {
            self.agents.current.remove(&agent);
        }

        self.set_status(format!("{agent} {label}"));
    }

    /// A member was removed. Its row stays so the removal is visible; the
    /// journal, worktree, and branch are untouched.
    pub(super) fn member_removed(&mut self, agent: String) {
        if let Some(view) = self.agents.views.iter_mut().find(|view| view.id == agent) {
            view.status = ChildStatus::Removed;
            view.queued = false;
        }

        self.agents.current.remove(&agent);

        self.set_status(format!("{agent} removed"));
    }

    /// One task graph row changed: upsert by id.
    pub(super) fn task_changed(
        &mut self,
        id: String,
        title: String,
        state: dx_core::task::TaskState,
        blocked: bool,
        owner: Option<String>,
    ) {
        let view = TaskView {
            id: id.clone(),
            title,
            state,
            blocked,
            owner,
            deps: Vec::new(),
        };

        match self.agents.tasks.iter_mut().find(|task| task.id == id) {
            Some(existing) => *existing = view,
            None => self.agents.tasks.push(view),
        }
    }
}
