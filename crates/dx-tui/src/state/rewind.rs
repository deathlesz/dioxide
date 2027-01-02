//! Message rewind: the double-Esc arming, and the selection walked while
//! choosing a user prompt to return to.
//!
//! # The double-Esc rule
//!
//! Every handled key clears the arm flag before it is applied, so any key that
//! is not part of the run breaks it. The arm flag is raised only by an `Esc`
//! that reaches the composer bindings and finds nothing to consume: no modal,
//! drawer, palette, or completion popup took the key, and no member view, drag
//! selection, busy turn, or draft was cleared by it. An `Esc` that did consume
//! something leaves the flag down, so it takes two fresh idles afterwards.
//!
//! When an `Esc` reaches the same place with the flag already raised, the
//! composer is idle by construction (nothing was there to consume it) and
//! rewind selection opens. Nothing here depends on timing: two `Esc` keys in a
//! row with no other handled key between them are the whole condition.
//!
//! While rewind selection is open it owns the keyboard after any overlay in
//! front of it: only the selection keys, `Enter`, `Esc`, and Ctrl-C mean
//! anything, and the composer and transcript bindings are suspended.

use super::{AppState, Entry};

/// The rewind selection, and whether the previous handled key armed it.
#[derive(Debug, Clone, Default)]
pub(crate) struct Rewind {
    /// Whether rewind selection owns the keyboard.
    pub(crate) active: bool,
    /// Highlighted candidate, as a 0-based ordinal among the session
    /// transcript's [`Entry::User`] entries. Meaningless while `active` is
    /// false.
    pub(crate) selected: usize,
    /// The previous handled key was an `Esc` the composer bindings spent on
    /// nothing, so the next one opens rewind selection.
    pub(crate) esc_armed: bool,
}

impl AppState {
    /// How many user prompts the session transcript holds.
    pub fn rewind_candidates(&self) -> usize {
        self.transcript
            .entries
            .iter()
            .filter(|entry| matches!(entry, Entry::User(..)))
            .count()
    }

    /// Whether rewind selection owns the keyboard.
    pub fn rewind_active(&self) -> bool {
        self.rewind.active
    }

    /// Index into `transcript.entries` of the entry the rewind highlight is on.
    pub fn rewind_highlight(&self) -> Option<usize> {
        if !self.rewind.active {
            return None;
        }

        self.transcript
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| matches!(entry, Entry::User(..)))
            .nth(self.rewind.selected)
            .map(|(index, _)| index)
    }

    /// The 0-based ordinal among the session transcript's user prompts that
    /// `TuiCommand::Rewind` names for the highlighted message.
    pub fn rewind_user_index(&self) -> Option<usize> {
        let total = self.rewind_candidates();
        (self.rewind.active && self.rewind.selected < total).then_some(self.rewind.selected)
    }

    /// Open rewind selection, or say why nothing can be rewound.
    ///
    /// The highlight starts on the most recent user prompt; a transcript with
    /// no user prompt stays closed and reports that there is nothing to rewind.
    pub fn enter_rewind(&mut self) {
        let total = self.rewind_candidates();
        if total == 0 {
            self.exit_rewind();
            self.set_status("nothing to rewind");

            return;
        }

        self.rewind.active = true;
        self.rewind.esc_armed = false;
        self.rewind.selected = total - 1;
        self.announce_rewind();
    }

    /// Close rewind selection and drop the arm flag.
    pub fn exit_rewind(&mut self) {
        self.rewind = Rewind::default();
    }

    /// Move the highlight one user prompt older, clamped at the first one.
    pub fn rewind_older(&mut self) {
        if self.rewind.active && self.rewind.selected > 0 {
            self.rewind.selected -= 1;
            self.announce_rewind();
        }
    }

    /// Move the highlight one user prompt newer, clamped at the last one.
    pub fn rewind_newer(&mut self) {
        if self.rewind.active && self.rewind.selected + 1 < self.rewind_candidates() {
            self.rewind.selected += 1;
            self.announce_rewind();
        }
    }

    /// Say which user prompt the highlight is on.
    fn announce_rewind(&mut self) {
        let total = self.rewind_candidates();
        self.set_status(format!(
            "rewind to message {}/{}",
            self.rewind.selected + 1,
            total
        ));
    }

    /// Apply the driver's answer to a rewind request.
    ///
    /// The transcript becomes the history the driver kept, the selected prompt
    /// is handed back to the composer for editing, and rewind selection closes:
    /// the request has been answered, so the highlight has nothing left to
    /// name.
    pub(super) fn apply_rewound(
        &mut self,
        entries: Vec<dx_core::event::HistoryEntry>,
        prompt: String,
    ) {
        self.view_memory
            .remove(&crate::state::ViewKey::root(self.session_epoch));
        self.transcript.pending_anchor = None;
        self.transcript.pending_anchor_ready = false;
        self.replace_transcript(entries);
        self.exit_rewind();
        self.clear_view_state();
        self.leave_member_for_root();
        self.clear_view_state();
        self.transcript.expanded = false;
        // The composer is refilled with the selected prompt's text alone: any
        // draft image the driver still holds is dropped and its removal is
        // forwarded by the run loop.
        let removed = self.clear_input();
        self.pending_attachment_removals.extend(removed);
        self.set_input(prompt);
        self.set_status("rewound to message");
    }

    /// Take the draft image identities a rewind dropped, so the run loop can
    /// forward their `RemoveAttachment`.
    pub(crate) fn take_pending_attachment_removals(&mut self) -> Vec<String> {
        std::mem::take(&mut self.pending_attachment_removals)
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dx_core::content::ImageInput;
    use dx_core::event::{AgentEvent, HistoryEntry, HistoryRole};
    use dx_core::policy::Mode;
    use dx_core::subagent::ChildStatus;

    use super::AppState;
    use crate::bridge::{AgentView, UiControl};
    use crate::state::{Entry, Header, Point, RowKey, Selection, ViewKey};

    fn state() -> AppState {
        AppState::new(Header {
            model: "vendor/model".to_owned(),
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: PathBuf::from("/work/project"),
            launch_dir: PathBuf::from("/work/project"),
            version: "0.1.0".to_owned(),
            branch: None,
        })
    }

    fn history_entry(role: HistoryRole, text: &str) -> HistoryEntry {
        HistoryEntry {
            compaction: None,
            nested_audit: Vec::new(),
            role,
            text: text.to_owned(),
            images: Vec::new(),
            tool: None,
            arguments: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
        }
    }

    fn image(path: &str) -> ImageInput {
        ImageInput::new("image/png", PathBuf::from(path), 1, 1, 2)
    }

    fn member() -> AgentView {
        AgentView {
            id: "a1".to_owned(),
            name: Some("worker".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status: ChildStatus::Working,
            elapsed_ms: 1_000,
            steps: 1,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        }
    }

    #[test]
    fn rewinding_starts_on_the_newest_prompt_and_maps_ordinals_past_other_entries() {
        let mut state = state();
        state.transcript.entries = vec![
            Entry::User("first".to_owned(), Mode::Coding),
            Entry::Assistant("reply".to_owned()),
            Entry::Images(vec![image("/tmp/one.png")]),
            Entry::User("second".to_owned(), Mode::Coding),
            Entry::Info("notice".to_owned()),
            Entry::User("third".to_owned(), Mode::Coding),
            Entry::Assistant("latest".to_owned()),
        ];

        assert_eq!(state.rewind_candidates(), 3);
        assert_eq!(state.rewind_highlight(), None);
        assert_eq!(state.rewind_user_index(), None);

        state.enter_rewind();

        assert!(state.rewind_active());
        assert_eq!(state.rewind.selected, 2);
        assert_eq!(state.rewind_highlight(), Some(5));
        assert_eq!(state.rewind_user_index(), Some(2));
        assert_eq!(state.status, "rewind to message 3/3");

        state.rewind_older();
        assert_eq!(state.rewind.selected, 1);
        assert_eq!(state.rewind_highlight(), Some(3));
        assert_eq!(state.status, "rewind to message 2/3");

        state.rewind_older();
        assert_eq!(state.rewind.selected, 0);
        assert_eq!(state.rewind_highlight(), Some(0));

        state.rewind_older();
        assert_eq!(state.rewind.selected, 0, "the oldest prompt clamps");

        state.rewind_newer();
        assert_eq!(state.rewind.selected, 1);

        state.rewind_newer();
        assert_eq!(state.rewind.selected, 2);

        state.rewind_newer();
        assert_eq!(state.rewind.selected, 2, "the newest prompt clamps");
    }

    #[test]
    fn rewinding_without_user_prompts_says_there_is_nothing_to_rewind() {
        let mut state = state();
        state.transcript.entries = vec![
            Entry::Assistant("answer".to_owned()),
            Entry::Images(vec![image("/tmp/one.png")]),
            Entry::Info("notice".to_owned()),
        ];
        state.rewind.esc_armed = true;

        state.enter_rewind();

        assert!(!state.rewind_active());
        assert!(!state.rewind.esc_armed);
        assert_eq!(state.rewind_highlight(), None);
        assert_eq!(state.rewind_user_index(), None);
        assert_eq!(state.status, "nothing to rewind");
    }

    #[test]
    fn rewound_applies_the_prefix_refills_text_and_clears_live_state() {
        let mut state = state();
        state
            .transcript
            .entries
            .push(Entry::User("dropped".to_owned(), Mode::Coding));
        state.apply_event(AgentEvent::TextDelta {
            text: "streaming answer".to_owned(),
        });
        state.apply_event(AgentEvent::ReasoningDelta {
            text: "streaming thought".to_owned(),
        });
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "sleep 10" }),
        });
        state.apply_event(UiControl::ProcessProgress {
            process_id: "proc-1".to_owned(),
            chunk: "output".to_owned(),
            truncated: false,
            reset: false,
        });
        state.transcript.selection = Some(Selection {
            anchor: Point::new(0, 0),
            focus: Point::new(0, 3),
            dragging: false,
            click_ms: 0,
            clicks: 1,
        });
        state.remember_steering("steer".to_owned());
        state.open_btw("why?");
        state.open_member(&member());
        state.record_prompt("dropped");
        state.apply_event(UiControl::AttachmentAdded {
            path: "/tmp/draft.png".to_owned(),
            media_type: "image/png".to_owned(),
            width: 1,
            height: 1,
            bytes: 2,
        });
        state.enter_rewind();

        state.apply_event(UiControl::Rewound {
            entries: vec![
                history_entry(HistoryRole::User, "kept"),
                history_entry(HistoryRole::Assistant, "kept reply"),
            ],
            prompt: "redo this".to_owned(),
        });

        assert!(!state.rewind_active());
        assert_eq!(state.rewind_highlight(), None);
        assert_eq!(
            state.transcript.entries,
            vec![
                Entry::User("kept".to_owned(), Mode::Coding),
                Entry::Assistant("kept reply".to_owned()),
            ]
        );
        assert!(!state.banner_pending);
        assert!(state.streams.text.is_empty());
        assert!(state.reasoning().is_empty());
        assert!(state.tools.runs.is_empty());
        assert!(state.processes.buffers.is_empty());
        assert!(state.processes.exits.is_empty());
        assert!(state.transcript.selection.is_none());
        assert!(state.pending_steering().is_empty());
        assert!(state.btw.panel.is_none());
        assert!(state.member.is_none());
        assert_eq!(state.input(), "redo this");
        assert!(state.input_editor().attachments().is_empty());
        assert_eq!(
            state.take_pending_attachment_removals(),
            vec!["/tmp/draft.png".to_owned()]
        );
        assert!(state.take_pending_attachment_removals().is_empty());
        assert_eq!(state.history.live, vec!["kept".to_owned()]);
        assert_eq!(state.status, "rewound to message");
    }

    #[test]
    fn rewinding_to_the_start_keeps_a_resumed_banners_suppression() {
        let mut state = state();
        state.apply_event(UiControl::HistoryRestored {
            entries: vec![history_entry(HistoryRole::User, "only prompt")],
        });
        assert!(!state.banner_pending);

        state.apply_event(UiControl::Rewound {
            entries: Vec::new(),
            prompt: "only prompt".to_owned(),
        });

        assert!(state.transcript.entries.is_empty());
        assert_eq!(state.input(), "only prompt");
        assert_eq!(state.status, "rewound to message");
    }

    #[test]
    fn replacing_history_or_switching_sessions_clears_rewind_selection() {
        let mut state = state();
        state
            .transcript
            .entries
            .push(Entry::User("prompt".to_owned(), Mode::Coding));
        state.enter_rewind();
        assert!(state.rewind_active());

        state.apply_event(UiControl::HistoryRestored {
            entries: vec![history_entry(HistoryRole::User, "restored")],
        });

        assert!(!state.rewind_active());
        assert!(!state.rewind.esc_armed);

        state
            .transcript
            .entries
            .push(Entry::User("another".to_owned(), Mode::Coding));
        state.enter_rewind();
        assert!(state.rewind_active());

        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });

        assert!(!state.rewind_active());
        assert!(!state.rewind.esc_armed);
    }
    #[test]
    fn rewind_clears_stale_root_view_state_and_memory() {
        for member_open in [false, true] {
            let mut state = state();
            state
                .transcript
                .push_row(Entry::User("drop".to_owned(), Mode::Coding), None);
            let stale = state.transcript.row_keys[0].clone();
            assert!(matches!(stale, RowKey::Local(_)));
            state.transcript.open_rows.insert(stale.clone());
            state.transcript.focus = Some(stale);
            state.transcript.expanded = true;
            if member_open {
                state.open_member(&member());
                assert!(
                    state
                        .view_memory
                        .contains_key(&ViewKey::root(state.session_epoch())),
                    "leaving root for the member did not save root memory"
                );
            }

            state.apply_event(UiControl::Rewound {
                entries: vec![history_entry(HistoryRole::User, "kept")],
                prompt: "kept".to_owned(),
            });

            assert!(state.member.is_none(), "member stayed open");
            assert!(
                state.transcript.open_rows.is_empty(),
                "stale row expansion survived rewind"
            );
            assert!(state.transcript.focus.is_none(), "stale focus survived");
            assert!(!state.transcript.expanded, "stale expand-all survived");
            assert!(
                !state
                    .view_memory
                    .contains_key(&ViewKey::root(state.session_epoch())),
                "rewind re-remembered stale root memory"
            );
            assert!(
                state.previous_views.is_empty(),
                "rewind kept a stale back stack"
            );
        }
    }
}
