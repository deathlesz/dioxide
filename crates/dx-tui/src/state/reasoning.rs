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
    pub(crate) filter: crate::edit::Editor,
    /// Position among the currently matching levels.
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
            filter: crate::edit::Editor::new(),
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

        self.replace_reasoning_levels(levels.clone());
        self.reasoning.source = ReasoningSource::Model;
    }

    /// Swap in a new level list, keeping the effort and an open picker's
    /// highlight on levels the model still offers. A list that lands while the
    /// picker is open must not move the user's cursor back to the current
    /// effort under a pending Enter.
    pub(super) fn replace_reasoning_levels(&mut self, levels: Vec<ReasoningEffort>) {
        let highlighted = self
            .reasoning
            .picker
            .and_then(|index| self.reasoning_at(index));

        self.reasoning.levels = levels;
        self.reasoning.effort = clamp_effort(&self.reasoning.levels, self.reasoning.effort);

        if self.reasoning.picker.is_some() {
            let rows = self.reasoning_rows();
            let kept = highlighted.and_then(|effort| {
                rows.iter()
                    .position(|&i| self.reasoning.levels[i] == effort)
            });
            self.reasoning.picker = Some(kept.unwrap_or_else(|| self.reasoning_index()));
        }
    }

    /// The reasoning levels this model offers, in display order.
    pub fn reasoning_options(&self) -> &[ReasoningEffort] {
        &self.reasoning.levels
    }

    pub fn move_reasoning_picker(&mut self, down: bool) {
        if let Some(index) = self.reasoning.picker {
            self.reasoning.picker = Some(super::picker_position(
                index,
                self.reasoning_rows().len(),
                down,
            ));
        }
    }

    pub(crate) fn reasoning_rows(&self) -> Vec<usize> {
        let labels: Vec<_> = self
            .reasoning
            .levels
            .iter()
            .map(|level| [level.label()])
            .collect();
        let fields: Vec<_> = labels.iter().map(|row| row.as_slice()).collect();
        super::overlays::ranked_indices(self.reasoning.filter.as_str(), &fields)
    }

    /// The effort at one picker index.
    pub fn reasoning_at(&self, index: usize) -> Option<ReasoningEffort> {
        self.reasoning
            .levels
            .get(*self.reasoning_rows().get(index)?)
            .copied()
    }

    /// Index of the current effort, when the model offers it.
    pub fn reasoning_index(&self) -> usize {
        self.reasoning_rows()
            .iter()
            .position(|&i| self.reasoning.levels[i] == self.reasoning.effort)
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
