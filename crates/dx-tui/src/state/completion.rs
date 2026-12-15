use crate::commands;

use super::{AppState, now_seconds};

/// The command and mention popup over the composer.
#[derive(Debug, Clone, Default)]
pub(crate) struct Completions {
    /// Command and argument rows currently offered above the composer.
    pub(crate) items: Vec<commands::Completion>,
    /// Selected position inside `items`.
    pub(crate) selected: Option<usize>,
    pub(crate) dismissed: bool,
    /// Number of completion scans run, so tests can prove cursor-only edits do
    /// not rescan a large project tree.
    #[cfg(test)]
    pub(crate) scans: usize,
}

impl AppState {
    /// Recompute command suggestions after an input edit. Editing always
    /// un-dismisses the popup offered by `Esc`.
    pub fn refresh_completions(&mut self) {
        #[cfg(test)]
        {
            self.completions.scans += 1;
        }

        // Borrowing the saved rows avoids cloning every session title on each
        // keystroke; the completion table only reads them.
        let sessions = self.resumable_sessions().collect::<Vec<_>>();
        let typed = self.input.typed_text();

        self.completions.items = commands::suggestions(
            &typed,
            &sessions,
            &self.discovery.skills,
            &self.discovery.files,
            &self.reasoning.levels,
            now_seconds(),
        );
        self.completions.dismissed = false;
        self.completions.selected = if self.completions.items.is_empty() {
            None
        } else {
            Some(
                self.completions
                    .selected
                    .unwrap_or(0)
                    .min(self.completions.items.len() - 1),
            )
        };
    }

    /// How many completion scans this state has run, for tests that pin the
    /// cost of an edit.
    #[cfg(test)]
    pub fn completion_scans(&self) -> usize {
        self.completions.scans
    }

    pub fn dismiss_completions(&mut self) {
        self.completions.dismissed = true;
    }

    /// Whether the visible completion rows are `@` file mentions.
    pub fn completion_is_mention(&self) -> bool {
        self.completions
            .items
            .first()
            .is_some_and(commands::Completion::is_mention)
    }

    pub fn completion_visible(&self) -> bool {
        !self.completions.dismissed
            && !self.completions.items.is_empty()
            && !self.help
            && self.login.picker.is_none()
            && self.login.modal.is_none()
            && self.catalog.picker.is_none()
            && self.sessions.picker.is_none()
            && self.reasoning.picker.is_none()
            && self.overlays.question.is_none()
    }

    /// The row selected in the completion popup, if it is visible.
    pub fn selected_completion(&self) -> Option<commands::Completion> {
        if !self.completion_visible() {
            return None;
        }

        let position = self.completions.selected?;

        self.completions.items.get(position).cloned()
    }

    pub fn move_completion(&mut self, down: bool) {
        if self.completions.items.is_empty() {
            return;
        }

        let last = self.completions.items.len() - 1;
        let position = self.completions.selected.unwrap_or(0);

        self.completions.selected = Some(if down {
            (position + 1).min(last)
        } else {
            position.saturating_sub(1)
        });
    }

    /// Replace the composer with the selected command. Returns whether a
    /// completion was applied.
    pub fn complete_selected(&mut self) -> bool {
        let Some(completion) = self.selected_completion() else {
            return false;
        };

        self.input.set_text(completion.completed_input());
        self.refresh_completions();

        true
    }
}
