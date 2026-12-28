use ratatui::layout::{Position, Rect};

use crate::bridge::TuiCommandSender;
use crate::commands;
use crate::edit::Editor;

use super::AppState;

/// The command and mention popup over the composer.
#[derive(Debug, Clone, Default)]
pub(crate) struct Completions {
    /// Command and argument rows currently offered above the composer.
    pub(crate) items: Vec<commands::Completion>,
    /// Selected position inside `items`.
    pub(crate) selected: Option<usize>,
    pub(crate) dismissed: bool,
    /// Set when a skill chosen from the popup disappeared on a catalog
    /// refresh. Later refreshes keep the popup unselected instead of falling
    /// back to the first remaining row until the user types or chooses again.
    selection_cleared: bool,
    /// Composer text the visible rows were computed for, so typing resets the
    /// selection to the first visible row while a list refresh keeps it.
    last_input: String,
    /// Number of completion scans run, so tests can prove cursor-only edits do
    /// not rescan a large project tree.
    #[cfg(test)]
    pub(crate) scans: usize,
    /// Last rendered palette rows and geometry for mouse hit testing.
    pub(crate) palette: PaletteGeometry,
    palette_press: Option<PalettePress>,
    palette_token: u64,
    palette_commands: Option<TuiCommandSender>,
    prefill: Option<PrefillDisplaced>,
    completion_popup: Option<Rect>,
}

/// One rendered palette command row with its clipped screen rectangle.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct PaletteRowHit {
    pub(crate) id: commands::PaletteRowId,
    pub(crate) rect: Rect,
}

/// The typed list, selection and screen rectangles the last palette frame drew.
#[derive(Debug, Clone, Default)]
pub(crate) struct PaletteGeometry {
    /// Changes whenever the rendered palette content or layout changes.
    pub(crate) revision: u64,
    pub(crate) session: String,
    pub(crate) filter: String,
    pub(crate) results: Vec<commands::PaletteRowId>,
    pub(crate) selected: Option<commands::PaletteRowId>,
    pub(crate) rows: Vec<PaletteRowHit>,
    signature: Option<PaletteSignature>,
}

#[derive(Debug, Clone, PartialEq)]
struct PaletteSignature {
    token: u64,
    session: String,
    filter: String,
    popup: Option<Rect>,
    results: Vec<commands::PaletteRowId>,
    selected: Option<commands::PaletteRowId>,
    rows: Vec<PaletteRowHit>,
}

/// Press state held between mouse down and up on a palette row.
#[derive(Debug, Clone)]
struct PalettePress {
    point: (u16, u16),
    session: String,
    filter: String,
    token: u64,
    revision: u64,
    row: commands::PaletteRowId,
    rect: Rect,
}

/// The draft a prefill displaced, kept so abandoning the command recovers it.
#[derive(Debug, Clone)]
struct PrefillDisplaced {
    prefix: String,
    displaced: Editor,
}

impl AppState {
    /// Recompute command suggestions after an input edit. Editing always
    /// un-dismisses the popup offered by `Esc`.
    pub fn refresh_completions(&mut self) {
        self.refresh_completions_inner(false);
    }

    /// Recompute suggestions after the skill catalog changed. A chosen skill
    /// that disappeared is not silently replaced by a different one.
    pub(crate) fn refresh_completions_after_catalog(&mut self) {
        self.refresh_completions_inner(true);
    }

    fn refresh_completions_inner(&mut self, catalog_refresh: bool) {
        #[cfg(test)]
        {
            self.completions.scans += 1;
        }

        // Borrowing the saved rows avoids cloning every session title on each
        // keystroke; the completion table only reads them.
        let sessions = self.resumable_sessions().collect::<Vec<_>>();
        let typed = self.input.typed_text();
        let input_changed = !catalog_refresh && self.completions.last_input != typed;
        let had_candidates = !self.completions.items.is_empty();
        let previous = self
            .completions
            .selected
            .and_then(|position| self.completions.items.get(position))
            .map(commands::Completion::id);

        let models_ready = !self.catalog_pending();
        self.completions.items = commands::suggestions_with_models(commands::SuggestionQuery {
            input: &typed,
            sessions: &sessions,
            skills: &self.discovery.skills,
            files: &self.discovery.files,
            models: &self.catalog.models,
            models_ready,
            reasoning: &self.reasoning.levels,
            now: dx_session::state::unix_seconds(),
        });
        self.completions.last_input = typed;
        self.completions.dismissed = false;
        let preserved = previous.as_ref().and_then(|id| {
            self.completions
                .items
                .iter()
                .position(|row| row.id() == *id)
        });

        let removed_skill = catalog_refresh
            && matches!(previous, Some(commands::CompletionId::Skill { .. }))
            && preserved.is_none();
        let prior_cleared = catalog_refresh && self.completions.selection_cleared;
        let (selected, cleared) = if self.completions.items.is_empty() {
            (None, prior_cleared || removed_skill)
        } else if input_changed {
            (Some(0), false)
        } else if catalog_refresh {
            match previous.as_ref() {
                Some(_) if preserved.is_some() => (preserved, false),
                Some(commands::CompletionId::Skill { .. }) => (None, true),
                Some(commands::CompletionId::Argument {
                    command: "/model", ..
                }) => (Some(preserved.unwrap_or(0)), false),
                Some(_) => (Some(preserved.unwrap_or(0)), false),
                None if self.completions.selection_cleared => (None, true),
                None if !had_candidates => (Some(0), false),
                None => (None, true),
            }
        } else if self.completions.selection_cleared && previous.is_none() {
            (None, true)
        } else {
            (Some(preserved.unwrap_or(0)), false)
        };
        self.completions.selected = selected;
        self.completions.selection_cleared = cleared;
    }

    /// How many completion scans this state has run, for tests that pin the
    /// cost of an edit.
    #[cfg(test)]
    pub fn completion_scans(&self) -> usize {
        self.completions.scans
    }

    pub fn dismiss_completions(&mut self) {
        self.completions.dismissed = true;
        self.completions.selected = None;
        self.completions.selection_cleared = false;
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
        let Some(position) = self.completions.selected else {
            self.completions.selection_cleared = false;
            self.completions.selected = Some(if down { 0 } else { last });

            return;
        };

        self.completions.selection_cleared = false;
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

    /// Record the screen rectangle of the completion popup for click routing.
    pub(crate) fn set_completion_popup(&mut self, rect: Option<Rect>) {
        self.completions.completion_popup = rect;
    }

    /// Whether a screen cell lies over the completion popup.
    pub(crate) fn completion_popup_contains(&self, column: u16, row: u16) -> bool {
        self.completions
            .completion_popup
            .is_some_and(|rect| rect.contains(Position::new(column, row)))
    }

    /// Start a new palette frame identity, invalidating any pending press.
    pub(crate) fn invalidate_palette(&mut self) {
        self.completions.palette_token = self.completions.palette_token.wrapping_add(1);
        self.completions.palette = PaletteGeometry::default();
        self.completions.palette_press = None;
    }

    /// Keep the sender the open palette uses to confirm a mouse row.
    pub(crate) fn set_palette_commands(&mut self, commands: &TuiCommandSender) {
        self.completions.palette_commands = Some(commands.clone());
    }

    pub(crate) fn clear_palette_commands(&mut self) {
        self.completions.palette_commands = None;
    }

    pub(crate) fn palette_commands(&self) -> Option<TuiCommandSender> {
        self.completions.palette_commands.clone()
    }

    /// Publish the visible palette rows and rectangles drawn this frame.
    pub(crate) fn publish_palette_geometry(
        &mut self,
        session: String,
        filter: String,
        popup: Rect,
        results: Vec<commands::PaletteRowId>,
        selected: Option<commands::PaletteRowId>,
        visible_rows: Vec<(commands::PaletteRowId, Rect)>,
    ) {
        let rows = visible_rows
            .into_iter()
            .map(|(id, rect)| PaletteRowHit { id, rect })
            .collect::<Vec<_>>();
        let token = self.completions.palette_token;
        let signature = PaletteSignature {
            token,
            session: session.clone(),
            filter: filter.clone(),
            popup: Some(popup),
            results: results.clone(),
            selected: selected.clone(),
            rows: rows.clone(),
        };
        let geometry = &mut self.completions.palette;

        if geometry.signature.as_ref() != Some(&signature) {
            geometry.revision = geometry.revision.wrapping_add(1);
            geometry.signature = Some(signature);
        }

        geometry.session = session;
        geometry.filter = filter;
        geometry.results = results;
        geometry.selected = selected;
        geometry.rows = rows;
    }

    /// Arm a palette click on the visible row under the pointer.
    pub(crate) fn arm_palette_click(&mut self, column: u16, row: u16) {
        self.completions.palette_press = None;

        if !self.help {
            return;
        }

        let point = Position::new(column, row);
        let Some(hit) = self
            .completions
            .palette
            .rows
            .iter()
            .find(|hit| hit.rect.contains(point))
            .cloned()
        else {
            return;
        };

        self.completions.palette_press = Some(PalettePress {
            point: (column, row),
            session: self.header.session_id.clone(),
            filter: self.palette_filter.as_str().to_owned(),
            token: self.completions.palette_token,
            revision: self.completions.palette.revision,
            row: hit.id,
            rect: hit.rect,
        });
    }

    /// Drop an armed palette press, as a drag or palette key does.
    pub(crate) fn cancel_palette_press(&mut self) {
        self.completions.palette_press = None;
    }

    /// Validate and take the palette row under the released pointer.
    pub(crate) fn take_palette_click(
        &mut self,
        column: u16,
        row: u16,
    ) -> Option<commands::PaletteRowId> {
        let press = self.completions.palette_press.take()?;

        if !self.help
            || self.header.session_id != press.session
            || self.palette_filter.as_str() != press.filter
            || self.completions.palette_token != press.token
        {
            return None;
        }

        let geometry = &self.completions.palette;

        if geometry.revision != press.revision
            || geometry.session != press.session
            || geometry.filter != press.filter
        {
            return None;
        }

        let current_results = commands::palette_row_ids(self, self.palette_filter.as_str());

        if current_results != geometry.results
            || commands::palette_selected_row(self) != geometry.selected
        {
            return None;
        }

        let hit = geometry.rows.iter().find(|hit| hit.id == press.row)?;

        if hit.rect != press.rect {
            return None;
        }

        let pressed = Position::new(press.point.0, press.point.1);
        let released = Position::new(column, row);

        if !hit.rect.contains(pressed) || !hit.rect.contains(released) {
            return None;
        }

        Some(press.row)
    }

    /// Remember the draft a prefill is about to displace.
    pub(crate) fn begin_prefill(&mut self, prefix: &str) {
        let typed = self.input.typed_text();

        if typed.trim() == prefix.trim() {
            return;
        }

        let current_command = typed.split_whitespace().next().unwrap_or_default();
        let pending_matches = self.completions.prefill.as_ref().is_some_and(|pending| {
            let pending_command = pending.prefix.split_whitespace().next().unwrap_or_default();

            current_command == pending_command
        });

        if !self.input.as_str().is_empty() && !pending_matches {
            self.completions.prefill = Some(PrefillDisplaced {
                prefix: prefix.to_owned(),
                displaced: self.input.clone(),
            });
        } else if let Some(pending) = &mut self.completions.prefill {
            pending.prefix = prefix.to_owned();
        }
    }

    /// Restore a displaced draft when its prefilled command is abandoned.
    ///
    /// Returns image identities that existed only in the abandoned draft and
    /// should be removed at the driver.
    pub(crate) fn abandon_prefill(&mut self) -> Option<Vec<String>> {
        let pending = self.completions.prefill.take()?;
        let typed = self.input.typed_text();
        let trimmed = typed.trim();

        if !trimmed.is_empty() {
            let command = pending.prefix.split_whitespace().next().unwrap_or_default();
            let current = trimmed.split_whitespace().next().unwrap_or_default();

            if current != command {
                return None;
            }
        }

        Some(self.restore_displaced(pending.displaced))
    }

    /// Restore a displaced draft after a prefilled command runs.
    pub(crate) fn finish_prefill(&mut self) -> Vec<String> {
        let Some(pending) = self.completions.prefill.take() else {
            return Vec::new();
        };

        self.restore_displaced(pending.displaced)
    }

    /// Forget any displaced draft when a different prompt takes over.
    pub(crate) fn discard_prefill(&mut self) {
        self.completions.prefill = None;
    }

    fn restore_displaced(&mut self, displaced: Editor) -> Vec<String> {
        let keep = displaced.attachment_ids();
        let removed = self
            .input
            .attachment_ids()
            .into_iter()
            .filter(|id| !keep.contains(id))
            .collect::<Vec<_>>();

        self.input = displaced;
        self.note_composer_activity();
        self.refresh_completions();

        removed
    }
}
