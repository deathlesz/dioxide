use crate::bridge::AgentViewExt;
use std::time::{Duration, Instant};

use dx_core::subagent::ChildStatus;

use crate::bridge::{AgentsSnapshot, TaskView, TasksSnapshot, Versioned};

use super::{AppState, Entry, friendly_tool_name};

/// Child agents and the task graph, as the driver last published them.
#[derive(Debug, Clone)]
pub struct Agents {
    /// Child agents, in start order. Running ones drive the footer count; a
    /// finished one keeps its report so `/agents` can show it.
    pub views: Vec<crate::bridge::AgentView>,
    /// The task graph.
    pub tasks: Vec<TaskView>,
    /// The tool each working member is running right now, from its own events.
    /// It is display detail for the status rows, never a transcript entry.
    pub(crate) current: std::collections::BTreeMap<String, String>,
    /// When each row's `elapsed_ms` was read, by agent id.
    ///
    /// A snapshot dates every row at the same instant; a row the dashboard
    /// synthesises (a spawn or a report) is dated at its own, so dating one row
    /// never moves another row's clock.
    pub(crate) measured: std::collections::BTreeMap<String, Instant>,
    /// When a row no publish dated was read: the fallback anchor for a view a
    /// caller built by hand.
    pub(crate) published_at: Instant,
    /// Model requests each member made since the rows above were published.
    /// Added to the published count, this keeps the step column moving between
    /// publishes; a publish retires them, since it counts them itself.
    pub(crate) steps: std::collections::BTreeMap<String, u32>,
    /// Reasoning a member streamed while its view was closed. Opening the view
    /// mid-stream seeds it so the first chunk is not lost.
    pub(crate) live_reasoning: std::collections::BTreeMap<String, String>,
}

impl Default for Agents {
    fn default() -> Self {
        Self {
            views: Vec::new(),
            tasks: Vec::new(),
            current: std::collections::BTreeMap::new(),
            measured: std::collections::BTreeMap::new(),
            published_at: Instant::now(),
            steps: std::collections::BTreeMap::new(),
            live_reasoning: std::collections::BTreeMap::new(),
        }
    }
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
        let now = Instant::now();

        self.agents.views = snapshot.agents;
        self.agents.published_at = now;
        // Every row in the snapshot was read at this instant; a row that left
        // the roster keeps no anchor.
        self.agents.measured = self
            .agents
            .views
            .iter()
            .map(|view| (view.id.clone(), now))
            .collect();
        // The snapshot's own step counts already include these requests.
        self.agents.steps.clear();
    }

    /// One row's elapsed time as of now.
    ///
    /// The driver publishes an elapsed snapshot, and it only republishes on a
    /// structural change, so a member that works for minutes would otherwise
    /// freeze the column that is meant to prove it is alive. A working member's
    /// clock runs from the instant its own row was read; a sleeping one's stays
    /// at the value it stopped at.
    pub fn agent_elapsed(&self, view: &crate::bridge::AgentView) -> Duration {
        self.agent_elapsed_at(view, Instant::now())
    }

    /// The same elapsed time at a fixed instant, for a test or a benchmark.
    pub fn agent_elapsed_at(&self, view: &crate::bridge::AgentView, now: Instant) -> Duration {
        let measured = Duration::from_millis(u64::try_from(view.elapsed_ms).unwrap_or(u64::MAX));

        if !view.status.is_working() {
            return measured;
        }

        let anchor = self
            .agents
            .measured
            .get(&view.id)
            .copied()
            .unwrap_or(self.agents.published_at);

        measured.saturating_add(now.saturating_duration_since(anchor))
    }

    /// Steps a member has taken as of now.
    ///
    /// The snapshot carries the registry's count at publish time; a member makes
    /// model requests between publishes, and each one is another step.
    pub fn agent_steps(&self, view: &crate::bridge::AgentView) -> u32 {
        let since_publish = self.agents.steps.get(&view.id).copied().unwrap_or(0);

        view.steps.saturating_add(since_publish)
    }

    /// The live elapsed time of the roster row for `agent`, if it has one.
    ///
    /// A view opened from the roster keeps the snapshot value it was built from;
    /// this recomputes it, so a banner can show the clock its row shows.
    pub fn member_elapsed(&self, agent: &str) -> Option<Duration> {
        self.agents
            .views
            .iter()
            .find(|view| view.id == agent)
            .map(|view| self.agent_elapsed(view))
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
        isolation: String,
        worktree: Option<String>,
    ) {
        self.set_status(format!("{agent} started ({role})"));
        self.agents.measured.insert(agent.clone(), Instant::now());
        self.agents.steps.remove(&agent);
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
            swarm: None,
            worktree: worktree.clone(),
            branch: None,
            report: None,
        });
        self.transcript.entries.push(Entry::Agent {
            id: agent,
            role,
            status: ChildStatus::Working,
            isolation,
            worktree,
            branch: None,
            prompt: String::new(),
            report: None,
        });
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

        self.agents.measured.insert(agent.clone(), Instant::now());
        self.agents.steps.remove(&agent);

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
                swarm: None,
                worktree: worktree.clone(),
                branch: branch.clone(),
                report: Some(report.clone()),
            });
        }

        let card = self
            .transcript
            .entries
            .iter()
            .position(|entry| matches!(entry, Entry::Agent { id, .. } if id == &agent));

        if let Some(index) = card {
            if let Some(Entry::Agent {
                status: entry_status,
                report: entry_report,
                worktree: entry_worktree,
                branch: entry_branch,
                ..
            }) = self.transcript.entries.get_mut(index)
            {
                *entry_status = status;
                *entry_report = Some(report);
                entry_worktree.clone_from(&worktree);
                entry_branch.clone_from(&branch);
            }

            // One card changed, so one card is laid out again.
            self.touch_entry(index);
        }

        self.agents.current.remove(&agent);
        self.agents.live_reasoning.remove(&agent);
        self.set_status(format!("{agent} {}", status.as_str()));
    }

    /// A child's own stream is display detail; the parent card is the
    /// transcript. Keeping the latest tool name is enough for a status line
    /// without pulling the child's output across.
    pub(super) fn agent_event(&mut self, agent: String, event: dx_core::event::AgentEvent) {
        match event {
            dx_core::event::AgentEvent::ToolCallStarted { tool, .. } => {
                let label = friendly_tool_name(&tool).into_owned();

                self.agents.current.insert(agent.clone(), label.clone());
                self.set_status(format!("{agent} running {label}"));
            }
            // One model request is one step, the same count the registry
            // publishes, so the column moves while the member works.
            dx_core::event::AgentEvent::ModelStarted { .. } => {
                let steps = self.agents.steps.entry(agent).or_insert(0);

                *steps = steps.saturating_add(1);
            }
            _ => {}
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
        self.agents.steps.remove(&agent);
        self.agents.measured.remove(&agent);
        self.agents.live_reasoning.remove(&agent);

        self.set_status(format!("{agent} removed"));
    }

    /// One task graph row changed: upsert by id.
    pub(super) fn task_changed(
        &mut self,
        id: String,
        title: String,
        state: dx_core::task::TaskState,
        blocked: bool,
    ) {
        let view = TaskView {
            id: id.clone(),
            title,
            state,
            blocked,
            deps: Vec::new(),
        };

        match self.agents.tasks.iter_mut().find(|task| task.id == id) {
            Some(existing) => *existing = view,
            None => self.agents.tasks.push(view),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use dx_core::policy::Mode;
    use dx_core::subagent::ChildStatus;

    use crate::bridge::{AgentView, AgentsSnapshot};
    use crate::state::{AppState, Header};

    fn state() -> AppState {
        AppState::new(Header {
            model: "vendor/model".to_owned(),
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: PathBuf::from("/work/project"),
            launch_dir: PathBuf::from("/work/project"),
            version: "0.1.0".to_owned(),
            branch: None,
        })
    }

    fn view(id: &str, status: ChildStatus, elapsed_ms: u128) -> AgentView {
        AgentView {
            id: id.to_owned(),
            name: None,
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            turns: 1,
            queued: false,
            status,
            elapsed_ms,
            steps: 2,
            swarm: Some("audit".to_owned()),
            worktree: None,
            branch: None,
            report: None,
        }
    }

    #[test]
    fn a_working_members_clock_runs_between_publishes_and_a_sleeping_ones_stops() {
        let mut state = state();

        state.set_agents(AgentsSnapshot {
            agents: vec![
                view("a2", ChildStatus::Working, 780_000),
                view("a3", ChildStatus::Sleeping, 780_000),
            ],
        });

        let published = state.agents.published_at;
        let later = published + Duration::from_secs(309);
        let working = state.agent_elapsed_at(&state.agents.views[0], later);
        let sleeping = state.agent_elapsed_at(&state.agents.views[1], later);

        assert_eq!(working, Duration::from_secs(1_089), "the clock froze");
        assert_eq!(sleeping, Duration::from_secs(780), "a stopped clock moved");
        assert_eq!(
            state.agent_elapsed_at(&state.agents.views[0], published),
            Duration::from_secs(780)
        );
    }

    #[test]
    fn a_publish_restarts_every_clock_from_its_own_elapsed_value() {
        let mut state = state();

        state.set_agents(AgentsSnapshot {
            agents: vec![view("a2", ChildStatus::Working, 60_000)],
        });

        let published = state.agents.published_at;
        let first =
            state.agent_elapsed_at(&state.agents.views[0], published + Duration::from_secs(30));

        // The driver republished: the row now carries a value measured then, so
        // the clock does not count the same seconds twice.
        state.set_agents(AgentsSnapshot {
            agents: vec![view("a2", ChildStatus::Working, 90_000)],
        });

        let republished = state.agents.published_at;
        let second = state.agent_elapsed_at(&state.agents.views[0], republished);

        assert_eq!(first, Duration::from_secs(90));
        assert_eq!(second, Duration::from_secs(90));
        assert!(republished >= published);
    }

    #[test]
    fn a_spawn_dated_row_does_not_move_another_members_clock() {
        use dx_core::event::AgentEvent;

        let mut state = state();

        state.set_agents(AgentsSnapshot {
            agents: vec![view("a3", ChildStatus::Working, 780_000)],
        });

        // The driver read these rows two minutes ago.
        let now = Instant::now();
        state.agents.published_at = now - Duration::from_secs(120);

        for anchor in state.agents.measured.values_mut() {
            *anchor = now - Duration::from_secs(120);
        }

        state.apply_event(AgentEvent::AgentSpawned {
            agent: "a2".to_owned(),
            role: "worker".to_owned(),
            isolation: "shared".to_owned(),
            worktree: None,
        });

        let a3 = state
            .agents
            .views
            .iter()
            .find(|view| view.id == "a3")
            .expect("a3's row");
        let elapsed = state.agent_elapsed_at(a3, now);

        assert_eq!(
            elapsed,
            Duration::from_secs(900),
            "a spawn reset another member's clock"
        );

        let a2 = state
            .agents
            .views
            .iter()
            .find(|view| view.id == "a2")
            .expect("a2's row");

        assert!(
            state.agent_elapsed_at(a2, now) < Duration::from_secs(1),
            "the new row started with someone else's elapsed"
        );
    }

    #[test]
    fn a_member_view_finds_live_elapsed_for_its_roster_row() {
        let mut state = state();

        state.set_agents(AgentsSnapshot {
            agents: vec![view("a2", ChildStatus::Working, 12_000)],
        });

        for anchor in state.agents.measured.values_mut() {
            *anchor -= Duration::from_secs(10);
        }

        let elapsed = state.member_elapsed("a2").expect("a roster row");

        assert!(elapsed >= Duration::from_secs(22), "{elapsed:?}");
        assert!(state.member_elapsed("a9").is_none());
    }
}
