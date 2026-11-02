use crate::question::QuestionProgress;

use super::AppState;

/// The modal offered after `present_plan` succeeds in plan mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanChoice {
    pub plan: String,
    pub highlight: usize,
}

/// What the user picked in the plan hand-off modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanAction {
    ImplementHere,
    ImplementInNewSession,
    Stay,
}

impl PlanChoice {
    pub const ROWS: usize = 3;

    pub fn move_highlight(&mut self, down: bool) {
        let last = Self::ROWS - 1;

        self.highlight = if down {
            (self.highlight + 1).min(last)
        } else {
            self.highlight.saturating_sub(1)
        };
    }

    pub fn action(&self) -> PlanAction {
        match self.highlight {
            0 => PlanAction::ImplementHere,
            1 => PlanAction::ImplementInNewSession,
            _ => PlanAction::Stay,
        }
    }
}

/// The two panels that open over the transcript and take the keyboard first.
#[derive(Debug, Clone, Default)]
pub struct Overlays {
    pub question: Option<QuestionProgress>,
    /// The plan hand-off modal offered once a plan-presenting turn finishes.
    pub plan_choice: Option<PlanChoice>,
    pub(super) pending_plan: Option<String>,
}

impl AppState {
    pub fn dismiss_plan_choice(&mut self) {
        self.overlays.plan_choice = None;
        self.overlays.pending_plan = None;
    }

    pub fn move_plan_choice(&mut self, down: bool) {
        if let Some(choice) = &mut self.overlays.plan_choice {
            choice.move_highlight(down);
        }
    }
}
