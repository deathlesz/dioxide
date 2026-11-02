use crate::bridge::{SessionSnapshot, SessionSummary};
use crate::edit::Editor;
use crate::fuzzy;

use super::{AppState, format_age, now_seconds};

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
}

impl AppState {
    /// Apply TUI-only saved-session state published by the driver.
    pub fn apply_sessions(&mut self, snapshot: SessionSnapshot) {
        match snapshot {
            SessionSnapshot::Pending => self.sessions.loaded = false,
            SessionSnapshot::Loaded { sessions } => {
                self.sessions.items = sessions;
                self.sessions.loaded = true;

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

    /// The multi-line `/sessions` report, including cross-project sessions,
    /// newest message first. The age column is the newest message, not the
    /// session's creation time.
    pub fn session_report(&self) -> String {
        if self.sessions.items.is_empty() {
            return "no saved sessions".to_owned();
        }

        let now = now_seconds();
        // The driver publishes the authoritative order, but a filter or a
        // manual snapshot can arrive unsorted; the report is always readable
        // newest message first.
        let mut sessions = self.sessions.items.iter().collect::<Vec<_>>();

        sessions.sort_by(|left, right| {
            right
                .last_message_at
                .cmp(&left.last_message_at)
                .then_with(|| left.id.cmp(&right.id))
        });

        sessions
            .into_iter()
            .map(|session| {
                let marker = if session.id == self.header.session_id {
                    "→ "
                } else {
                    "  "
                };

                format!(
                    "{marker}{:<30}  {:<5}  {:<16}  {}",
                    session.id,
                    format_age(session.last_message_at, now),
                    session.project,
                    session.title
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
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

    /// Apply one editing command to the session filter.
    pub fn edit_session_filter(&mut self, edit: crate::edit::Edit) {
        self.sessions.filter.apply(edit);
        self.reselect_session();
    }

    pub fn selected_session(&self) -> Option<SessionSummary> {
        let rows = self.session_picker_rows();

        rows.get(self.sessions.picker?).cloned()
    }

    pub fn open_session_picker(&mut self) {
        self.sessions.filter.clear();
        self.sessions.filter.set_cursor(0);
        self.sessions.picker = Some(0);
    }

    pub fn close_session_picker(&mut self) {
        self.sessions.picker = None;
        self.sessions.filter.clear();
    }

    pub fn move_session_picker(&mut self, down: bool) {
        let last = self.session_picker_rows().len().saturating_sub(1);
        let position = self.sessions.picker.unwrap_or(0);

        self.sessions.picker = Some(if down {
            (position + 1).min(last)
        } else {
            position.saturating_sub(1)
        });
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
