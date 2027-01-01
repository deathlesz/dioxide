//! Session-local activity drawer state and snapshot navigation.

use std::collections::BTreeMap;

use crate::bridge::AgentViewExt;
use crate::bridge::{McpAction, McpLifecycle, ProcessReply, TuiCommand};
use crate::state::{AppState, DownView};
use dx_core::event::ProcessState;
use dx_core::task::TaskState;
use ratatui::crossterm::event::KeyCode;

/// Actions a drawer row currently offers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct RowActions {
    pub stop: bool,
    pub resume: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct Activity {
    pub open: bool,
    pub view: DownView,
    pub last: Option<DownView>,
    pub tab_hits: Vec<(std::ops::Range<u16>, DownView)>,
    forced: Option<DownView>,
    pub area: Option<ratatui::layout::Rect>,
    selected: BTreeMap<DownView, String>,
    pub detail: Option<(u64, String)>,
    pub output: Option<String>,
    pub detail_scroll: usize,
    pub stop_message: Option<String>,
    pub confirm: Option<String>,
    pub pending: Option<String>,
    pub pending_resume: bool,
    pub pending_generation: u64,
    confirm_epoch: u64,
    confirm_generation: u64,
    sequence: u64,
}

impl Default for Activity {
    fn default() -> Self {
        Self {
            open: false,
            view: DownView::Agents,
            last: None,
            tab_hits: Vec::new(),
            forced: None,
            area: None,
            selected: BTreeMap::new(),
            detail: None,
            output: None,
            detail_scroll: 0,
            stop_message: None,
            confirm: None,
            pending: None,
            pending_resume: false,
            pending_generation: 0,
            confirm_epoch: 0,
            confirm_generation: 0,
            sequence: 0,
        }
    }
}

pub(crate) struct Row<'a> {
    pub id: &'a str,
    pub name: String,
    pub status: String,
    /// A running process or a working member.
    pub running: bool,
    pub elapsed_ms: Option<u128>,
    pub meta: String,
    pub actions: RowActions,
    pub generation: u64,
}

/// The status word shown for a task state.
pub(crate) fn task_status_label(state: TaskState) -> &'static str {
    match state {
        TaskState::Pending => "pending",
        TaskState::InProgress => "in progress",
        TaskState::Completed => "completed",
        TaskState::Cancelled => "cancelled",
    }
}

/// The status word shown for an MCP server lifecycle.
pub(crate) fn mcp_status_label(state: McpLifecycle) -> &'static str {
    state.label()
}

/// Only a running server can be stopped; only a user-stopped server can be
/// resumed. Disabled, untrusted and failed servers stay non-actionable.
pub(crate) fn mcp_actions(actions: crate::bridge::McpActions) -> RowActions {
    RowActions {
        stop: actions.stop,
        resume: actions.resume,
    }
}

pub(crate) fn process_name(process: &crate::bridge::ProcessView) -> &str {
    process
        .name
        .as_deref()
        .into_iter()
        .chain([process.command.as_str()])
        .map(str::trim)
        .find(|name| !name.is_empty() && *name != process.id)
        .unwrap_or("process")
}

fn process_meta(process: &crate::bridge::ProcessView) -> String {
    let mut parts = Vec::new();

    if process.total_bytes > 0 {
        parts.push(format!("{} B", process.total_bytes));
    }

    if let Some(code) = process.exit_code {
        parts.push(format!("exit {code}"));
    }

    if process.truncated {
        parts.push("truncated".to_owned());
    }

    parts.join(" · ")
}

impl AppState {
    pub(crate) fn steer_agent(
        &mut self,
        address: &str,
        commands: &crate::bridge::TuiCommandSender,
    ) {
        if self
            .agents
            .live()
            .any(|agent| agent.id == address && agent.name.is_none())
        {
            self.show_member(address, commands);
            return;
        }

        self.input.set_text(format!("@{address} {}", self.input()));
        self.set_status(format!("steering @{address}"));
        self.refresh_completions();
    }

    pub(crate) fn drawer_view(&self) -> Option<DownView> {
        if self.board.open {
            return Some(match self.board.pane {
                crate::board::Pane::Feed => DownView::Board,
                crate::board::Pane::Roster => DownView::Agents,
            });
        }
        (self.activity.open && self.activity.view != DownView::Mcp).then_some(self.activity.view)
    }

    pub(crate) fn drawer_tabs(&self) -> Vec<DownView> {
        let swarm = self.swarm.is_some();
        let forced = self.drawer_view().and(self.activity.forced);
        [
            (DownView::Board, swarm),
            (
                DownView::Agents,
                swarm || self.agents.live().next().is_some(),
            ),
            (DownView::Tasks, !self.agents.tasks.is_empty()),
            (DownView::Processes, !self.processes.views.is_empty()),
        ]
        .into_iter()
        .filter_map(|(view, available)| (available || forced == Some(view)).then_some(view))
        .collect()
    }

    pub(crate) fn open_drawer(
        &mut self,
        view: DownView,
        commands: &crate::bridge::TuiCommandSender,
    ) {
        self.clear_notice();
        self.activity.forced = None;
        if view == DownView::Mcp {
            self.open_activity(view);
            return;
        }
        if !self.drawer_tabs().contains(&view) {
            self.activity.forced = Some(view);
        }
        self.select_drawer(view, commands);
    }

    pub(crate) fn select_drawer(
        &mut self,
        view: DownView,
        commands: &crate::bridge::TuiCommandSender,
    ) {
        use crate::board::Pane;
        self.activity.last = Some(view);
        self.board.close_reader();
        if view == DownView::Board || (view == DownView::Agents && self.swarm.is_some()) {
            self.activity.detail = None;
            self.activity.output = None;
            self.board.pane = if view == DownView::Board {
                Pane::Feed
            } else {
                Pane::Roster
            };
            crate::board::open_board(self);
        } else {
            self.open_activity(view);
            if view == DownView::Processes {
                let _ = commands.send(TuiCommand::ProcessList);
            }
        }
    }

    pub(crate) fn switch_drawer(
        &mut self,
        view: DownView,
        commands: &crate::bridge::TuiCommandSender,
    ) {
        if self.activity.confirm.is_none()
            && !self.board.filtering
            && self.drawer_view() != Some(view)
        {
            self.select_drawer(view, commands);
        }
    }

    pub(crate) fn reconcile_drawer(&mut self, commands: &crate::bridge::TuiCommandSender) {
        let Some(view) = self.drawer_view() else {
            return;
        };
        let tabs = self.drawer_tabs();
        if !tabs.contains(&view) {
            self.activity.confirm = None;
            self.board.filtering = false;
            if let Some(first) = tabs.first() {
                self.select_drawer(*first, commands);
            } else {
                self.activity.open = false;
                self.board.open = false;
            }
        } else if view == DownView::Agents && self.board.open != self.swarm.is_some() {
            self.select_drawer(view, commands);
        }
    }

    pub(crate) fn drawer_tab_key(
        &mut self,
        key: KeyCode,
        commands: &crate::bridge::TuiCommandSender,
    ) -> bool {
        let Some(step) = crate::state::tab_step(key) else {
            return false;
        };
        let Some(view) = self.drawer_view() else {
            return false;
        };
        let tabs = self.drawer_tabs();
        if let Some(i) = tabs.iter().position(|v| *v == view) {
            let next = (i as isize + step).rem_euclid(tabs.len() as isize) as usize;
            self.switch_drawer(tabs[next], commands);
        }
        true
    }
}

impl Activity {
    pub fn open(state: &mut AppState, view: DownView) {
        debug_assert_ne!(view, DownView::Board, "the board opens through open_board");
        state.board.open = false;
        let pending = if view == DownView::Processes {
            state.processes.pending_stop.clone()
        } else {
            None
        };
        let drawer = &mut state.activity;
        drawer.view = view;
        drawer.confirm = None;
        drawer.confirm_epoch = 0;
        drawer.confirm_generation = 0;
        drawer.detail = None;
        drawer.output = None;
        drawer.detail_scroll = 0;
        drawer.stop_message = None;
        drawer.pending = pending;
        drawer.pending_resume = false;
        drawer.pending_generation = 0;
        drawer.sequence = drawer.sequence.wrapping_add(1);
        drawer.open = true;
        drawer.area = None;
        Self::remember_selection(state);
    }

    pub fn shown(&self) -> bool {
        self.open && self.area.is_none_or(|area| !area.is_empty())
    }

    pub fn reset(&mut self) {
        *self = Self {
            sequence: self.sequence,
            ..Self::default()
        };
    }

    pub fn rows<'a>(&self, state: &'a AppState) -> Vec<Row<'a>> {
        let mut rows: Vec<Row<'a>> = match self.view {
            DownView::Processes => state
                .processes
                .views
                .iter()
                .map(|process| {
                    let running = process.state == ProcessState::Running;
                    let name = process_name(process).to_owned();

                    Row {
                        id: &process.id,
                        name,
                        status: process.state.as_str().to_owned(),
                        running,
                        elapsed_ms: Some(process.elapsed_ms),
                        meta: process_meta(process),
                        actions: RowActions {
                            stop: running,
                            resume: false,
                        },
                        generation: process.session_generation,
                    }
                })
                .collect(),
            DownView::Tasks => state
                .agents
                .tasks
                .iter()
                .map(|task| {
                    let title = task.title.trim();
                    let name = if title.is_empty() {
                        task.id.clone()
                    } else {
                        format!("{} {title}", task.id)
                    };
                    let meta = if task.deps.is_empty() {
                        String::new()
                    } else {
                        format!("↳ {}", task.deps.join(", "))
                    };

                    Row {
                        id: &task.id,
                        name,
                        status: task_status_label(task.state).to_owned(),
                        running: task.state == TaskState::InProgress,
                        elapsed_ms: None,
                        meta,
                        actions: RowActions::default(),
                        generation: 0,
                    }
                })
                .collect(),
            DownView::Mcp => state
                .discovery
                .mcp
                .iter()
                .map(|server| {
                    let meta = match server.state {
                        McpLifecycle::Stopping { active_calls } if active_calls > 0 => {
                            format!(
                                "{active_calls} active call{}",
                                if active_calls == 1 { "" } else { "s" }
                            )
                        }
                        _ if !server.tools.is_empty() => {
                            format!(
                                "{} tool{}",
                                server.tools.len(),
                                if server.tools.len() == 1 { "" } else { "s" }
                            )
                        }
                        _ => String::new(),
                    };

                    Row {
                        id: &server.name,
                        name: server.name.clone(),
                        status: mcp_status_label(server.state).to_owned(),
                        running: server.state == McpLifecycle::Running,
                        elapsed_ms: None,
                        meta,
                        actions: mcp_actions(server.actions),
                        generation: server.generation,
                    }
                })
                .collect(),
            DownView::Agents => state
                .agents
                .live()
                .map(|agent| {
                    let id = agent.name.as_deref().unwrap_or(&agent.id);

                    Row {
                        id,
                        name: agent.drawer_label(),
                        status: agent.status_label().to_owned(),
                        running: agent.status.is_working(),
                        elapsed_ms: Some(state.agent_elapsed(agent).as_millis()),
                        meta: if agent.name.is_some() {
                            agent.role.clone()
                        } else {
                            String::new()
                        },
                        actions: RowActions::default(),
                        generation: 0,
                    }
                })
                .collect(),
            DownView::Board => Vec::new(),
        };
        if matches!(self.view, DownView::Agents | DownView::Processes) {
            rows.sort_by_key(|row| !row.running);
        }
        rows
    }

    pub fn remember_selection(state: &mut AppState) {
        if !state.activity.open {
            return;
        }
        let view = state.activity.view;
        let id = {
            let rows = state.activity.rows(state);
            let selected = state.activity.selected(&rows);
            rows.get(selected).map(|row| row.id.to_owned())
        };
        match id {
            Some(id) => {
                state.activity.selected.insert(view, id);
            }
            None => {
                state.activity.selected.remove(&view);
            }
        }
    }

    pub fn selected(&self, rows: &[Row<'_>]) -> usize {
        let id = self.selected.get(&self.view).map(String::as_str);
        rows.iter().position(|row| Some(row.id) == id).unwrap_or(0)
    }

    pub fn accept(&mut self, reply: ProcessReply) {
        let reply = match reply {
            ProcessReply::Detail(reply) => reply,
            ProcessReply::Stop { id, error, .. } => {
                if self.pending.as_deref() == Some(&id) {
                    self.pending = None;
                    self.stop_message =
                        error.map(|error| format!("Could not stop process: {error}"));
                }
                return;
            }
        };
        if self.open
            && self.view == DownView::Processes
            && self
                .detail
                .as_ref()
                .is_some_and(|(request, id)| *request == reply.request && *id == reply.id)
        {
            self.output = Some(reply.text);
        }
    }

    pub fn key(state: &mut AppState, key: KeyCode, commands: &crate::bridge::TuiCommandSender) {
        if state.drawer_tab_key(key, commands) {
            return;
        }
        let mut drawer = std::mem::take(&mut state.activity);
        // The rows borrow the state, so the actions below are collected and
        // applied once the drawer is back in place.
        let mut open_member = None;
        let mut prefill = None;
        let mut expected_stop = None;
        let rows = drawer.rows(state);
        let index = drawer.selected(&rows);
        let selected = rows.get(index);
        let detail_row = drawer
            .detail
            .as_ref()
            .and_then(|(_, id)| rows.iter().find(|row| row.id == id));
        if drawer.view == DownView::Mcp
            && let Some(id) = drawer.pending.as_deref()
            && rows
                .iter()
                .all(|row| row.id != id || row.generation != drawer.pending_generation)
        {
            drawer.pending = None;
            drawer.pending_resume = false;
            drawer.pending_generation = 0;
        }
        let process_pending = drawer.pending.is_some() || state.processes.pending_stop.is_some();
        let mcp_pending = drawer.pending.is_some();
        let stop_pending = match drawer.view {
            DownView::Processes => process_pending,
            DownView::Mcp => mcp_pending,
            _ => false,
        };

        if let Some(id) = drawer.confirm.clone() {
            match key {
                KeyCode::Esc => drawer.confirm = None,
                KeyCode::Enter => {
                    drawer.confirm = None;
                    let epoch_ok = state.session_epoch() == drawer.confirm_epoch;
                    let live = rows.iter().find(|row| row.id == id);
                    match drawer.view {
                        DownView::Processes => {
                            let current = live.is_some_and(|row| {
                                row.actions.stop && row.generation == drawer.confirm_generation
                            });
                            if epoch_ok && current && !process_pending {
                                let _ = commands.send(TuiCommand::ProcessStop(id.clone()));
                                drawer.pending = Some(id.clone());
                                drawer.pending_resume = false;
                                drawer.pending_generation = 0;
                                expected_stop = Some(id);
                            } else {
                                drawer.stop_message =
                                    Some("Process is no longer running".to_owned());
                            }
                        }
                        DownView::Mcp => {
                            let current = live.is_some_and(|row| {
                                row.actions.stop && row.generation == drawer.confirm_generation
                            });
                            if epoch_ok && current && !mcp_pending {
                                let command = TuiCommand::McpAction {
                                    epoch: drawer.confirm_epoch,
                                    server: id.clone(),
                                    generation: drawer.confirm_generation,
                                    action: McpAction::Stop,
                                };
                                if commands.send(command).is_ok() {
                                    drawer.pending = Some(id.clone());
                                    drawer.pending_resume = false;
                                    drawer.pending_generation = drawer.confirm_generation;
                                } else {
                                    drawer.stop_message =
                                        Some("Could not request process stop".to_owned());
                                }
                            } else {
                                drawer.stop_message =
                                    Some("Process is no longer running".to_owned());
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        } else if key == KeyCode::Char('s')
            && matches!(drawer.view, DownView::Processes | DownView::Mcp)
            && !stop_pending
        {
            // Stop handling runs before detail key routing so a running process
            // or server can be stopped from either the list or its details.
            let target = if drawer.detail.is_some() {
                detail_row
            } else {
                selected
            };
            if let Some(row) = target.filter(|row| row.actions.stop) {
                drawer.stop_message = None;
                drawer.confirm = Some(row.id.to_owned());
                drawer.confirm_epoch = state.session_epoch();
                drawer.confirm_generation = row.generation;
            }
        } else if key == KeyCode::Char('r') && drawer.view == DownView::Mcp && !mcp_pending {
            let target = if drawer.detail.is_some() {
                detail_row
            } else {
                selected
            };
            if let Some(row) = target.filter(|row| row.actions.resume) {
                let command = TuiCommand::McpAction {
                    epoch: state.session_epoch(),
                    server: row.id.to_owned(),
                    generation: row.generation,
                    action: McpAction::Resume,
                };
                if commands.send(command).is_ok() {
                    drawer.stop_message = None;
                    drawer.pending = Some(row.id.to_owned());
                    drawer.pending_resume = true;
                    drawer.pending_generation = row.generation;
                } else {
                    drawer.stop_message = Some(format!("could not request resume for {}", row.id));
                }
            }
        } else if drawer.detail.is_some() || drawer.output.is_some() {
            match key {
                KeyCode::Esc => {
                    drawer.detail = None;
                    drawer.output = None;
                    drawer.detail_scroll = 0;
                    drawer.sequence = drawer.sequence.wrapping_add(1);
                }
                KeyCode::Up => drawer.detail_scroll = drawer.detail_scroll.saturating_sub(1),
                KeyCode::Down => drawer.detail_scroll = drawer.detail_scroll.saturating_add(1),
                _ => {}
            }
        } else if key == KeyCode::Esc {
            drawer.open = false;
            drawer.confirm = None;
            drawer.detail = None;
            drawer.output = None;
            drawer.detail_scroll = 0;
            drawer.stop_message = None;
            drawer.sequence = drawer.sequence.wrapping_add(1);
        } else {
            match key {
                KeyCode::Up | KeyCode::Down => {
                    let next = if key == KeyCode::Up {
                        index.saturating_sub(1)
                    } else {
                        index.saturating_add(1)
                    };
                    if let Some(row) = rows.get(next.min(rows.len().saturating_sub(1))) {
                        let view = drawer.view;
                        drawer.selected.insert(view, row.id.to_owned());
                    }
                }
                KeyCode::Enter => {
                    if let Some(row) = selected {
                        let view = drawer.view;
                        drawer.selected.insert(view, row.id.to_owned());
                        match drawer.view {
                            DownView::Processes => {
                                drawer.sequence = drawer.sequence.wrapping_add(1);
                                drawer.detail = Some((drawer.sequence, row.id.to_owned()));
                                drawer.output = None;
                                drawer.detail_scroll = 0;
                                drawer.stop_message = None;
                                let _ = commands.send(TuiCommand::InspectProcess {
                                    request: drawer.sequence,
                                    id: row.id.to_owned(),
                                });
                            }
                            DownView::Agents => {
                                if let Some(agent) = state
                                    .agents
                                    .live()
                                    .find(|agent| agent.address() == row.id)
                                    .map(|agent| agent.id.clone())
                                {
                                    // An agent row opens the member's own conversation;
                                    // its report is already a card in the transcript.
                                    open_member = Some(agent);
                                }
                            }
                            DownView::Tasks | DownView::Mcp => {
                                drawer.sequence = drawer.sequence.wrapping_add(1);
                                drawer.detail = Some((drawer.sequence, row.id.to_owned()));
                                drawer.output = None;
                                drawer.detail_scroll = 0;
                                drawer.stop_message = None;
                            }
                            DownView::Board => {}
                        }
                    }
                }
                KeyCode::Char('m') if drawer.view == DownView::Agents => {
                    if let Some(row) = selected {
                        drawer.open = false;
                        prefill = Some(row.id.to_owned());
                    }
                }
                _ => {}
            }
        }
        state.activity = drawer;
        if let Some(id) = expected_stop {
            state.expect_process_stop(id);
        }

        if let Some(agent) = open_member {
            state.show_member(&agent, commands);

            return;
        }

        if let Some(address) = prefill {
            state.steer_agent(&address, commands);

            return;
        }

        Self::remember_selection(state);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dx_core::event::ProcessState;
    use dx_core::policy::Mode;
    use dx_core::subagent::ChildStatus;
    use dx_core::task::TaskState;
    use ratatui::crossterm::event::KeyCode;

    use super::Activity;
    use crate::bridge::{
        AgentView, McpActions, McpLifecycle, McpServerRow, McpSnapshot, ProcessReply, ProcessView,
        TaskView, TuiCommand, Versioned,
    };
    use crate::state::{AppState, DownView, Entry, Header};

    fn fixture() -> AppState {
        let mut state = AppState::new(Header {
            model: "vendor/model".to_owned(),
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: PathBuf::from("/work/project"),
            launch_dir: PathBuf::from("/work/project"),
            version: "0.1.0".to_owned(),
            branch: None,
        });
        state.processes.views = vec![ProcessView {
            session_generation: 0,
            name: None,
            id: "process-1".to_owned(),
            command: "cargo test".to_owned(),
            state: ProcessState::Running,
            exit_code: None,
            signal: None,
            elapsed_ms: 0,
            total_bytes: 0,
            truncated: false,
            output_incomplete: false,
            cleanup_error: None,
        }];
        Activity::open(&mut state, DownView::Processes);

        state
    }

    fn screen(state: &mut AppState, width: u16, height: u16) -> String {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
        let mut layout = crate::ui::TranscriptLayout::default();

        terminal
            .draw(|frame| crate::ui::render(frame, state, &mut layout))
            .expect("draw succeeds");

        let buffer = terminal.backend().buffer();
        let mut screen = String::new();

        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                screen.push_str(buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "));
            }
            screen.push('\n');
        }

        screen
    }

    fn process(id: &str, command: &str, state: ProcessState) -> ProcessView {
        ProcessView {
            session_generation: 0,
            name: None,
            id: id.to_owned(),
            command: command.to_owned(),
            state,
            exit_code: None,
            signal: None,
            elapsed_ms: 1_000,
            total_bytes: 0,
            truncated: false,
            output_incomplete: false,
            cleanup_error: None,
        }
    }

    #[test]
    fn drawer_stop_confirms_through_reply() {
        assert!(!screen(&mut fixture(), 80, 24).contains("process-1"));
        for (name, stopped, error, expected) in [
            (
                "a confirmed stop",
                Some(ProcessState::Exited),
                None,
                "cargo test stopped (exited)",
            ),
            (
                "a failed stop",
                None,
                Some("no such process"),
                "could not stop cargo test: no such process",
            ),
        ] {
            let mut state = fixture();
            let (commands, mut received) = crate::bridge::command_channel();

            Activity::key(&mut state, KeyCode::Char('s'), &commands);
            assert_eq!(
                state.activity.confirm.as_deref(),
                Some("process-1"),
                "{name}"
            );

            Activity::key(&mut state, KeyCode::Enter, &commands);
            assert_eq!(
                received.try_recv(),
                Ok(TuiCommand::ProcessStop("process-1".to_owned())),
                "{name}"
            );
            assert_eq!(
                state.processes.pending_stop.as_deref(),
                Some("process-1"),
                "{name}: the drawer stop was not remembered"
            );

            state.apply_process_reply(Versioned::new(
                0,
                ProcessReply::Stop {
                    id: "process-1".to_owned(),
                    state: stopped,
                    error: error.map(str::to_owned),
                },
            ));

            assert_eq!(
                state.transcript.entries.last(),
                Some(&Entry::Info(expected.to_owned())),
                "{name}"
            );
            assert!(state.processes.pending_stop.is_none(), "{name}");
            assert!(state.activity.pending.is_none(), "{name}");
            assert!(
                state
                    .transcript
                    .entries
                    .iter()
                    .filter(|entry| matches!(entry, Entry::Info(_)))
                    .count()
                    == 1,
                "{name}: the stop confirmation was repeated"
            );
        }
    }

    #[test]
    fn self_member_closes_activity_drawer_without_reopening() {
        let mut state = AppState::new(Header {
            model: "vendor/model".to_owned(),
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: PathBuf::from("/work/project"),
            launch_dir: PathBuf::from("/work/project"),
            version: "0.1.0".to_owned(),
            branch: None,
        });
        let agent = AgentView {
            id: "a2".to_owned(),
            name: Some("worker".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status: ChildStatus::Working,
            elapsed_ms: 0,
            steps: 0,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        };
        state.agents.views = vec![agent.clone()];
        state.open_member(&agent);
        let stack = state.previous_views.len();
        let generation = state.member.as_ref().expect("member").open_generation;
        Activity::open(&mut state, DownView::Agents);
        assert!(state.activity.open);
        let (commands, mut received) = crate::bridge::command_channel();

        Activity::key(&mut state, KeyCode::Enter, &commands);

        assert!(!state.activity.open, "self member left the drawer open");
        assert_eq!(
            state.member.as_ref().expect("member").agent,
            "a2",
            "self member changed destination"
        );
        assert_eq!(
            state.member.as_ref().expect("member").open_generation,
            generation
        );
        assert_eq!(state.previous_views.len(), stack);
        assert!(received.try_recv().is_err(), "self member sent a request");
    }

    #[test]
    fn drawer_tabs_include_retained_processes() {
        let mut state = fixture();
        state.processes.views[0].state = ProcessState::Exited;
        assert_eq!(state.down_view(), Some(DownView::Processes));
        state.processes.views.clear();
        assert_eq!(state.down_view(), None);
    }

    #[test]
    fn drawer_tabs_leave_details_but_not_confirmations() {
        let mut state = fixture();
        let (commands, _) = crate::bridge::command_channel();
        state.open_drawer(DownView::Tasks, &commands);
        Activity::key(&mut state, KeyCode::Right, &commands);
        assert_eq!(state.drawer_view(), Some(DownView::Processes));
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert!(state.activity.detail.is_some());
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        Activity::key(&mut state, KeyCode::Left, &commands);
        assert_eq!(state.drawer_view(), Some(DownView::Processes));
        Activity::key(&mut state, KeyCode::Esc, &commands);
        Activity::key(&mut state, KeyCode::Left, &commands);
        assert_eq!(state.drawer_view(), Some(DownView::Tasks));
        assert!(state.activity.detail.is_none());
    }

    #[test]
    fn process_drawer_stop_requires_confirmation() {
        let mut state = fixture();
        state.processes.views = vec![
            process("process-a", "cargo test", ProcessState::Running),
            process("process-b", "cargo build", ProcessState::Running),
        ];
        Activity::open(&mut state, DownView::Processes);
        let (commands, mut received) = crate::bridge::command_channel();

        state.processes.views[0].name = Some("unit tests".into());
        let rows = state.activity.rows(&state);
        assert_eq!(rows[0].name, "unit tests");
        assert_eq!(rows[1].name, "cargo build");

        // From the list: `s` then Esc cancels without sending anything.
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        assert_eq!(state.activity.confirm.as_deref(), Some("process-a"));
        Activity::key(&mut state, KeyCode::Esc, &commands);
        assert!(state.activity.confirm.is_none());
        assert!(received.try_recv().is_err(), "Esc sent a stop");

        // From the list: `s` then Enter sends exactly one ProcessStop for the
        // confirmed running ID, and duplicates are rejected while pending.
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::ProcessStop("process-a".to_owned()))
        );
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        assert!(
            state.activity.confirm.is_none(),
            "a duplicate confirm was armed"
        );
        assert!(received.try_recv().is_err(), "a duplicate stop was sent");

        // The reply clears the pending state and the output stays available.
        state.apply_process_reply(Versioned::new(
            0,
            ProcessReply::Stop {
                id: "process-a".to_owned(),
                state: Some(ProcessState::Exited),
                error: None,
            },
        ));
        assert!(state.activity.pending.is_none());
        assert!(state.processes.pending_stop.is_none());

        // From the details: Enter opens the output, `s` then Esc cancels, and
        // `s` then Enter stops the selected running process.
        let mut state = fixture();
        state.processes.views = vec![
            process("process-a", "cargo test", ProcessState::Running),
            process("process-b", "cargo build", ProcessState::Running),
        ];
        Activity::open(&mut state, DownView::Processes);
        let (commands, mut received) = crate::bridge::command_channel();
        Activity::key(&mut state, KeyCode::Enter, &commands);
        let Ok(TuiCommand::InspectProcess { request, id }) = received.try_recv() else {
            panic!("expected a detail request")
        };
        assert_eq!(id, "process-a");
        state.apply_process_reply(Versioned::new(
            0,
            ProcessReply::Detail(crate::bridge::ProcessDetail {
                request,
                id: id.clone(),
                text: "process output line".to_owned(),
            }),
        ));
        assert_eq!(
            state.activity.output.as_deref(),
            Some("process output line")
        );
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        Activity::key(&mut state, KeyCode::Esc, &commands);
        assert!(state.activity.confirm.is_none());
        assert!(received.try_recv().is_err());
        assert_eq!(
            state.activity.output.as_deref(),
            Some("process output line")
        );

        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::ProcessStop("process-a".to_owned()))
        );
        state.apply_process_reply(Versioned::new(
            0,
            ProcessReply::Stop {
                id: "process-a".to_owned(),
                state: Some(ProcessState::Exited),
                error: None,
            },
        ));
        state.apply_processes(Versioned::new(
            0,
            crate::bridge::ProcessSnapshot::Loaded {
                processes: vec![process("process-a", "cargo test", ProcessState::Exited)],
            },
        ));
        assert_eq!(
            state.activity.output.as_deref(),
            Some("process output line")
        );
        assert!(screen(&mut state, 80, 24).contains("process output line"));

        // Leaving details returns to the list, and the next Esc closes.
        Activity::key(&mut state, KeyCode::Esc, &commands);
        assert!(state.activity.detail.is_none());
        assert!(state.activity.open);
        Activity::key(&mut state, KeyCode::Esc, &commands);
        assert!(!state.activity.open);

        // Confirmations never follow the selection to another process.
        let mut state = fixture();
        state.processes.views = vec![
            process("process-a", "cargo test", ProcessState::Running),
            process("process-b", "cargo build", ProcessState::Running),
        ];
        Activity::open(&mut state, DownView::Processes);
        let (commands, mut received) = crate::bridge::command_channel();
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        state.processes.views.reverse();
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::ProcessStop("process-a".to_owned())),
            "reordering the list changed the confirmed target"
        );

        // A process that exits or is replaced before Enter is never stopped,
        // and another process is never substituted for it.
        let mut state = fixture();
        state.processes.views = vec![
            process("process-a", "cargo test", ProcessState::Running),
            process("process-b", "cargo build", ProcessState::Running),
        ];
        Activity::open(&mut state, DownView::Processes);
        let (commands, mut received) = crate::bridge::command_channel();
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        state.processes.views.remove(0);
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert!(received.try_recv().is_err(), "another process was stopped");
        assert!(state.activity.confirm.is_none());
        assert!(state.activity.stop_message.is_some());

        // A stale confirmation across a same-id resume epoch change is ignored.
        let mut state = fixture();
        state.apply_event(crate::bridge::UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });
        Activity::open(&mut state, DownView::Processes);
        let (commands, mut received) = crate::bridge::command_channel();
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        let epoch = state.session_epoch();
        state.apply_event(crate::bridge::UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });
        assert_ne!(
            state.session_epoch(),
            epoch,
            "the resume did not advance the epoch"
        );
        assert!(state.processes.pending_stop.is_none());
        assert!(state.activity.confirm.is_none());
        Activity::key(&mut state, KeyCode::Enter, &commands);
        let sent: Vec<_> = std::iter::from_fn(|| received.try_recv().ok()).collect();
        assert!(
            !sent
                .iter()
                .any(|command| matches!(command, TuiCommand::ProcessStop(_))),
            "a stale confirmation stopped a process: {sent:?}"
        );
    }

    #[test]
    fn process_cards_use_names_even_when_the_snapshot_arrives_late() {
        use dx_core::event::AgentEvent;
        use dx_core::tool::ToolStatus;

        for tool in [
            "process_wait",
            "process_output",
            "process_status",
            "process_stop",
        ] {
            let mut state = fixture();
            let mut row = state.processes.views.remove(0);
            row.name = Some("unit tests".into());
            let snapshot = Versioned::new(
                0,
                crate::bridge::ProcessSnapshot::Loaded {
                    processes: vec![row],
                },
            );
            let start = AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "call".into(),
                tool: tool.into(),
                arguments: serde_json::json!({"process_id": "process-1"}),
            };

            if tool == "process_wait" {
                state.apply_event(start);
                state.apply_processes(snapshot);
            } else {
                state.apply_processes(snapshot);
                state.apply_event(start);
            }

            assert_eq!(state.tools.runs[0].title, "unit tests");
            assert_eq!(state.tools.runs[0].arguments["process_id"], "process-1");

            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "call".into(),
                tool: tool.into(),
                status: ToolStatus::Ok,
                content: "done".into(),
                truncated: false,
                process_id: Some("process-1".into()),
                images: Vec::new(),
                facts: None,
            });
            assert!(
                matches!(state.transcript.entries.last(), Some(Entry::Tool { title, .. }) if title == "unit tests")
            );
        }
    }

    #[test]
    fn process_stop_state_clears_on_session_switch_and_resume() {
        // A new session switch drops an in-flight stop and its pending marker,
        // and a stale reply from the old session cannot block a new stop.
        let mut state = fixture();
        state.processes.views = vec![process("old-proc", "cargo test", ProcessState::Running)];
        Activity::open(&mut state, DownView::Processes);
        let (commands, mut received) = crate::bridge::command_channel();
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::ProcessStop("old-proc".to_owned()))
        );
        assert_eq!(state.processes.pending_stop.as_deref(), Some("old-proc"));

        state.apply_event(crate::bridge::UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });
        assert!(state.processes.pending_stop.is_none());
        assert!(state.activity.pending.is_none());
        assert!(state.activity.confirm.is_none());
        assert!(state.activity.stop_message.is_none());
        assert!(!state.activity.open);
        assert!(!state.drawer_tabs().contains(&DownView::Processes));
        state.apply_process_reply(Versioned::new(
            0,
            ProcessReply::Stop {
                id: "old-proc".to_owned(),
                state: Some(ProcessState::Exited),
                error: None,
            },
        ));
        assert!(state.transcript.entries.is_empty());

        state.processes.views = vec![process("new-proc", "cargo build", ProcessState::Running)];
        Activity::open(&mut state, DownView::Processes);
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::ProcessStop("new-proc".to_owned()))
        );
        assert_eq!(state.processes.pending_stop.as_deref(), Some("new-proc"));
        state.apply_process_reply(Versioned::new(
            1,
            ProcessReply::Stop {
                id: "new-proc".to_owned(),
                state: Some(ProcessState::Exited),
                error: None,
            },
        ));
        assert!(state.processes.pending_stop.is_none());
        assert!(state.activity.pending.is_none());

        // A same-id resume drops the pending marker and confirmation, rejects
        // the old reply, and allows a stop in the new epoch.
        let mut state = fixture();
        state.apply_event(crate::bridge::UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });
        let epoch = state.session_epoch();
        state.processes.views = vec![process("old-proc", "cargo test", ProcessState::Running)];
        Activity::open(&mut state, DownView::Processes);
        let (commands, mut received) = crate::bridge::command_channel();
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::ProcessStop("old-proc".to_owned()))
        );
        assert_eq!(state.processes.pending_stop.as_deref(), Some("old-proc"));

        state.apply_event(crate::bridge::UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });
        assert_eq!(state.session_epoch(), epoch + 1);
        assert!(state.processes.pending_stop.is_none());
        assert!(state.activity.pending.is_none());
        assert!(state.activity.confirm.is_none());
        assert!(state.activity.stop_message.is_none());
        state.apply_process_reply(Versioned::new(
            epoch,
            ProcessReply::Stop {
                id: "old-proc".to_owned(),
                state: Some(ProcessState::Exited),
                error: None,
            },
        ));
        assert!(state.transcript.entries.is_empty());

        state.processes.views = vec![process("new-proc", "cargo build", ProcessState::Running)];
        Activity::open(&mut state, DownView::Processes);
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::ProcessStop("new-proc".to_owned()))
        );
        assert_eq!(state.processes.pending_stop.as_deref(), Some("new-proc"));
        state.apply_process_reply(Versioned::new(
            epoch + 1,
            ProcessReply::Stop {
                id: "new-proc".to_owned(),
                state: Some(ProcessState::Exited),
                error: None,
            },
        ));
        assert!(state.processes.pending_stop.is_none());
        assert!(state.activity.pending.is_none());

        // A confirmation armed before a same-id resume is cleared instead of
        // sending a stop when Enter arrives after the resume.
        let mut state = fixture();
        state.apply_event(crate::bridge::UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });
        state.processes.views = vec![process("old-proc", "cargo test", ProcessState::Running)];
        Activity::open(&mut state, DownView::Processes);
        let (commands, mut received) = crate::bridge::command_channel();
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        assert_eq!(state.activity.confirm.as_deref(), Some("old-proc"));
        state.apply_event(crate::bridge::UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });
        assert!(state.activity.confirm.is_none());
        Activity::key(&mut state, KeyCode::Enter, &commands);
        let sent: Vec<_> = std::iter::from_fn(|| received.try_recv().ok()).collect();
        assert!(
            !sent
                .iter()
                .any(|command| matches!(command, TuiCommand::ProcessStop(_))),
            "a stale confirmation stopped a process: {sent:?}"
        );
    }

    #[test]
    fn stop_pending_state_is_per_drawer() {
        let mut state = fixture();
        state.processes.views = vec![process("process-1", "cargo test", ProcessState::Running)];
        state.apply_mcp(McpSnapshot::Ready {
            servers: vec![McpServerRow {
                name: "server-1".to_owned(),
                state: McpLifecycle::Running,
                tools: vec!["tool".to_owned()],
                detail: String::new(),
                generation: 1,
                actions: McpActions {
                    stop: true,
                    resume: false,
                },
            }],
        });
        let (commands, mut received) = crate::bridge::command_channel();
        Activity::open(&mut state, DownView::Processes);
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::ProcessStop("process-1".to_owned()))
        );
        assert_eq!(state.processes.pending_stop.as_deref(), Some("process-1"));

        // A process stop in flight does not hide MCP's stop hint or block the
        // MCP confirmation.
        Activity::open(&mut state, DownView::Mcp);
        let hint = screen(&mut state, 80, 24);
        assert!(
            hint.contains("s stop"),
            "process pending hid the MCP stop hint: {hint}"
        );
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        assert_eq!(
            state.activity.confirm.as_deref(),
            Some("server-1"),
            "process pending blocked the MCP confirmation"
        );
        Activity::key(&mut state, KeyCode::Esc, &commands);
        assert!(state.activity.confirm.is_none());
        assert!(received.try_recv().is_err());

        // An MCP pending marker is cleared per view and does not block a
        // process stop.
        state.apply_process_reply(Versioned::new(
            0,
            ProcessReply::Stop {
                id: "process-1".to_owned(),
                state: Some(ProcessState::Exited),
                error: None,
            },
        ));
        assert!(state.processes.pending_stop.is_none());
        state.activity.pending = Some("server-1".to_owned());
        state.processes.views = vec![process("process-2", "cargo build", ProcessState::Running)];
        Activity::open(&mut state, DownView::Processes);
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        assert_eq!(
            state.activity.confirm.as_deref(),
            Some("process-2"),
            "MCP pending blocked the process confirmation"
        );
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::ProcessStop("process-2".to_owned()))
        );
    }

    #[test]
    fn drawer_tasks_and_mcp_details_and_actions() {
        let mut state = fixture();
        state.agents.tasks = vec![
            TaskView {
                id: "#1".to_owned(),
                title: "Write parser".to_owned(),
                state: TaskState::Completed,
                blocked: false,
                deps: Vec::new(),
            },
            TaskView {
                id: "#2".to_owned(),
                title: "Test rendering on narrow terminals".to_owned(),
                state: TaskState::Pending,
                blocked: true,
                deps: vec!["#1".to_owned()],
            },
        ];
        Activity::open(&mut state, DownView::Tasks);
        let (commands, mut received) = crate::bridge::command_channel();
        let list = screen(&mut state, 80, 24);
        assert!(
            list.contains("Tasks") && (list.contains("in progress") || list.contains("pending"))
        );
        assert!(list.contains("#2 Test rendering on narrow"), "{list}");
        assert!(list.contains("↳ #1"), "{list}");
        assert!(screen(&mut state, 40, 24).contains("#2 Test"));
        assert!(list.contains("Enter details"));
        assert!(!list.contains("s stop") && !list.contains("r resume"));

        // Enter opens task details with status, title/description and deps.
        Activity::key(&mut state, KeyCode::Down, &commands);
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert!(state.activity.detail.is_some());
        let detail = screen(&mut state, 80, 24);
        for expected in [
            "pending",
            "Test rendering on narrow terminals",
            "Blocked by #1",
            "Write parser",
            "Esc back",
        ] {
            assert!(detail.contains(expected), "missing {expected}: {detail}");
        }
        for forbidden in ["s stop", "r resume", "edit", "delete", "update"] {
            assert!(!detail.contains(forbidden), "{forbidden} in {detail}");
        }
        // Long details scroll.
        state.agents.tasks[1].deps = (0..20).map(|i| format!("t{i}")).collect();
        let before = screen(&mut state, 80, 24);
        Activity::key(&mut state, KeyCode::Down, &commands);
        let after = screen(&mut state, 80, 24);
        assert_ne!(before, after, "scrolling long task details did nothing");
        // Esc backs out to the list, and the next Esc closes.
        Activity::key(&mut state, KeyCode::Esc, &commands);
        assert!(state.activity.open && state.activity.detail.is_none());
        Activity::key(&mut state, KeyCode::Esc, &commands);
        assert!(!state.activity.open);
        assert!(received.try_recv().is_err());

        // MCP pending, empty, failed, stopping and stopped states.
        let mut state = fixture();
        state.apply_mcp(McpSnapshot::Pending);
        Activity::open(&mut state, DownView::Mcp);
        assert!(screen(&mut state, 80, 24).contains("MCP servers"));
        assert!(screen(&mut state, 80, 24).contains("starting MCP servers"));

        state.apply_mcp(McpSnapshot::Ready {
            servers: Vec::new(),
        });
        assert!(screen(&mut state, 80, 24).contains("No MCP servers configured"));

        state.apply_mcp(McpSnapshot::Ready {
            servers: vec![
                McpServerRow {
                    name: "docs".to_owned(),
                    state: McpLifecycle::Stopping { active_calls: 1 },
                    tools: vec!["lookup".to_owned()],
                    detail: "draining active calls".to_owned(),
                    generation: 1,
                    actions: McpActions::default(),
                },
                McpServerRow {
                    name: "search".to_owned(),
                    state: McpLifecycle::Failed,
                    tools: Vec::new(),
                    detail: "start timed out after 12s".to_owned(),
                    generation: 1,
                    actions: McpActions::default(),
                },
                McpServerRow {
                    name: "disabled".to_owned(),
                    state: McpLifecycle::Skipped,
                    tools: Vec::new(),
                    detail: "disabled in settings".to_owned(),
                    generation: 1,
                    actions: McpActions::default(),
                },
                McpServerRow {
                    name: "browser".to_owned(),
                    state: McpLifecycle::Stopped,
                    tools: Vec::new(),
                    detail: "stopped by user".to_owned(),
                    generation: 1,
                    actions: McpActions {
                        stop: false,
                        resume: true,
                    },
                },
                McpServerRow {
                    name: "active".to_owned(),
                    state: McpLifecycle::Running,
                    tools: vec!["open".to_owned(), "click".to_owned()],
                    detail: String::new(),
                    generation: 1,
                    actions: McpActions {
                        stop: true,
                        resume: false,
                    },
                },
            ],
        });
        let (commands, mut received) = crate::bridge::command_channel();
        let list = screen(&mut state, 80, 30);
        assert!(list.contains("stopping") && list.contains("failed") && list.contains("stopped"));
        assert!(list.contains("2 tools"));
        // No resume hint while the stopping server is selected, and no stop for
        // a stopped or skipped server. Each row is selected from a clean top.
        for (index, expected_hint, forbidden_hint) in [
            (0usize, None, Some("r resume")),
            (1, None, Some("s stop")),
            (2, None, Some("r resume")),
            (3, Some("r resume"), None),
            (4, Some("s stop"), None),
        ] {
            Activity::open(&mut state, DownView::Mcp);
            for _ in 0..10 {
                Activity::key(&mut state, KeyCode::Up, &commands);
            }
            for _ in 0..index {
                Activity::key(&mut state, KeyCode::Down, &commands);
            }
            let screen = screen(&mut state, 80, 30);
            if let Some(expected) = expected_hint {
                assert!(screen.contains(expected), "missing {expected}: {screen}");
            }
            if let Some(forbidden) = forbidden_hint {
                assert!(
                    !screen.contains(forbidden),
                    "unexpected {forbidden}: {screen}"
                );
            }
        }

        // Enter opens server details with tools and safe diagnostics; Esc backs
        // out and the next Esc closes.
        Activity::open(&mut state, DownView::Mcp);
        for _ in 0..10 {
            Activity::key(&mut state, KeyCode::Up, &commands);
        }
        for _ in 0..3 {
            Activity::key(&mut state, KeyCode::Down, &commands);
        }
        Activity::key(&mut state, KeyCode::Enter, &commands);
        let detail = screen(&mut state, 80, 24);
        assert!(detail.contains("browser") && detail.contains("stopped"));
        assert!(detail.contains("stopped by user"));
        assert!(detail.contains("r resume") && detail.contains("Esc back"));
        Activity::key(&mut state, KeyCode::Esc, &commands);
        assert!(state.activity.open && state.activity.detail.is_none());
        Activity::key(&mut state, KeyCode::Esc, &commands);
        assert!(!state.activity.open);

        // Failed and stopping servers show safe diagnostics and no actions.
        for (index, expected) in [
            (
                0usize,
                vec!["docs", "stopping", "Draining active calls", "lookup"],
            ),
            (1, vec!["search", "failed", "start timed out after 12s"]),
        ] {
            Activity::open(&mut state, DownView::Mcp);
            for _ in 0..10 {
                Activity::key(&mut state, KeyCode::Up, &commands);
            }
            for _ in 0..index {
                Activity::key(&mut state, KeyCode::Down, &commands);
            }
            Activity::key(&mut state, KeyCode::Enter, &commands);
            let detail = screen(&mut state, 80, 24);
            for item in expected {
                assert!(detail.contains(item), "missing {item}: {detail}");
            }
            assert!(
                !detail.contains("s stop") && !detail.contains("r resume"),
                "unavailable action shown: {detail}"
            );
        }

        // Selecting stopped resumes only that row; skipped/failed/running never
        // expose resume. `s` confirms stop on a running server and Esc cancels.
        Activity::open(&mut state, DownView::Mcp);
        for _ in 0..10 {
            Activity::key(&mut state, KeyCode::Up, &commands);
        }
        for _ in 0..3 {
            Activity::key(&mut state, KeyCode::Down, &commands);
        }
        Activity::key(&mut state, KeyCode::Char('r'), &commands);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::McpAction {
                epoch: state.session_epoch(),
                server: "browser".to_owned(),
                generation: 1,
                action: crate::bridge::McpAction::Resume,
            })
        );
        // The pending resume does not arm the running server's stop controls.
        state.activity.pending = None;
        Activity::key(&mut state, KeyCode::Down, &commands);
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        assert_eq!(state.activity.confirm.as_deref(), Some("active"));
        Activity::key(&mut state, KeyCode::Esc, &commands);
        assert!(state.activity.confirm.is_none());
        assert!(received.try_recv().is_err());

        // A stale MCP confirmation clears when the row stops being stoppable.
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        assert_eq!(state.activity.confirm.as_deref(), Some("active"));
        state.apply_mcp(McpSnapshot::Ready {
            servers: vec![McpServerRow {
                name: "active".to_owned(),
                state: McpLifecycle::Stopping { active_calls: 0 },
                tools: Vec::new(),
                detail: String::new(),
                generation: 2,
                actions: McpActions::default(),
            }],
        });
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert!(state.activity.confirm.is_none());
        assert!(received.try_recv().is_err());
        assert!(state.activity.stop_message.is_some());
    }

    fn mcp_row(
        name: &str,
        state: McpLifecycle,
        detail: &str,
        generation: u64,
        actions: McpActions,
    ) -> McpServerRow {
        McpServerRow {
            name: name.to_owned(),
            state,
            tools: if state == McpLifecycle::Running {
                vec![format!("mcp__{name}__echo")]
            } else {
                Vec::new()
            },
            detail: detail.to_owned(),
            generation,
            actions,
        }
    }

    #[test]
    fn drawer_mcp_controls_route_actions() {
        let mut state = fixture();
        state.apply_mcp(McpSnapshot::Ready {
            servers: vec![
                mcp_row(
                    "alpha",
                    McpLifecycle::Running,
                    "",
                    7,
                    McpActions {
                        stop: true,
                        resume: false,
                    },
                ),
                mcp_row(
                    "draining",
                    McpLifecycle::Stopping { active_calls: 2 },
                    "",
                    8,
                    McpActions::default(),
                ),
                mcp_row(
                    "user",
                    McpLifecycle::Stopped,
                    "stopped by user",
                    9,
                    McpActions {
                        stop: false,
                        resume: true,
                    },
                ),
                mcp_row(
                    "disabled",
                    McpLifecycle::Skipped,
                    "disabled in settings",
                    9,
                    McpActions::default(),
                ),
                mcp_row(
                    "untrusted",
                    McpLifecycle::Failed,
                    "not trusted for plan mode",
                    9,
                    McpActions::default(),
                ),
                mcp_row(
                    "failed-resume",
                    McpLifecycle::Stopped,
                    "could not resume MCP server `failed-resume`: server refused",
                    9,
                    McpActions {
                        stop: false,
                        resume: true,
                    },
                ),
            ],
        });
        let (commands, mut received) = crate::bridge::command_channel();
        Activity::open(&mut state, DownView::Mcp);

        // s then Esc is a no-op; s then Enter sends exactly one typed action for
        // the selected server and its captured generation.
        assert!(screen(&mut state, 80, 30).contains("s stop"));
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        assert_eq!(state.activity.confirm.as_deref(), Some("alpha"));
        let confirm = screen(&mut state, 80, 30);
        assert!(confirm.contains("Stop alpha?") && confirm.contains("Enter confirm · Esc cancel"));
        Activity::key(&mut state, KeyCode::Esc, &commands);
        assert!(state.activity.confirm.is_none());
        assert!(received.try_recv().is_err());

        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        Activity::key(&mut state, KeyCode::Enter, &commands);
        let stop = received.try_recv().expect("one stop action");
        assert_eq!(
            stop,
            TuiCommand::McpAction {
                epoch: state.session_epoch(),
                server: "alpha".to_owned(),
                generation: 7,
                action: crate::bridge::McpAction::Stop,
            }
        );
        assert!(screen(&mut state, 80, 30).contains("Stopping alpha…"));

        // Stopping ignores repeats and a stopping row offers no controls.
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        assert!(state.activity.confirm.is_none());
        assert!(received.try_recv().is_err());
        state.apply_mcp(McpSnapshot::Ready {
            servers: vec![
                mcp_row(
                    "alpha",
                    McpLifecycle::Stopping { active_calls: 1 },
                    "",
                    8,
                    McpActions::default(),
                ),
                mcp_row(
                    "draining",
                    McpLifecycle::Stopping { active_calls: 2 },
                    "",
                    8,
                    McpActions::default(),
                ),
            ],
        });
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        assert!(state.activity.confirm.is_none());
        assert!(received.try_recv().is_err());
        let stopping = screen(&mut state, 80, 30);
        assert!(
            stopping.contains("stopping") && stopping.contains("1 active call"),
            "{stopping}"
        );
        assert!(!stopping.contains("s stop") && !stopping.contains("r resume"));

        // A fresh snapshot restores user-stopped, skipped and failed rows.
        state.apply_mcp(McpSnapshot::Ready {
            servers: vec![
                mcp_row(
                    "alpha",
                    McpLifecycle::Running,
                    "",
                    7,
                    McpActions {
                        stop: true,
                        resume: false,
                    },
                ),
                mcp_row(
                    "draining",
                    McpLifecycle::Stopping { active_calls: 2 },
                    "",
                    8,
                    McpActions::default(),
                ),
                mcp_row(
                    "user",
                    McpLifecycle::Stopped,
                    "stopped by user",
                    9,
                    McpActions {
                        stop: false,
                        resume: true,
                    },
                ),
                mcp_row(
                    "disabled",
                    McpLifecycle::Skipped,
                    "disabled in settings",
                    9,
                    McpActions::default(),
                ),
                mcp_row(
                    "untrusted",
                    McpLifecycle::Failed,
                    "not trusted for plan mode",
                    9,
                    McpActions::default(),
                ),
                mcp_row(
                    "failed-resume",
                    McpLifecycle::Stopped,
                    "could not resume MCP server `failed-resume`: server refused",
                    9,
                    McpActions {
                        stop: false,
                        resume: true,
                    },
                ),
            ],
        });
        Activity::open(&mut state, DownView::Mcp);

        // Hints match availability in the list: user-stopped resumes directly.
        for _ in 0..2 {
            Activity::key(&mut state, KeyCode::Down, &commands);
        }
        let user_list = screen(&mut state, 80, 30);
        assert!(user_list.contains("r resume"), "{user_list}");
        assert!(!user_list.contains("s stop"), "{user_list}");
        Activity::key(&mut state, KeyCode::Char('r'), &commands);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::McpAction {
                epoch: state.session_epoch(),
                server: "user".to_owned(),
                generation: 9,
                action: crate::bridge::McpAction::Resume,
            })
        );
        assert!(screen(&mut state, 80, 30).contains("Resuming user…"));

        // Details carry the same available actions and safe failure detail.
        state.activity.pending = None;
        state.activity.pending_resume = false;
        state.activity.pending_generation = 0;
        for _ in 0..5 {
            Activity::key(&mut state, KeyCode::Down, &commands);
        }
        let failure_list = screen(&mut state, 80, 30);
        assert!(failure_list.contains("r resume"), "{failure_list}");
        Activity::key(&mut state, KeyCode::Enter, &commands);
        let failure_detail = screen(&mut state, 80, 30);
        assert!(
            failure_detail.contains("could not resume MCP server `failed-resume`: server refused")
                && failure_detail.contains("r resume")
                && failure_detail.contains("Esc back"),
            "{failure_detail}"
        );
        Activity::key(&mut state, KeyCode::Char('r'), &commands);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::McpAction {
                epoch: state.session_epoch(),
                server: "failed-resume".to_owned(),
                generation: 9,
                action: crate::bridge::McpAction::Resume,
            })
        );

        // Disabled and untrusted rows never send stop or resume.
        for index in [3usize, 4] {
            state.activity.pending = None;
            state.activity.pending_resume = false;
            Activity::open(&mut state, DownView::Mcp);
            for _ in 0..10 {
                Activity::key(&mut state, KeyCode::Up, &commands);
            }
            for _ in 0..index {
                Activity::key(&mut state, KeyCode::Down, &commands);
            }
            let list = screen(&mut state, 80, 30);
            assert!(
                !list.contains("s stop") && !list.contains("r resume"),
                "{list}"
            );
            Activity::key(&mut state, KeyCode::Char('s'), &commands);
            Activity::key(&mut state, KeyCode::Char('r'), &commands);
            assert!(state.activity.confirm.is_none());
            assert!(received.try_recv().is_err());
            Activity::key(&mut state, KeyCode::Enter, &commands);
            let detail = screen(&mut state, 80, 30);
            assert!(
                !detail.contains("s stop") && !detail.contains("r resume"),
                "{detail}"
            );
            Activity::key(&mut state, KeyCode::Char('r'), &commands);
            assert!(received.try_recv().is_err());
        }

        // Stale generation and stale epoch confirmations never send a stop.
        state.activity.pending = None;
        state.activity.pending_resume = false;
        Activity::open(&mut state, DownView::Mcp);
        for _ in 0..10 {
            Activity::key(&mut state, KeyCode::Up, &commands);
        }
        Activity::key(&mut state, KeyCode::Char('s'), &commands);
        assert_eq!(state.activity.confirm.as_deref(), Some("alpha"));
        state.apply_mcp(McpSnapshot::Ready {
            servers: vec![mcp_row(
                "alpha",
                McpLifecycle::Running,
                "",
                8,
                McpActions {
                    stop: true,
                    resume: false,
                },
            )],
        });
        assert_eq!(
            state.activity.confirm.as_deref(),
            Some("alpha"),
            "the pending confirmation must survive the snapshot update"
        );
        Activity::key(&mut state, KeyCode::Enter, &commands);
        assert!(state.activity.confirm.is_none());
        assert!(received.try_recv().is_err());
        assert!(state.activity.stop_message.is_some());

        // Keep a live confirmation armed, then advance the session epoch it
        // captured before Enter. The stale confirmation is rejected rather than
        // discarded by an intervening drawer open or session reset.
        let mut stale_epoch = fixture();
        stale_epoch.apply_mcp(McpSnapshot::Ready {
            servers: vec![mcp_row(
                "alpha",
                McpLifecycle::Running,
                "",
                7,
                McpActions {
                    stop: true,
                    resume: false,
                },
            )],
        });
        Activity::open(&mut stale_epoch, DownView::Mcp);
        let (commands, mut received) = crate::bridge::command_channel();
        Activity::key(&mut stale_epoch, KeyCode::Char('s'), &commands);
        assert_eq!(stale_epoch.activity.confirm.as_deref(), Some("alpha"));
        let armed_epoch = stale_epoch.activity.confirm_epoch;
        stale_epoch.activity.confirm_epoch = armed_epoch.wrapping_add(1);
        assert_ne!(
            stale_epoch.activity.confirm_epoch,
            stale_epoch.session_epoch(),
            "the confirmation must hold a stale epoch"
        );
        Activity::key(&mut stale_epoch, KeyCode::Enter, &commands);
        assert!(stale_epoch.activity.confirm.is_none());
        assert!(received.try_recv().is_err());
        assert!(stale_epoch.activity.stop_message.is_some());
    }
}
