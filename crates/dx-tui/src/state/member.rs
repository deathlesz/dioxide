//! One member's conversation, drawn in place of the session transcript.
//!
//! A member runs its own agent loop with its own journal, so its conversation is
//! rebuilt from that journal when the drawer opens it and then streams live from
//! the nested events the driver forwards. It is its own [`Transcript`] — with its
//! own scroll, selection, live tool runs, and layout cache — so the session's
//! transcript keeps its position and its cached layout while a member is shown,
//! and both views draw through the same renderer.

use dx_core::content::ImageInput;
use dx_core::event::AgentEvent;
use dx_core::subagent::ChildStatus;
use dx_core::tool::ToolStatus;
use tokio::sync::mpsc;

use crate::bridge::TuiCommand;
use crate::transcript::TranscriptLayout;

use super::{
    AppState, Entry, Streams, ToolRuns, Transcript, TranscriptView, entries_from_history,
    format_elapsed, preview_from_result, status_label,
};

/// The member whose conversation replaced the transcript.
#[derive(Debug, Default)]
pub struct MemberView {
    pub agent: String,
    /// The member's public name, or its id when the spawn gave it none.
    pub name: String,
    pub status: Option<ChildStatus>,
    pub elapsed_ms: u128,
    pub queued: bool,
    /// When the member's current stretch of work started, while it is working.
    ///
    /// The live tool-card glyph and the `Thinking` spinner follow the root's own
    /// turn clock, which is stopped while a member is watched at an idle prompt:
    /// this is the clock that keeps them moving.
    pub working_since: Option<std::time::Instant>,
    /// Set until the driver answers with the member's history.
    pub loading: bool,
    /// The member's conversation, with its own scroll and selection.
    pub transcript: Transcript,
    /// Tool calls the member has in flight, so their cards stream here too.
    pub tools: ToolRuns,
    /// Assistant text and reasoning still arriving.
    pub streams: Streams,
    /// The cached layout of this conversation. It lives with the view so opening
    /// and closing a member never rebuilds the session's own layout.
    pub layout: TranscriptLayout,
    /// The composer text this view installed, so `Esc` can tell the prefill
    /// from a draft the user typed.
    pub prefill: String,
    /// Tool events that arrived before this view's history did.
    pending: Vec<PendingCall>,
}

/// A tool event the view received while its history was still being read.
///
/// The history snapshot replaces the entry list outright, so a card the view
/// applied in that window would be erased, or doubled when the snapshot carries
/// the same call. These are held here and applied after the snapshot, in the
/// order they arrived.
#[derive(Debug)]
enum PendingCall {
    Started {
        call_id: String,
        tool: String,
        arguments: serde_json::Value,
    },
    Progress {
        call_id: String,
        chunk: String,
        truncated: bool,
    },
    Result(MemberCall),
}

impl PendingCall {
    /// The buffered form of a tool event, or `None` for anything else.
    fn of(event: &AgentEvent) -> Option<Self> {
        match event {
            AgentEvent::ToolCallStarted {
                call_id,
                tool,
                arguments,
            } => Some(Self::Started {
                call_id: call_id.clone(),
                tool: tool.clone(),
                arguments: arguments.clone(),
            }),
            AgentEvent::ToolProgress {
                call_id,
                chunk,
                truncated,
            } => Some(Self::Progress {
                call_id: call_id.clone(),
                chunk: chunk.clone(),
                truncated: *truncated,
            }),
            AgentEvent::ToolResult {
                call_id,
                tool,
                status,
                content,
                truncated,
                images,
                ..
            } => Some(Self::Result(MemberCall {
                call_id: call_id.clone(),
                tool: tool.clone(),
                status: *status,
                content: content.clone(),
                truncated: *truncated,
                images: images.clone(),
            })),
            _ => None,
        }
    }

    /// The call this event belongs to.
    fn call_id(&self) -> &str {
        match self {
            Self::Started { call_id, .. } | Self::Progress { call_id, .. } => call_id,
            Self::Result(call) => &call.call_id,
        }
    }
}

impl Clone for MemberView {
    fn clone(&self) -> Self {
        Self {
            agent: self.agent.clone(),
            name: self.name.clone(),
            status: self.status,
            elapsed_ms: self.elapsed_ms,
            queued: self.queued,
            working_since: self.working_since,
            loading: self.loading,
            transcript: self.transcript.clone(),
            tools: self.tools.clone(),
            streams: self.streams.clone(),
            // A cached layout is a rendering detail: a clone draws itself again
            // from the entries it carries.
            layout: TranscriptLayout::default(),
            prefill: self.prefill.clone(),
            // A buffered event belongs to the view that was open when it
            // arrived; a clone rebuilds itself from the history it receives.
            pending: Vec::new(),
        }
    }
}

impl MemberView {
    /// The one row above the transcript.
    pub fn banner(&self) -> String {
        self.banner_at(self.elapsed_ms)
    }

    /// The banner with a live elapsed time, which the roster row recomputes on
    /// every frame while the member works.
    pub fn banner_at(&self, elapsed_ms: u128) -> String {
        let state = self.status.map_or("unknown", ChildStatus::as_str);
        let queued = if self.queued && self.status == Some(ChildStatus::Sleeping) {
            " (queued)"
        } else {
            ""
        };

        format!(
            "viewing @{} · {state}{queued} · {} · esc back",
            self.name,
            format_elapsed(elapsed_ms)
        )
    }

    /// The address the composer prefill and the board use.
    pub fn address(&self) -> String {
        format!("@{} ", self.name)
    }

    /// This member's transcript, as the shared renderer takes it.
    pub fn view<'a>(
        &'a mut self,
        theme: crate::theme::Theme,
        show_reasoning: bool,
        session_id: &'a str,
        spinner_phase: usize,
    ) -> TranscriptView<'a> {
        TranscriptView {
            transcript: &mut self.transcript,
            tools: &self.tools,
            streams: &self.streams,
            // The banner above already says the member is working; a second
            // spinner row under its transcript would only say it twice.
            busy: None,
            show_reasoning,
            theme,
            session_id,
            spinner_phase,
        }
    }

    /// Whether this view already holds `call_id`, live or committed.
    fn knows_call(&self, call_id: &str) -> bool {
        self.tools.runs.iter().any(|run| run.call_id == call_id)
            || self
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Tool { call_id: id, .. } if id == call_id))
    }

    /// Tell the layout cache that the member's conversation is a new one.
    ///
    /// A replacement bumps the revision; an entry rewritten in place goes
    /// through [`Transcript::mark_entry`](crate::state::Transcript::mark_entry)
    /// instead, so one card that changed never lays out the rest again.
    fn touch(&mut self) {
        self.transcript.generation = self.transcript.generation.wrapping_add(1);
    }

    fn push(&mut self, entry: Entry) {
        self.transcript.entries.push(entry);
    }

    /// Commit buffered reasoning as its own display-only entry, the way the
    /// session transcript does at the next content boundary.
    fn commit_reasoning(&mut self) {
        let Some((text, duration)) = self.streams.take_reasoning() else {
            return;
        };

        if !text.trim().is_empty() {
            self.push(Entry::Reasoning { text, duration });
        }
    }

    fn push_text(&mut self, text: &str) {
        self.commit_reasoning();
        self.streams.push_text(text);
    }

    fn complete_text(&mut self, text: &str) {
        self.commit_reasoning();
        self.streams.clear_text();

        // A whitespace-only completion renders nothing, and an entry for it
        // would still separate the cards around it.
        if !text.trim().is_empty() {
            self.push(Entry::Assistant(text.to_owned()));
        }
    }

    /// A call started: its card streams at the dispatch position.
    fn start_call(&mut self, call_id: String, tool: String, arguments: serde_json::Value) {
        self.commit_reasoning();

        let anchor = self.transcript.entries.len();

        self.tools.start(call_id, tool, arguments, anchor);
    }

    /// A call finished: the row it started completes in place.
    ///
    /// A row restored from the member's journal carries the call id, so a view
    /// opened mid-call completes that row instead of adding a second card for
    /// the same call.
    fn complete_call(&mut self, call: MemberCall) {
        self.commit_reasoning();

        let label = status_label(call.status);
        let start = self.tools.take(&call.call_id);
        let existing = self.transcript.entries.iter().position(
            |entry| matches!(entry, Entry::Tool { call_id, .. } if call_id == &call.call_id),
        );
        let placement = start
            .as_ref()
            .map(|start| start.placement)
            .unwrap_or_else(|| self.tools.next_placement(self.transcript.entries.len()));

        // The member's own calls draw the same cards the root transcript does:
        // one that has text worth reading is a block, live and restored alike.
        if let Some(card) = super::tools::call_card(
            &call.tool,
            start.as_ref().map(|start| &start.arguments),
            call.status,
            &call.content,
            placement,
        ) {
            match existing {
                Some(index) => {
                    self.transcript.entries[index] = card;
                    self.transcript.mark_entry(index);
                }
                None => self.transcript.entries.push(card),
            }

            return;
        }

        let preview = start
            .as_ref()
            .map(|start| {
                preview_from_result(
                    &call.tool,
                    &start.arguments,
                    &start.preview,
                    call.status,
                    &call.content,
                )
            })
            .unwrap_or_default();
        let duration = start.as_ref().map(|start| start.started.elapsed());
        let title = start
            .as_ref()
            .map(|start| start.title.clone())
            .or_else(|| {
                existing.and_then(|index| match &self.transcript.entries[index] {
                    Entry::Tool { title, .. } => Some(title.clone()),
                    _ => None,
                })
            })
            .unwrap_or_default();

        let entry = Entry::Tool {
            call_id: call.call_id,
            name: call.tool,
            status: label,
            content: call.content,
            truncated: call.truncated,
            title,
            preview,
            duration,
            placement,
            images: call.images,
        };

        match existing {
            Some(index) => {
                self.transcript.entries[index] = entry;
                // One card changed in place: the layout rebuilds that entry, not
                // every card of the member's conversation.
                self.transcript.mark_entry(index);
            }
            None => self.transcript.entries.push(entry),
        }
    }

    /// The turn ended: the streamed tail commits and no call is still running.
    fn finish_turn(&mut self) {
        self.commit_reasoning();

        if let Some(text) = self.streams.take_text()
            && !text.trim().is_empty()
        {
            self.push(Entry::Assistant(text));
        }

        self.tools.clear();
    }
}

/// One finished tool call inside a member's turn.
#[derive(Debug)]
struct MemberCall {
    call_id: String,
    tool: String,
    status: ToolStatus,
    content: String,
    truncated: bool,
    images: Vec<ImageInput>,
}

impl AppState {
    /// Show one member's conversation and ask the driver for its history.
    ///
    /// The drawers that list members all open a member this way, so the report
    /// text, the prefill, and the request for the member's journal never drift
    /// apart.
    pub fn show_member(&mut self, agent: &str, commands: &mpsc::UnboundedSender<TuiCommand>) {
        let Some(view) = self
            .agents
            .views
            .iter()
            .find(|view| view.id == agent)
            .cloned()
        else {
            self.set_status(format!("{agent} is not on the roster"));

            return;
        };

        self.activity.open = false;
        self.board.open = false;
        self.open_member(&view);
        let _ = commands.send(TuiCommand::OpenMember {
            agent: view.id.clone(),
        });
    }

    /// Open one member's conversation. The history arrives from the driver as
    /// [`crate::bridge::UiControl::MemberHistory`].
    pub fn open_member(&mut self, agent: &crate::bridge::AgentView) {
        let name = agent.name.clone().unwrap_or_else(|| agent.id.clone());
        let prefill = format!("@{name} ");

        self.member = Some(MemberView {
            agent: agent.id.clone(),
            name,
            status: Some(agent.status),
            elapsed_ms: agent.elapsed_ms,
            queued: agent.queued,
            working_since: agent.status.is_working().then(std::time::Instant::now),
            loading: true,
            transcript: Transcript::default(),
            tools: ToolRuns::default(),
            streams: Streams::default(),
            layout: TranscriptLayout::default(),
            prefill: prefill.clone(),
            pending: Vec::new(),
        });
        self.input.set_text(prefill);
        self.jump_to_latest();
        self.set_status(format!("viewing @{}", agent.id));
    }

    /// The driver rebuilt the member's conversation from its journal.
    pub(super) fn apply_member_history(
        &mut self,
        agent: String,
        entries: Vec<dx_core::event::HistoryEntry>,
    ) {
        let mode = self.header.mode;
        let Some(member) = self.member.as_mut().filter(|member| member.agent == agent) else {
            return;
        };

        let (running, answered): (Vec<_>, Vec<_>) =
            entries.into_iter().partition(|entry| entry.running);

        // A call the snapshot already answered is drawn from that answer. A
        // buffered event for the same call would draw it a second time, and the
        // message cards carry no call id to match on, so the calls are collected
        // here instead.
        let answered_calls = answered
            .iter()
            .filter_map(|entry| entry.call_id.clone())
            .collect::<std::collections::HashSet<String>>();

        member.transcript.entries = entries_from_history(answered, mode);

        // A call the journal dispatched and never answered is a live card, not a
        // row: the output it streams while the member finishes it lands in the
        // view, and the result that arrives completes it in place.
        for entry in running {
            let Some(call_id) = entry.call_id else {
                continue;
            };

            if member.knows_call(&call_id) {
                continue;
            }

            let anchor = member.transcript.entries.len();

            member.tools.start(
                call_id,
                entry.tool.unwrap_or_else(|| "tool".to_owned()),
                entry.arguments.unwrap_or_default(),
                anchor,
            );
        }

        // Tool events applied while the read was in flight are applied again on
        // top of the snapshot, which is the state the journal had not recorded
        // yet. A call the snapshot already knows is left to the snapshot.
        for call in std::mem::take(&mut member.pending) {
            if answered_calls.contains(call.call_id()) {
                continue;
            }

            match call {
                PendingCall::Started {
                    call_id,
                    tool,
                    arguments,
                } => {
                    if !member.knows_call(&call_id) {
                        member.start_call(call_id, tool, arguments);
                    }
                }
                PendingCall::Progress {
                    call_id,
                    chunk,
                    truncated,
                } => member.tools.record_progress(&call_id, &chunk, truncated),
                PendingCall::Result(call) => member.complete_call(call),
            }
        }

        member.touch();
        member.loading = false;
        self.jump_to_latest();
    }

    /// Return to the session's transcript, where it was left.
    pub fn close_member(&mut self) {
        let Some(member) = self.member.take() else {
            return;
        };

        if self.input() == member.prefill {
            self.clear_input();
        }

        self.set_status("back to the session".to_owned());
    }

    /// Whether the member view is showing the prefill and nothing else, so
    /// `Esc` closes it instead of clearing the composer.
    pub fn member_prefill_only(&self) -> bool {
        self.member
            .as_ref()
            .is_some_and(|member| self.input() == member.prefill)
    }

    /// A member's state changed; the banner follows it.
    pub(super) fn member_status(&mut self, agent: &str, status: ChildStatus, queued: bool) {
        if let Some(member) = self.member.as_mut().filter(|member| member.agent == agent) {
            member.status = Some(status);
            member.queued = queued;

            // Each stretch of work gets its own clock, so the glyph starts from
            // the first frame of the turn that is running now.
            member.working_since = match status.is_working() {
                true => member
                    .working_since
                    .or_else(|| Some(std::time::Instant::now())),
                false => None,
            };
        }
    }

    /// A member's own event, applied the way the session's own events are.
    ///
    /// Only the viewed member's stream reaches its transcript; every other
    /// member's stays a status line, and opening it replays its journal.
    pub(super) fn member_event(&mut self, agent: &str, event: &AgentEvent) {
        let mode = self.header.mode;

        let Some(member) = self.member.as_mut().filter(|member| member.agent == agent) else {
            return;
        };

        // The history snapshot replaces what this view holds, so a tool event
        // that arrives first is applied after it instead.
        if member.loading
            && let Some(call) = PendingCall::of(event)
        {
            member.pending.push(call);

            return;
        }

        match event {
            AgentEvent::ReasoningDelta { text } => member.streams.push_reasoning(text),
            AgentEvent::TextDelta { text } => member.push_text(text),
            AgentEvent::TextCompleted { text } => member.complete_text(text),
            AgentEvent::ToolCallStarted {
                call_id,
                tool,
                arguments,
            } => member.start_call(call_id.clone(), tool.clone(), arguments.clone()),
            AgentEvent::ToolProgress {
                call_id,
                chunk,
                truncated,
            } => member.tools.record_progress(call_id, chunk, *truncated),
            AgentEvent::ToolResult {
                call_id,
                tool,
                status,
                content,
                truncated,
                images,
                ..
            } => member.complete_call(MemberCall {
                call_id: call_id.clone(),
                tool: tool.clone(),
                status: *status,
                content: content.clone(),
                truncated: *truncated,
                images: images.clone(),
            }),
            AgentEvent::UserMessage { text, .. } => {
                // Board posts steered into a working member are a notice, not
                // something anyone typed.
                if let Some(notice) = super::notice_entry(text) {
                    member.push(notice);
                } else if !text.trim().is_empty() {
                    member.push(Entry::User(text.clone(), mode));
                }
            }
            AgentEvent::Error { message } => member.push(Entry::Error(message.clone())),
            AgentEvent::TurnFinished { .. } => member.finish_turn(),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dx_core::event::{AgentEvent, HistoryEntry, HistoryRole};
    use dx_core::policy::Mode;
    use dx_core::subagent::ChildStatus;
    use dx_core::tool::ToolStatus;

    use crate::bridge::{AgentView, UiControl};
    use crate::state::{AppState, CardPlacement, Entry, Header};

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

    fn member(id: &str, name: Option<&str>, status: ChildStatus) -> AgentView {
        AgentView {
            id: id.to_owned(),
            name: name.map(str::to_owned),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            turns: 1,
            queued: false,
            status,
            elapsed_ms: 4_000,
            steps: 2,
            swarm: false,
            worktree: None,
            branch: None,
            report: None,
        }
    }

    fn history(role: HistoryRole, text: &str) -> HistoryEntry {
        HistoryEntry {
            role,
            text: text.to_owned(),
            images: Vec::new(),
            tool: None,
            arguments: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
        }
    }

    /// A tool row the view replay produced: a call the member is still inside.
    fn unanswered(call_id: &str) -> HistoryEntry {
        HistoryEntry {
            role: HistoryRole::Tool,
            text: String::new(),
            images: Vec::new(),
            tool: Some("bash".to_owned()),
            arguments: Some(serde_json::json!({ "command": "cargo test" })),
            status: None,
            truncated: false,
            call_id: Some(call_id.to_owned()),
            running: true,
        }
    }

    /// A tool row the view replay produced: a call the journal already answered.
    fn answered(call_id: &str, content: &str) -> HistoryEntry {
        HistoryEntry {
            role: HistoryRole::Tool,
            text: content.to_owned(),
            images: Vec::new(),
            tool: Some("bash".to_owned()),
            arguments: Some(serde_json::json!({ "command": "cargo test" })),
            status: Some(ToolStatus::Ok),
            truncated: false,
            call_id: Some(call_id.to_owned()),
            running: false,
        }
    }

    fn nested(agent: &str, event: AgentEvent) -> AgentEvent {
        AgentEvent::AgentEvent {
            agent: agent.to_owned(),
            event: Box::new(event),
        }
    }

    fn tool_cards(state: &AppState) -> Vec<(String, String, String)> {
        state
            .member
            .as_ref()
            .expect("a member view")
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Tool {
                    call_id,
                    name,
                    status,
                    ..
                } => Some((call_id.clone(), name.clone(), status.clone())),
                _ => None,
            })
            .collect()
    }

    fn result(call_id: &str, content: &str) -> AgentEvent {
        nested(
            "a2",
            AgentEvent::ToolResult {
                call_id: call_id.to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: content.to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
            },
        )
    }

    /// A member's own post is the card the root transcript draws, not a tool
    /// row: the post is the part a person reads.
    #[test]
    fn a_members_post_draws_the_same_card_as_the_root_transcript() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: Vec::new(),
        });

        state.apply_event(nested(
            "a2",
            AgentEvent::ToolCallStarted {
                call_id: "call-1".to_owned(),
                tool: "board_post".to_owned(),
                arguments: serde_json::json!({ "to": ["coordinator"], "text": "parser is green" }),
            },
        ));
        state.apply_event(nested(
            "a2",
            AgentEvent::ToolResult {
                call_id: "call-1".to_owned(),
                tool: "board_post".to_owned(),
                status: ToolStatus::Ok,
                content: "posted #7 to @coordinator.".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
            },
        ));

        let entries = &state
            .member
            .as_ref()
            .expect("a member view")
            .transcript
            .entries;

        let Entry::MemberCard {
            heading,
            body,
            placement,
        } = &entries[0]
        else {
            panic!("the post drew no card: {entries:?}");
        };

        assert_eq!(
            (heading.as_str(), body.as_str()),
            ("Post #7", "parser is green")
        );
        assert_eq!(
            placement.anchor, 0,
            "the card took the position its call was dispatched at"
        );
        assert_eq!(entries.len(), 1, "the post drew twice: {entries:?}");
        assert!(tool_cards(&state).is_empty(), "the post drew a tool row");
    }

    /// A post that finishes while the member's journal is being read is already
    /// answered by the snapshot. Replaying its buffered result would draw the
    /// same card twice, and a message card carries no call id to match on.
    #[test]
    fn a_message_answered_by_the_history_snapshot_is_not_drawn_twice() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));

        // The post finishes while the journal is being read, so its result
        // arrives before the snapshot that already holds it.
        state.apply_event(nested(
            "a2",
            AgentEvent::ToolResult {
                call_id: "call-1".to_owned(),
                tool: "board_post".to_owned(),
                status: ToolStatus::Ok,
                content: "posted #7, mentioning @coordinator.".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
            },
        ));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: vec![HistoryEntry {
                role: HistoryRole::Tool,
                text: "posted #7, mentioning @coordinator.".to_owned(),
                images: Vec::new(),
                tool: Some("board_post".to_owned()),
                arguments: Some(serde_json::json!({ "text": "parser is green" })),
                status: Some(ToolStatus::Ok),
                truncated: false,
                call_id: Some("call-1".to_owned()),
                running: false,
            }],
        });

        let entries = &state
            .member
            .as_ref()
            .expect("a member view")
            .transcript
            .entries;

        assert_eq!(entries.len(), 1, "the post was drawn twice: {entries:?}");
        assert_eq!(
            entries[0],
            Entry::MemberCard {
                heading: "Post #7".to_owned(),
                body: "parser is green".to_owned(),
                placement: CardPlacement::default(),
            }
        );
    }

    #[test]
    fn opening_a_member_shows_a_banner_prefills_the_composer_and_loads_history() {
        let mut state = state();
        state.push_info("the session's own transcript");

        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));

        assert_eq!(state.input(), "@verifier ");
        assert_eq!(
            state.member.as_ref().expect("a member view").banner(),
            "viewing @verifier · working · 4.0s · esc back"
        );
        assert!(state.member.as_ref().expect("a member view").loading);

        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: vec![
                history(HistoryRole::User, "check the parser"),
                history(HistoryRole::Assistant, "on it"),
            ],
        });

        let member = state.member.as_ref().expect("a member view");
        assert!(!member.loading);
        assert_eq!(member.transcript.entries.len(), 2);
        assert_eq!(
            state.transcript.entries.len(),
            1,
            "the root transcript was disturbed"
        );
    }

    /// A member is woken, and steered, with board posts. A live run drew that
    /// envelope as a user prompt full of `&quot;` entities; it is a notice and
    /// draws as the decoded board card, whether it came from the member's
    /// history or arrived live as steered input, in the member view and in the
    /// session's own transcript alike.
    #[test]
    fn a_board_notice_draws_as_a_board_card_not_a_user_prompt() {
        const NOTICE: &str = "<board_notice swarm=\"calc\">\n<post id=\"7\" from=\"coordinator\" to=\"lexer\" at=\"1\">run &quot;tests&quot; -&gt; green</post>\nReply with board_post. Posts are shared with the whole swarm.\n</board_notice>";

        let steered = || AgentEvent::UserMessage {
            text: NOTICE.to_owned(),
            source: dx_core::event::UserMessageSource::Steered,
            images: Vec::new(),
        };

        let mut history_view = state();
        history_view.open_member(&member("a2", Some("lexer"), ChildStatus::Working));
        history_view.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: vec![history(HistoryRole::Info, NOTICE)],
        });

        let mut live_view = state();
        live_view.open_member(&member("a2", Some("lexer"), ChildStatus::Working));
        live_view.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: Vec::new(),
        });
        live_view.apply_event(nested("a2", steered()));

        let mut root = state();
        root.apply_event(steered());

        let entries = [
            (
                "member history",
                history_view.member.expect("a view").transcript.entries,
            ),
            (
                "member live",
                live_view.member.expect("a view").transcript.entries,
            ),
            ("root live", root.transcript.entries),
        ];

        for (label, entries) in entries {
            assert!(
                !entries.iter().any(|entry| matches!(entry, Entry::User(..))),
                "{label}: drawn as a user prompt: {entries:?}"
            );

            let card = entries
                .iter()
                .find_map(|entry| match entry {
                    Entry::Notice { title, body, .. } => Some((title.clone(), body.clone())),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{label}: no board card: {entries:?}"));

            assert_eq!(card.0, "Swarm calc · board", "{label}");
            assert!(
                card.1.contains("run \"tests\" -> green"),
                "{label}: {}",
                card.1
            );
        }
    }

    #[test]
    fn nested_events_stream_into_the_viewed_member_only() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: Vec::new(),
        });

        state.apply_event(nested(
            "a2",
            AgentEvent::TextCompleted {
                text: "the parser is clean".to_owned(),
            },
        ));
        state.apply_event(nested(
            "a3",
            AgentEvent::TextCompleted {
                text: "not my transcript".to_owned(),
            },
        ));

        let member = state.member.as_ref().expect("a member view");
        assert_eq!(
            member.transcript.entries.len(),
            1,
            "{:?}",
            member.transcript.entries
        );
        assert!(
            member
                .transcript
                .entries
                .iter()
                .all(|entry| entry.body() != "not my transcript")
        );
    }

    #[test]
    fn a_members_tool_call_is_one_live_card_that_its_result_completes() {
        let mut state = state();
        state.open_member(&member("a2", None, ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: Vec::new(),
        });

        state.apply_event(nested(
            "a2",
            AgentEvent::ToolCallStarted {
                call_id: "call-1".to_owned(),
                tool: "read_file".to_owned(),
                arguments: serde_json::json!({ "path": "src/main.rs" }),
            },
        ));
        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .tools
                .runs
                .len(),
            1,
            "the call is in flight, so its card is live"
        );

        state.apply_event(result("call-1", "fn main() {}"));

        assert_eq!(
            tool_cards(&state),
            vec![("call-1".to_owned(), "bash".to_owned(), "ok".to_owned())]
        );
        assert!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .tools
                .runs
                .is_empty(),
            "the live card committed"
        );
        assert_eq!(
            state.member.as_ref().expect("a member view").banner(),
            "viewing @a2 · working · 4.0s · esc back",
            "a member without a name is addressed by its id"
        );
    }

    fn started(call_id: &str) -> AgentEvent {
        nested(
            "a2",
            AgentEvent::ToolCallStarted {
                call_id: call_id.to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": "cargo test" }),
            },
        )
    }

    #[test]
    fn a_tool_start_that_arrived_while_the_history_loaded_is_not_duplicated() {
        let mut state = state();
        state.open_member(&member("a2", None, ChildStatus::Working));

        // The call starts while the journal is being read.
        state.apply_event(started("call-1"));

        assert!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .tools
                .runs
                .is_empty(),
            "the call was applied before the snapshot it would lose"
        );

        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: vec![unanswered("call-1")],
        });

        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .tools
                .runs
                .len(),
            1,
            "the same call opened two live cards"
        );

        state.apply_event(result("call-1", "12 passed"));

        assert_eq!(
            tool_cards(&state),
            vec![("call-1".to_owned(), "bash".to_owned(), "ok".to_owned())],
            "the call did not commit exactly one card"
        );
        assert!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .tools
                .runs
                .is_empty(),
            "a ghost card stayed running after the result"
        );
    }

    #[test]
    fn a_result_that_arrived_while_the_history_loaded_still_completes_the_call() {
        let mut state = state();
        state.open_member(&member("a2", None, ChildStatus::Working));

        // The call finishes while the journal is being read, so the snapshot
        // still shows it in flight.
        state.apply_event(result("call-1", "12 passed"));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: vec![unanswered("call-1")],
        });

        assert_eq!(
            tool_cards(&state),
            vec![("call-1".to_owned(), "bash".to_owned(), "ok".to_owned())],
            "the result was lost with the snapshot"
        );
        assert!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .tools
                .runs
                .is_empty(),
            "the call stayed running although its result had arrived"
        );
    }

    #[test]
    fn a_second_start_for_a_call_already_running_does_not_duplicate_its_card() {
        let mut state = state();
        state.open_member(&member("a2", None, ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: Vec::new(),
        });

        state.apply_event(started("call-1"));
        state.apply_event(started("call-1"));

        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .tools
                .runs
                .len(),
            1,
            "one call id produced two live cards"
        );
    }

    #[test]
    fn a_view_opened_mid_call_completes_the_call_instead_of_adding_a_card() {
        let mut state = state();
        state.open_member(&member("a2", None, ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: vec![
                history(HistoryRole::User, "run the tests"),
                unanswered("call-1"),
            ],
        });

        let member = state.member.as_ref().expect("a member view");

        assert_eq!(
            member
                .tools
                .runs
                .iter()
                .map(|run| (run.call_id.as_str(), run.title.as_str()))
                .collect::<Vec<_>>(),
            vec![("call-1", "cargo test")],
            "a call the member is inside is running, not an outcome"
        );
        assert!(
            tool_cards(&state).is_empty(),
            "a second card was committed for a call that had not finished"
        );

        state.apply_event(result("call-1", "12 passed"));

        assert_eq!(
            tool_cards(&state),
            vec![("call-1".to_owned(), "bash".to_owned(), "ok".to_owned())],
            "the live result completed the call in place"
        );
        assert!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .tools
                .runs
                .is_empty(),
            "the completed call kept a live card"
        );
    }

    #[test]
    fn a_members_reasoning_streams_and_commits_before_its_answer() {
        let mut state = state();
        state.open_member(&member("a2", None, ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: Vec::new(),
        });

        state.apply_event(nested(
            "a2",
            AgentEvent::ReasoningDelta {
                text: "the parser is the suspect".to_owned(),
            },
        ));
        state.apply_event(nested(
            "a2",
            AgentEvent::TextCompleted {
                text: "it is clean".to_owned(),
            },
        ));

        let member = state.member.as_ref().expect("a member view");
        assert!(
            member.streams.reasoning.is_empty(),
            "reasoning was committed at the content boundary"
        );
        assert!(matches!(
            member.transcript.entries.as_slice(),
            [Entry::Reasoning { text, .. }, Entry::Assistant(answer)]
                if text == "the parser is the suspect" && answer == "it is clean"
        ));
    }

    #[test]
    fn escape_returns_to_the_untouched_root_transcript() {
        let mut state = state();
        state.push_info("root entry");
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Sleeping));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: vec![history(HistoryRole::Assistant, "member entry")],
        });

        assert!(state.member_prefill_only(), "the composer holds a draft");

        state.close_member();

        assert!(state.member.is_none());
        assert_eq!(state.input(), "", "the prefill stayed in the composer");
        let entries = &state.transcript.entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].body(), "root entry");
    }

    #[test]
    fn a_view_switch_leaves_the_root_scroll_where_it_was() {
        let mut state = state();

        for index in 0..40 {
            state.push_info(format!("root entry {index}"));
        }

        state.transcript.height = 5;
        state.transcript.max_scroll = 100;
        state.scroll_up(7);

        assert_eq!(state.transcript.scroll, 7);

        state.open_member(&member("a2", None, ChildStatus::Working));

        // The member view publishes its own viewport when it is drawn.
        let member = state.member.as_mut().expect("a member view");

        member.transcript.height = 5;
        member.transcript.max_scroll = 100;

        state.scroll_up(3);

        assert_eq!(
            state.transcript.scroll, 7,
            "the root transcript scrolled while a member was on screen"
        );
        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .transcript
                .scroll,
            3,
            "the member view has its own scroll"
        );

        state.close_member();

        assert_eq!(
            state.transcript.scroll, 7,
            "closing the member moved the root transcript"
        );
    }

    /// Watching a working member at an idle prompt still animates its live tool
    /// cards: the glyph's clock is the member's own work, not only the root turn.
    #[test]
    fn the_spinner_follows_the_viewed_member_while_the_root_is_idle() {
        use std::time::{Duration, Instant};

        let mut state = state();

        assert_eq!(state.spinner_anchor(), None, "nothing is running");

        state.open_member(&member("a2", None, ChildStatus::Working));

        let anchor = state
            .spinner_anchor()
            .expect("the viewed member is working, so a glyph animates");

        // The member has been working for ten frames: the glyph is not stuck on
        // its first frame because the root's own turn is over.
        let working = anchor - Duration::from_millis(1_200);

        state.member.as_mut().expect("a member view").working_since = Some(working);

        assert_eq!(
            state.spinner_anchor(),
            Some(working),
            "the glyph does not follow the member's work"
        );
        assert!(
            crate::spinner::frame_phase(state.spinner_anchor().expect("a clock").elapsed()) >= 10,
            "the member's work does not advance the glyph"
        );

        // The member stops working: the glyph stops with it.
        state.member_status("a2", ChildStatus::Sleeping, false);

        assert_eq!(
            state.spinner_anchor(),
            None,
            "a sleeping member kept the glyph animating"
        );

        // A root turn of its own is the clock again, even with a member on screen.
        let started = Instant::now();

        state.turn.started = Some(started);

        assert_eq!(state.spinner_anchor(), Some(started));
    }

    #[test]
    fn a_member_card_that_takes_its_result_in_place_is_the_only_entry_laid_out_again() {
        let mut state = state();
        state.open_member(&member("a2", None, ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: vec![
                history(HistoryRole::User, "check the parser"),
                answered("call-1", "exit 0"),
                history(HistoryRole::Assistant, "on it"),
            ],
        });

        let mut layout = crate::transcript::TranscriptLayout::default();

        layout.sync_member(&mut state, 40);
        let builds = layout.entry_builds();

        // The result for the restored row lands after the view was drawn: the
        // card that is already there takes it instead of a second card.
        state.apply_event(result("call-1", "exit 0"));

        layout.sync_member(&mut state, 40);

        assert_eq!(
            layout.entry_builds(),
            builds + 1,
            "completing one member card laid the whole member transcript out again"
        );
        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .transcript
                .entries
                .len(),
            3,
            "the result added a card instead of completing the one it belongs to"
        );
    }

    #[test]
    fn a_root_info_line_does_not_move_the_member_view() {
        let mut state = state();

        for index in 0..40 {
            state.push_info(format!("root entry {index}"));
        }

        state.open_member(&member("a2", None, ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            entries: (0..40)
                .map(|index| history(HistoryRole::Assistant, &format!("member entry {index}")))
                .collect(),
        });

        // Both views are scrolled up, as the user left them.
        state.transcript.scroll = 7;
        state
            .member
            .as_mut()
            .expect("a member view")
            .transcript
            .scroll = 3;

        // A line the session appends: `/swarm status`, `/tasks`, a warning.
        state.push_info("swarm audit · live");

        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .transcript
                .scroll,
            3,
            "a line in the session's transcript yanked the member view to its tail"
        );
        assert_eq!(
            state.transcript.scroll, 0,
            "the root transcript did not follow the line it appended"
        );
    }

    #[test]
    fn a_session_switch_closes_the_member_view() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));

        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });

        assert!(
            state.member.is_none(),
            "a member of the old session stayed on screen"
        );
        assert_eq!(state.input(), "", "the prefill survived the switch");
    }

    #[test]
    fn a_member_state_change_moves_the_banner() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));

        state.apply_event(AgentEvent::MemberState {
            agent: "a2".to_owned(),
            name: Some("verifier".to_owned()),
            status: ChildStatus::Sleeping,
            queued: true,
        });

        assert_eq!(
            state.member.as_ref().expect("a member view").banner(),
            "viewing @verifier · sleeping (queued) · 4.0s · esc back"
        );
    }
}
