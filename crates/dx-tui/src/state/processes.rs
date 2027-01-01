use std::collections::HashMap;

use dx_core::event::ProcessState;

use crate::bridge::{ProcessReply, ProcessSnapshot, Versioned};

use super::{AppState, Entry, PendingProcessOutput, TOOL_PROGRESS_CAP, ToolRun};

/// Managed processes the driver has published, plus the display-only output
/// that has not been bound to a card yet.
#[derive(Debug, Clone, Default)]
pub(crate) struct Processes {
    /// Running managed processes, one display line each.
    pub(crate) lines: Vec<String>,
    /// Full background-process rows for `/process`.
    pub(crate) views: Vec<crate::bridge::ProcessView>,
    pub(crate) loaded: bool,
    /// Display-only output for a process that has not been bound to a Bash card
    /// yet, or whose card is no longer live.
    pub(crate) buffers: HashMap<String, PendingProcessOutput>,
    /// Processes that exited before their Bash result linked the card.
    pub(crate) exits: HashMap<String, (ProcessState, Option<i32>)>,
    /// Process id a drawer stop request is waiting on, for its confirmation.
    pub(crate) pending_stop: Option<String>,
}

impl Processes {
    pub(super) fn label_calls(&self, runs: &mut [ToolRun]) {
        for run in runs {
            if !matches!(
                run.tool.as_str(),
                "process_wait" | "process_output" | "process_status" | "process_stop"
            ) {
                continue;
            }

            if let Some(id) = run.arguments.get("process_id").and_then(|id| id.as_str())
                && let Some(view) = self.views.iter().find(|view| view.id == id)
            {
                let name = crate::activity::process_name(view)
                    .lines()
                    .next()
                    .unwrap_or_default();
                if run.title != name {
                    name.clone_into(&mut run.title);
                    run.generation = run.generation.wrapping_add(1);
                }
            }
        }
    }
}

impl AppState {
    pub(crate) fn apply_process_reply(&mut self, reply: Versioned<ProcessReply>) {
        if !self.session_gates.processes.accepts(reply.epoch()) {
            return;
        }
        let reply = reply.into_value();
        if let ProcessReply::Stop { id, state, error } = &reply {
            self.process_stop_replied(id, *state, error.as_deref());
        }
        self.activity.accept(reply);
    }

    /// Apply TUI-only background-process state published by the driver.
    pub fn apply_processes(&mut self, snapshot: Versioned<ProcessSnapshot>) {
        if let Some(snapshot) = self.session_gates.processes.offer(snapshot) {
            self.set_processes(snapshot);
        }
    }

    pub(super) fn set_processes(&mut self, snapshot: ProcessSnapshot) {
        match snapshot {
            ProcessSnapshot::Pending => self.processes.loaded = false,
            ProcessSnapshot::Loaded { processes } => {
                self.processes.views = processes;
                self.processes.label_calls(&mut self.tools.runs);
                self.processes.loaded = true;
                crate::activity::Activity::remember_selection(self);
            }
        }
    }

    pub fn processes_loaded(&self) -> bool {
        self.processes.loaded
    }

    /// Remember a requested drawer stop so its reply can report the outcome.
    pub fn expect_process_stop(&mut self, id: impl Into<String>) {
        self.processes.pending_stop = Some(id.into());
    }

    /// The driver answered a stop request.
    ///
    /// The reply, not a process status, confirms the stop: a process that had
    /// already ended and been reported gets no second status, so the
    /// confirmation would otherwise never arrive.
    pub fn process_stop_replied(
        &mut self,
        id: &str,
        stopped: Option<ProcessState>,
        error: Option<&str>,
    ) {
        if let Some(stopped) = stopped
            && let Some(row) = self.processes.views.iter_mut().find(|row| row.id == id)
        {
            row.state = stopped;
        }

        if self.processes.pending_stop.as_deref() != Some(id) {
            return;
        }

        self.processes.pending_stop = None;

        let name = self
            .processes
            .views
            .iter()
            .find(|row| row.id == id)
            .map_or("process", crate::activity::process_name);
        let message = match (stopped, error) {
            (Some(stopped), _) => format!("{name} stopped ({})", stopped.as_str()),
            (None, Some(error)) => format!("could not stop {name}: {error}"),
            (None, None) => format!("could not stop {name}"),
        };

        self.transcript.push_row(Entry::Info(message), None);
    }

    /// A managed process started; it occupies one running-process line.
    pub(super) fn process_started(&mut self, process_id: String, command: String) {
        self.processes
            .lines
            .push(format!("{process_id} running {command}"));
    }

    pub(super) fn process_status(
        &mut self,
        process_id: String,
        state: ProcessState,
        exit_code: Option<i32>,
    ) {
        if state != ProcessState::Running && !self.commit_process_run(&process_id) {
            self.processes
                .exits
                .insert(process_id.clone(), (state, exit_code));
        }

        if let Some(view) = self
            .processes
            .views
            .iter_mut()
            .find(|view| view.id == process_id)
        {
            view.state = state;
            view.exit_code = exit_code;
        }

        self.processes
            .lines
            .retain(|line| line.split_whitespace().next() != Some(process_id.as_str()));

        // A finished process keeps its transcript result and can still be
        // queried with process_status; it no longer occupies a running-process
        // slot in the notice.
        if state == ProcessState::Running {
            let exit = exit_code
                .map(|code| format!(" (exit {code})"))
                .unwrap_or_default();

            self.processes
                .lines
                .push(format!("{process_id} {}{exit}", state.as_str()));
        }
    }

    /// Stream display-only output for a process no card has claimed yet, and
    /// mirror it onto the live card when one has.
    pub(super) fn process_progress(
        &mut self,
        process_id: String,
        chunk: String,
        truncated: bool,
        reset: bool,
    ) {
        let buffer = self
            .processes
            .buffers
            .entry(process_id.clone())
            .or_default();

        if reset {
            let mut take = chunk.len().min(TOOL_PROGRESS_CAP);

            while take > 0 && !chunk.is_char_boundary(take) {
                take -= 1;
            }

            buffer.text.clear();
            buffer.text.push_str(&chunk[..take]);

            if take < chunk.len() {
                buffer.truncated = true;
            }
        } else {
            let room = TOOL_PROGRESS_CAP.saturating_sub(buffer.text.len());
            let mut take = chunk.len().min(room);

            while take > 0 && !chunk.is_char_boundary(take) {
                take -= 1;
            }

            buffer.text.push_str(&chunk[..take]);

            if take < chunk.len() {
                buffer.truncated = true;
            }
        }

        buffer.truncated |= truncated;

        if let Some(run) = self
            .tools
            .runs
            .iter_mut()
            .find(|run| run.process_id.as_deref() == Some(process_id.as_str()))
        {
            run.progress = buffer.text.clone();
            run.truncated |= buffer.truncated;
            run.generation = run.generation.wrapping_add(1);
        }
    }

    /// Move a background Bash card from the live area into the transcript.
    ///
    /// The tool result and the streamed output are joined once; the result
    /// stays authoritative and the process buffer is released.
    pub(super) fn commit_process_run(&mut self, process_id: &str) -> bool {
        let Some(index) = self
            .tools
            .runs
            .iter()
            .position(|run| run.process_id.as_deref() == Some(process_id))
        else {
            return false;
        };

        let run = self.remove_tool_run_at(index);
        let row_key = run
            .scope
            .as_ref()
            .map(|scope| super::RowKey::Call(scope.clone()))
            .or_else(|| {
                (!run.call_id.is_empty()).then(|| super::RowKey::CallId(run.call_id.clone()))
            });
        let ToolRun {
            call_id,
            tool,
            title,
            preview,
            started,
            progress,
            mut truncated,
            result,
            facts,
            placement,
            ..
        } = run;
        let status = result
            .as_ref()
            .map(|result| result.status.clone())
            .unwrap_or_else(|| "running".to_owned());
        let mut content = result
            .as_ref()
            .map(|result| result.content.clone())
            .unwrap_or_default();

        if let Some(result) = &result {
            truncated |= result.truncated;
        }

        if !progress.is_empty() {
            if !content.is_empty() {
                content.push('\n');
            }

            content.push_str(&progress);
        }

        if truncated && !progress.is_empty() {
            content.push_str("\n[streamed output truncated]\n");
        }

        self.processes.buffers.remove(process_id);
        self.transcript.push_row(
            Entry::Tool {
                call_id,
                name: tool,
                status,
                content,
                truncated,
                title,
                preview,
                duration: Some(started.elapsed()),
                placement,
                images: Vec::new(),
                facts,
            },
            row_key,
        );

        true
    }
}
