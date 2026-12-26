use std::time::Instant;

use dx_core::TurnFinishReason;
use dx_core::event::SkillInvocation;
use dx_core::usage::Total;
use dx_session::runtime::SkillDelivery;

use super::{AppState, Entry, ViewKey};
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
    /// When the current compaction pass started, for its busy line.
    pub(crate) compacting: Option<Instant>,
    /// Stable busy-line verb seed for this turn.
    pub(crate) seed: u64,
    /// Index of the rotating busy frame.
    pub(crate) spinner_phase: usize,
    /// The UI asked for a turn and is waiting for it to start.
    pub(crate) awaiting: bool,
    admission: u64,
    pub(super) pending_draft: Option<Editor>,
    /// Unsent skill activations waiting for the driver's admission verdict.
    /// An accepted continuation is dropped when its delivery or queue update
    /// arrives; a rejected one restores its compact invocation to the draft.
    pub(super) pending_skills: Vec<PendingSkillAdmission>,
    /// Display-only telemetry from the live turn, never journaled.
    pub(crate) display: Option<TurnDisplay>,
}

/// One optimistic skill admission whose draft can still be restored.
#[derive(Debug, Clone)]
pub(super) struct PendingSkillAdmission {
    pub(super) admission: u64,
    pub(super) draft: Editor,
    pub(super) label: String,
    /// Whether the activation was optimistically shown as pending steering.
    pub(super) steering: bool,
    /// The view and target the activation was bound to at submission.
    pub(super) view: ViewKey,
}

impl AppState {
    /// A driver-started turn: the busy line and the turn's own usage counters
    /// start from zero.
    pub(super) fn begin_turn(&mut self, turn: u64) {
        self.busy = true;
        self.turn.awaiting = false;
        self.turn.pending_draft = None;
        self.turn.started = Some(Instant::now());
        self.turn.compacting = None;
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

    /// Reserve one truthful optimistic admission identity.
    fn reserve_admission(&mut self) -> u64 {
        self.turn.admission = self.turn.admission.wrapping_add(1);
        self.turn.admission
    }

    /// Mark the UI as waiting for a driver-started turn.
    pub fn request_turn(&mut self, status: impl Into<String>) {
        self.busy = true;
        self.turn.awaiting = true;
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
        let admission = self.reserve_admission();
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
        invocation: SkillInvocation,
        command: &str,
        delivery: SkillDelivery,
    ) {
        let view = self.view_key();
        let _ = self.send_skill_in_view(commands, view, invocation, command, delivery);
    }

    /// Send one skill activation bound to the view captured before crossing
    /// the bridge. A member follow-up is refused locally so the draft stays.
    /// Returns whether the activation was handed to the driver.
    pub(crate) fn send_skill_in_view(
        &mut self,
        commands: &TuiCommandSender,
        view: ViewKey,
        invocation: SkillInvocation,
        command: &str,
        delivery: SkillDelivery,
    ) -> bool {
        let name = invocation.name.clone();
        let label = invocation.label();
        let draft = Editor::from_text(command.to_owned());

        if view.agent.is_none() && self.header.model.trim().is_empty() {
            let message = self.no_model_message();
            self.refuse(message);

            return false;
        }

        if view.agent.is_some() && delivery == SkillDelivery::FollowUp {
            self.refuse(
                "follow-up queue is not supported for a member; press Enter to send the skill",
            );

            return false;
        }

        let target_name = view
            .agent
            .as_ref()
            .and_then(|id| {
                self.agents
                    .views
                    .iter()
                    .find(|agent| agent.id == *id)
                    .and_then(|agent| agent.name.clone())
            })
            .or_else(|| view.agent.clone())
            .unwrap_or_default();
        let member_busy = view.agent.as_ref().is_some_and(|id| {
            self.agents
                .views
                .iter()
                .find(|agent| agent.id == *id)
                .is_some_and(|agent| agent.status == dx_core::subagent::ChildStatus::Working)
        });
        let admission = self.reserve_admission();
        let agent = view.agent.clone();
        if commands
            .send(TuiCommand::ActivateSkill {
                admission: Some(admission),
                epoch: view.epoch,
                agent,
                invocation,
                delivery,
            })
            .is_err()
        {
            self.restore_draft(draft);
            return false;
        }

        if view.agent.is_some() {
            let current = self.view_key() == view;
            match delivery {
                SkillDelivery::Enter if member_busy => {
                    self.turn.pending_skills.push(PendingSkillAdmission {
                        admission,
                        draft,
                        label: label.clone(),
                        steering: true,
                        view,
                    });
                    if current {
                        self.remember_steering(label);
                        self.set_status("steering after the current step".to_owned());
                    }
                }
                SkillDelivery::Enter => {
                    self.turn.pending_skills.push(PendingSkillAdmission {
                        admission,
                        draft,
                        label,
                        steering: false,
                        view,
                    });
                    if current {
                        self.set_status(format!("loading skill {name} for @{target_name}…"));
                    }
                }
                SkillDelivery::FollowUp => {}
            }

            return true;
        }

        let was_busy = self.busy;
        match (delivery, was_busy) {
            (SkillDelivery::Enter, false) => {
                self.request_turn("requesting the model…");
                self.turn.pending_draft = Some(draft);
                self.set_status(format!("loading skill {name}…"));
            }
            (SkillDelivery::Enter, true) => {
                self.turn.pending_skills.push(PendingSkillAdmission {
                    admission,
                    draft,
                    label: label.clone(),
                    steering: true,
                    view,
                });
                self.remember_steering(label);
                self.set_status("steering after the current step".to_owned());
            }
            (SkillDelivery::FollowUp, _) => {
                self.turn.pending_skills.push(PendingSkillAdmission {
                    admission,
                    draft,
                    label,
                    steering: false,
                    view,
                });
                self.set_status(format!("queuing skill {name}…"));
            }
        }

        true
    }

    #[cfg(test)]
    pub(crate) fn pending_skill_count(&self) -> usize {
        self.turn.pending_skills.len()
    }

    /// Drop the optimistic pending row once its skill is delivered.
    pub(super) fn acknowledge_skill_delivery(&mut self, invocation: &SkillInvocation) {
        let label = invocation.label();
        if let Some(position) = self
            .turn
            .pending_skills
            .iter()
            .position(|pending| pending.view.agent.is_none() && pending.label == label)
        {
            let pending = self.turn.pending_skills.remove(position);
            if pending.steering {
                self.drop_steering(&label);
            }
        }
    }

    /// Drop the matching pending row for the view that received the skill.
    pub(super) fn acknowledge_skill_delivery_for(
        &mut self,
        view: &ViewKey,
        invocation: &SkillInvocation,
    ) {
        let label = invocation.label();
        let Some(position) = self
            .turn
            .pending_skills
            .iter()
            .position(|pending| pending.view == *view && pending.label == label)
        else {
            return;
        };
        let pending = self.turn.pending_skills.remove(position);
        if pending.steering {
            self.drop_steering(&label);
        }
    }

    /// Newly queued skills are no longer awaiting a rejection verdict.
    pub(super) fn accept_queued_skills(&mut self, added: &[String]) {
        for label in added {
            if let Some(position) = self
                .turn
                .pending_skills
                .iter()
                .position(|pending| pending.view.agent.is_none() && pending.label == *label)
            {
                let pending = self.turn.pending_skills.remove(position);
                if pending.steering {
                    self.drop_steering(&pending.label);
                }
            }
        }
    }

    fn restore_draft(&mut self, draft: Editor) {
        self.input.prepend_draft(draft);
        self.refresh_completions();
    }

    /// Restore a deferred skill draft after its replay was rejected while the
    /// same view and epoch remain current.
    pub(crate) fn restore_skill_draft(&mut self, draft: Editor) {
        if self.input_editor().same_draft(&draft) {
            return;
        }
        self.restore_draft(draft);
    }

    /// Clear a deferred skill command from the composer when the user has not
    /// edited it since the defer, preserving any newer draft.
    pub(crate) fn clear_deferred_skill_draft(&mut self, draft: &Editor) {
        if self.input_editor().same_draft(draft) {
            self.set_input(String::new());
        }
    }

    pub(super) fn reject_turn(
        &mut self,
        admission: u64,
        epoch: u64,
        agent: Option<String>,
        message: String,
    ) {
        if epoch != self.session_epoch {
            if let Some(position) = self
                .turn
                .pending_skills
                .iter()
                .position(|pending| pending.admission == admission)
            {
                let pending = self.turn.pending_skills.remove(position);
                if pending.steering {
                    self.drop_steering(&pending.label);
                }
            }

            return;
        }

        let current_view = self.view_key();

        if self.turn.awaiting && self.turn.admission == admission && agent.is_none() {
            if let Some(draft) = self.turn.pending_draft.take() {
                self.abandon_awaiting_turn();
                self.restore_draft(draft);
            }
            if current_view.agent.is_none() {
                self.push_info(format!("warning: {message}"));
            } else {
                self.refuse(format!("turn refused: {message}"));
            }

            return;
        }

        if let Some(position) = self
            .turn
            .pending_skills
            .iter()
            .position(|pending| pending.admission == admission)
        {
            let pending = self.turn.pending_skills.remove(position);
            if pending.steering {
                self.drop_steering(&pending.label);
            }
            if pending.view.epoch == epoch
                && pending.view.agent == agent
                && current_view == pending.view
            {
                self.restore_draft(pending.draft);
                if pending.view.agent.is_none() {
                    self.push_info(format!("warning: {message}"));
                } else {
                    self.refuse(format!("skill not loaded: {message}"));
                }
            }

            return;
        }

        if agent.is_none() {
            if current_view.agent.is_none() {
                self.push_info(format!("warning: {message}"));
            } else {
                self.refuse(format!("turn refused: {message}"));
            }
        }
    }

    /// The turn ended: clear the busy state and return the summary card it
    /// earned, if it streamed any text.
    ///
    /// A failed or cancelled turn is not worth a summary, and a step that did
    /// not report its output tokens leaves the rate unknown rather than
    /// guessing.
    pub(super) fn finish_turn(&mut self, reason: TurnFinishReason) -> Option<Entry> {
        self.busy = false;
        self.turn.compacting = None;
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

    /// Whether a compaction pass is currently displayed as running.
    pub(crate) fn compacting(&self) -> bool {
        self.turn.compacting.is_some()
    }

    /// Whether the viewed member has a compaction pass in flight.
    pub(crate) fn member_compacting(&self) -> bool {
        self.member
            .as_ref()
            .is_some_and(|member| member.compacting.is_some())
    }

    /// Whether the root draws the busy line and its interrupt controls.
    pub(crate) fn busy_indicator(&self) -> bool {
        self.busy || self.compacting()
    }
}
