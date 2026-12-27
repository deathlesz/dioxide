use crate::bridge::{SessionSnapshot, SessionSummary};
use crate::edit::Editor;
use crate::fuzzy;

use super::AppState;

/// Saved sessions the driver published and the picker over them.
#[derive(Debug, Clone, Default)]
pub(crate) struct SessionList {
    /// Saved sessions, newest message first.
    pub(crate) items: Vec<SessionSummary>,
    pub(crate) loaded: bool,
    /// Index of the highlighted row in [`AppState::session_picker_rows`].
    pub(crate) picker: Option<usize>,
    /// Fuzzy filter typed into the session picker.
    pub(crate) filter: Editor,
    /// Selected session id waiting for the second delete key press.
    pub(crate) confirm_delete: Option<String>,
}

impl AppState {
    /// Apply TUI-only saved-session state published by the driver.
    pub fn apply_sessions(&mut self, snapshot: SessionSnapshot) {
        match snapshot {
            SessionSnapshot::Pending => self.sessions.loaded = false,
            SessionSnapshot::Loaded { sessions } => {
                self.sessions.items = sessions;
                self.sessions.loaded = true;

                if let Some(confirm) = &self.sessions.confirm_delete
                    && !self
                        .sessions
                        .items
                        .iter()
                        .any(|session| &session.id == confirm)
                {
                    self.sessions.confirm_delete = None;
                }

                // A refresh can shrink the list under an open picker.
                if self.sessions.picker.is_some() {
                    self.reselect_session();
                }
            }
        }
    }

    pub fn sessions_loaded(&self) -> bool {
        self.sessions.loaded
    }

    /// Sessions this project can resume: same root, not the open one.
    pub fn resumable_sessions(&self) -> impl Iterator<Item = &SessionSummary> {
        self.sessions
            .items
            .iter()
            .filter(|session| session.resumable && session.id != self.header.session_id)
    }

    /// Rows the session picker shows: resumable sessions ranked by the filter.
    pub fn session_picker_rows(&self) -> Vec<SessionSummary> {
        let mut rows = self
            .resumable_sessions()
            .filter_map(|session| {
                let score = fuzzy::best(
                    self.sessions.filter.as_str(),
                    [session.id.as_str(), session.title.as_str()],
                )?;

                Some((score, session.last_message_at, session.clone()))
            })
            .collect::<Vec<_>>();

        rows.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
        rows.into_iter().map(|(_, _, session)| session).collect()
    }

    /// Text shown on the session picker's filter line.
    pub fn session_picker_filter(&self) -> &str {
        self.sessions.filter.as_str()
    }

    pub fn selected_session(&self) -> Option<SessionSummary> {
        let rows = self.session_picker_rows();

        rows.get(self.sessions.picker?).cloned()
    }

    pub fn open_session_picker(&mut self) {
        self.sessions.filter.clear();
        self.sessions.filter.set_cursor(0);
        self.sessions.confirm_delete = None;
        self.sessions.picker = Some(0);
    }

    pub fn close_session_picker(&mut self) {
        self.sessions.picker = None;
        self.sessions.filter.clear();
        self.sessions.confirm_delete = None;
    }

    /// Drop a deleted saved session from the picker and clear any armed
    /// confirmation for it.
    pub(crate) fn session_deleted(&mut self, id: &str) {
        self.sessions.items.retain(|session| session.id != id);

        if self.sessions.confirm_delete.as_deref() == Some(id) {
            self.sessions.confirm_delete = None;
        }

        if self.sessions.picker.is_some() {
            if self.session_picker_rows().is_empty() {
                self.close_session_picker();
            } else {
                self.reselect_session();
            }
        }
    }

    /// Narrow the picker, keeping the selected session when it still matches.
    pub fn session_picker_push_char(&mut self, character: char) {
        self.sessions.filter.insert(character);
        self.reselect_session();
    }

    fn reselect_session(&mut self) {
        let selected = self.selected_session().map(|session| session.id);
        let rows = self.session_picker_rows();
        let preserved = selected.and_then(|id| rows.iter().position(|session| session.id == id));

        self.sessions.picker = Some(preserved.unwrap_or(0));
    }
}
