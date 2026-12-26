use super::{AppState, HISTORY_PROMPT_CAP};

/// The prompt ring a recall walks and the position inside it.
#[derive(Debug, Clone, Default)]
pub(crate) struct PromptHistory {
    /// Whether the cross-session ring has been loaded on demand.
    pub(crate) loaded: bool,
    /// Whether a load request is already in flight.
    pub(crate) requested: bool,
    /// Prompts from earlier sessions in this project, newest first.
    pub(crate) earlier: Vec<String>,
    /// Prompts sent in this session, newest first.
    pub(crate) live: Vec<String>,
    /// Position in the ring while a recall is active.
    pub(crate) index: Option<usize>,
    /// The composer text the recall started from, restored on the way back.
    pub(crate) draft: String,
}

impl AppState {
    /// Publish the cross-session prompt ring.
    pub fn apply_history(&mut self, snapshot: crate::bridge::HistorySnapshot) {
        if !snapshot.loaded {
            // A failed load releases the pending request so the next Up retries.
            self.history.requested = false;

            return;
        }

        self.history.earlier = snapshot.prompts;
        self.history.loaded = true;
        self.history.requested = true;
    }

    /// Whether pressing Up should ask for the cross-session prompt ring.
    pub fn history_needs_load(&self) -> bool {
        !self.history.loaded && !self.history.requested
    }

    /// Mark the one on-demand history load as requested.
    pub fn mark_history_requested(&mut self) {
        self.history.requested = true;
    }

    /// Remember a prompt this session sent, newest first.
    ///
    /// Sending the same prompt twice keeps one copy: the ring is for reaching a
    /// prompt again, not for replaying a history of sends.
    pub fn record_prompt(&mut self, text: &str) {
        let text = text.trim();

        if text.is_empty() {
            return;
        }

        self.history.live.retain(|prompt| prompt != text);
        self.history.live.insert(0, text.to_owned());
        self.history.live.truncate(HISTORY_PROMPT_CAP);
    }

    /// The ring a recall walks: this session's prompts, then earlier sessions'.
    ///
    /// Borrowed so recalling a prompt copies only the entry placed in the
    /// editor, not the whole history.
    fn history_ring(&self) -> Vec<&str> {
        let mut seen = std::collections::HashSet::new();

        self.history
            .live
            .iter()
            .chain(self.history.earlier.iter())
            .map(String::as_str)
            .filter(|prompt| seen.insert(*prompt))
            .collect()
    }

    /// How many prompts the ring holds.
    pub fn history_ring_len(&self) -> usize {
        self.history_ring().len()
    }

    /// Move one prompt older, returning `(index, total)` for the status line.
    pub fn history_previous(&mut self) -> Option<(usize, usize)> {
        let (next, total, entry) = {
            let ring = self.history_ring();

            if ring.is_empty() {
                return None;
            }

            let next = self
                .history
                .index
                .map_or(0, |index| index + 1)
                .min(ring.len() - 1);

            (next, ring.len(), String::from(ring[next]))
        };

        // The draft is saved once, on the press that starts the walk, so the
        // half-typed text is restored at the end rather than the first recall.
        if self.history.index.is_none() {
            self.history.draft = self.input();
        }

        self.history.index = Some(next);
        self.input.set_text(entry);

        Some((next + 1, total))
    }

    /// Move one prompt newer, returning `None` once the draft is back.
    ///
    /// The outer `None` means no recall is active, so the caller can fall
    /// through to the editor's own line motion.
    pub fn history_next(&mut self) -> Option<Option<(usize, usize)>> {
        let index = self.history.index?;

        if index == 0 {
            let draft = std::mem::take(&mut self.history.draft);

            self.input.set_text(draft);
            self.history.index = None;

            return Some(None);
        }

        let (next, total, entry) = {
            let ring = self.history_ring();
            let next = index - 1;
            let entry = String::from(*ring.get(next)?);

            (next, ring.len(), entry)
        };

        self.history.index = Some(next);
        self.input.set_text(entry);

        Some(Some((next + 1, total)))
    }

    /// End a recall, leaving the composer text in place.
    pub fn end_history(&mut self) {
        if self.history.index.take().is_some() {
            self.history.draft.clear();
        }
    }

    /// Restored history is a different conversation state: this session's
    /// prompts restart from its own transcript, because the driver journals
    /// every prompt and the restored user entries are exactly the live part.
    pub(super) fn adopt_restored_prompts(&mut self, entries: &[dx_core::event::HistoryEntry]) {
        self.history.live = entries
            .iter()
            .filter(|entry| entry.role == dx_core::event::HistoryRole::User)
            .map(|entry| entry.text.trim())
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .rev()
            .collect();
        self.history.live.truncate(HISTORY_PROMPT_CAP);
        self.end_history();
    }

    /// A new session owns a fresh prompt ring of its own.
    pub(super) fn clear_live_prompts(&mut self) {
        self.history.live.clear();
    }
}
