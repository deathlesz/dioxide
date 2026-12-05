//! Session-local activity drawer state and snapshot navigation.

use crate::bridge::{ProcessReply, TuiCommand};
use crate::state::AppState;
use dx_core::event::ProcessState;
use ratatui::crossterm::event::KeyCode;
use tokio::sync::mpsc;

#[derive(Debug, Clone, Default)]
pub(crate) struct Activity {
    pub open: bool,
    pub processes: bool,
    opened: bool,
    pub area: Option<ratatui::layout::Rect>,
    selected: [Option<String>; 2],
    pub detail: Option<(u64, String)>,
    pub output: Option<String>,
    pub detail_scroll: usize,
    pub stop_message: Option<String>,
    pub confirm: Option<String>,
    pub pending: Option<String>,
    sequence: u64,
}

pub(crate) struct Row<'a> {
    pub id: &'a str,
    pub status: &'a str,
    /// Only a running row can be stopped.
    pub running: bool,
    pub elapsed_ms: u128,
    pub description: String,
}

impl Activity {
    pub fn open(state: &mut AppState) {
        let drawer = &mut state.activity;
        if !drawer.opened {
            drawer.processes = state.agents.views.is_empty() && !state.processes.views.is_empty();
            drawer.opened = true;
        }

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
        let mut rows: Vec<_> = if self.processes {
            state
                .processes
                .views
                .iter()
                .map(|p| Row {
                    id: &p.id,
                    status: p.state.as_str(),
                    running: p.state == ProcessState::Running,
                    elapsed_ms: p.elapsed_ms,
                    description: p.command.clone(),
                })
                .collect()
        } else {
            state
                .agents
                .views
                .iter()
                .map(|a| Row {
                    id: a.name.as_deref().unwrap_or(&a.id),
                    status: a.status_label(),
                    running: a.status.is_working(),
                    elapsed_ms: state.agent_elapsed(a).as_millis(),
                    description: a.role.clone(),
                })
                .collect()
        };
        rows.sort_by_key(|row| !row.running);
        rows
    }

    pub fn remember_selection(state: &mut AppState) {
        if !state.activity.open {
            return;
        }
        let rows = state.activity.rows(state);
        let selected = state.activity.selected(&rows);
        let id = rows.get(selected).map(|row| row.id.to_owned());
        state.activity.selected[usize::from(state.activity.processes)] = id;
    }

    pub fn selected(&self, rows: &[Row<'_>]) -> usize {
        let id = self.selected[usize::from(self.processes)].as_deref();
        rows.iter().position(|row| Some(row.id) == id).unwrap_or(0)
    }

    pub fn accept(&mut self, reply: ProcessReply) {
        let reply = match reply {
            ProcessReply::Detail(reply) => reply,
            ProcessReply::Stop { id, error, .. } => {
                if self.pending.as_deref() == Some(&id) {
                    self.pending = None;
                    self.stop_message = error.map(|error| format!("Could not stop {id}: {error}"));
                }
                return;
            }
        };
        if self.open
            && self.processes
            && self
                .detail
                .as_ref()
                .is_some_and(|(request, id)| *request == reply.request && *id == reply.id)
        {
            self.output = Some(reply.text);
        }
    }

    pub fn key(state: &mut AppState, key: KeyCode, commands: &mpsc::UnboundedSender<TuiCommand>) {
        let mut drawer = std::mem::take(&mut state.activity);
        // The rows borrow the state, so the actions below are collected and
        // applied once the drawer is back in place.
        let mut open_member = None;
        let mut prefill = None;
        let rows = drawer.rows(state);
        let index = drawer.selected(&rows);
        let selected = rows.get(index);
        if let Some(id) = drawer.confirm.clone() {
            match key {
                KeyCode::Esc => drawer.confirm = None,
                KeyCode::Enter => {
                    drawer.confirm = None;
                    if rows.iter().any(|row| row.id == id && row.running) {
                        let _ = commands.send(TuiCommand::ProcessStop(id.clone()));
                        drawer.pending = Some(id);
                    } else {
                        drawer.stop_message = Some(format!("{id} is no longer running"));
                    }
                }
                _ => {}
            }
        } else if drawer.detail.is_some() || drawer.output.is_some() {
            match key {
                KeyCode::Esc => {
                    drawer.detail = None;
                    drawer.output = None;
                    drawer.detail_scroll = 0;
                }
                KeyCode::Up => drawer.detail_scroll = drawer.detail_scroll.saturating_sub(1),
                KeyCode::Down => drawer.detail_scroll = drawer.detail_scroll.saturating_add(1),
                _ => {}
            }
        } else {
            match key {
                KeyCode::Esc => drawer.open = false,
                KeyCode::Left | KeyCode::Right => drawer.processes = !drawer.processes,
                KeyCode::Up | KeyCode::Down => {
                    let next = if key == KeyCode::Up {
                        index.saturating_sub(1)
                    } else {
                        index + 1
                    };
                    if let Some(row) = rows.get(next.min(rows.len().saturating_sub(1))) {
                        drawer.selected[usize::from(drawer.processes)] = Some(row.id.to_owned());
                    }
                }
                KeyCode::Enter => {
                    if let Some(row) = selected {
                        drawer.selected[usize::from(drawer.processes)] = Some(row.id.to_owned());
                        if drawer.processes {
                            drawer.sequence = drawer.sequence.wrapping_add(1);
                            drawer.detail = Some((drawer.sequence, row.id.to_owned()));
                            let _ = commands.send(TuiCommand::InspectProcess {
                                request: drawer.sequence,
                                id: row.id.to_owned(),
                            });
                        } else if let Some(agent) = state
                            .agents
                            .views
                            .iter()
                            .find(|agent| agent.address() == row.id)
                            .map(|agent| agent.id.clone())
                        {
                            // An agent row opens the member's own conversation;
                            // its report is already a card in the transcript.
                            open_member = Some(agent);
                        }
                    }
                }
                KeyCode::Char('m') if !drawer.processes => {
                    if let Some(row) = selected {
                        drawer.open = false;
                        prefill = Some(row.id.to_owned());
                    }
                }
                KeyCode::Char('s') if drawer.processes && drawer.pending.is_none() => {
                    if let Some(row) = selected.filter(|row| row.running) {
                        drawer.stop_message = None;
                        drawer.confirm = Some(row.id.to_owned());
                    }
                }
                _ => {}
            }
        }
        state.activity = drawer;

        if let Some(agent) = open_member {
            state.show_member(&agent, commands);

            return;
        }

        if let Some(address) = prefill {
            state.input.set_text(format!("@{address} "));
            state.set_status(format!("steering @{address}"));
            state.refresh_completions();

            return;
        }

        Self::remember_selection(state);
    }
}
