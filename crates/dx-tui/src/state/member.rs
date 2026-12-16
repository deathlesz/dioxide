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
use dx_core::journal::UsageRecord;
use dx_core::subagent::ChildStatus;
use dx_core::tool::ToolStatus;
use tokio::sync::mpsc;

use crate::bridge::TuiCommand;
use crate::transcript::TranscriptLayout;

use super::{
    AppState, Entry, Streams, ToolRuns, Transcript, TranscriptView, UsageTotals, format_elapsed,
    preview_from_result, status_label,
};

/// The member whose conversation replaced the transcript.
#[derive(Debug, Default)]
pub struct MemberView {
    pub agent: String,
    /// The session the member belongs to. An answer for another session is not
    /// this view's history, even when the agent id matches.
    pub(crate) session: String,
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
    /// The member's own spend and token totals: the journal's records plus the
    /// live events since this view opened.
    pub(crate) usage: UsageTotals,
    /// Request ids already counted. A live event for a request the journal
    /// snapshot already holds is the same request, not another one.
    counted_requests: std::collections::HashSet<String>,
    /// Live usage that arrived while the journal was being read, merged onto
    /// the snapshot when it lands.
    pending_usage: Vec<UsageRecord>,
    /// Board post ids this view already holds, from its history or from live
    /// notices. One post is one block, even when a late event repeats it.
    seen_post_ids: std::collections::HashSet<u64>,
    /// Delivery identities this view already holds, so a live event for a
    /// delivery the journal snapshot carries is merged instead of drawn twice.
    seen_deliveries: std::collections::HashSet<String>,
    /// The cached layout of this conversation. It lives with the view so opening
    /// and closing a member never rebuilds the session's own layout.
    pub layout: TranscriptLayout,
    /// Events that arrived before this view's history did.
    pending: Vec<PendingEvent>,
}

/// An event the view received while its history was still being read.
///
/// The history snapshot replaces the entry list outright, so a card the view
/// applied in that window would be erased, or doubled when the snapshot carries
/// the same message or call. These are held here and applied after the snapshot,
/// in the order they arrived.
#[derive(Debug)]
enum PendingEvent {
    Reasoning {
        text: String,
    },
    TextDelta {
        text: String,
    },
    TextCompleted {
        text: String,
    },
    TurnFinished,
    Error {
        message: String,
    },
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
    Nested(Box<AgentEvent>),
    Input {
        text: String,
        source: dx_core::event::UserMessageSource,
        delivery_id: Option<String>,
    },
}

impl PendingEvent {
    /// The buffered form of one event, or `None` for anything else.
    fn of(event: &AgentEvent) -> Option<Self> {
        match event {
            AgentEvent::ReasoningDelta { text } => Some(Self::Reasoning { text: text.clone() }),
            AgentEvent::TextDelta { text } => Some(Self::TextDelta { text: text.clone() }),
            AgentEvent::TextCompleted { text } => Some(Self::TextCompleted { text: text.clone() }),
            AgentEvent::TurnFinished { .. } => Some(Self::TurnFinished),
            AgentEvent::Error { message } => Some(Self::Error {
                message: message.clone(),
            }),
            AgentEvent::ToolCallStarted {
                parent_call_id: Some(_),
                ..
            }
            | AgentEvent::ToolResult {
                parent_call_id: Some(_),
                ..
            } => Some(Self::Nested(Box::new(event.clone()))),
            AgentEvent::ToolCallStarted {
                call_id,
                tool,
                arguments,
                ..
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
            AgentEvent::UserMessage {
                text,
                source,
                delivery_id,
                ..
            } => Some(Self::Input {
                text: text.clone(),
                source: *source,
                delivery_id: delivery_id.clone(),
            }),
            _ => None,
        }
    }

    /// The call this event belongs to, when it is a tool event.
    fn call_id(&self) -> Option<&str> {
        match self {
            Self::Started { call_id, .. } | Self::Progress { call_id, .. } => Some(call_id),
            Self::Result(call) => Some(&call.call_id),
            Self::Reasoning { .. }
            | Self::TextDelta { .. }
            | Self::TextCompleted { .. }
            | Self::TurnFinished
            | Self::Error { .. }
            | Self::Nested(_)
            | Self::Input { .. } => None,
        }
    }
}

impl Clone for MemberView {
    fn clone(&self) -> Self {
        Self {
            agent: self.agent.clone(),
            session: self.session.clone(),
            name: self.name.clone(),
            status: self.status,
            elapsed_ms: self.elapsed_ms,
            queued: self.queued,
            working_since: self.working_since,
            loading: self.loading,
            transcript: self.transcript.clone(),
            tools: self.tools.clone(),
            streams: self.streams.clone(),
            usage: self.usage.clone(),
            counted_requests: self.counted_requests.clone(),
            pending_usage: self.pending_usage.clone(),
            seen_post_ids: self.seen_post_ids.clone(),
            seen_deliveries: self.seen_deliveries.clone(),
            // A cached layout is a rendering detail: a clone draws itself again
            // from the entries it carries.
            layout: TranscriptLayout::default(),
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

    /// The visible composer destination while this member's conversation is
    /// shown. It is chrome, never editable draft text.
    pub fn destination(&self) -> String {
        format!("→ @{} ", self.name)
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
            // Rewind selection walks the session's own prompts, never a
            // member's.
            highlighted: None,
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

    /// Count one usage record, unless this view already counted that request.
    ///
    /// While the journal is being read, the record is held instead: the
    /// snapshot replaces the totals it may already be part of, and the merge
    /// happens once the snapshot is here.
    fn record_usage(&mut self, record: UsageRecord) {
        if self.loading {
            self.pending_usage.push(record);

            return;
        }

        self.apply_usage(record);
    }

    fn apply_usage(&mut self, record: UsageRecord) {
        if !record.request_id.is_empty() && !self.counted_requests.insert(record.request_id.clone())
        {
            return;
        }

        self.usage.record(
            record.usage.input_tokens,
            record.usage.output_tokens,
            record.usage.cache_read_tokens,
            record.usage.cache_write_tokens,
            record.usage.cost_usd.as_deref(),
        );
    }

    /// Replace the totals with the journal's, then add the live records the
    /// journal had not caught up with.
    ///
    /// Both sides are identified by request id: a record the snapshot holds and
    /// a live event for that request are one request, and a repeated record or
    /// event is still one. Input recorded before request ids existed counts on
    /// its own.
    fn apply_history_usage(&mut self, records: Vec<UsageRecord>) {
        let mut seen = std::collections::HashSet::new();
        let history: Vec<UsageRecord> = records
            .into_iter()
            .filter(|record| record.request_id.is_empty() || seen.insert(record.request_id.clone()))
            .collect();

        self.usage = UsageTotals::from_records(&history);
        self.counted_requests = seen;

        for record in std::mem::take(&mut self.pending_usage) {
            self.apply_usage(record);
        }
    }

    /// Draw one delivered input at the point it reached this conversation.
    ///
    /// A board notice becomes one block per post it carries, and a post this
    /// view already shows is skipped: the history snapshot and a late event can
    /// describe the same delivery. A delivered message is matched by its
    /// delivery identity, so repeated identical text stays two deliveries; only
    /// a record that predates identities falls back to counting text. A live
    /// delivery after the snapshot passes an empty text map.
    fn push_input(
        &mut self,
        text: String,
        source: dx_core::event::UserMessageSource,
        delivery_id: Option<&str>,
        mode: dx_core::policy::Mode,
        history_messages: &mut std::collections::HashMap<String, usize>,
    ) {
        if let Some(rows) = super::board_post_rows(&text) {
            for (post_id, card) in rows {
                if self.seen_post_ids.insert(post_id) {
                    self.push(card);
                }
            }

            return;
        }

        if source == dx_core::event::UserMessageSource::Delivered {
            let already_drawn = match delivery_id {
                Some(id) => !self.seen_deliveries.insert(id.to_owned()),
                None => take_history_message(history_messages, &text),
            };

            if already_drawn {
                return;
            }

            if !text.trim().is_empty() {
                self.push(Entry::MemberCard {
                    heading: "Message received".to_owned(),
                    body: text,
                    placement: super::CardPlacement::default(),
                });
            }

            return;
        }

        // Input recorded without delivery provenance stays the user row it was
        // journaled as.
        if let Some(notice) = super::notice_entry(&text) {
            self.push(notice);
        } else if !text.trim().is_empty() {
            self.push(Entry::User(text, mode));
        }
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

/// What a rebuilt history already holds, for merging a live event that arrived
/// while the journal was being read.
struct HistoryMarks {
    /// Board post ids the snapshot carries.
    posts: std::collections::HashSet<u64>,
    /// Delivery identities the snapshot carries.
    deliveries: std::collections::HashSet<String>,
    /// Delivered messages written before identities existed, by text.
    messages: std::collections::HashMap<String, usize>,
}

fn history_marks(entries: &[dx_core::event::HistoryEntry]) -> HistoryMarks {
    let mut marks = HistoryMarks {
        posts: std::collections::HashSet::new(),
        deliveries: std::collections::HashSet::new(),
        messages: std::collections::HashMap::new(),
    };

    for entry in entries {
        match entry.role {
            dx_core::event::HistoryRole::Info => {
                if let Some(dx_core::notice::NoticeRow::Board(notice)) =
                    dx_core::notice::parse_notice(&entry.text)
                {
                    marks
                        .posts
                        .extend(notice.posts.into_iter().map(|post| post.id));
                }
            }
            dx_core::event::HistoryRole::Message => match &entry.delivery_id {
                Some(id) => {
                    marks.deliveries.insert(id.clone());
                }
                None => *marks.messages.entry(entry.text.clone()).or_insert(0) += 1,
            },
            _ => {}
        }
    }

    marks
}

/// Whether the history still holds one message with this text.
fn take_history_message(
    messages: &mut std::collections::HashMap<String, usize>,
    text: &str,
) -> bool {
    match messages.get_mut(text) {
        Some(count) if *count > 0 => {
            *count -= 1;

            true
        }
        _ => false,
    }
}

impl AppState {
    /// Show one member's conversation and ask the driver for its history.
    ///
    /// The drawers that list members all open a member this way, so the report
    /// text, the visible destination, and the request for the member's journal
    /// never drift apart.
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
        let mut pending = Vec::new();

        // Reasoning streamed before the view was opened is not in the journal
        // until its content boundary, so replay it ahead of the history
        // snapshot to keep the first chunk visible.
        if let Some(reasoning) = self.agents.live_reasoning.remove(&agent.id)
            && !reasoning.is_empty()
        {
            pending.push(PendingEvent::Reasoning { text: reasoning });
        }

        self.member = Some(MemberView {
            agent: agent.id.clone(),
            session: self.header.session_id.clone(),
            name,
            status: Some(agent.status),
            elapsed_ms: agent.elapsed_ms,
            queued: agent.queued,
            working_since: agent.status.is_working().then(std::time::Instant::now),
            loading: true,
            transcript: Transcript::default(),
            tools: ToolRuns::default(),
            streams: Streams::default(),
            usage: UsageTotals::default(),
            counted_requests: std::collections::HashSet::new(),
            pending_usage: Vec::new(),
            seen_post_ids: std::collections::HashSet::new(),
            seen_deliveries: std::collections::HashSet::new(),
            layout: TranscriptLayout::default(),
            pending,
        });
        self.jump_to_latest();
        self.set_status(format!("viewing @{}", agent.id));
    }

    /// The driver rebuilt the member's conversation from its journal.
    pub(super) fn apply_member_history(
        &mut self,
        session_id: &str,
        agent: String,
        entries: Vec<dx_core::event::HistoryEntry>,
        usage: Vec<UsageRecord>,
    ) {
        let mode = self.header.mode;
        let current_session = self.header.session_id.as_str();
        // An answer with no session is a session that was never recorded; the
        // view it is answering can still show its empty history. A non-empty
        // answer must belong to both the view and the session on screen.
        let same_session = session_id.is_empty()
            || (session_id == current_session
                && self
                    .member
                    .as_ref()
                    .is_some_and(|member| member.session == session_id));
        let Some(member) = self
            .member
            .as_mut()
            .filter(|member| member.agent == agent && same_session)
        else {
            return;
        };

        let (running, answered): (Vec<_>, Vec<_>) =
            entries.into_iter().partition(|entry| entry.running);

        // What the history already shows, so a buffered event that arrived while
        // the read was in flight is added only for what the snapshot lacks.
        let mut marks = history_marks(&answered);

        // A call the snapshot already answered is drawn from that answer. A
        // buffered event for the same call would draw it a second time, and the
        // message cards carry no call id to match on, so the calls are collected
        // here instead.
        let answered_calls = answered
            .iter()
            .filter_map(|entry| entry.call_id.clone())
            .collect::<std::collections::HashSet<String>>();

        let snapshot_reasoning = answered
            .iter()
            .rev()
            .find(|entry| entry.role == dx_core::event::HistoryRole::Reasoning)
            .map(|entry| entry.text.clone());

        member.transcript.entries = super::member_entries_from_history(answered, mode);
        // The snapshot's posts and deliveries are already on screen; a late
        // event for one of them must not draw it a second time. A delivery that
        // happened after the read is not in either set and still lands.
        member.seen_post_ids = marks.posts;
        member.seen_deliveries = marks.deliveries;

        // A reasoning run whose exact text the snapshot already holds was
        // journaled before the read completed. Drop the buffered copy so the
        // pending boundary that follows does not draw it twice.
        let mut leading_reasoning = String::new();
        let mut leading = 0;

        while let Some(PendingEvent::Reasoning { text }) = member.pending.get(leading) {
            leading_reasoning.push_str(text);
            leading += 1;
        }

        if !leading_reasoning.is_empty()
            && snapshot_reasoning.as_deref() == Some(leading_reasoning.as_str())
        {
            member.pending.drain(..leading);
        }

        // The usage totals belong to the same journal read as those entries. A
        // live record for a request the snapshot holds is applied after it
        // instead of before, so it counts once.
        member.apply_history_usage(usage);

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
                call_id.clone(),
                entry.tool.unwrap_or_else(|| "tool".to_owned()),
                entry.arguments.unwrap_or_default(),
                anchor,
            );
            member.tools.seed_nested(&call_id, entry.nested_audit);
        }

        // Events applied while the read was in flight are applied again on top
        // of the snapshot, which is the state the journal had not recorded yet.
        // A call or post the snapshot already knows is left to the snapshot.
        for pending in std::mem::take(&mut member.pending) {
            if pending
                .call_id()
                .is_some_and(|call_id| answered_calls.contains(call_id))
            {
                continue;
            }

            match pending {
                PendingEvent::Reasoning { text } => {
                    member.streams.push_reasoning(&text);
                }
                PendingEvent::TextDelta { text } => member.push_text(&text),
                PendingEvent::TextCompleted { text } => {
                    if member.transcript.entries.last().is_some_and(
                        |entry| matches!(entry, Entry::Assistant(existing) if existing == &text),
                    ) {
                        member.streams.take_reasoning();
                        member.streams.clear_text();
                    } else {
                        member.complete_text(&text);
                    }
                }
                PendingEvent::TurnFinished => member.finish_turn(),
                PendingEvent::Error { message } => {
                    member.commit_reasoning();

                    if let Some(text) = member.streams.take_text()
                        && !text.trim().is_empty()
                    {
                        member.push(Entry::Assistant(text));
                    }

                    member.push(Entry::Error(message));
                }
                PendingEvent::Started {
                    call_id,
                    tool,
                    arguments,
                } => {
                    if !member.knows_call(&call_id) {
                        member.start_call(call_id, tool, arguments);
                    }
                }
                PendingEvent::Progress {
                    call_id,
                    chunk,
                    truncated,
                } => member.tools.record_progress(&call_id, &chunk, truncated),
                PendingEvent::Result(call) => member.complete_call(call),
                PendingEvent::Nested(event) => {
                    member.tools.apply_nested(&event);
                }
                PendingEvent::Input {
                    text,
                    source,
                    delivery_id,
                } => {
                    member.push_input(
                        text,
                        source,
                        delivery_id.as_deref(),
                        mode,
                        &mut marks.messages,
                    );
                }
            }
        }

        member.touch();
        member.loading = false;
        self.jump_to_latest();
    }

    /// Return to the session's transcript, where it was left.
    pub fn close_member(&mut self) {
        if let Some(member) = self.member.take() {
            // Keep an unfinished reasoning run so reopening the view while the
            // member is still thinking starts from the first chunk.
            let mut reasoning = member.streams.reasoning;

            if member.loading {
                for pending in &member.pending {
                    if let PendingEvent::Reasoning { text } = pending {
                        reasoning.push_str(text);
                    }
                }
            }

            if !reasoning.is_empty() {
                self.agents.live_reasoning.insert(member.agent, reasoning);
            }

            self.set_status("back to the session".to_owned());
        }
    }

    /// Track a member's in-flight reasoning while its view is closed.
    ///
    /// The journal records reasoning at content boundaries, so deltas before
    /// the first boundary exist only here until the view opens.
    pub(crate) fn cache_member_event(&mut self, agent: &str, event: &AgentEvent) {
        match event {
            AgentEvent::ReasoningDelta { text } => {
                self.agents
                    .live_reasoning
                    .entry(agent.to_owned())
                    .or_default()
                    .push_str(text);
            }
            AgentEvent::TextDelta { .. }
            | AgentEvent::TextCompleted { .. }
            | AgentEvent::ToolCallStarted { .. }
            | AgentEvent::ToolResult { .. }
            | AgentEvent::TurnFinished { .. }
            | AgentEvent::Error { .. }
            | AgentEvent::UserMessage { .. } => {
                self.agents.live_reasoning.remove(agent);
            }
            _ => {}
        }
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

        // The history snapshot replaces what this view holds, so an event that
        // arrives first is applied after it instead.
        if member.loading
            && let Some(pending) = PendingEvent::of(event)
        {
            member.pending.push(pending);

            return;
        }

        if member.tools.apply_nested(event) {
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
                ..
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
            AgentEvent::UserMessage {
                text,
                source,
                delivery_id,
                ..
            } => {
                // A delivered board notice is the posts the member was handed,
                // one block each, at the point they reached this transcript. A
                // message is a received block; input without delivery
                // provenance stays the user row it was journaled as.
                member.push_input(
                    text.clone(),
                    *source,
                    delivery_id.as_deref(),
                    mode,
                    &mut std::collections::HashMap::new(),
                );
            }
            AgentEvent::UsageRecorded {
                request_id,
                model,
                agent: _,
                kind,
                input_tokens,
                output_tokens,
                cost_usd,
                generation_id,
                cache_read_tokens,
                cache_write_tokens,
                reasoning_tokens,
            } => member.record_usage(UsageRecord {
                request_id: request_id.clone(),
                model: model.clone(),
                agent: agent.to_owned(),
                kind: kind.as_str().to_owned(),
                usage: dx_core::usage::Usage {
                    input_tokens: *input_tokens,
                    output_tokens: *output_tokens,
                    cache_read_tokens: *cache_read_tokens,
                    cache_write_tokens: *cache_write_tokens,
                    reasoning_tokens: *reasoning_tokens,
                    cost_usd: cost_usd.clone(),
                    charge_source: None,
                    generation_id: generation_id.clone().map(dx_core::GenerationId::new),
                },
            }),
            AgentEvent::Error { message } => {
                member.commit_reasoning();

                if let Some(text) = member.streams.take_text()
                    && !text.trim().is_empty()
                {
                    member.push(Entry::Assistant(text));
                }

                member.push(Entry::Error(message.clone()));
            }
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
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        }
    }

    fn history(role: HistoryRole, text: &str) -> HistoryEntry {
        HistoryEntry {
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
        }
    }

    /// A tool row the view replay produced: a call the member is still inside.
    fn unanswered(call_id: &str) -> HistoryEntry {
        HistoryEntry {
            nested_audit: Vec::new(),
            role: HistoryRole::Tool,
            text: String::new(),
            images: Vec::new(),
            tool: Some("bash".to_owned()),
            arguments: Some(serde_json::json!({ "command": "cargo test" })),
            status: None,
            truncated: false,
            call_id: Some(call_id.to_owned()),
            running: true,
            delivery_id: None,
        }
    }

    /// A tool row the view replay produced: a call the journal already answered.
    fn answered(call_id: &str, content: &str) -> HistoryEntry {
        HistoryEntry {
            nested_audit: Vec::new(),
            role: HistoryRole::Tool,
            text: content.to_owned(),
            images: Vec::new(),
            tool: Some("bash".to_owned()),
            arguments: Some(serde_json::json!({ "command": "cargo test" })),
            status: Some(ToolStatus::Ok),
            truncated: false,
            call_id: Some(call_id.to_owned()),
            running: false,
            delivery_id: None,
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
                nested_arguments: None,
                parent_call_id: None,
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
            session_id: "session-1".to_owned(),
            entries: Vec::new(),

            usage: Vec::new(),
        });

        state.apply_event(nested(
            "a2",
            AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: "board_post".to_owned(),
                arguments: serde_json::json!({ "to": ["coordinator"], "text": "parser is green" }),
            },
        ));
        state.apply_event(nested(
            "a2",
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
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
                nested_arguments: None,
                parent_call_id: None,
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
            session_id: "session-1".to_owned(),
            entries: vec![HistoryEntry {
                nested_audit: Vec::new(),
                role: HistoryRole::Tool,
                text: "posted #7, mentioning @coordinator.".to_owned(),
                images: Vec::new(),
                tool: Some("board_post".to_owned()),
                arguments: Some(serde_json::json!({ "text": "parser is green" })),
                status: Some(ToolStatus::Ok),
                truncated: false,
                call_id: Some("call-1".to_owned()),
                running: false,
                delivery_id: None,
            }],

            usage: Vec::new(),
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
    fn opening_a_member_shows_a_banner_and_leaves_the_draft_alone() {
        let mut state = state();
        state.push_info("the session's own transcript");
        state.set_input("a root draft");

        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));

        assert_eq!(
            state.input(),
            "a root draft",
            "opening a member rewrote the draft"
        );
        assert_eq!(
            state.member.as_ref().expect("a member view").destination(),
            "→ @verifier "
        );
        assert_eq!(
            state.member.as_ref().expect("a member view").banner(),
            "viewing @verifier · working · 4.0s · esc back"
        );
        assert!(state.member.as_ref().expect("a member view").loading);

        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![
                history(HistoryRole::User, "check the parser"),
                history(HistoryRole::Assistant, "on it"),
            ],

            usage: Vec::new(),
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
    /// envelope as a user prompt full of `&quot;` entities; the member view
    /// draws the delivered posts as one block each, and the session's own
    /// transcript draws the notice it received as the decoded board card.
    #[test]
    fn a_board_notice_draws_as_a_board_card_not_a_user_prompt() {
        const NOTICE: &str = "<board_notice swarm=\"calc\">\n<post id=\"7\" from=\"coordinator\" to=\"lexer\" at=\"1\">run &quot;tests&quot; -&gt; green</post>\nReply with board_post. Posts are shared with the whole swarm.\n</board_notice>";

        let steered = || AgentEvent::UserMessage {
            text: NOTICE.to_owned(),
            source: dx_core::event::UserMessageSource::Steered,
            images: Vec::new(),
            delivery_id: None,
        };

        let mut history_view = state();
        history_view.open_member(&member("a2", Some("lexer"), ChildStatus::Working));
        history_view.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![history(HistoryRole::Info, NOTICE)],

            usage: Vec::new(),
        });

        let mut live_view = state();
        live_view.open_member(&member("a2", Some("lexer"), ChildStatus::Working));
        live_view.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),

            usage: Vec::new(),
        });
        live_view.apply_event(nested("a2", steered()));

        let mut root = state();
        root.apply_event(steered());

        let entries = [
            (
                "member history",
                history_view.member.expect("a view").transcript.entries,
                true,
            ),
            (
                "member live",
                live_view.member.expect("a view").transcript.entries,
                true,
            ),
            ("root live", root.transcript.entries, false),
        ];

        for (label, entries, member) in entries {
            assert!(
                !entries.iter().any(|entry| matches!(entry, Entry::User(..))),
                "{label}: drawn as a user prompt: {entries:?}"
            );

            if member {
                assert_eq!(
                    entries,
                    vec![Entry::MemberCard {
                        heading: "Post #7 · @coordinator".to_owned(),
                        body: "run \"tests\" -> green".to_owned(),
                        placement: CardPlacement::default(),
                    }],
                    "{label}: the delivered post did not draw its own block"
                );

                continue;
            }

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
            session_id: "session-1".to_owned(),
            entries: Vec::new(),

            usage: Vec::new(),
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
            session_id: "session-1".to_owned(),
            entries: Vec::new(),

            usage: Vec::new(),
        });

        state.apply_event(nested(
            "a2",
            AgentEvent::ToolCallStarted {
                parent_call_id: None,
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
                parent_call_id: None,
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
            session_id: "session-1".to_owned(),
            entries: vec![unanswered("call-1")],

            usage: Vec::new(),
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
            session_id: "session-1".to_owned(),
            entries: vec![unanswered("call-1")],

            usage: Vec::new(),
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
            session_id: "session-1".to_owned(),
            entries: Vec::new(),

            usage: Vec::new(),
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
            session_id: "session-1".to_owned(),
            entries: vec![
                history(HistoryRole::User, "run the tests"),
                unanswered("call-1"),
            ],

            usage: Vec::new(),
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
            session_id: "session-1".to_owned(),
            entries: Vec::new(),

            usage: Vec::new(),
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
    fn member_history_restores_reasoning_ahead_of_every_message() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![
                history(HistoryRole::Reasoning, "first thought"),
                history(HistoryRole::Assistant, "first answer"),
                history(HistoryRole::Reasoning, "second thought"),
                history(HistoryRole::Assistant, "second answer"),
            ],
            usage: Vec::new(),
        });

        let entries = &state
            .member
            .as_ref()
            .expect("a member view")
            .transcript
            .entries;

        assert!(
            matches!(
                entries.as_slice(),
                [
                    Entry::Reasoning { text: first_reasoning, duration: None },
                    Entry::Assistant(first_answer),
                    Entry::Reasoning { text: second_reasoning, duration: None },
                    Entry::Assistant(second_answer),
                ] if first_reasoning == "first thought"
                    && first_answer == "first answer"
                    && second_reasoning == "second thought"
                    && second_answer == "second answer"
            ),
            "the member view lost reasoning for earlier messages: {entries:?}"
        );
    }

    /// A member view opened while reasoning is in flight must keep the deltas
    /// that arrive during loading, including when a content boundary commits
    /// them before the journal snapshot lands.
    #[test]
    fn member_loading_keeps_every_reasoning_chunk_and_its_answer() {
        let mut state = state();
        state.open_member(&member("a2", None, ChildStatus::Working));

        for chunk in ["first ", "second ", "third"] {
            state.apply_event(nested(
                "a2",
                AgentEvent::ReasoningDelta {
                    text: chunk.to_owned(),
                },
            ));
        }
        state.apply_event(nested(
            "a2",
            AgentEvent::TextCompleted {
                text: "answer".to_owned(),
            },
        ));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),
            usage: Vec::new(),
        });

        let member = state.member.as_ref().expect("a member view");
        assert!(
            matches!(
                member.transcript.entries.as_slice(),
                [Entry::Reasoning { text, .. }, Entry::Assistant(answer)]
                    if text == "first second third" && answer == "answer"
            ),
            "the snapshot overwrote the reasoning that was in flight: {:?}",
            member.transcript.entries
        );
    }

    /// Reasoning streamed before the member view opened is kept in the TUI
    /// while its journal record has not reached a content boundary yet.
    #[test]
    fn reopening_a_member_mid_reasoning_keeps_the_prefix() {
        let mut state = state();
        state.open_member(&member("a2", None, ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),
            usage: Vec::new(),
        });
        state.close_member();

        // The member keeps reasoning while its view is closed.
        for chunk in ["first ", "second"] {
            state.apply_event(nested(
                "a2",
                AgentEvent::ReasoningDelta {
                    text: chunk.to_owned(),
                },
            ));
        }

        state.open_member(&member("a2", None, ChildStatus::Working));
        state.apply_event(nested(
            "a2",
            AgentEvent::ReasoningDelta {
                text: " third".to_owned(),
            },
        ));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),
            usage: Vec::new(),
        });
        state.apply_event(nested(
            "a2",
            AgentEvent::TextCompleted {
                text: "answer".to_owned(),
            },
        ));

        let member = state.member.as_ref().expect("a member view");
        assert!(
            matches!(
                member.transcript.entries.as_slice(),
                [Entry::Reasoning { text, .. }, Entry::Assistant(answer)]
                    if text == "first second third" && answer == "answer"
            ),
            "opening the member mid-reasoning cut off its prefix: {:?}",
            member.transcript.entries
        );
    }

    #[test]
    fn escape_returns_to_the_untouched_root_transcript() {
        let mut state = state();
        state.push_info("root entry");
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Sleeping));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![history(HistoryRole::Assistant, "member entry")],

            usage: Vec::new(),
        });

        assert_eq!(state.input(), "");

        state.close_member();

        assert!(state.member.is_none());
        assert_eq!(state.input(), "", "closing the member invented a draft");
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
            session_id: "session-1".to_owned(),
            entries: vec![
                history(HistoryRole::User, "check the parser"),
                answered("call-1", "exit 0"),
                history(HistoryRole::Assistant, "on it"),
            ],

            usage: Vec::new(),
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
            session_id: "session-1".to_owned(),
            entries: (0..40)
                .map(|index| history(HistoryRole::Assistant, &format!("member entry {index}")))
                .collect(),

            usage: Vec::new(),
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
        assert_eq!(state.input(), "", "the composer gained a prefill");
    }

    /// A history answer carries the session whose journal it read. A view opened
    /// in another session must not apply it, even when the agent id matches.
    #[test]
    fn a_history_answer_from_another_session_is_ignored() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));

        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-2".to_owned(),
            entries: vec![history(HistoryRole::Assistant, "the old session's answer")],
            usage: vec![dx_core::journal::UsageRecord {
                request_id: "old-1".to_owned(),
                model: "vendor/model".to_owned(),
                agent: "a2".to_owned(),
                kind: "turn".to_owned(),
                usage: dx_core::usage::Usage {
                    cost_usd: Some("0.20".to_owned()),
                    ..dx_core::usage::Usage::default()
                },
            }],
        });

        let member = state.member.as_ref().expect("a member view");

        assert!(member.loading, "a stale answer cleared the loading row");
        assert!(
            member.transcript.entries.is_empty(),
            "a stale session's transcript was applied: {:?}",
            member.transcript.entries
        );
        assert_eq!(
            member.usage,
            crate::state::UsageTotals::default(),
            "a stale session's spend was applied"
        );

        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![history(HistoryRole::Assistant, "this session's answer")],
            usage: Vec::new(),
        });

        let member = state.member.as_ref().expect("a member view");

        assert!(!member.loading);
        assert_eq!(member.transcript.entries.len(), 1);
        assert_eq!(
            member.transcript.entries[0],
            Entry::Assistant("this session's answer".to_owned())
        );
    }

    /// A message that arrives while the journal is being read is held with the
    /// tool events and merged onto the snapshot: a post the snapshot already
    /// carries is not drawn twice, and a direct message the snapshot carries is
    /// not repeated.
    #[test]
    fn an_input_delivered_while_history_loads_is_merged_once() {
        let mut state = state();
        state.open_member(&member("a2", Some("lexer"), ChildStatus::Working));

        let notice = two_post_notice();
        state.apply_event(input_event(
            dx_core::event::UserMessageSource::Steered,
            &notice,
        ));
        state.apply_event(input_event(
            dx_core::event::UserMessageSource::Delivered,
            "also check the lexer",
        ));

        assert!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .transcript
                .entries
                .is_empty(),
            "an event drawn before the snapshot would be lost with it"
        );

        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![
                history(HistoryRole::Info, &notice),
                history(HistoryRole::Message, "also check the lexer"),
            ],
            usage: Vec::new(),
        });

        let cards = message_cards(&state);

        assert_eq!(
            cards,
            vec![
                (
                    "Post #7 · @coordinator".to_owned(),
                    "run \"tests\" -> green".to_owned()
                ),
                (
                    "Post #8 · @verifier".to_owned(),
                    "then the lexer".to_owned()
                ),
                (
                    "Message received".to_owned(),
                    "also check the lexer".to_owned()
                ),
            ],
            "the buffered delivery was lost or doubled: {cards:?}"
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
            "the snapshot and the buffered event both drew the same delivery"
        );
    }

    /// A delivery identity merges the same delivery in either event order and
    /// keeps repeated identical text as two deliveries, which text matching
    /// cannot do.
    #[test]
    fn a_delivery_is_merged_by_identity_not_by_its_text() {
        let mut state = state();
        state.open_member(&member("a2", Some("lexer"), ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![delivered_history("same text", "d1")],
            usage: Vec::new(),
        });

        assert_eq!(
            message_cards(&state).len(),
            1,
            "the journaled delivery did not draw"
        );

        // Journal first, live event after the answer: it belongs to the block
        // already on screen.
        state.apply_event(delivered_event("same text", "d1"));
        assert_eq!(
            message_cards(&state).len(),
            1,
            "a live event for the snapshot's delivery drew it again"
        );

        // A genuinely new delivery with identical text has its own identity.
        state.apply_event(delivered_event("same text", "d2"));
        assert_eq!(
            message_cards(&state).len(),
            2,
            "repeated text collapsed two deliveries"
        );

        // Event first, answer second: the pending replay consumes the identity
        // already recorded by the snapshot.
        state.close_member();
        state.open_member(&member("a2", Some("lexer"), ChildStatus::Working));
        state.apply_event(delivered_event("same text", "d3"));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![delivered_history("same text", "d3")],
            usage: Vec::new(),
        });

        assert_eq!(
            message_cards(&state).len(),
            1,
            "the event and the snapshot each drew the delivery"
        );

        state.apply_event(delivered_event("same text", "d4"));
        assert_eq!(
            message_cards(&state).len(),
            2,
            "a later identical delivery was merged by text"
        );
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

    /// A notice the board rendered for one member: two posts, in the order the
    /// member is handed them.
    fn two_post_notice() -> String {
        let first = dx_core::board::Post {
            id: 7,
            at_ms: 1_000,
            from: "coordinator".to_owned(),
            to: vec!["lexer".to_owned()],
            text: "run \"tests\" -> green".to_owned(),
            done: false,
        };
        let second = dx_core::board::Post {
            id: 8,
            at_ms: 2_000,
            from: "verifier".to_owned(),
            to: vec!["lexer".to_owned()],
            text: "then the lexer".to_owned(),
            done: false,
        };

        dx_core::board::render_notice("calc", &[&first, &second])
    }

    fn input_event(source: dx_core::event::UserMessageSource, text: &str) -> AgentEvent {
        nested(
            "a2",
            AgentEvent::UserMessage {
                text: text.to_owned(),
                source,
                images: Vec::new(),
                delivery_id: None,
            },
        )
    }

    fn delivered_event(text: &str, delivery_id: &str) -> AgentEvent {
        nested(
            "a2",
            AgentEvent::UserMessage {
                text: text.to_owned(),
                source: dx_core::event::UserMessageSource::Delivered,
                images: Vec::new(),
                delivery_id: Some(delivery_id.to_owned()),
            },
        )
    }

    fn delivered_history(text: &str, delivery_id: &str) -> HistoryEntry {
        HistoryEntry {
            nested_audit: Vec::new(),
            delivery_id: Some(delivery_id.to_owned()),
            ..history(HistoryRole::Message, text)
        }
    }

    fn message_cards(state: &AppState) -> Vec<(String, String)> {
        state
            .member
            .as_ref()
            .expect("a member view")
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::MemberCard { heading, body, .. } => Some((heading.clone(), body.clone())),
                _ => None,
            })
            .collect()
    }

    /// A member's transcript shows messages when they are delivered to it, not
    /// when the board publishes them. A delivered notice is one block per post,
    /// carrying the post's id, sender and the delivered text; a new direct
    /// message is a received block; input recorded before provenance existed
    /// stays the user row it was journaled as.
    #[test]
    fn member_message_blocks_follow_delivery_not_board_publication() {
        let mut state = state();
        state.open_member(&member("a2", Some("lexer"), ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![history(HistoryRole::Assistant, "on it")],
            usage: Vec::new(),
        });

        // Publication alone is not delivery: a queued post stays on the board.
        // A live swarm makes the publication path run its real guard and feed,
        // rather than returning at its early "no swarm" check.
        state.apply_event(AgentEvent::SwarmStarted {
            name: "calc".to_owned(),
            budget_usd: "5".to_owned(),
        });
        state.apply_event(AgentEvent::BoardPosted {
            swarm: "calc".to_owned(),
            id: 7,
            at_ms: 1_000,
            from: "coordinator".to_owned(),
            to: vec!["lexer".to_owned()],
            text: "run \"tests\" -> green".to_owned(),
            done: false,
        });
        assert_eq!(
            state.swarm.as_ref().map(|swarm| swarm.posts.len()),
            Some(1),
            "the live publication did not reach the board"
        );
        assert_eq!(
            message_cards(&state),
            Vec::new(),
            "the board publication drew a transcript block"
        );

        // The notice reaches the working member, so its posts arrive at this
        // point in the conversation: after the answer already on screen. A
        // notice-only wake is steered input, the source the runtime uses.
        state.apply_event(input_event(
            dx_core::event::UserMessageSource::Steered,
            &two_post_notice(),
        ));

        let delivered = message_cards(&state);

        assert_eq!(
            delivered,
            vec![
                (
                    "Post #7 · @coordinator".to_owned(),
                    "run \"tests\" -> green".to_owned()
                ),
                (
                    "Post #8 · @verifier".to_owned(),
                    "then the lexer".to_owned()
                ),
            ],
            "the notice did not draw one block per delivered post: {delivered:?}"
        );
        let entries = &state
            .member
            .as_ref()
            .expect("a member view")
            .transcript
            .entries;
        assert_eq!(entries[0], Entry::Assistant("on it".to_owned()));
        assert_eq!(
            entries.len(),
            3,
            "the posts did not land at the delivery point: {entries:?}"
        );

        // A new direct message is a received block, not a phantom coordinator
        // turn in the member's own transcript.
        state.apply_event(input_event(
            dx_core::event::UserMessageSource::Delivered,
            "also check the lexer",
        ));
        assert_eq!(
            message_cards(&state).last(),
            Some(&(
                "Message received".to_owned(),
                "also check the lexer".to_owned()
            ))
        );

        // Input journaled before delivery provenance existed stays exactly what
        // it was recorded as.
        state.apply_event(input_event(
            dx_core::event::UserMessageSource::Steered,
            "a legacy steer",
        ));
        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .transcript
                .entries
                .last(),
            Some(&Entry::User(
                "a legacy steer".to_owned(),
                dx_core::policy::Mode::Coding
            ))
        );

        // Reopening rebuilds the same blocks from the journal, once each.
        state.close_member();
        state.open_member(&member("a2", Some("lexer"), ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![
                history(HistoryRole::Assistant, "on it"),
                history(HistoryRole::Info, &two_post_notice()),
                history(HistoryRole::Message, "also check the lexer"),
                history(HistoryRole::User, "a legacy steer"),
            ],
            usage: Vec::new(),
        });

        let rebuilt = message_cards(&state);

        assert_eq!(
            rebuilt,
            vec![
                (
                    "Post #7 · @coordinator".to_owned(),
                    "run \"tests\" -> green".to_owned()
                ),
                (
                    "Post #8 · @verifier".to_owned(),
                    "then the lexer".to_owned()
                ),
                (
                    "Message received".to_owned(),
                    "also check the lexer".to_owned()
                ),
            ],
            "the rebuilt transcript repeated or lost a delivered block: {rebuilt:?}"
        );
        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .transcript
                .entries
                .last(),
            Some(&Entry::User(
                "a legacy steer".to_owned(),
                dx_core::policy::Mode::Coding
            )),
            "legacy input was inferred into a delivered block"
        );
    }
}
