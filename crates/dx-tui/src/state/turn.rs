use std::time::Instant;

use dx_core::TurnFinishReason;
use dx_core::usage::Total;

use super::{AppState, Entry};
use crate::bridge::{TuiCommand, TuiCommandSender};
use crate::edit::Editor;

#[derive(Debug, Clone)]
pub(crate) struct TurnDisplay {
    pub(super) mode: dx_core::policy::Mode,
    pub(super) model: String,
    pub(super) has_text: bool,
    /// Output tokens of this turn; partial when a step did not report them.
    pub(super) output: Total<u64>,
}

/// The busy line and the turn it belongs to.
#[derive(Debug, Clone, Default)]
pub(crate) struct TurnState {
    /// When the current turn started, for the busy line.
    pub(crate) started: Option<Instant>,
    /// Stable busy-line verb seed for this turn.
    pub(crate) seed: u64,
    /// Index of the rotating busy frame.
    pub(crate) spinner_phase: usize,
    /// The UI asked for a turn and is waiting for it to start.
    pub(crate) awaiting: bool,
    admission: u64,
    pub(super) pending_draft: Option<Editor>,
    /// Display-only telemetry from the live turn, never journaled.
    pub(crate) display: Option<TurnDisplay>,
}

impl AppState {
    /// A driver-started turn: the busy line and the turn's own usage counters
    /// start from zero.
    pub(super) fn begin_turn(&mut self, turn: u64) {
        self.busy = true;
        self.turn.awaiting = false;
        self.turn.pending_draft = None;
        self.turn.started = Some(Instant::now());
        self.turn.display = Some(TurnDisplay {
            mode: self.header.mode,
            model: self.header.model.clone(),
            has_text: false,
            output: Total::default(),
        });
        self.turn.seed = crate::spinner::turn_seed(turn, &self.header.session_id);
        self.turn.spinner_phase = 0;
        self.set_status(format!("turn {turn} started"));
    }

    /// Mark the UI as waiting for a driver-started turn.
    pub fn request_turn(&mut self, status: impl Into<String>) {
        self.busy = true;
        self.turn.awaiting = true;
        self.turn.admission = self.turn.admission.wrapping_add(1);
        self.turn.pending_draft = None;
        self.set_status(status);
    }

    /// Keep the original editor (including image identities and addresses) until
    /// this request starts or the adapter explicitly refuses it.
    pub fn send_prompt(&mut self, commands: &TuiCommandSender, text: String) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        let admission = self.turn.admission.wrapping_add(1);
        if commands
            .send(TuiCommand::Submit {
                admission: Some(admission),
                prompt: text.to_owned(),
                attachments: self.input.attachment_ids(),
            })
            .is_err()
        {
            return;
        }

        self.record_prompt(text);
        self.note_composer_activity();
        self.request_turn("requesting the model…");
        self.turn.pending_draft = Some(self.input.clone());
        self.input.clear();
        self.input.take_removed_attachments();
        self.refresh_completions();
        self.jump_to_latest();
    }

    pub fn send_skill(
        &mut self,
        commands: &TuiCommandSender,
        name: &str,
        value: Option<String>,
        argument: &str,
    ) {
        let admission = value.as_ref().map(|_| self.turn.admission.wrapping_add(1));
        let draft = Editor::from_text(format!("/skill {argument}"));
        if commands
            .send(TuiCommand::ActivateSkill {
                admission,
                name: name.to_owned(),
                value,
            })
            .is_err()
        {
            self.restore_draft(draft);
            return;
        }
        if admission.is_some() {
            self.request_turn("requesting the model…");
            self.turn.pending_draft = Some(draft);
        }
        self.set_status(format!("loading skill {name}…"));
    }

    fn restore_draft(&mut self, draft: Editor) {
        self.input.prepend_draft(draft);
        self.refresh_completions();
    }

    pub(super) fn reject_turn(&mut self, admission: u64, message: String) {
        if self.turn.awaiting
            && self.turn.admission == admission
            && let Some(draft) = self.turn.pending_draft.take()
        {
            self.abandon_awaiting_turn();
            self.restore_draft(draft);
        }
        self.push_info(format!("warning: {message}"));
    }

    /// The turn ended: clear the busy state and return the summary card it
    /// earned, if it streamed any text.
    ///
    /// A failed or cancelled turn is not worth a summary, and a step that did
    /// not report its output tokens leaves the rate unknown rather than
    /// guessing.
    pub(super) fn finish_turn(&mut self, reason: TurnFinishReason) -> Option<Entry> {
        self.busy = false;
        self.turn.awaiting = false;
        self.turn.pending_draft = None;

        let started = self.turn.started.take();
        let turn = self.turn.display.take();

        let (Some(started), Some(turn)) = (started, turn) else {
            return None;
        };

        if !turn.has_text
            || matches!(
                reason,
                TurnFinishReason::Error | TurnFinishReason::Cancelled
            )
        {
            return None;
        }

        let duration = started.elapsed();
        let rate = turn
            .output
            .value()
            .filter(|_| !turn.output.is_partial() && !duration.is_zero())
            .map(|tokens| tokens as f64 / duration.as_secs_f64());

        Some(Entry::TurnSummary {
            mode: turn.mode,
            model: self.model_display_name(&turn.model),
            duration,
            rate,
        })
    }

    /// An error before `TurnStarted` clears the busy state instead of leaving
    /// it stuck.
    pub(super) fn abandon_awaiting_turn(&mut self) {
        if self.turn.awaiting {
            self.turn.awaiting = false;
            self.turn.pending_draft = None;
            self.busy = false;
        }
    }
}
