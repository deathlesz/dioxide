use dx_core::provider::{ReasoningEffort, ReasoningProfile};

use crate::bridge::{ReasoningSnapshot, Versioned};

use super::AppState;

/// Where [`Reasoning::levels`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningSource {
    /// Derived from the capability flag; a published list may replace it.
    Default,
    /// Published by the driver for the selected model.
    Model,
}

/// The selected model's reasoning capability, the effort in use, and the
/// picker that chooses one.
#[derive(Debug, Clone)]
pub struct Reasoning {
    /// Provider reasoning is display-only and hidden unless enabled.
    pub show_reasoning: bool,
    /// `Some(false)` means the selected model does not advertise reasoning.
    pub supports: Option<bool>,
    /// Levels the selected model offers, from the driver.
    pub levels: Vec<ReasoningEffort>,
    /// Where [`Reasoning::levels`] came from, so a later capability event does
    /// not overwrite a model-specific list.
    pub source: ReasoningSource,
    pub effort: ReasoningEffort,
    /// Index into [`ReasoningEffort::ALL`] while choosing an effort.
    pub picker: Option<usize>,
}

impl Default for Reasoning {
    fn default() -> Self {
        Self {
            show_reasoning: false,
            supports: None,
            levels: ReasoningProfile::unknown().levels(),
            source: ReasoningSource::Default,
            effort: ReasoningEffort::Default,
            picker: None,
        }
    }
}

impl AppState {
    /// Show or hide provider reasoning, rebuilding only reasoning entries.
    pub fn toggle_reasoning(&mut self) {
        self.reasoning.show_reasoning = !self.reasoning.show_reasoning;
    }

    /// Apply the selected model's published reasoning levels.
    pub fn apply_reasoning(&mut self, snapshot: Versioned<ReasoningSnapshot>) {
        if let Some(snapshot) = self.session_gates.reasoning.offer(snapshot) {
            self.set_reasoning(&snapshot);
        }
    }

    pub(super) fn set_reasoning(&mut self, snapshot: &ReasoningSnapshot) {
        let ReasoningSnapshot::Loaded { levels } = snapshot else {
            return;
        };

        self.reasoning.levels = levels.clone();
        self.reasoning.source = ReasoningSource::Model;
        self.clamp_reasoning_selection();
    }

    /// Move the selected effort to one the model offers.
    pub(super) fn clamp_reasoning_selection(&mut self) {
        self.reasoning.effort = clamp_effort(&self.reasoning.levels, self.reasoning.effort);

        if self.reasoning.picker.is_some() {
            self.reasoning.picker = Some(self.reasoning_index());
        }
    }

    /// The reasoning levels this model offers, in display order.
    pub fn reasoning_options(&self) -> &[ReasoningEffort] {
        &self.reasoning.levels
    }

    pub fn move_reasoning_picker(&mut self, down: bool) {
        let Some(current) = self.reasoning.picker else {
            return;
        };

        let last = self.reasoning.levels.len().saturating_sub(1);
        self.reasoning.picker = Some(if down {
            (current + 1).min(last)
        } else {
            current.saturating_sub(1)
        });
    }

    /// The effort at one picker index.
    pub fn reasoning_at(&self, index: usize) -> Option<ReasoningEffort> {
        self.reasoning.levels.get(index).copied()
    }

    /// Index of the current effort, when the model offers it.
    pub fn reasoning_index(&self) -> usize {
        self.reasoning
            .levels
            .iter()
            .position(|level| *level == self.reasoning.effort)
            .unwrap_or(0)
    }
}

/// Move an unsupported effort to the nearest level the model offers.
fn clamp_effort(levels: &[ReasoningEffort], effort: ReasoningEffort) -> ReasoningEffort {
    if levels.contains(&effort) || levels.is_empty() {
        return effort;
    }

    let start = ReasoningEffort::ALL
        .iter()
        .position(|candidate| *candidate == effort)
        .unwrap_or_default();

    ReasoningEffort::ALL
        .iter()
        .skip(start)
        .chain(ReasoningEffort::ALL.iter().take(start).rev())
        .find(|candidate| levels.contains(candidate))
        .copied()
        .unwrap_or(ReasoningEffort::Default)
}
