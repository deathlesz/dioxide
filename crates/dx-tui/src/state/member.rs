//! One member's conversation, drawn in place of the session transcript.
//!
//! A member runs its own agent loop with its own journal, so its conversation is
//! rebuilt from that journal when the drawer opens it and then streams live from
//! the nested events the driver forwards. It is its own [`Transcript`] — with its
//! own scroll, selection, live tool runs, and layout cache — so the session's
//! transcript keeps its position and its cached layout while a member is shown,
//! and both views draw through the same renderer.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use dx_core::content::ImageInput;
use dx_core::event::{
    AgentEvent, EventIdentity, HistoryEntry, HistoryRole, MemberFailureRecord, OccurrenceId,
    ScopedCallId, SnapshotBoundary,
};
use dx_core::journal::UsageRecord;
use dx_core::subagent::ChildStatus;
use dx_core::tool::ToolStatus;
use dx_session::runtime::requests::MemberHistoryContext;

use crate::bridge::{AgentViewExt, TuiCommand};
use crate::state::{BusyTurn, ViewKey};
use crate::transcript::TranscriptLayout;

use super::agents::{LiveBlock, fold_live_block};
use super::{
    AppState, CardPlacement, Entry, Streams, ToolRuns, Transcript, TranscriptView, UsageTotals,
    preview_from_result, status_label,
};

/// The member whose conversation replaced the transcript.
#[derive(Debug, Default)]
pub struct MemberView {
    pub agent: String,
    /// The session the member belongs to. An answer for another session is not
    /// this view's history, even when the agent id matches.
    pub(crate) session: String,
    /// Session epoch this view was opened in.
    pub(crate) epoch: u64,
    /// Open-request generation this view was opened with.
    pub(crate) open_generation: u64,
    /// The member's public name, or its id when the spawn gave it none.
    pub name: String,
    /// The model the current context window was measured against.
    pub model: String,
    /// The member's context window for that model, normalized from its route,
    /// or `None` when unknown. Never borrowed from the root catalog.
    pub context_limit: Option<u64>,
    /// An announced model change is waiting for its matching snapshot; a
    /// snapshot for the previous model must not restore its old window.
    model_change_pending: bool,
    pub status: Option<ChildStatus>,
    pub elapsed_ms: u128,
    pub queued: bool,
    /// When the member's current stretch of work started, while it is working.
    pub working_since: Option<std::time::Instant>,
    /// When the member's current compaction pass started, until it ends.
    pub compacting: Option<Instant>,
    /// Set until the driver answers with the member's history.
    pub loading: bool,
    /// The member's conversation, with its own scroll and selection.
    pub transcript: Transcript,
    /// Tool calls the member has in flight, so their cards stream here too.
    pub tools: ToolRuns,
    /// Assistant text and reasoning still arriving.
    pub streams: Streams,
    /// The member's own spend and token totals.
    pub(crate) usage: UsageTotals,
    counted_requests: HashSet<String>,
    pending_usage: Vec<UsageRecord>,
    seen_post_ids: HashSet<u64>,
    seen_deliveries: HashSet<String>,
    /// Committed records the journal snapshot actually covered.
    boundary: SnapshotBoundary,
    /// Entry occurrences already installed or consumed.
    seen_occurrences: HashSet<OccurrenceId>,
    /// Bytes of reasoning already displayed per occurrence.
    covered_reasoning: HashMap<OccurrenceId, u64>,
    /// Bytes of assistant text covered per occurrence, even when it rendered no row.
    covered_text: HashMap<OccurrenceId, u64>,
    reasoning_entries: HashMap<OccurrenceId, usize>,
    assistant_entries: HashMap<OccurrenceId, usize>,
    call_entries: HashMap<ScopedCallId, usize>,
    /// The cached layout of this conversation. Reopening a member rebuilds
    /// this layout because its history is read from the journal again, while
    /// committed markdown rows come from the content-keyed cache in
    /// [`crate::markdown::render`].
    pub layout: TranscriptLayout,
    /// Events that arrived before this view's history did.
    pending: Vec<PendingEvent>,
}

/// An event the view received while its history was still being read.
#[derive(Debug)]
struct PendingEvent {
    identity: Option<EventIdentity>,
    kind: PendingKind,
}

#[derive(Debug)]
enum PendingKind {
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
    CompactionStarted {
        estimated_tokens: u64,
        context_limit: u64,
    },
    CompactionFinished {
        checkpoint: Option<dx_core::context::Checkpoint>,
        covered_messages: usize,
        summary: String,
        estimated_tokens: u64,
    },
    CompactionFailed {
        message: String,
    },
    MemberFailure(MemberFailureRecord),
    CachedFailure(MemberFailureRecord),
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
    Input(MemberInput),
}

#[derive(Debug, Clone)]
struct MemberInput {
    text: String,
    source: dx_core::event::UserMessageSource,
    delivery_id: Option<String>,
    skill: Option<(dx_core::event::SkillInvocation, bool)>,
}

impl PendingEvent {
    fn of(event: &AgentEvent, identity: Option<EventIdentity>) -> Option<Self> {
        let kind = match event {
            AgentEvent::ReasoningDelta { text } => PendingKind::Reasoning { text: text.clone() },
            AgentEvent::TextDelta { text } => PendingKind::TextDelta { text: text.clone() },
            AgentEvent::TextCompleted { text } => PendingKind::TextCompleted { text: text.clone() },
            AgentEvent::TurnFinished { .. } => PendingKind::TurnFinished,
            AgentEvent::Error { message } => PendingKind::Error {
                message: message.clone(),
            },
            AgentEvent::CompactionStarted {
                estimated_tokens,
                context_limit,
            } => PendingKind::CompactionStarted {
                estimated_tokens: *estimated_tokens,
                context_limit: *context_limit,
            },
            AgentEvent::CompactionFinished {
                checkpoint,
                covered_messages,
                summary,
                estimated_tokens,
                ..
            } => PendingKind::CompactionFinished {
                checkpoint: checkpoint.clone(),
                covered_messages: *covered_messages,
                summary: summary.clone(),
                estimated_tokens: *estimated_tokens,
            },
            AgentEvent::CompactionFailed { message } => PendingKind::CompactionFailed {
                message: message.clone(),
            },
            AgentEvent::MemberFailure {
                agent,
                turn,
                message,
                position,
                launch,
            } => PendingKind::MemberFailure(MemberFailureRecord {
                agent: agent.clone(),
                turn: *turn,
                message: message.clone(),
                position: *position,
                launch: *launch,
            }),
            AgentEvent::ToolCallStarted {
                parent_call_id: Some(_),
                ..
            }
            | AgentEvent::ToolResult {
                parent_call_id: Some(_),
                ..
            } => PendingKind::Nested(Box::new(event.clone())),
            AgentEvent::ToolCallStarted {
                call_id,
                tool,
                arguments,
                ..
            } => PendingKind::Started {
                call_id: call_id.clone(),
                tool: tool.clone(),
                arguments: arguments.clone(),
            },
            AgentEvent::ToolProgress {
                call_id,
                chunk,
                truncated,
            } => PendingKind::Progress {
                call_id: call_id.clone(),
                chunk: chunk.clone(),
                truncated: *truncated,
            },
            AgentEvent::ToolResult {
                call_id,
                tool,
                status,
                content,
                truncated,
                images,
                facts,
                ..
            } => PendingKind::Result(MemberCall {
                call_id: call_id.clone(),
                tool: tool.clone(),
                status: *status,
                content: content.clone(),
                truncated: *truncated,
                images: images.clone(),
                facts: facts.clone(),
            }),
            AgentEvent::UserMessage {
                text,
                source,
                delivery_id,
                skill,
                skill_truncated,
                ..
            } => PendingKind::Input(MemberInput {
                text: text.clone(),
                source: *source,
                delivery_id: delivery_id.clone(),
                skill: skill
                    .clone()
                    .map(|invocation| (invocation, *skill_truncated)),
            }),
            _ => return None,
        };

        Some(Self { identity, kind })
    }

    /// The call this event belongs to, when it is a tool event.
    fn call_id(&self) -> Option<&str> {
        match &self.kind {
            PendingKind::Started { call_id, .. } | PendingKind::Progress { call_id, .. } => {
                Some(call_id)
            }
            PendingKind::Result(call) => Some(&call.call_id),
            _ => None,
        }
    }
}

impl Clone for MemberView {
    fn clone(&self) -> Self {
        Self {
            agent: self.agent.clone(),
            session: self.session.clone(),
            epoch: self.epoch,
            open_generation: self.open_generation,
            name: self.name.clone(),
            model: self.model.clone(),
            context_limit: self.context_limit,
            model_change_pending: self.model_change_pending,
            status: self.status,
            elapsed_ms: self.elapsed_ms,
            queued: self.queued,
            working_since: self.working_since,
            compacting: self.compacting,
            loading: self.loading,
            transcript: self.transcript.clone(),
            tools: self.tools.clone(),
            streams: self.streams.clone(),
            usage: self.usage.clone(),
            counted_requests: self.counted_requests.clone(),
            pending_usage: self.pending_usage.clone(),
            seen_post_ids: self.seen_post_ids.clone(),
            seen_deliveries: self.seen_deliveries.clone(),
            boundary: self.boundary.clone(),
            seen_occurrences: self.seen_occurrences.clone(),
            covered_reasoning: self.covered_reasoning.clone(),
            covered_text: self.covered_text.clone(),
            reasoning_entries: self.reasoning_entries.clone(),
            assistant_entries: self.assistant_entries.clone(),
            call_entries: self.call_entries.clone(),
            layout: TranscriptLayout::default(),
            pending: Vec::new(),
        }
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
    facts: Option<dx_core::tool::ToolDisplayFacts>,
}

/// What a rebuilt history already holds, for merging a live event that arrived
/// while the journal was being read.
struct HistoryMarks {
    posts: HashSet<u64>,
    deliveries: HashSet<String>,
    messages: HashMap<String, usize>,
}

impl HistoryMarks {
    fn new() -> Self {
        Self {
            posts: HashSet::new(),
            deliveries: HashSet::new(),
            messages: HashMap::new(),
        }
    }

    /// Record one entry's identities. Message text is copied only when a
    /// pending legacy delivery may need text matching; without one the text
    /// map is never consulted.
    fn record(&mut self, entry: &dx_core::event::HistoryEntry, include_messages: bool) {
        match entry.role {
            dx_core::event::HistoryRole::Info => {
                if let Some(dx_core::notice::NoticeRow::Board(notice)) =
                    dx_core::notice::parse_notice(&entry.text)
                {
                    self.posts
                        .extend(notice.posts.into_iter().map(|post| post.id));
                }
            }
            dx_core::event::HistoryRole::Message => match &entry.delivery_id {
                Some(id) => {
                    self.deliveries.insert(id.clone());
                }
                None if include_messages => {
                    *self.messages.entry(entry.text.clone()).or_insert(0) += 1;
                }
                None => {}
            },
            _ => {}
        }
    }
}

fn take_history_message(messages: &mut HashMap<String, usize>, text: &str) -> bool {
    match messages.get_mut(text) {
        Some(count) if *count > 0 => {
            *count -= 1;

            true
        }
        _ => false,
    }
}

fn normalize_context_limit(limit: Option<u64>) -> Option<u64> {
    limit.filter(|limit| *limit > 0)
}

impl MemberView {
    pub fn destination(&self) -> String {
        if self.name == self.agent {
            "Subagent ".to_owned()
        } else {
            format!("@{} ", self.name)
        }
    }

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
            busy: self.compacting.map(|started| BusyTurn {
                started: Some(started),
                seed: 0,
                compacting: true,
            }),
            show_reasoning,
            theme,
            session_id,
            spinner_phase,
            view: ViewKey::member(self.epoch, &self.agent),
            loading: self.loading,
            highlighted: None,
            focus_accent: theme.accent,
        }
    }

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

    fn apply_history_usage(&mut self, records: Vec<UsageRecord>) {
        let mut seen = HashSet::new();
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

    fn apply_compaction_started(&mut self, _estimated_tokens: u64, _context_limit: u64) {
        self.compacting = Some(Instant::now());
    }

    fn apply_compaction_failed(&mut self, message: String) {
        self.compacting = None;
        self.push(Entry::Warning(message), None);
    }

    fn apply_compaction_finished(
        &mut self,
        checkpoint: Option<dx_core::context::Checkpoint>,
        covered_messages: usize,
        summary: String,
        estimated_tokens: u64,
    ) {
        self.compacting = None;
        self.push(
            Entry::Compaction {
                checkpoint,
                covered_messages,
                summary,
            },
            None,
        );
        self.usage.context_used = Some(estimated_tokens);
    }

    fn push_input(
        &mut self,
        input: MemberInput,
        mode: dx_core::policy::Mode,
        history_messages: &mut HashMap<String, usize>,
        key: Option<super::RowKey>,
    ) {
        let MemberInput {
            text,
            source,
            delivery_id,
            skill,
        } = input;
        let delivery_id = delivery_id.as_deref();
        let mut key = key;

        if let Some((invocation, truncated)) = skill {
            if !text.is_empty() {
                self.push(
                    Entry::Skill {
                        invocation,
                        content: text,
                        truncated,
                    },
                    key,
                );
            }

            return;
        }

        if source == dx_core::event::UserMessageSource::Swarm {
            self.push(
                Entry::Info(dx_core::event::HistoryRole::SWARM_STARTED.to_owned()),
                key,
            );

            return;
        }

        if let Some(rows) = super::board_post_rows(&text) {
            for (post_id, card) in rows {
                if self.seen_post_ids.insert(post_id) {
                    self.push(card, key.take());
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
                self.push(
                    Entry::MemberCard {
                        heading: "Message received".to_owned(),
                        body: text,
                        placement: CardPlacement::default(),
                        call_id: None,
                    },
                    key,
                );
            }

            return;
        }

        if let Some(notice) = super::notice_entry(&text) {
            self.push(notice, key);
        } else if !text.trim().is_empty() {
            self.push(Entry::User(text, mode), key);
        }
    }

    fn touch(&mut self) {
        self.transcript.generation = self.transcript.generation.wrapping_add(1);
    }

    fn push(&mut self, entry: Entry, key: Option<super::RowKey>) {
        self.transcript.push_row(entry, key);
    }

    fn commit_reasoning(&mut self) {
        let occurrence = self.streams.reasoning_occurrence;
        let seen_bytes = self.streams.reasoning_bytes;
        let Some((text, duration)) = self.streams.take_reasoning() else {
            return;
        };

        if !text.trim().is_empty() {
            let index = self.transcript.entries.len();
            self.push(
                Entry::Reasoning {
                    text: text.clone(),
                    duration,
                },
                occurrence.map(super::RowKey::Message),
            );
            if let Some(occurrence) = occurrence {
                self.seen_occurrences.insert(occurrence);
                self.covered_reasoning
                    .entry(occurrence)
                    .and_modify(|bytes| *bytes = (*bytes).max(seen_bytes.max(text.len() as u64)))
                    .or_insert(seen_bytes.max(text.len() as u64));
                self.reasoning_entries.insert(occurrence, index);
            }
        }
    }

    fn apply_reasoning_fragment(&mut self, identity: Option<&EventIdentity>, text: &str) {
        let occurrence = identity.and_then(|identity| identity.occurrence);
        let span = identity.and_then(|identity| identity.byte_span);

        if let Some(occurrence) = occurrence {
            let covered = self
                .covered_reasoning
                .get(&occurrence)
                .copied()
                .or_else(|| self.boundary.reasoning_bytes(occurrence));
            if let Some(covered) = covered {
                let start = span.map_or(covered, |span| span.0);
                let end = span.map_or(covered.saturating_add(text.len() as u64), |span| span.1);
                if end <= covered {
                    return;
                }
                let mut skip = covered.saturating_sub(start) as usize;
                skip = skip.min(text.len());
                while skip < text.len() && !text.is_char_boundary(skip) {
                    skip += 1;
                }
                let suffix = &text[skip..].to_owned();
                let existing = self
                    .reasoning_entries
                    .get(&occurrence)
                    .copied()
                    .filter(|index| {
                        matches!(
                            self.transcript.entries.get(*index),
                            Some(Entry::Reasoning { .. })
                        )
                    });
                if let Some(index) = existing
                    && let Some(Entry::Reasoning { text: body, .. }) =
                        self.transcript.entries.get_mut(index)
                {
                    body.push_str(suffix);
                    self.transcript.mark_entry(index);
                } else if !suffix.trim().is_empty() {
                    let index = self.transcript.entries.len();
                    self.push(
                        Entry::Reasoning {
                            text: suffix.clone(),
                            duration: None,
                        },
                        Some(super::RowKey::Message(occurrence)),
                    );
                    self.reasoning_entries.insert(occurrence, index);
                }
                self.covered_reasoning.insert(occurrence, end);
                self.seen_occurrences.insert(occurrence);

                return;
            }
        }

        if occurrence.is_some()
            && self.streams.reasoning_occurrence != occurrence
            && !self.streams.reasoning.is_empty()
        {
            self.commit_reasoning();
        }
        self.streams.push_reasoning_fragment(occurrence, span, text);
    }

    fn apply_text_fragment(&mut self, identity: Option<&EventIdentity>, text: &str) {
        if !text.is_empty() {
            self.commit_reasoning();
        }
        let occurrence = identity.and_then(|identity| identity.occurrence);
        let span = identity.and_then(|identity| identity.byte_span);

        if let Some(occurrence) = occurrence {
            let existing = self
                .assistant_entries
                .get(&occurrence)
                .copied()
                .filter(|index| {
                    matches!(
                        self.transcript.entries.get(*index),
                        Some(Entry::Assistant(_))
                    )
                });
            let covered = self
                .covered_text
                .get(&occurrence)
                .copied()
                .or_else(|| {
                    existing.and_then(|index| match &self.transcript.entries[index] {
                        Entry::Assistant(existing) => Some(existing.len() as u64),
                        _ => None,
                    })
                })
                .unwrap_or(0);
            let is_covered = covered > 0
                || existing.is_some()
                || self.seen_occurrences.contains(&occurrence)
                || self.boundary.covers_entry(occurrence);
            if is_covered {
                let start = span.map_or(covered, |span| span.0);
                let end = span.map_or(covered.saturating_add(text.len() as u64), |span| span.1);
                if end <= covered {
                    return;
                }
                let mut skip = covered.saturating_sub(start) as usize;
                skip = skip.min(text.len());
                while skip < text.len() && !text.is_char_boundary(skip) {
                    skip += 1;
                }
                let suffix = &text[skip..].to_owned();
                if let Some(index) = existing
                    && let Some(Entry::Assistant(existing)) = self.transcript.entries.get_mut(index)
                {
                    existing.push_str(suffix);
                    self.transcript.mark_entry(index);
                    self.covered_text.insert(occurrence, end);
                } else if !suffix.trim().is_empty() {
                    let index = self.transcript.entries.len();
                    self.push(
                        Entry::Assistant(suffix.clone()),
                        Some(super::RowKey::Message(occurrence)),
                    );
                    self.assistant_entries.insert(occurrence, index);
                    self.seen_occurrences.insert(occurrence);
                    self.covered_text.insert(occurrence, end);
                } else {
                    self.covered_text.insert(occurrence, end);
                }

                return;
            }
        }

        if occurrence.is_some()
            && self.streams.text_occurrence != occurrence
            && !self.streams.text.is_empty()
        {
            let previous_occurrence = self.streams.text_occurrence;
            if let Some(previous) = self.streams.take_text()
                && !previous.trim().is_empty()
            {
                let index = self.transcript.entries.len();
                self.push(
                    Entry::Assistant(previous),
                    previous_occurrence.map(super::RowKey::Message),
                );
                if let Some(previous_occurrence) = previous_occurrence {
                    self.seen_occurrences.insert(previous_occurrence);
                    self.assistant_entries.insert(previous_occurrence, index);
                }
            }
        }
        self.streams.push_text_fragment(occurrence, span, text);
    }

    fn complete_text_identified(&mut self, identity: Option<&EventIdentity>, text: &str) {
        let occurrence = identity.and_then(|identity| identity.occurrence);
        if let Some(occurrence) = occurrence
            && (self.seen_occurrences.contains(&occurrence)
                || self.assistant_entries.contains_key(&occurrence))
        {
            if self.streams.text_occurrence == Some(occurrence) {
                self.streams.clear_text();
            }

            return;
        }
        let stream_occurrence = self.streams.text_occurrence;
        self.commit_reasoning();
        self.streams.clear_text();

        if !text.trim().is_empty() {
            let index = self.transcript.entries.len();
            let key_occurrence = occurrence.or(stream_occurrence);
            self.push(
                Entry::Assistant(text.to_owned()),
                key_occurrence.map(super::RowKey::Message),
            );
            if let Some(occurrence) = key_occurrence {
                self.seen_occurrences.insert(occurrence);
                self.assistant_entries.insert(occurrence, index);
            }
        } else if let Some(occurrence) = occurrence {
            self.seen_occurrences.insert(occurrence);
        }
    }

    fn start_call_identified(
        &mut self,
        identity: Option<&EventIdentity>,
        call_id: String,
        tool: String,
        arguments: serde_json::Value,
    ) {
        self.commit_reasoning();
        let scope = identity.and_then(|identity| identity.call.clone());
        if let Some(scope) = scope {
            if self.boundary.covers_call(&scope) || self.call_entries.contains_key(&scope) {
                return;
            }
            let anchor = self.transcript.entries.len();
            self.tools
                .start_scoped(scope, call_id, tool, arguments, anchor);

            return;
        }
        if self.tools.contains_raw(&call_id) {
            return;
        }
        let anchor = self.transcript.entries.len();
        self.tools.start(call_id, tool, arguments, anchor);
    }

    fn apply_progress(
        &mut self,
        identity: Option<&EventIdentity>,
        call_id: &str,
        chunk: &str,
        truncated: bool,
    ) {
        self.tools
            .record_progress_scoped(identity, call_id, chunk, truncated);
    }

    fn complete_call_scoped(&mut self, identity: Option<&EventIdentity>, call: MemberCall) {
        self.commit_reasoning();

        let scope = identity.and_then(|identity| identity.call.clone());
        let start = match &scope {
            Some(scope) => self.tools.take_scoped(scope),
            None => self.tools.take(&call.call_id),
        };
        let existing = match &scope {
            Some(scope) => self.call_entries.get(scope).copied(),
            None => self.transcript.entries.iter().position(
                |entry| matches!(entry, Entry::Tool { call_id, .. } if call_id == &call.call_id),
            ),
        };
        let placement = start
            .as_ref()
            .map(|start| start.placement)
            .or_else(|| existing.and_then(|index| self.transcript.entries[index].placement()))
            .unwrap_or_else(|| self.tools.next_placement(self.transcript.entries.len()));

        let label = status_label(call.status);
        if let Some(card) = super::tools::call_card(
            &call.tool,
            Some(&call.call_id),
            start.as_ref().map(|start| &start.arguments),
            call.status,
            &call.content,
            placement,
        ) {
            let index = match existing {
                Some(index) => {
                    self.transcript.entries[index] = card;
                    self.transcript.mark_entry(index);
                    index
                }
                None => {
                    let index = self.transcript.entries.len();
                    let key = match &scope {
                        Some(scope) => Some(super::RowKey::Call(scope.clone())),
                        None => super::row_key_for_call(identity, &call.call_id),
                    };
                    self.transcript.push_row(card, key);
                    index
                }
            };
            if let Some(scope) = &scope {
                self.call_entries.insert(scope.clone(), index);
            }
            if let Some(occurrence) = identity.and_then(|identity| identity.occurrence) {
                self.seen_occurrences.insert(occurrence);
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
            .map(|start| {
                crate::transcript::groups::retained_title(
                    &call.tool,
                    &start.title,
                    &start.arguments,
                )
            })
            .or_else(|| {
                existing.and_then(|index| match &self.transcript.entries[index] {
                    Entry::Tool { title, .. } => Some(title.clone()),
                    _ => None,
                })
            })
            .unwrap_or_default();

        let new_row_key = match &scope {
            Some(scope) => Some(super::RowKey::Call(scope.clone())),
            None => super::row_key_for_call(identity, &call.call_id),
        };
        let facts = crate::transcript::groups::attach_spawn_facts(
            &call.tool,
            start.as_ref().map(|start| &start.arguments),
            call.facts,
        );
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
            facts,
        };

        let index = match existing {
            Some(index) => {
                self.transcript.entries[index] = entry;
                self.transcript.mark_entry(index);
                index
            }
            None => {
                let index = self.transcript.entries.len();
                self.transcript.push_row(entry, new_row_key);
                index
            }
        };
        if let Some(scope) = &scope {
            self.call_entries.insert(scope.clone(), index);
        }
        if let Some(occurrence) = identity.and_then(|identity| identity.occurrence) {
            self.seen_occurrences.insert(occurrence);
        }
    }

    fn finish_turn_identified(&mut self) {
        let occurrence = self.streams.text_occurrence;
        self.commit_reasoning();
        if let Some(text) = self.streams.take_text()
            && !text.trim().is_empty()
        {
            let index = self.transcript.entries.len();
            self.push(
                Entry::Assistant(text),
                occurrence.map(super::RowKey::Message),
            );
            if let Some(occurrence) = occurrence {
                self.seen_occurrences.insert(occurrence);
                self.assistant_entries.insert(occurrence, index);
            }
        }

        self.tools.clear();
    }

    fn record_failure(&mut self, message: &str) {
        self.commit_reasoning();

        if let Some(text) = self.streams.take_text()
            && !text.trim().is_empty()
        {
            self.push(Entry::Assistant(text), None);
        }

        let entry = Entry::MemberFailure {
            agent: self.name.clone(),
            message: message.to_owned(),
        };
        let existing = self
            .transcript
            .entries
            .iter()
            .position(|entry| matches!(entry, Entry::MemberFailure { .. }));

        match existing {
            Some(index) => {
                if self.transcript.entries[index] != entry {
                    self.transcript.entries[index] = entry;
                    self.transcript.mark_entry(index);
                }
            }
            None => self.push(entry, None),
        }
    }

    fn apply_input(
        &mut self,
        identity: Option<&EventIdentity>,
        input: MemberInput,
        mode: dx_core::policy::Mode,
        history_messages: &mut HashMap<String, usize>,
    ) {
        let occurrence = identity.and_then(|identity| identity.occurrence);
        if let Some(occurrence) = occurrence
            && (self.seen_occurrences.contains(&occurrence)
                || self.boundary.covers_entry(occurrence))
        {
            return;
        }
        let key = match input.skill {
            Some(_) => occurrence.map(super::RowKey::Skill),
            None => occurrence.map(super::RowKey::Message),
        };
        self.push_input(input, mode, history_messages, key);
        if let Some(occurrence) = occurrence {
            self.seen_occurrences.insert(occurrence);
        }
    }

    fn apply_nested_identified(
        &mut self,
        event: &AgentEvent,
        identity: Option<&EventIdentity>,
    ) -> bool {
        self.tools.apply_nested_identified(event, identity)
    }

    fn note_history_identity_at(
        &mut self,
        occurrence: OccurrenceId,
        role: HistoryRole,
        text_len: usize,
        index: Option<usize>,
    ) {
        if occurrence.ordinal > 0 {
            self.seen_occurrences.insert(occurrence);
        }
        if role == HistoryRole::Reasoning {
            self.covered_reasoning.insert(occurrence, text_len as u64);
            if let Some(index) = index {
                self.reasoning_entries.insert(occurrence, index);
            }
        }
        if role == HistoryRole::Assistant {
            self.covered_text.insert(occurrence, text_len as u64);
            if let Some(index) = index {
                self.assistant_entries.insert(occurrence, index);
            }
        }
    }

    fn note_history_identity(&mut self, entry: &HistoryEntry, index: Option<usize>) {
        self.note_history_identity_at(
            entry.identity.occurrence,
            entry.role,
            entry.text.len(),
            index,
        );
    }
}

fn bump_live_order(order: &mut std::collections::BTreeMap<String, u64>, agent: &str) -> u64 {
    match order.get_mut(agent) {
        Some(next) => {
            *next += 1;
            *next
        }
        None => {
            order.insert(agent.to_owned(), 1);
            1
        }
    }
}

impl AppState {
    pub fn show_member(&mut self, agent: &str, commands: &crate::bridge::TuiCommandSender) {
        let Some(view) = self
            .agents
            .views
            .iter()
            .find(|view| view.id == agent)
            .cloned()
        else {
            self.set_status("Agent is not on the roster".to_owned());

            return;
        };
        if view.status.is_removed() {
            self.set_status(format!("{} was removed", view.drawer_label()));

            return;
        }
        let target = ViewKey::member(self.session_epoch, &view.id);
        if self.view_key() == target {
            self.activity.open = false;
            self.board.open = false;

            return;
        }
        self.activity.open = false;
        self.board.open = false;
        self.open_member_inner(&view, true, Some(commands));
    }

    pub fn open_member(&mut self, agent: &crate::bridge::AgentView) {
        if self.member_stale_removed(agent) {
            self.set_status(format!("{} was removed", agent.drawer_label()));

            return;
        }
        self.open_member_inner(agent, true, None);
    }

    fn member_stale_removed(&self, agent: &crate::bridge::AgentView) -> bool {
        match self.agents.views.iter().find(|view| view.id == agent.id) {
            Some(current) => current.status.is_removed(),
            None => agent.status.is_removed(),
        }
    }

    fn view_is_removed(&self, view: &ViewKey) -> bool {
        view.agent.as_ref().is_some_and(|agent| {
            self.agents
                .views
                .iter()
                .any(|view| view.id == *agent && view.status.is_removed())
        })
    }

    fn open_member_inner(
        &mut self,
        agent: &crate::bridge::AgentView,
        push_previous: bool,
        commands: Option<&crate::bridge::TuiCommandSender>,
    ) {
        let target = ViewKey::member(self.session_epoch, &agent.id);
        if self.view_key() == target {
            return;
        }
        if self.member_stale_removed(agent) {
            self.set_status(format!("{} was removed", agent.drawer_label()));

            return;
        }
        if push_previous {
            self.remember_current_view();
            let current = self.view_key();
            if !self.view_is_removed(&current) {
                self.push_previous_view(current);
            }
        }
        let _ = self.take_member_view();

        let name = agent.name.clone().unwrap_or_else(|| agent.id.clone());
        self.member_open_generation = self.member_open_generation.wrapping_add(1);
        let open_generation = self.member_open_generation;
        let epoch = self.session_epoch;
        let mut pending = Vec::new();

        let mut seeded = Vec::new();
        if let Some(blocks) = self.agents.live_reasoning.remove(&agent.id) {
            for block in blocks {
                if block.text.is_empty() {
                    continue;
                }
                seeded.push((
                    block.order,
                    PendingEvent {
                        identity: block.seed_identity(),
                        kind: PendingKind::Reasoning { text: block.text },
                    },
                ));
            }
        }

        if let Some(blocks) = self.agents.live_text.remove(&agent.id) {
            for block in blocks {
                if block.text.is_empty() {
                    continue;
                }
                let identity = block.seed_identity();
                let kind = if block.completed {
                    PendingKind::TextCompleted { text: block.text }
                } else {
                    PendingKind::TextDelta { text: block.text }
                };
                seeded.push((block.order, PendingEvent { identity, kind }));
            }
        }
        seeded.sort_by_key(|(order, _)| *order);
        pending.extend(seeded.into_iter().map(|(_, event)| event));
        self.agents.live_order.remove(&agent.id);

        if let Some(failure) = self.agents.failures.get(&agent.id).cloned() {
            pending.push(PendingEvent {
                identity: None,
                kind: PendingKind::CachedFailure(failure),
            });
        }

        self.member = Some(MemberView {
            agent: agent.id.clone(),
            session: self.header.session_id.clone(),
            epoch,
            open_generation,
            name,
            model: agent.model.clone(),
            context_limit: normalize_context_limit(agent.context_limit),
            model_change_pending: false,
            status: Some(agent.status),
            elapsed_ms: agent.elapsed_ms,
            queued: agent.queued,
            working_since: agent.status.is_working().then(Instant::now),
            compacting: None,
            loading: true,
            transcript: Transcript::default(),
            tools: ToolRuns::default(),
            streams: Streams::default(),
            usage: UsageTotals::default(),
            counted_requests: HashSet::new(),
            pending_usage: Vec::new(),
            seen_post_ids: HashSet::new(),
            seen_deliveries: HashSet::new(),
            boundary: SnapshotBoundary::default(),
            seen_occurrences: HashSet::new(),
            covered_reasoning: HashMap::new(),
            covered_text: HashMap::new(),
            reasoning_entries: HashMap::new(),
            assistant_entries: HashMap::new(),
            call_entries: HashMap::new(),
            layout: TranscriptLayout::default(),
            pending,
        });
        self.sync_skill_target(Some(agent.id.clone()));
        if self.view_memory.contains_key(&target) {
            self.apply_view_memory(&target, false);
        } else {
            self.jump_to_latest();
        }
        self.set_status(format!("viewing {}", agent.drawer_label()));

        if let Some(commands) = commands {
            let _ = commands.send(TuiCommand::OpenMember {
                view: target,
                open_generation,
            });
        }
    }

    /// Replace the viewed member's context window from a roster snapshot.
    ///
    /// The window is tied to the snapshot's model revision: while an explicit
    /// model change is awaiting its snapshot, an older model's snapshot cannot
    /// restore the previous window.
    pub(super) fn apply_agent_snapshot(&mut self, agent: &crate::bridge::AgentView) {
        let Some(member) = self
            .member
            .as_mut()
            .filter(|member| member.agent == agent.id)
        else {
            return;
        };

        if member.model_change_pending && agent.model != member.model {
            return;
        }

        member.model = agent.model.clone();
        member.context_limit = normalize_context_limit(agent.context_limit);
        member.model_change_pending = false;
    }

    /// A member's model changed: drop the old model's context window from the
    /// view and roster until a snapshot with the new revision arrives.
    pub(super) fn member_model_changed(&mut self, agent: &str, model: &str) {
        if let Some(view) = self.agents.views.iter_mut().find(|view| view.id == agent)
            && view.model != model
        {
            view.model = model.to_owned();
            view.context_limit = None;
        }

        if let Some(member) = self.member.as_mut().filter(|member| member.agent == agent)
            && member.model != model
        {
            member.model = model.to_owned();
            member.context_limit = None;
            member.model_change_pending = true;
        }
    }

    /// Return to the previous valid destination, skipping removed agents and
    /// stale epoch entries without re-pushing while navigating back.
    pub fn back(&mut self, commands: &crate::bridge::TuiCommandSender) {
        if self.member.is_none() {
            return;
        }
        self.remember_current_view();
        let epoch = self.session_epoch;
        let current = self.view_key();

        loop {
            let Some(previous) = self.previous_views.pop() else {
                self.leave_member_for_root();

                return;
            };
            if previous.epoch != epoch {
                self.view_memory.remove(&previous);

                continue;
            }
            if previous == current {
                continue;
            }
            match previous.agent {
                None => {
                    self.leave_member_for_root();

                    return;
                }
                Some(agent) => {
                    let view = self
                        .agents
                        .views
                        .iter()
                        .find(|view| view.id == agent && !view.status.is_removed())
                        .cloned();
                    let Some(view) = view else {
                        self.forget_agent_view(&agent);

                        continue;
                    };
                    self.open_member_inner(&view, false, Some(commands));

                    return;
                }
            }
        }
    }

    pub(crate) fn leave_member_for_root(&mut self) {
        if self.take_member_view().is_some() {
            self.set_status("back to the session".to_owned());
        }
        self.sync_skill_target(None);
        self.restore_root_memory();
    }

    /// Return explicitly to the session transcript from any member depth.
    pub fn navigate_root(&mut self) {
        if self.member.is_none() {
            return;
        }
        self.remember_current_view();
        let current = self.view_key();
        if !self.view_is_removed(&current) {
            self.push_previous_view(current);
        }
        self.leave_member_for_root();
    }

    /// The driver rebuilt the member's conversation from its journal.
    pub(super) fn apply_member_history(
        &mut self,
        session_id: &str,
        agent: String,
        entries: Vec<HistoryEntry>,
        usage: Vec<UsageRecord>,
        context: MemberHistoryContext,
    ) {
        let mode = self.header.mode;
        let current_session = self.header.session_id.as_str();
        let same_session = session_id.is_empty()
            || (session_id == current_session
                && self
                    .member
                    .as_ref()
                    .is_some_and(|member| member.session == session_id));
        let valid = self.member.as_ref().is_some_and(|member| {
            member.agent == agent
                && same_session
                && (context.epoch == 0 || member.epoch == context.epoch)
                && (context.open_generation == 0
                    || member.open_generation == context.open_generation)
        });
        if !valid || (context.epoch != 0 && context.epoch != self.session_epoch) {
            return;
        }
        if let Some(reason) = context.root_reason {
            self.member_failure(agent.clone(), 0, reason, 0, false);
        }
        let Some(member) = self.member.as_mut() else {
            return;
        };

        let boundary = if context.boundary.entries.is_empty() && !entries.is_empty() {
            SnapshotBoundary::from_entries(context.boundary.records, &entries)
        } else {
            context.boundary
        };
        let mut history_failure = None;
        let mut marks = HistoryMarks::new();
        let include_message_marks = member
            .pending
            .iter()
            .any(|pending| matches!(pending.kind, PendingKind::Input(_)));
        let mut answered_calls_legacy = HashSet::new();

        member.transcript.clear_for_history();
        member.tools.clear();
        member.streams = Streams::default();
        member.boundary = boundary;
        member.seen_occurrences.clear();
        member.covered_reasoning.clear();
        member.covered_text.clear();
        member.reasoning_entries.clear();
        member.assistant_entries.clear();
        member.call_entries.clear();

        for mut entry in entries {
            if entry.role == HistoryRole::Error {
                history_failure = Some(entry.text);
                continue;
            }

            if entry.role == HistoryRole::Tool && entry.running {
                member.note_history_identity(&entry, None);
                let call_id = entry.call_id.unwrap_or_default();
                let tool = entry.tool.unwrap_or_else(|| "tool".to_owned());
                let arguments = entry.arguments.unwrap_or_default();
                let placement = member.tools.next_placement(member.transcript.entries.len());
                let scope = entry.identity.call;
                member.tools.start_restored(
                    scope.clone(),
                    call_id.clone(),
                    tool,
                    arguments,
                    placement,
                );
                member
                    .tools
                    .seed_nested_scoped(scope.as_ref(), &call_id, entry.nested_audit);
                continue;
            }

            marks.record(&entry, include_message_marks);
            if let Some(call_id) = &entry.call_id {
                answered_calls_legacy.insert(call_id.clone());
            }
            let first_index = member.transcript.entries.len();
            let scoped_tool = entry.role == HistoryRole::Tool && entry.identity.call.is_some();
            let placement =
                scoped_tool.then(|| member.tools.next_placement(member.transcript.entries.len()));
            let key = super::row_key_for_history_entry(&entry);
            let occurrence = entry.identity.occurrence;
            let role = entry.role;
            let text_len = entry.text.len();
            let call_scope = entry.identity.call.take();
            let mut converted = super::member_entries_from_history(vec![entry], mode, &member.name);
            if let Some(placement) = placement {
                for item in &mut converted {
                    match item {
                        Entry::Tool {
                            placement: slot, ..
                        } => *slot = placement,
                        Entry::Plan {
                            placement: slot, ..
                        } => *slot = placement,
                        _ => {}
                    }
                }
            }
            let created_index = (!converted.is_empty()).then_some(first_index);
            if let Some(scope) = call_scope
                && created_index.is_some()
            {
                member.call_entries.insert(scope, first_index);
            }
            let role_matches = match role {
                HistoryRole::Reasoning => {
                    matches!(converted.first(), Some(Entry::Reasoning { .. }))
                }
                HistoryRole::Assistant => matches!(converted.first(), Some(Entry::Assistant(_))),
                _ => true,
            };
            for (offset, item) in converted.into_iter().enumerate() {
                member
                    .transcript
                    .push_row(item, (offset == 0).then(|| key.clone()));
            }
            member.note_history_identity_at(
                occurrence,
                role,
                text_len,
                created_index.filter(|_| role_matches),
            );
        }

        let HistoryMarks {
            posts,
            deliveries,
            mut messages,
        } = marks;
        member.seen_post_ids = posts;
        member.seen_deliveries = deliveries;
        member.apply_history_usage(usage);

        let mut pending_provisional_failure = None;
        let mut pending_member_failure = None;
        let mut pending_cached_failure = None;
        for pending in std::mem::take(&mut member.pending) {
            if pending.identity.is_none()
                && pending
                    .call_id()
                    .is_some_and(|call_id| answered_calls_legacy.contains(call_id))
            {
                continue;
            }
            match pending.kind {
                PendingKind::Reasoning { text } => {
                    member.apply_reasoning_fragment(pending.identity.as_ref(), &text);
                }
                PendingKind::TextDelta { text } => {
                    member.apply_text_fragment(pending.identity.as_ref(), &text);
                }
                PendingKind::TextCompleted { text } => {
                    member.complete_text_identified(pending.identity.as_ref(), &text);
                }
                PendingKind::TurnFinished => member.finish_turn_identified(),
                PendingKind::Error { message } => {
                    if history_failure.is_none() && pending_member_failure.is_none() {
                        pending_provisional_failure = Some(message);
                    }
                }
                PendingKind::MemberFailure(record) => {
                    pending_member_failure = Some(record.message);
                    pending_provisional_failure = None;
                }
                PendingKind::CachedFailure(record) => {
                    pending_cached_failure = Some(record.message);
                }
                PendingKind::CompactionStarted {
                    estimated_tokens,
                    context_limit,
                } => member.apply_compaction_started(estimated_tokens, context_limit),
                PendingKind::CompactionFinished {
                    checkpoint,
                    covered_messages,
                    summary,
                    estimated_tokens,
                } => member.apply_compaction_finished(
                    checkpoint,
                    covered_messages,
                    summary,
                    estimated_tokens,
                ),
                PendingKind::CompactionFailed { message } => {
                    member.apply_compaction_failed(message)
                }
                PendingKind::Started {
                    call_id,
                    tool,
                    arguments,
                } => {
                    member.start_call_identified(
                        pending.identity.as_ref(),
                        call_id,
                        tool,
                        arguments,
                    );
                }
                PendingKind::Progress {
                    call_id,
                    chunk,
                    truncated,
                } => member.apply_progress(pending.identity.as_ref(), &call_id, &chunk, truncated),
                PendingKind::Result(call) => {
                    member.complete_call_scoped(pending.identity.as_ref(), call);
                }
                PendingKind::Nested(event) => {
                    let _ = member.apply_nested_identified(&event, pending.identity.as_ref());
                }
                PendingKind::Input(input) => {
                    member.apply_input(pending.identity.as_ref(), input, mode, &mut messages);
                }
            }
        }

        let failure_message = pending_member_failure
            .or(history_failure)
            .or(pending_provisional_failure)
            .or(pending_cached_failure);
        if let Some(message) = failure_message {
            member.record_failure(&message);
        }

        member.touch();
        member.loading = false;
        let pending_restore = member.transcript.has_pending_anchor();
        if pending_restore {
            member.transcript.mark_restore_ready();
        }
        if !pending_restore {
            self.jump_to_latest();
        }
    }

    pub fn close_member(&mut self) {
        self.remember_current_view();
        self.previous_views.clear();
        if self.take_member_view().is_some() {
            self.set_status("back to the session".to_owned());
        }
        self.sync_skill_target(None);
        self.restore_root_memory();
    }

    fn take_member_view(&mut self) -> Option<MemberView> {
        let member = self.member.take()?;
        let mut reasoning_blocks = Vec::<LiveBlock>::new();
        let mut text_blocks = Vec::<LiveBlock>::new();
        let mut order = *self.agents.live_order.get(&member.agent).unwrap_or(&0);

        if !member.streams.reasoning.is_empty() {
            order += 1;
            let bytes = member
                .streams
                .reasoning_bytes
                .max(member.streams.reasoning.len() as u64);
            fold_live_block(
                &mut reasoning_blocks,
                member.streams.reasoning_occurrence,
                Some((0, bytes)),
                &member.streams.reasoning,
                false,
                order,
            );
        }
        if !member.streams.text.is_empty() {
            order += 1;
            let bytes = member
                .streams
                .text_bytes
                .max(member.streams.text.len() as u64);
            fold_live_block(
                &mut text_blocks,
                member.streams.text_occurrence,
                Some((0, bytes)),
                &member.streams.text,
                false,
                order,
            );
        }

        if member.loading {
            for pending in &member.pending {
                let occurrence = pending
                    .identity
                    .as_ref()
                    .and_then(|identity| identity.occurrence);
                let span = pending
                    .identity
                    .as_ref()
                    .and_then(|identity| identity.byte_span);
                match &pending.kind {
                    PendingKind::Reasoning { text } => {
                        order += 1;
                        fold_live_block(
                            &mut reasoning_blocks,
                            occurrence,
                            span,
                            text,
                            false,
                            order,
                        );
                    }
                    PendingKind::TextDelta { text } => {
                        order += 1;
                        fold_live_block(&mut text_blocks, occurrence, span, text, false, order);
                    }
                    PendingKind::TextCompleted { text } => {
                        order += 1;
                        fold_live_block(&mut text_blocks, occurrence, span, text, true, order);
                    }
                    _ => {}
                }
            }
        }

        if order > 0 {
            self.agents.live_order.insert(member.agent.clone(), order);
        }
        if !reasoning_blocks.is_empty() {
            self.agents
                .live_reasoning
                .insert(member.agent.clone(), reasoning_blocks);
        }
        if !text_blocks.is_empty() {
            self.agents
                .live_text
                .insert(member.agent.clone(), text_blocks);
        }

        Some(member)
    }

    pub(crate) fn cache_member_event(&mut self, agent: &str, event: &AgentEvent) {
        self.cache_member_event_identified(agent, event, None);
    }

    pub(crate) fn cache_member_event_identified(
        &mut self,
        agent: &str,
        event: &AgentEvent,
        identity: Option<EventIdentity>,
    ) {
        if let AgentEvent::UserMessage {
            skill: Some(invocation),
            ..
        } = event
        {
            let view = ViewKey::member(self.session_epoch, agent);
            self.acknowledge_skill_delivery_for(&view, invocation);
        }
        let occurrence = identity.as_ref().and_then(|identity| identity.occurrence);
        let span = identity.as_ref().and_then(|identity| identity.byte_span);
        match event {
            AgentEvent::ReasoningDelta { text } => {
                let order = bump_live_order(&mut self.agents.live_order, agent);
                let blocks = match self.agents.live_reasoning.get_mut(agent) {
                    Some(blocks) => blocks,
                    None => self
                        .agents
                        .live_reasoning
                        .entry(agent.to_owned())
                        .or_default(),
                };
                fold_live_block(blocks, occurrence, span, text, false, order);
            }
            AgentEvent::TextDelta { text } => {
                let order = bump_live_order(&mut self.agents.live_order, agent);
                let blocks = match self.agents.live_text.get_mut(agent) {
                    Some(blocks) => blocks,
                    None => self.agents.live_text.entry(agent.to_owned()).or_default(),
                };
                fold_live_block(blocks, occurrence, span, text, false, order);
            }
            AgentEvent::TextCompleted { .. }
            | AgentEvent::ToolCallStarted { .. }
            | AgentEvent::ToolResult { .. }
            | AgentEvent::TurnFinished { .. }
            | AgentEvent::Error { .. }
            | AgentEvent::UserMessage { .. } => {
                self.agents.live_reasoning.remove(agent);
                self.agents.live_text.remove(agent);
            }
            AgentEvent::MemberFailure { .. } => {}
            _ => {}
        }
    }

    pub(super) fn member_status(&mut self, agent: &str, status: ChildStatus, queued: bool) {
        if let Some(member) = self.member.as_mut().filter(|member| member.agent == agent) {
            member.status = Some(status);
            member.queued = queued;
            member.working_since = match status.is_working() {
                true => member
                    .working_since
                    .or_else(|| Some(std::time::Instant::now())),
                false => None,
            };
        }
    }

    pub(super) fn member_failure(
        &mut self,
        agent: String,
        turn: u64,
        message: String,
        position: u64,
        launch: bool,
    ) {
        let record = MemberFailureRecord {
            agent: agent.clone(),
            turn,
            message: message.clone(),
            position,
            launch,
        };

        self.agents.failures.insert(agent.clone(), record.clone());

        if self.agents.reported_failures.get(&agent).copied() != Some((turn, launch)) {
            self.agents
                .reported_failures
                .insert(agent.clone(), (turn, launch));
            let label = self.agent_label(&agent);
            let reason = super::short_failure_reason(&message);

            self.transcript.push_row(
                Entry::MemberFailure {
                    agent: label,
                    message: reason,
                },
                None,
            );
        }

        if let Some(member) = self.member.as_mut().filter(|member| member.agent == agent) {
            if member.loading {
                member.pending.push(PendingEvent {
                    identity: None,
                    kind: PendingKind::MemberFailure(record),
                });
            } else {
                member.record_failure(&message);
            }
        }
    }

    pub(super) fn member_event_identified(
        &mut self,
        agent: &str,
        event: &AgentEvent,
        identity: Option<EventIdentity>,
    ) {
        if let AgentEvent::UserMessage {
            skill: Some(invocation),
            ..
        } = event
        {
            let view = ViewKey::member(self.session_epoch, agent);
            self.acknowledge_skill_delivery_for(&view, invocation);
        }
        let mode = self.header.mode;

        let Some(member) = self.member.as_mut().filter(|member| member.agent == agent) else {
            return;
        };

        if member.loading
            && let Some(pending) = PendingEvent::of(event, identity.clone())
        {
            member.pending.push(pending);
            if !matches!(
                event,
                AgentEvent::CompactionStarted { .. }
                    | AgentEvent::CompactionFinished { .. }
                    | AgentEvent::CompactionFailed { .. }
            ) {
                return;
            }
        }

        if member.apply_nested_identified(event, identity.as_ref()) {
            return;
        }

        let mut status_update = None;
        match event {
            AgentEvent::ReasoningDelta { text } => {
                member.apply_reasoning_fragment(identity.as_ref(), text);
            }
            AgentEvent::TextDelta { text } => {
                member.apply_text_fragment(identity.as_ref(), text);
            }
            AgentEvent::TextCompleted { text } => {
                member.complete_text_identified(identity.as_ref(), text);
            }
            AgentEvent::ToolCallStarted {
                call_id,
                tool,
                arguments,
                ..
            } => member.start_call_identified(
                identity.as_ref(),
                call_id.clone(),
                tool.clone(),
                arguments.clone(),
            ),
            AgentEvent::ToolProgress {
                call_id,
                chunk,
                truncated,
            } => member.apply_progress(identity.as_ref(), call_id, chunk, *truncated),
            AgentEvent::ToolResult {
                call_id,
                tool,
                status,
                content,
                truncated,
                images,
                facts,
                ..
            } => member.complete_call_scoped(
                identity.as_ref(),
                MemberCall {
                    call_id: call_id.clone(),
                    tool: tool.clone(),
                    status: *status,
                    content: content.clone(),
                    truncated: *truncated,
                    images: images.clone(),
                    facts: facts.clone(),
                },
            ),
            AgentEvent::UserMessage {
                text,
                source,
                delivery_id,
                skill,
                skill_truncated,
                ..
            } => {
                member.apply_input(
                    identity.as_ref(),
                    MemberInput {
                        text: text.clone(),
                        source: *source,
                        delivery_id: delivery_id.clone(),
                        skill: skill
                            .clone()
                            .map(|invocation| (invocation, *skill_truncated)),
                    },
                    mode,
                    &mut HashMap::new(),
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
            AgentEvent::Warning { message } => {
                member.push(Entry::Warning(message.clone()), None);
                status_update = Some("warning".to_owned());
            }
            AgentEvent::CompactionFailed { message } => {
                member.apply_compaction_failed(message.clone());
                status_update = Some("warning".to_owned());
            }
            AgentEvent::Error { message } => {
                member.compacting = None;
                member.record_failure(message);
                status_update = Some("error".to_owned());
            }
            AgentEvent::MemberFailure { message, .. } => {
                member.compacting = None;
                member.record_failure(message);
            }
            AgentEvent::TurnFinished { .. } => {
                member.compacting = None;
                member.finish_turn_identified();
            }
            AgentEvent::CompactionStarted {
                estimated_tokens,
                context_limit,
            } => {
                member.apply_compaction_started(*estimated_tokens, *context_limit);
                status_update = Some(format!(
                    "compacting context ({}/{} tokens)",
                    crate::ui::format_tokens(Some(*estimated_tokens)),
                    crate::ui::format_tokens(Some(*context_limit))
                ));
            }
            AgentEvent::CompactionFinished {
                checkpoint,
                covered_messages,
                summary,
                estimated_tokens,
                ..
            } => {
                member.apply_compaction_finished(
                    checkpoint.clone(),
                    *covered_messages,
                    summary.clone(),
                    *estimated_tokens,
                );
                status_update = Some("context compacted".to_owned());
            }
            _ => {}
        }

        if let Some(status) = status_update {
            self.set_status(status);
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

    use crate::bridge::{AgentView, UiControl, UiEvent};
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
            context_limit: None,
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

    /// A tool row the view replay produced: a call the member is still inside.
    fn unanswered(call_id: &str) -> HistoryEntry {
        HistoryEntry {
            compaction: None,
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
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
        }
    }

    /// A tool row the view replay produced: a call the journal already answered.
    fn answered(call_id: &str, content: &str) -> HistoryEntry {
        HistoryEntry {
            compaction: None,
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
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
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
                facts: None,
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
            context: Default::default(),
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
                facts: None,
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
            ..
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
                facts: None,
            },
        ));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![HistoryEntry {
                compaction: None,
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
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
            }],

            usage: Vec::new(),
            context: Default::default(),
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
                call_id: Some("call-1".to_owned()),
            }
        );
    }

    #[test]
    fn opening_a_member_shows_a_destination_and_leaves_the_draft_alone() {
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
            "@verifier "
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
            context: Default::default(),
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
            skill: None,
            skill_truncated: false,
        };

        let mut history_view = state();
        history_view.open_member(&member("a2", Some("lexer"), ChildStatus::Working));
        history_view.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![history(HistoryRole::Info, NOTICE)],

            usage: Vec::new(),
            context: Default::default(),
        });

        let mut live_view = state();
        live_view.open_member(&member("a2", Some("lexer"), ChildStatus::Working));
        live_view.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),

            usage: Vec::new(),
            context: Default::default(),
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
                        call_id: None,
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

            assert_eq!(card.0, "Swarm · board", "{label}");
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
            context: Default::default(),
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
            context: Default::default(),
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
            state.member.as_ref().expect("a member view").destination(),
            "Subagent ",
            "a member without a name keeps its id private"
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
            context: Default::default(),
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
            context: Default::default(),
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
            context: Default::default(),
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
            context: Default::default(),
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
            context: Default::default(),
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

    // Reproduces the literal `" "` reasoning body seen in
    // no-thoughts-head-empty.png. The raw provider stream behind that
    // screenshot is unavailable, so this proves dx preserves the text when it
    // arrives rather than claiming an end-to-end reproduction.
    #[test]
    fn member_reasoning_trace_preserves_provider_text() {
        let quoted_space = "\" \"";
        let split_text = "first h\u{00e9}llo\u{2192} w\u{00f6}rld\nsecond";
        let mut state = state();
        state.open_member(&member("a2", None, ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),
            usage: Vec::new(),
            context: Default::default(),
        });

        for chunk in ["\"", " ", "\"", "", ""] {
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
                text: "first answer".to_owned(),
            },
        ));

        for chunk in [
            "first ",
            "h\u{00e9}llo\u{2192}",
            " w\u{00f6}rld\nsecond",
            "",
        ] {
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
                text: "second answer".to_owned(),
            },
        ));

        for chunk in [quoted_space, ""] {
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
                text: "third answer".to_owned(),
            },
        ));

        {
            let member = state.member.as_ref().expect("a member view");
            assert!(
                matches!(
                    member.transcript.entries.as_slice(),
                    [
                        Entry::Reasoning { text: first, duration: Some(_) },
                        Entry::Assistant(first_answer),
                        Entry::Reasoning { text: split, duration: Some(_) },
                        Entry::Assistant(second_answer),
                        Entry::Reasoning { text: repeated, duration: Some(_) },
                        Entry::Assistant(third_answer),
                    ] if first == quoted_space
                        && repeated == quoted_space
                        && split == split_text
                        && first_answer == "first answer"
                        && second_answer == "second answer"
                        && third_answer == "third answer"
                ),
                "live member reasoning changed provider text: {:?}",
                member.transcript.entries
            );
        }

        state.close_member();
        state.open_member(&member("a2", None, ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![
                history(HistoryRole::Reasoning, quoted_space),
                history(HistoryRole::Assistant, "first answer"),
                history(HistoryRole::Reasoning, split_text),
                history(HistoryRole::Assistant, "second answer"),
                history(HistoryRole::Reasoning, quoted_space),
                history(HistoryRole::Assistant, "third answer"),
            ],
            usage: Vec::new(),
            context: Default::default(),
        });

        {
            let member = state.member.as_ref().expect("a reopened member view");
            assert!(
                matches!(
                    member.transcript.entries.as_slice(),
                    [
                        Entry::Reasoning { text: first, duration: None },
                        Entry::Assistant(first_answer),
                        Entry::Reasoning { text: split, duration: None },
                        Entry::Assistant(second_answer),
                        Entry::Reasoning { text: repeated, duration: None },
                        Entry::Assistant(third_answer),
                    ] if first == quoted_space
                        && repeated == quoted_space
                        && split == split_text
                        && first_answer == "first answer"
                        && second_answer == "second answer"
                        && third_answer == "third answer"
                ),
                "replayed member reasoning changed provider text: {:?}",
                member.transcript.entries
            );
        }

        state.reasoning.show_reasoning = true;
        let mut layout = crate::transcript::TranscriptLayout::default();
        layout.sync_member(&mut state, 80);
        let rendered = layout
            .visible_lines(0, layout.total_lines())
            .into_iter()
            .map(|(line, _)| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");

        assert_eq!(rendered.matches("Thought").count(), 3, "{rendered}");
        assert_eq!(
            rendered.matches(quoted_space).count(),
            2,
            "both equal literal thoughts must display: {rendered}"
        );
        assert!(rendered.contains("h\u{00e9}llo\u{2192}"), "{rendered}");
        assert!(rendered.contains("first answer"), "{rendered}");
    }

    #[test]
    fn member_reasoning_trace_ignores_empty_deltas() {
        let mut state = state();
        state.open_member(&member("a2", None, ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),
            usage: Vec::new(),
            context: Default::default(),
        });

        for chunk in ["", "", ""] {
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

        let member = state.member.as_ref().expect("a member view");
        assert!(
            matches!(
                member.transcript.entries.as_slice(),
                [Entry::Assistant(answer)] if answer == "answer"
            ),
            "empty reasoning deltas fabricated a Thought: {:?}",
            member.transcript.entries
        );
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
            context: Default::default(),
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
            context: Default::default(),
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
            context: Default::default(),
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
            context: Default::default(),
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
            context: Default::default(),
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
            context: Default::default(),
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
            context: Default::default(),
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
        state.push_info("swarm · live");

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
            state.transcript.scroll, 7,
            "a background line moved a scrolled-up root transcript"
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
            context: Default::default(),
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
            context: Default::default(),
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
            context: Default::default(),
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
            context: Default::default(),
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
            context: Default::default(),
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
    fn member_compaction_shows_the_compacting_loader_and_updates_the_transcript() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Sleeping));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),
            usage: Vec::new(),
            context: Default::default(),
        });
        state
            .member
            .as_mut()
            .expect("member view")
            .usage
            .context_used = Some(900);

        state.apply_event(nested(
            "a2",
            AgentEvent::CompactionStarted {
                estimated_tokens: 64_000,
                context_limit: 128_000,
            },
        ));

        assert!(
            state
                .member
                .as_ref()
                .expect("member view")
                .compacting
                .is_some()
        );
        assert!(state.spinner_anchor().is_some());
        assert!(
            state.status.contains("compacting context"),
            "{}",
            state.status
        );
        let theme = state.theme;
        let session_id = state.header.session_id.clone();
        let busy = state
            .member
            .as_mut()
            .expect("member view")
            .view(theme, false, &session_id, 0)
            .busy
            .expect("member compaction busy line");
        assert!(busy.compacting);

        state.apply_event(nested(
            "a2",
            AgentEvent::CompactionFinished {
                checkpoint: None,
                covered_messages: 4,
                summary_chars: 12,
                summary: "kept context".to_owned(),
                estimated_tokens: 42,
            },
        ));

        let member = state.member.as_ref().expect("member view");
        assert!(member.compacting.is_none());
        assert!(member.transcript.entries.iter().any(|entry| matches!(
            entry,
            Entry::Compaction { covered_messages: 4, summary, .. } if summary == "kept context"
        )));
        assert_eq!(member.usage.context_used, Some(42));
        assert_eq!(state.status, "context compacted");
        assert!(
            state
                .member
                .as_mut()
                .expect("member view")
                .view(theme, false, &session_id, 0)
                .busy
                .is_none()
        );
    }

    #[test]
    fn member_automatic_compaction_shows_the_loader_during_a_working_turn() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),
            usage: Vec::new(),
            context: Default::default(),
        });

        state.apply_event(nested(
            "a2",
            AgentEvent::CompactionStarted {
                estimated_tokens: 50_000,
                context_limit: 128_000,
            },
        ));

        let theme = state.theme;
        let session_id = state.header.session_id.clone();
        let member = state.member.as_mut().expect("member view");
        assert_eq!(member.status, Some(ChildStatus::Working));
        assert!(member.compacting.is_some());
        assert!(
            member
                .view(theme, false, &session_id, 0)
                .busy
                .expect("automatic member compaction loader")
                .compacting
        );

        state.apply_event(nested(
            "a2",
            AgentEvent::CompactionFinished {
                checkpoint: None,
                covered_messages: 8,
                summary_chars: 12,
                summary: "kept context".to_owned(),
                estimated_tokens: 42,
            },
        ));

        let member = state.member.as_mut().expect("member view");
        assert!(member.compacting.is_none());
        assert!(member.view(theme, false, &session_id, 0).busy.is_none());
        assert_eq!(member.status, Some(ChildStatus::Working));
    }

    #[test]
    fn member_compaction_loader_clears_on_failure_cancel_and_reset() {
        let clears = [
            nested(
                "a2",
                AgentEvent::CompactionFailed {
                    message: "context summary failed".to_owned(),
                },
            ),
            AgentEvent::CompactionFailed {
                message: "member compaction failed".to_owned(),
            },
            nested(
                "a2",
                AgentEvent::TurnFinished {
                    turn: 1,
                    reason: dx_core::TurnFinishReason::Cancelled,
                },
            ),
        ];

        for clear in clears {
            let mut state = state();
            state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
            state.apply_event(UiControl::MemberHistory {
                agent: "a2".to_owned(),
                session_id: "session-1".to_owned(),
                entries: Vec::new(),
                usage: Vec::new(),
                context: Default::default(),
            });
            state.apply_event(nested(
                "a2",
                AgentEvent::CompactionStarted {
                    estimated_tokens: 64_000,
                    context_limit: 128_000,
                },
            ));
            assert!(
                state
                    .member
                    .as_ref()
                    .expect("member view")
                    .compacting
                    .is_some()
            );
            state.apply_event(clear.clone());
            assert!(
                state
                    .member
                    .as_ref()
                    .expect("member view")
                    .compacting
                    .is_none(),
                "the loader stayed through {clear:?}"
            );
        }

        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),
            usage: Vec::new(),
            context: Default::default(),
        });
        state.apply_event(nested(
            "a2",
            AgentEvent::CompactionStarted {
                estimated_tokens: 64_000,
                context_limit: 128_000,
            },
        ));
        state.apply_event(nested(
            "a2",
            AgentEvent::Warning {
                message: "unrelated member warning".to_owned(),
            },
        ));
        assert!(
            state
                .member
                .as_ref()
                .expect("member view")
                .compacting
                .is_some(),
            "an unrelated warning cleared the member loader"
        );
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });
        assert!(state.member.is_none(), "the old member view survived reset");
    }

    #[test]
    fn a_member_state_change_updates_the_view_state() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));

        state.apply_event(AgentEvent::MemberState {
            agent: "a2".to_owned(),
            name: Some("verifier".to_owned()),
            status: ChildStatus::Sleeping,
            queued: true,
        });

        let member = state.member.as_ref().expect("a member view");
        assert_eq!(member.status, Some(ChildStatus::Sleeping));
        assert!(member.queued);
        assert_eq!(member.destination(), "@verifier ");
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
                skill: None,
                skill_truncated: false,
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
                skill: None,
                skill_truncated: false,
            },
        )
    }

    fn delivered_history(text: &str, delivery_id: &str) -> HistoryEntry {
        HistoryEntry {
            compaction: None,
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
            context: Default::default(),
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
            context: Default::default(),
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
    #[test]
    fn tui_member_failure_delivery_shows_once() {
        let mut state = state();

        state.apply_event(AgentEvent::AgentSpawned {
            agent: "a2".to_owned(),
            role: "worker".to_owned(),
            isolation: "shared".to_owned(),
            worktree: None,
        });
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![history(HistoryRole::User, "check the parser")],
            usage: Vec::new(),
            context: Default::default(),
        });

        // The nested error is provisional; the terminal failure record for the
        // same turn replaces it in place instead of drawing a second row.
        state.apply_event(nested(
            "a2",
            AgentEvent::Error {
                message: "provider failed".to_owned(),
            },
        ));
        state.apply_event(AgentEvent::MemberFailure {
            agent: "a2".to_owned(),
            turn: 1,
            message: "provider request timed out while waiting for the model response".to_owned(),
            position: 3,
            launch: false,
        });
        state.apply_event(AgentEvent::AgentFinished {
            agent: "a2".to_owned(),
            role: "worker".to_owned(),
            status: ChildStatus::Failed,
            summary: "provider failed".to_owned(),
            steps: 1,
            worktree: None,
            branch: None,
            elapsed_ms: 50,
        });
        state.apply_event(AgentEvent::MemberState {
            agent: "a2".to_owned(),
            name: Some("verifier".to_owned()),
            status: ChildStatus::Failed,
            queued: false,
        });

        let view = state.member.as_ref().expect("a member view");
        let member_failures: Vec<_> = view
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::MemberFailure { agent, message } => Some((agent.clone(), message.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            member_failures,
            vec![(
                "verifier".to_owned(),
                "provider request timed out while waiting for the model response".to_owned()
            )],
            "the member transcript did not show the full safe diagnostic once: {:?}",
            view.transcript.entries
        );

        let root_failures: Vec<_> = state
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::MemberFailure { agent, message } => Some((agent.clone(), message.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            root_failures,
            vec![(
                "worker".to_owned(),
                "provider request timed out while waiting for the model response".to_owned()
            )],
            "root did not show one short safe reason: {:?}",
            state.transcript.entries
        );

        // Closing and reopening the member re-reads the journal's error row;
        // the cached/live failure is not appended a second time.
        state.close_member();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Failed));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![
                history(HistoryRole::User, "check the parser"),
                history(
                    HistoryRole::Error,
                    "provider request timed out while waiting for the model response",
                ),
            ],
            usage: Vec::new(),
            context: Default::default(),
        });

        let view = state.member.as_ref().expect("a member view");
        assert_eq!(
            view.transcript
                .entries
                .iter()
                .filter(|entry| matches!(entry, Entry::MemberFailure { .. }))
                .count(),
            1,
            "reopening duplicated the member failure: {:?}",
            view.transcript.entries
        );
        assert!(
            matches!(
                view.transcript.entries.last(),
                Some(Entry::MemberFailure { agent, message })
                    if agent == "verifier"
                        && message.contains("provider request timed out")
            ),
            "{:?}",
            view.transcript.entries
        );
        assert_eq!(
            state
                .transcript
                .entries
                .iter()
                .filter(|entry| matches!(entry, Entry::MemberFailure { .. }))
                .count(),
            1,
            "the root failure was duplicated: {:?}",
            state.transcript.entries
        );

        // A failure whose message mentions cancellation is retained.
        state.close_member();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Failed));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![history(HistoryRole::Error, "request cancelled upstream")],
            usage: Vec::new(),
            context: Default::default(),
        });
        assert!(
            matches!(
                state.member.as_ref().expect("view").transcript.entries.as_slice(),
                [Entry::MemberFailure { message, .. }] if message == "request cancelled upstream"
            ),
            "a genuine failure mentioning cancellation disappeared: {:?}",
            state.member.as_ref().expect("view").transcript.entries
        );
    }

    #[test]
    fn member_cancel_wait_keeps_partial_work_and_cancelled_reason() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),
            usage: Vec::new(),
            context: Default::default(),
        });

        state.apply_event(nested(
            "a2",
            AgentEvent::TextDelta {
                text: "partial answer".to_owned(),
            },
        ));
        state.apply_event(nested(
            "a2",
            AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": "cargo test" }),
            },
        ));
        state.apply_event(nested(
            "a2",
            AgentEvent::ToolProgress {
                call_id: "call-1".to_owned(),
                chunk: "partial output".to_owned(),
                truncated: false,
            },
        ));
        state.apply_event(nested(
            "a2",
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Indeterminate,
                content: "cancelled while running; the outcome is unknown and the call will not be replayed"
                    .to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),

    facts: None,
},
        ));
        state.apply_event(nested(
            "a2",
            AgentEvent::TurnFinished {
                turn: 1,
                reason: dx_core::TurnFinishReason::Cancelled,
            },
        ));
        state.apply_event(AgentEvent::MemberState {
            agent: "a2".to_owned(),
            name: Some("verifier".to_owned()),
            status: ChildStatus::Paused,
            queued: false,
        });

        let view = state.member.as_ref().expect("a member view");
        assert!(
            view.transcript.entries.iter().any(|entry| matches!(
                entry,
                Entry::Assistant(text) if text == "partial answer"
            )),
            "the partial answer was lost: {:?}",
            view.transcript.entries
        );
        assert!(
            view.transcript.entries.iter().any(|entry| matches!(
                entry,
                Entry::Tool { status, content, .. }
                    if status == "indeterminate" && content.contains("will not be replayed")
            )),
            "the interrupted tool outcome was hidden: {:?}",
            view.transcript.entries
        );
        assert!(
            !view.transcript.entries.iter().any(|entry| matches!(
                entry,
                Entry::Error(_) | Entry::MemberFailure { .. } | Entry::Info(_)
            )),
            "user interruption added a warning or failure row: {:?}",
            view.transcript.entries
        );
        assert!(
            !state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Error(_) | Entry::MemberFailure { .. })),
            "cancellation reached root as an error: {:?}",
            state.transcript.entries
        );

        // A genuine error mentioning cancellation is never hidden.
        state.apply_event(AgentEvent::Error {
            message: "request cancelled upstream".to_owned(),
        });
        assert!(
            matches!(
                state.transcript.entries.last(),
                Some(Entry::Error(message)) if message == "request cancelled upstream"
            ),
            "a genuine cancellation-like error disappeared: {:?}",
            state.transcript.entries
        );
        state.apply_event(nested(
            "a2",
            AgentEvent::Error {
                message: "provider cancelled the stream".to_owned(),
            },
        ));
        assert!(
            matches!(
                state.member.as_ref().expect("view").transcript.entries.last(),
                Some(Entry::MemberFailure { message, .. })
                    if message == "provider cancelled the stream"
            ),
            "a genuine member error mentioning cancellation disappeared: {:?}",
            state.member.as_ref().expect("view").transcript.entries
        );
    }
    #[test]
    fn member_failure_merge_respects_bounds() {
        // Closed-member failure: root records it immediately; opening and
        // reopening merges the cached failure with the journal snapshot once.
        let mut state1 = state();
        state1.apply_event(AgentEvent::AgentSpawned {
            agent: "a2".to_owned(),
            role: "worker".to_owned(),
            isolation: "shared".to_owned(),
            worktree: None,
        });
        state1.apply_event(AgentEvent::MemberFailure {
            agent: "a2".to_owned(),
            turn: 1,
            message: "provider request timed out".to_owned(),
            position: 1,
            launch: false,
        });
        assert!(state1.member.is_none());
        assert_eq!(
            state1
                .transcript
                .entries
                .iter()
                .filter(|entry| matches!(entry, Entry::MemberFailure { .. }))
                .count(),
            1
        );

        state1.open_member(&member("a2", Some("verifier"), ChildStatus::Failed));
        state1.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![
                history(HistoryRole::User, "check"),
                HistoryEntry::member_failure("provider request timed out"),
            ],
            usage: Vec::new(),
            context: Default::default(),
        });
        let view = state1.member.as_ref().expect("view");
        assert_eq!(
            view.transcript.entries.len(),
            2,
            "{:?}",
            view.transcript.entries
        );
        assert!(
            matches!(
                view.transcript.entries.last(),
                Some(Entry::MemberFailure { message, .. }) if message == "provider request timed out"
            ),
            "{:?}",
            view.transcript.entries
        );
        state1.close_member();
        state1.open_member(&member("a2", Some("verifier"), ChildStatus::Failed));
        state1.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![HistoryEntry::member_failure("provider request timed out")],
            usage: Vec::new(),
            context: Default::default(),
        });
        assert_eq!(
            state1
                .member
                .as_ref()
                .expect("view")
                .transcript
                .entries
                .iter()
                .filter(|entry| matches!(entry, Entry::MemberFailure { .. }))
                .count(),
            1,
            "reopen duplicated the failure"
        );
        assert_eq!(
            state1
                .transcript
                .entries
                .iter()
                .filter(|entry| matches!(entry, Entry::MemberFailure { .. }))
                .count(),
            1,
            "root failure was duplicated"
        );

        // Pending text stays before the authoritative tail failure; a
        // provisional nested error cannot leak raw text.
        let mut state2 = state();
        state2.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        state2.apply_event(nested(
            "a2",
            AgentEvent::TextDelta {
                text: "partial answer".to_owned(),
            },
        ));
        state2.apply_event(nested(
            "a2",
            AgentEvent::Error {
                message: "RAW_BODY_SENTINEL".to_owned(),
            },
        ));
        state2.apply_event(AgentEvent::MemberFailure {
            agent: "a2".to_owned(),
            turn: 1,
            message: "provider request failed".to_owned(),
            position: 2,
            launch: false,
        });
        state2.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![history(HistoryRole::User, "work")],
            usage: Vec::new(),
            context: Default::default(),
        });
        let entries = &state2.member.as_ref().expect("view").transcript.entries;
        assert!(
            matches!(
                entries.as_slice(),
                [
                    Entry::User(_, _),
                    Entry::Assistant(text),
                    Entry::MemberFailure { message, .. }
                ] if text == "partial answer" && message == "provider request failed"
            ),
            "{entries:?}"
        );
        assert!(
            !format!("{entries:?}").contains("RAW_BODY_SENTINEL"),
            "raw provisional error leaked into the transcript: {entries:?}"
        );

        // Pending provisional Error is skipped when history already carries a
        // terminal failure; pending MemberFailure replaces that message.
        let mut state3 = state();
        state3.open_member(&member("a2", Some("verifier"), ChildStatus::Failed));
        state3.apply_event(nested(
            "a2",
            AgentEvent::Error {
                message: "provisional only".to_owned(),
            },
        ));
        state3.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![HistoryEntry::member_failure("journal authoritative")],
            usage: Vec::new(),
            context: Default::default(),
        });
        assert!(
            matches!(
                state3.member.as_ref().expect("view").transcript.entries.as_slice(),
                [Entry::MemberFailure { message, .. }] if message == "journal authoritative"
            ),
            "provisional pending error overrode history: {:?}",
            state3.member.as_ref().expect("view").transcript.entries
        );

        let mut state4 = state();
        state4.open_member(&member("a2", Some("verifier"), ChildStatus::Failed));
        state4.apply_event(AgentEvent::MemberFailure {
            agent: "a2".to_owned(),
            turn: 1,
            message: "live authoritative".to_owned(),
            position: 2,
            launch: false,
        });
        state4.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![HistoryEntry::member_failure("journal older")],
            usage: Vec::new(),
            context: Default::default(),
        });
        assert!(
            matches!(
                state4.member.as_ref().expect("view").transcript.entries.as_slice(),
                [Entry::MemberFailure { message, .. }] if message == "live authoritative"
            ),
            "pending MemberFailure did not replace history: {:?}",
            state4.member.as_ref().expect("view").transcript.entries
        );

        // A non-selected agent's failure binds to that agent at root and does
        // not touch the selected member view; root short reason is bounded.
        let mut state5 = state();
        state5.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        state5.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),
            usage: Vec::new(),
            context: Default::default(),
        });
        let long = format!("{}END", "x".repeat(300));
        state5.apply_event(AgentEvent::MemberFailure {
            agent: "a3".to_owned(),
            turn: 1,
            message: long.clone(),
            position: 4,
            launch: false,
        });
        let root_failure = state5
            .transcript
            .entries
            .iter()
            .find_map(|entry| match entry {
                Entry::MemberFailure { agent, message } => Some((agent.clone(), message.clone())),
                _ => None,
            })
            .expect("root reason");
        assert_eq!(root_failure.0, "Subagent");
        assert_eq!(root_failure.1.chars().count(), 160);
        assert!(root_failure.1.ends_with('…'));
        assert!(
            state5
                .member
                .as_ref()
                .expect("view")
                .transcript
                .entries
                .is_empty(),
            "another agent's failure landed in the selected view"
        );
        assert!(matches!(
            state5
                .member
                .as_ref()
                .expect("view")
                .transcript
                .entries
                .as_slice(),
            []
        ));
    }
    use dx_core::event::{
        EventIdentity, HistoryIdentity, OccurrenceId, ScopedCallId, SnapshotBoundary,
    };
    use dx_session::runtime::requests::MemberHistoryContext;

    fn occurrence(turn: u64, role: HistoryRole, ordinal: u64) -> OccurrenceId {
        OccurrenceId::new(turn, role, ordinal)
    }

    fn scope(turn: u64, call_id: &str, ordinal: u64) -> ScopedCallId {
        ScopedCallId::top_level(turn, call_id, ordinal)
    }

    fn identified(
        role: HistoryRole,
        text: &str,
        occurrence: OccurrenceId,
        call: Option<ScopedCallId>,
    ) -> HistoryEntry {
        let mut entry = history(role, text);
        entry.identity = HistoryIdentity {
            occurrence,
            call: call.clone(),
        };
        if let Some(call) = call {
            entry.call_id = Some(call.call_id);
        }
        entry
    }

    fn tool_identified(
        call_id: &str,
        command: &str,
        content: &str,
        running: bool,
        occurrence: OccurrenceId,
        call: ScopedCallId,
    ) -> HistoryEntry {
        HistoryEntry {
            compaction: None,
            nested_audit: Vec::new(),
            role: HistoryRole::Tool,
            text: content.to_owned(),
            images: Vec::new(),
            tool: Some("bash".to_owned()),
            arguments: Some(serde_json::json!({ "command": command })),
            status: (!running).then_some(ToolStatus::Ok),
            truncated: false,
            call_id: Some(call_id.to_owned()),
            running,
            delivery_id: None,
            identity: HistoryIdentity {
                occurrence,
                call: Some(call),
            },
            facts: None,
            skill: None,
        }
    }

    fn identity(
        occurrence: OccurrenceId,
        call: Option<ScopedCallId>,
        span: Option<(u64, u64)>,
    ) -> EventIdentity {
        EventIdentity {
            occurrence: Some(occurrence),
            byte_span: span,
            call,
        }
    }

    fn send_scoped(state: &mut AppState, identity: EventIdentity, event: AgentEvent) {
        let view = state.view_key();
        let agent = view.agent.clone().expect("a member view");
        state.apply_event(UiEvent::Scoped {
            view,
            identity: Some(identity),
            event: nested(&agent, event),
        });
    }

    fn history_context(
        epoch: u64,
        open_generation: u64,
        entries: &[HistoryEntry],
    ) -> MemberHistoryContext {
        MemberHistoryContext {
            epoch,
            open_generation,
            boundary: SnapshotBoundary::from_entries(entries.len() as u64, entries),
            root_reason: None,
        }
    }

    fn apply_identified_history(
        state: &mut AppState,
        agent: &str,
        entries: Vec<HistoryEntry>,
        usage: Vec<dx_core::journal::UsageRecord>,
        epoch: u64,
        open_generation: u64,
    ) {
        let context = history_context(epoch, open_generation, &entries);
        state.apply_event(UiControl::MemberHistory {
            agent: agent.to_owned(),
            session_id: "session-1".to_owned(),
            entries,
            usage,
            context,
        });
    }

    fn markers(state: &mut AppState, wanted: &[(&str, &str)]) -> Vec<String> {
        state.reasoning.show_reasoning = true;
        state
            .member
            .as_mut()
            .expect("a member view")
            .transcript
            .expanded = true;
        let mut layout = crate::transcript::TranscriptLayout::default();
        layout.sync_member(state, 100);
        let text = layout
            .visible_lines(0, layout.total_lines())
            .into_iter()
            .map(|(line, _)| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        let mut found = wanted
            .iter()
            .filter_map(|(name, needle)| {
                let count = text.matches(needle).count();
                assert_eq!(
                    count, 1,
                    "marker {needle:?} appeared {count} times:\n{text}"
                );
                text.find(needle)
                    .map(|position| (position, (*name).to_owned()))
            })
            .collect::<Vec<_>>();
        found.sort_by_key(|(position, _)| *position);
        found.into_iter().map(|(_, name)| name).collect()
    }

    #[test]
    fn member_live_and_restored_history_order_preserved() {
        let marker_list = [
            ("run", "M-RUN"),
            ("thought", "M-THOUGHT"),
            ("working", "M-WORK"),
            ("A", "M-CMD-A"),
            ("B", "M-CMD-B"),
            ("ping", "M-PING"),
            ("C", "M-CMD-C"),
        ];
        let entries = |a_running: bool, a_text: &str| {
            vec![
                identified(
                    HistoryRole::User,
                    "M-RUN",
                    occurrence(1, HistoryRole::User, 1),
                    None,
                ),
                identified(
                    HistoryRole::Reasoning,
                    "M-THOUGHT",
                    occurrence(1, HistoryRole::Reasoning, 1),
                    None,
                ),
                identified(
                    HistoryRole::Assistant,
                    "M-WORK",
                    occurrence(1, HistoryRole::Assistant, 1),
                    None,
                ),
                tool_identified(
                    "A",
                    "M-CMD-A",
                    a_text,
                    a_running,
                    occurrence(1, HistoryRole::Tool, 1),
                    scope(1, "A", 1),
                ),
                tool_identified(
                    "B",
                    "M-CMD-B",
                    "RES-B",
                    false,
                    occurrence(1, HistoryRole::Tool, 2),
                    scope(1, "B", 2),
                ),
                {
                    let mut message = identified(
                        HistoryRole::Message,
                        "M-PING",
                        occurrence(1, HistoryRole::Message, 1),
                        None,
                    );
                    message.delivery_id = Some("delivery-ping".to_owned());
                    message
                },
                tool_identified(
                    "C",
                    "M-CMD-C",
                    "RES-C",
                    false,
                    occurrence(1, HistoryRole::Tool, 3),
                    scope(1, "C", 3),
                ),
            ]
        };

        // Live: B completes before A, yet A keeps its dispatch slot.
        let mut live = state();
        live.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        let live_epoch = live.session_epoch();
        let live_generation = live.member.as_ref().expect("view").open_generation;
        apply_identified_history(
            &mut live,
            "a2",
            Vec::new(),
            Vec::new(),
            live_epoch,
            live_generation,
        );
        send_scoped(
            &mut live,
            identity(occurrence(1, HistoryRole::User, 1), None, None),
            AgentEvent::UserMessage {
                text: "M-RUN".to_owned(),
                source: dx_core::event::UserMessageSource::Submitted,
                images: Vec::new(),
                delivery_id: None,
                skill: None,
                skill_truncated: false,
            },
        );
        send_scoped(
            &mut live,
            identity(occurrence(1, HistoryRole::Reasoning, 1), None, Some((0, 9))),
            AgentEvent::ReasoningDelta {
                text: "M-THOUGHT".to_owned(),
            },
        );
        send_scoped(
            &mut live,
            identity(occurrence(1, HistoryRole::Assistant, 1), None, None),
            AgentEvent::TextCompleted {
                text: "M-WORK".to_owned(),
            },
        );
        for (call_id, command, ordinal) in [("A", "M-CMD-A", 1), ("B", "M-CMD-B", 2)] {
            send_scoped(
                &mut live,
                identity(
                    occurrence(1, HistoryRole::Tool, ordinal),
                    Some(scope(1, call_id, ordinal)),
                    None,
                ),
                AgentEvent::ToolCallStarted {
                    parent_call_id: None,
                    call_id: call_id.to_owned(),
                    tool: "bash".to_owned(),
                    arguments: serde_json::json!({ "command": command }),
                },
            );
        }
        send_scoped(
            &mut live,
            identity(
                occurrence(1, HistoryRole::Tool, 2),
                Some(scope(1, "B", 2)),
                None,
            ),
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "B".to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: "RES-B".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            },
        );
        send_scoped(
            &mut live,
            identity(
                occurrence(1, HistoryRole::Tool, 1),
                Some(scope(1, "A", 1)),
                None,
            ),
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "A".to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: "RES-A".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            },
        );
        send_scoped(
            &mut live,
            identity(occurrence(1, HistoryRole::Message, 1), None, None),
            AgentEvent::UserMessage {
                text: "M-PING".to_owned(),
                source: dx_core::event::UserMessageSource::Delivered,
                images: Vec::new(),
                delivery_id: Some("delivery-ping".to_owned()),
                skill: None,
                skill_truncated: false,
            },
        );
        send_scoped(
            &mut live,
            identity(
                occurrence(1, HistoryRole::Tool, 3),
                Some(scope(1, "C", 3)),
                None,
            ),
            AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "C".to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": "M-CMD-C" }),
            },
        );
        send_scoped(
            &mut live,
            identity(
                occurrence(1, HistoryRole::Tool, 3),
                Some(scope(1, "C", 3)),
                None,
            ),
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "C".to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: "RES-C".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            },
        );
        let expected = vec!["run", "thought", "working", "A", "B", "ping", "C"];
        assert_eq!(markers(&mut live, &marker_list), expected);

        // Open during A and deliver A's result while the read is still in flight.
        let mut restored = state();
        restored.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        send_scoped(
            &mut restored,
            identity(
                occurrence(1, HistoryRole::Tool, 1),
                Some(scope(1, "A", 1)),
                None,
            ),
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "A".to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: "RES-A".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            },
        );
        let epoch = restored.session_epoch();
        let generation = restored.member.as_ref().expect("view").open_generation;
        apply_identified_history(
            &mut restored,
            "a2",
            entries(true, ""),
            Vec::new(),
            epoch,
            generation,
        );
        assert_eq!(markers(&mut restored, &marker_list), expected);
        let restored_member = restored.member.as_ref().expect("restored view");
        assert!(
            restored_member.tools.runs.is_empty(),
            "a completed restored call kept a live tool run"
        );
        let a_rows: Vec<_> = restored_member
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Tool {
                    call_id,
                    content,
                    status,
                    ..
                } if call_id == "A" => Some((content.as_str(), status.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(a_rows, vec![("RES-A", "ok")], "A was not answered once");

        // Reopening from the journal shows the same rows in the same order.
        let mut reopened = state();
        reopened.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        let epoch = reopened.session_epoch();
        let generation = reopened.member.as_ref().expect("view").open_generation;
        apply_identified_history(
            &mut reopened,
            "a2",
            entries(false, "RES-A"),
            Vec::new(),
            epoch,
            generation,
        );
        assert_eq!(markers(&mut reopened, &marker_list), expected);
    }

    #[test]
    fn member_overlap_rejects_stale_and_merges_occurrences_once() {
        let view_a = member("a2", Some("verifier"), ChildStatus::Working);
        let view_b = member("a3", Some("reviewer"), ChildStatus::Working);
        let mut view_b_state = state();

        // Gate member read, start A->B->A, release the oldest A last.
        let mut state = state();
        state.open_member(&view_a);
        let epoch = state.session_epoch();
        let stale_entries = vec![identified(
            HistoryRole::Assistant,
            "STALE-A",
            occurrence(1, HistoryRole::Assistant, 1),
            None,
        )];
        let stale_generation = state.member.as_ref().expect("view").open_generation;
        state.open_member(&view_b);
        let b_generation = state.member.as_ref().expect("view").open_generation;
        let b_entries = vec![identified(
            HistoryRole::Assistant,
            "B-VIEW-RESULT",
            occurrence(1, HistoryRole::Assistant, 1),
            None,
        )];
        apply_identified_history(
            &mut state,
            "a3",
            b_entries.clone(),
            Vec::new(),
            epoch,
            b_generation,
        );
        assert_eq!(
            state.member.as_ref().expect("B view").transcript.entries,
            vec![Entry::Assistant("B-VIEW-RESULT".to_owned())]
        );

        state.open_member(&view_a);
        let current_generation = state.member.as_ref().expect("view").open_generation;
        // The oldest A response arrives after B and after A was reopened.
        apply_identified_history(
            &mut state,
            "a2",
            stale_entries.clone(),
            Vec::new(),
            epoch,
            stale_generation,
        );
        assert!(
            state
                .member
                .as_ref()
                .expect("A view")
                .transcript
                .entries
                .is_empty(),
            "a stale A history reply landed in the newly opened A view"
        );
        assert!(state.member.as_ref().expect("A view").loading);
        // A reply for another epoch is rejected too.
        apply_identified_history(
            &mut state,
            "a2",
            b_entries.clone(),
            Vec::new(),
            epoch + 7,
            current_generation,
        );
        assert!(
            state
                .member
                .as_ref()
                .expect("A view")
                .transcript
                .entries
                .is_empty()
        );

        // Current A snapshot: two identical summaries, a reasoning prefix, calls
        // A/B/C answered, a running D for overlapping progress, and a board
        // delivery whose posts must stay single cards.
        let notice = two_post_notice();
        let mut history_entries = vec![
            identified(
                HistoryRole::Reasoning,
                "prefix ",
                occurrence(1, HistoryRole::Reasoning, 1),
                None,
            ),
            identified(
                HistoryRole::Assistant,
                "same summary",
                occurrence(1, HistoryRole::Assistant, 1),
                None,
            ),
            identified(
                HistoryRole::Assistant,
                "same summary",
                occurrence(1, HistoryRole::Assistant, 2),
                None,
            ),
            tool_identified(
                "A",
                "M-CMD-A",
                "A-old",
                false,
                occurrence(1, HistoryRole::Tool, 1),
                scope(1, "A", 1),
            ),
            tool_identified(
                "B",
                "M-CMD-B",
                "B-old",
                false,
                occurrence(1, HistoryRole::Tool, 2),
                scope(1, "B", 2),
            ),
            tool_identified(
                "C",
                "M-CMD-C",
                "C-old",
                false,
                occurrence(1, HistoryRole::Tool, 3),
                scope(1, "C", 3),
            ),
            tool_identified(
                "D",
                "M-CMD-D",
                "",
                true,
                occurrence(1, HistoryRole::Tool, 4),
                scope(1, "D", 4),
            ),
            identified(
                HistoryRole::Info,
                &notice,
                occurrence(1, HistoryRole::Info, 1),
                None,
            ),
        ];
        let renamed: Vec<_> = history_entries
            .iter()
            .filter_map(|entry| entry.call_id.clone())
            .collect();
        assert_eq!(renamed, vec!["A", "B", "C", "D"]);

        // Events that race the snapshot read arrive while loading.
        send_scoped(
            &mut state,
            identity(
                occurrence(1, HistoryRole::Reasoning, 1),
                None,
                Some((0, "prefix suffix".len() as u64)),
            ),
            AgentEvent::ReasoningDelta {
                text: "prefix suffix".to_owned(),
            },
        );
        // Duplicate of the second identical summary occurrence must not add one.
        send_scoped(
            &mut state,
            identity(occurrence(1, HistoryRole::Assistant, 2), None, None),
            AgentEvent::TextCompleted {
                text: "same summary".to_owned(),
            },
        );
        for (span, chunk) in [
            ((0, 5), "hello"),
            ((3, 8), "lo wo"),
            ((5, 11), " world"),
            ((0, 5), "hello"),
        ] {
            send_scoped(
                &mut state,
                identity(
                    occurrence(1, HistoryRole::Tool, 4),
                    Some(scope(1, "D", 4)),
                    Some(span),
                ),
                AgentEvent::ToolProgress {
                    call_id: "D".to_owned(),
                    chunk: chunk.to_owned(),
                    truncated: false,
                },
            );
        }
        // An already journaled result replayed while loading replaces in place.
        send_scoped(
            &mut state,
            identity(
                occurrence(1, HistoryRole::Tool, 2),
                Some(scope(1, "B", 2)),
                None,
            ),
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "B".to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: "B-old".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            },
        );
        send_scoped(
            &mut state,
            EventIdentity::default(),
            AgentEvent::Error {
                message: "provisional error".to_owned(),
            },
        );
        send_scoped(
            &mut state,
            EventIdentity::default(),
            AgentEvent::MemberFailure {
                agent: "a2".to_owned(),
                turn: 1,
                message: "newer error".to_owned(),
                position: 3,
                launch: false,
            },
        );
        let usage_record = |request_id: &str| dx_core::journal::UsageRecord {
            request_id: request_id.to_owned(),
            model: "vendor/model".to_owned(),
            agent: "a2".to_owned(),
            kind: "turn".to_owned(),
            usage: dx_core::usage::Usage {
                cost_usd: Some("0.10".to_owned()),
                ..dx_core::usage::Usage::default()
            },
        };
        // A live usage event for the snapshot's request arrives while loading.
        let view = state.view_key();
        state.apply_event(UiEvent::Scoped {
            view,
            identity: None,
            event: nested(
                "a2",
                AgentEvent::UsageRecorded {
                    request_id: "req-1".to_owned(),
                    model: "vendor/model".to_owned(),
                    agent: "a2".to_owned(),
                    kind: dx_core::event::UsageKind::Turn,
                    input_tokens: None,
                    output_tokens: None,
                    cost_usd: Some("0.10".to_owned()),
                    generation_id: None,
                    cache_read_tokens: None,
                    cache_write_tokens: None,
                    reasoning_tokens: None,
                },
            ),
        });

        history_entries.push(identified(
            HistoryRole::Reasoning,
            "M-THOUGHT",
            occurrence(1, HistoryRole::Reasoning, 2),
            None,
        ));
        apply_identified_history(
            &mut state,
            "a2",
            history_entries,
            vec![usage_record("req-1")],
            epoch,
            current_generation,
        );

        let member = state.member.as_ref().expect("A view");
        let reasoning = member
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Reasoning { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            reasoning,
            vec!["prefix suffix".to_owned(), "M-THOUGHT".to_owned()],
            "partial reasoning prefix was duplicated or lost"
        );
        let summaries = member
            .transcript
            .entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Assistant(text) if text == "same summary"))
            .count();
        assert_eq!(summaries, 2, "identical summaries collapsed or duplicated");
        let tool_count = member
            .transcript
            .entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Tool { .. }))
            .count();
        assert_eq!(
            tool_count, 3,
            "running placeholder or duplicate result added a card"
        );
        let b_cards = member
            .transcript
            .entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Tool { call_id, content, .. } if call_id == "B" && content == "B-old"))
            .count();
        assert_eq!(b_cards, 1, "already journaled result duplicated");
        let progress = member
            .tools
            .runs
            .iter()
            .find(|run| run.call_id == "D")
            .expect("running D");
        assert_eq!(progress.progress, "hello world");
        assert_eq!(
            member
                .transcript
                .entries
                .iter()
                .filter(|entry| matches!(entry, Entry::MemberFailure { .. }))
                .collect::<Vec<_>>(),
            vec![&Entry::MemberFailure {
                agent: "verifier".to_owned(),
                message: "newer error".to_owned(),
            }]
        );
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
            ]
        );
        // A repeated delivery of the same notice must not add cards again.
        state.apply_event(crate::bridge::UiEvent::Scoped {
            view: state.view_key(),
            identity: None,
            event: nested(
                "a2",
                AgentEvent::UserMessage {
                    text: notice,
                    source: dx_core::event::UserMessageSource::Steered,
                    images: Vec::new(),
                    delivery_id: None,
                    skill: None,
                    skill_truncated: false,
                },
            ),
        });
        assert_eq!(
            message_cards(&state).len(),
            2,
            "a board delivery was counted twice"
        );
        let cost = state
            .member
            .as_ref()
            .expect("A view")
            .usage
            .cost_usd
            .value()
            .expect("usage cost");
        assert_eq!(
            cost,
            dx_core::usage::Decimal::parse("0.10").expect("decimal"),
            "usage request was counted twice"
        );

        // The same text as a distinct assistant occurrence still adds a row.
        send_scoped(
            &mut state,
            identity(occurrence(2, HistoryRole::Assistant, 1), None, None),
            AgentEvent::TextCompleted {
                text: "same summary".to_owned(),
            },
        );
        assert_eq!(
            state
                .member
                .as_ref()
                .expect("A view")
                .transcript
                .entries
                .iter()
                .filter(|entry| matches!(entry, Entry::Assistant(text) if text == "same summary"))
                .count(),
            3,
            "a distinct identical summary was dropped"
        );

        // Reuse the same provider call id in a new turn of A and in view B.
        send_scoped(
            &mut state,
            identity(
                occurrence(2, HistoryRole::Tool, 1),
                Some(scope(2, "A", 1)),
                None,
            ),
            AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "A".to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": "M-CMD-A2" }),
            },
        );
        send_scoped(
            &mut state,
            identity(
                occurrence(2, HistoryRole::Tool, 1),
                Some(scope(2, "A", 1)),
                None,
            ),
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "A".to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: "A-new".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            },
        );
        let a_tools: Vec<_> = state
            .member
            .as_ref()
            .expect("A view")
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Tool {
                    call_id, content, ..
                } if call_id == "A" => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(a_tools, vec!["A-old".to_owned(), "A-new".to_owned()]);
        let scopes = state
            .member
            .as_ref()
            .expect("A view")
            .call_entries
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        assert!(scopes.contains(&scope(1, "A", 1)));
        assert!(scopes.contains(&scope(2, "A", 1)));
        assert_ne!(scope(1, "A", 1), scope(2, "A", 1));

        // Releasing the oldest A reply last still cannot replace the current
        // A transcript or its scoped call rows.
        let before_entries = state
            .member
            .as_ref()
            .expect("A view")
            .transcript
            .entries
            .clone();
        let before_root = state.transcript.entries.clone();
        let before_usage = state
            .member
            .as_ref()
            .expect("A view")
            .usage
            .cost_usd
            .value();
        let mut stale_last_entries = stale_entries;
        stale_last_entries.push(dx_core::event::HistoryEntry::member_failure(
            "stale read error",
        ));
        let stale_usage = vec![dx_core::journal::UsageRecord {
            request_id: "stale-req".to_owned(),
            model: "vendor/model".to_owned(),
            agent: "a2".to_owned(),
            kind: "turn".to_owned(),
            usage: dx_core::usage::Usage {
                cost_usd: Some("9.99".to_owned()),
                ..dx_core::usage::Usage::default()
            },
        }];
        let stale_context = MemberHistoryContext {
            epoch,
            open_generation: stale_generation,
            boundary: SnapshotBoundary::from_entries(0, &stale_last_entries),
            root_reason: Some("stale read error".to_owned()),
        };
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: stale_last_entries,
            usage: stale_usage,
            context: stale_context,
        });
        assert_eq!(
            state.member.as_ref().expect("A view").transcript.entries,
            before_entries,
            "the oldest A history reply landed after the current one"
        );
        assert_eq!(state.transcript.entries, before_root);
        assert_eq!(
            state
                .member
                .as_ref()
                .expect("A view")
                .usage
                .cost_usd
                .value(),
            before_usage,
            "stale A usage was counted after the view reopened"
        );
        assert!(
            state
                .transcript
                .entries
                .iter()
                .all(|entry| !matches!(entry, Entry::MemberFailure { .. })),
            "stale A error contaminated root after the view reopened"
        );
        assert!(
            state
                .member
                .as_ref()
                .expect("A view")
                .transcript
                .entries
                .iter()
                .all(|entry| entry.body() != "STALE-A")
        );

        view_b_state.open_member(&view_b);
        let epoch_b = view_b_state.session_epoch();
        let generation_b = view_b_state
            .member
            .as_ref()
            .expect("B view")
            .open_generation;
        let b_reused = vec![tool_identified(
            "A",
            "M-CMD-BA",
            "B-view-output",
            false,
            occurrence(1, HistoryRole::Tool, 1),
            scope(1, "A", 1),
        )];
        apply_identified_history(
            &mut view_b_state,
            "a3",
            b_reused,
            Vec::new(),
            epoch_b,
            generation_b,
        );
        let b_tools: Vec<_> = view_b_state
            .member
            .as_ref()
            .expect("B view")
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Tool { content, .. } => Some(content.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(b_tools, vec!["B-view-output".to_owned()]);
    }
    #[test]
    fn member_history_preserves_whitespace_fragments() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        let epoch = state.session_epoch();
        let generation = state.member.as_ref().expect("view").open_generation;

        // Fragments race a snapshot whose whitespace-only rows rendered nothing.
        send_scoped(
            &mut state,
            identity(occurrence(1, HistoryRole::Reasoning, 1), None, Some((0, 6))),
            AgentEvent::ReasoningDelta {
                text: "   ok!".to_owned(),
            },
        );
        send_scoped(
            &mut state,
            identity(occurrence(1, HistoryRole::Assistant, 1), None, Some((0, 7))),
            AgentEvent::TextDelta {
                text: "   hi!!".to_owned(),
            },
        );
        let entries = vec![
            identified(
                HistoryRole::Reasoning,
                "   ",
                occurrence(1, HistoryRole::Reasoning, 1),
                None,
            ),
            identified(
                HistoryRole::Assistant,
                "   ",
                occurrence(1, HistoryRole::Assistant, 1),
                None,
            ),
        ];
        apply_identified_history(&mut state, "a2", entries, Vec::new(), epoch, generation);

        let rows: Vec<_> = state
            .member
            .as_ref()
            .expect("view")
            .transcript
            .entries
            .iter()
            .map(|entry| (entry.label(), entry.body().to_owned()))
            .collect();
        assert_eq!(
            rows,
            vec![("reasoning", "ok!".to_owned()), ("dx", "hi!!".to_owned())],
            "whitespace history panicked or dropped the uncovered suffix"
        );

        // A later duplicate of the whitespace-only prefix stays covered.
        send_scoped(
            &mut state,
            identity(occurrence(1, HistoryRole::Reasoning, 1), None, Some((0, 3))),
            AgentEvent::ReasoningDelta {
                text: "   ".to_owned(),
            },
        );
        send_scoped(
            &mut state,
            identity(occurrence(1, HistoryRole::Assistant, 1), None, Some((0, 3))),
            AgentEvent::TextDelta {
                text: "   ".to_owned(),
            },
        );
        assert_eq!(
            state
                .member
                .as_ref()
                .expect("view")
                .transcript
                .entries
                .len(),
            2
        );
    }

    #[test]
    fn member_stale_history_error_is_rejected() {
        let view_a = member("a2", Some("verifier"), ChildStatus::Working);
        let view_b = member("a3", Some("reviewer"), ChildStatus::Working);
        let mut state = state();
        let epoch = state.session_epoch();

        state.open_member(&view_a);
        let oldest_generation = state.member.as_ref().expect("view").open_generation;
        state.open_member(&view_b);
        state.open_member(&view_a);
        let current_generation = state.member.as_ref().expect("view").open_generation;

        let stale_entries = vec![dx_core::event::HistoryEntry::member_failure(
            "stale read error",
        )];
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: stale_entries.clone(),
            usage: Vec::new(),
            context: MemberHistoryContext {
                epoch,
                open_generation: oldest_generation,
                boundary: SnapshotBoundary::from_entries(0, &stale_entries),
                root_reason: Some("stale read error".to_owned()),
            },
        });
        let member = state.member.as_ref().expect("view");
        assert!(member.loading, "a stale history error cleared loading");
        assert!(member.transcript.entries.is_empty());
        assert!(
            state
                .transcript
                .entries
                .iter()
                .all(|entry| !matches!(entry, Entry::MemberFailure { .. })),
            "a stale history error contaminated root: {:?}",
            state.transcript.entries
        );
        assert!(!state.agents.failures.contains_key("a2"));

        let fresh_entries = vec![dx_core::event::HistoryEntry::member_failure(
            "fresh read error",
        )];
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: fresh_entries.clone(),
            usage: Vec::new(),
            context: MemberHistoryContext {
                epoch,
                open_generation: current_generation,
                boundary: SnapshotBoundary::from_entries(0, &fresh_entries),
                root_reason: Some("fresh read error".to_owned()),
            },
        });
        let root_failures: Vec<_> = state
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::MemberFailure { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(root_failures, vec!["fresh read error"]);
        let member_failures: Vec<_> = state
            .member
            .as_ref()
            .expect("view")
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::MemberFailure { message, .. } => Some(message.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(member_failures, vec!["fresh read error"]);
    }

    #[test]
    fn member_close_during_load_preserves_fragments() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        let r1 = occurrence(1, HistoryRole::Reasoning, 1);
        let r2 = occurrence(1, HistoryRole::Reasoning, 2);
        let a1 = occurrence(1, HistoryRole::Assistant, 1);
        send_scoped(
            &mut state,
            identity(r1, None, Some((0, 5))),
            AgentEvent::ReasoningDelta {
                text: "first".to_owned(),
            },
        );
        send_scoped(
            &mut state,
            identity(a1, None, Some((0, 3))),
            AgentEvent::TextDelta {
                text: "abc".to_owned(),
            },
        );
        send_scoped(
            &mut state,
            identity(r2, None, Some((0, 6))),
            AgentEvent::ReasoningDelta {
                text: "second".to_owned(),
            },
        );
        send_scoped(
            &mut state,
            identity(a1, None, Some((3, 6))),
            AgentEvent::TextDelta {
                text: "def".to_owned(),
            },
        );
        send_scoped(
            &mut state,
            identity(a1, None, None),
            AgentEvent::TextCompleted {
                text: "abcdef".to_owned(),
            },
        );

        state.close_member();
        let reasoning = state
            .agents
            .live_reasoning
            .get("a2")
            .expect("cached reasoning");
        assert_eq!(reasoning.len(), 2, "different occurrences concatenated");
        assert_eq!(reasoning[0].occurrence, Some(r1));
        assert_eq!(reasoning[0].text, "first");
        assert_eq!(reasoning[0].bytes, 5);
        assert_eq!(reasoning[1].occurrence, Some(r2));
        assert_eq!(reasoning[1].text, "second");
        assert_eq!(reasoning[1].bytes, 6);
        let text = state.agents.live_text.get("a2").expect("cached text");
        assert_eq!(text.len(), 1);
        assert_eq!(text[0].occurrence, Some(a1));
        assert_eq!(text[0].text, "abcdef");
        assert!(text[0].completed);
        assert_eq!(text[0].bytes, 6);

        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        let epoch = state.session_epoch();
        let generation = state.member.as_ref().expect("view").open_generation;
        apply_identified_history(&mut state, "a2", Vec::new(), Vec::new(), epoch, generation);
        let member = state.member.as_ref().expect("view");
        assert_eq!(member.streams.reasoning, "second");
        let rows: Vec<_> = member
            .transcript
            .entries
            .iter()
            .map(|entry| (entry.label(), entry.body().to_owned()))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("reasoning", "first".to_owned()),
                ("dx", "abcdef".to_owned())
            ]
        );
    }

    #[test]
    fn member_history_preserves_multibyte_fragments() {
        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        let epoch = state.session_epoch();
        let generation = state.member.as_ref().expect("view").open_generation;
        let r1 = occurrence(1, HistoryRole::Reasoning, 1);
        let a1 = occurrence(1, HistoryRole::Assistant, 1);
        send_scoped(
            &mut state,
            identity(r1, None, Some((0, "αβγ".len() as u64))),
            AgentEvent::ReasoningDelta {
                text: "αβγ".to_owned(),
            },
        );
        send_scoped(
            &mut state,
            identity(a1, None, Some((0, "aé🚀".len() as u64))),
            AgentEvent::TextDelta {
                text: "aé🚀".to_owned(),
            },
        );
        let entries = vec![
            identified(HistoryRole::Reasoning, "α", r1, None),
            identified(HistoryRole::Assistant, "aé", a1, None),
        ];
        apply_identified_history(&mut state, "a2", entries, Vec::new(), epoch, generation);
        let rows: Vec<_> = state
            .member
            .as_ref()
            .expect("view")
            .transcript
            .entries
            .iter()
            .map(|entry| entry.body().to_owned())
            .collect();
        assert_eq!(rows, vec!["αβγ".to_owned(), "aé🚀".to_owned()]);
    }

    fn restored_tool_history_entry(
        call_id: &str,
        facts: dx_core::tool::ToolDisplayFacts,
    ) -> HistoryEntry {
        let mut entry = history(HistoryRole::Tool, "body");
        entry.tool = Some("read_file".to_owned());
        entry.arguments = Some(serde_json::json!({ "path": "src/x.rs" }));
        entry.status = Some(ToolStatus::Ok);
        entry.call_id = Some(call_id.to_owned());
        entry.facts = Some(facts);
        entry
    }

    #[test]
    fn member_replay_preserves_path_facts_and_identity() {
        use dx_core::tool::{FileFacts, LineRange, ToolDisplayFacts};

        let facts_a = ToolDisplayFacts {
            workdir: Some("wd-a".to_owned()),
            files: vec![FileFacts {
                path: "src/x.rs".to_owned(),
                identity: "wd-a:src/x.rs".to_owned(),
                read_range: Some(LineRange {
                    first_line: 120,
                    last_line: 184,
                }),
                written_lines: None,
                additions: None,
                deletions: None,
            }],
            agents: None,
            ..ToolDisplayFacts::default()
        };
        let facts_b = ToolDisplayFacts {
            workdir: Some("wd-b".to_owned()),
            files: vec![FileFacts {
                path: "src/x.rs".to_owned(),
                identity: "wd-b:src/x.rs".to_owned(),
                read_range: Some(LineRange {
                    first_line: 1,
                    last_line: 1,
                }),
                written_lines: None,
                additions: None,
                deletions: None,
            }],
            agents: None,
            ..ToolDisplayFacts::default()
        };
        let entries = vec![
            restored_tool_history_entry("call-1", facts_a.clone()),
            restored_tool_history_entry("call-2", facts_b.clone()),
        ];

        let mut state = state();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: entries.clone(),
            usage: Vec::new(),
            context: Default::default(),
        });

        let replayed = state
            .member
            .as_ref()
            .expect("member view")
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Tool { facts, .. } => facts.clone(),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(replayed, vec![facts_a.clone(), facts_b.clone()]);
        assert_eq!(replayed[0].files[0].path, "src/x.rs");
        assert_ne!(replayed[0].files[0].identity, replayed[1].files[0].identity);
        let range = replayed[0].files[0].read_range.expect("range");
        assert_eq!((range.first_line, range.last_line), (120, 184));

        // Closing and reopening the member replays the same facts and identity.
        state.close_member();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        state.apply_event(UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries,
            usage: Vec::new(),
            context: Default::default(),
        });
        let reopened = state
            .member
            .as_ref()
            .expect("member view")
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Tool { facts, .. } => facts.clone(),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(reopened, vec![facts_a, facts_b]);
    }

    #[test]
    fn member_context_limit_respects_model_revision() {
        let mut state = state();
        let mut view = member("a2", Some("ui"), ChildStatus::Sleeping);
        view.model = "vendor/a".to_owned();
        view.context_limit = Some(400_000);
        state.agents.views = vec![view.clone()];
        state.open_member(&view);

        let opened = state.member.as_ref().expect("member view");
        assert_eq!(opened.model, "vendor/a");
        assert_eq!(opened.context_limit, Some(400_000));

        // A model change clears the old model's window and rejects a stale
        // snapshot for the previous revision.
        state.apply_event(AgentEvent::MemberModel {
            agent: "a2".to_owned(),
            model: "vendor/b".to_owned(),
            reasoning_effort: None,
        });
        assert_eq!(state.member.as_ref().unwrap().model, "vendor/b");
        assert_eq!(state.member.as_ref().unwrap().context_limit, None);
        let mut stale = view.clone();
        stale.context_limit = Some(100_000);
        state.apply_agents(crate::bridge::Versioned::new(
            0,
            crate::bridge::AgentsSnapshot {
                agents: vec![stale],
            },
        ));
        assert_eq!(state.member.as_ref().unwrap().model, "vendor/b");
        assert_eq!(state.member.as_ref().unwrap().context_limit, None);

        // The matching revision replaces both the model and the window.
        let mut current = view.clone();
        current.model = "vendor/b".to_owned();
        current.context_limit = Some(200_000);
        state.apply_agents(crate::bridge::Versioned::new(
            0,
            crate::bridge::AgentsSnapshot {
                agents: vec![current],
            },
        ));
        assert_eq!(state.member.as_ref().unwrap().context_limit, Some(200_000));

        // Reopening preserves the roster snapshot's normalized window.
        state.close_member();
        let (commands, _received) = crate::bridge::command_channel();
        state.show_member("a2", &commands);
        assert_eq!(state.member.as_ref().unwrap().context_limit, Some(200_000));

        // Zero is unknown, not a zero-sized window.
        state.close_member();
        let mut zero = view;
        zero.context_limit = Some(0);
        state.agents.views = vec![zero.clone()];
        state.open_member(&zero);
        assert_eq!(state.member.as_ref().unwrap().context_limit, None);
    }

    #[test]
    fn member_unviewed_cache_updates_per_agent_and_clears_completed_blocks() {
        let mut state = state();
        let text = occurrence(1, HistoryRole::Assistant, 1);
        let reasoning = occurrence(1, HistoryRole::Reasoning, 1);

        state.cache_member_event_identified(
            "a1",
            &AgentEvent::TextDelta {
                text: "one".to_owned(),
            },
            Some(identity(text, None, Some((0, 3)))),
        );
        state.cache_member_event_identified(
            "a2",
            &AgentEvent::TextDelta {
                text: "two".to_owned(),
            },
            Some(identity(text, None, Some((0, 3)))),
        );
        state.cache_member_event_identified(
            "a1",
            &AgentEvent::TextDelta {
                text: "three".to_owned(),
            },
            Some(identity(text, None, Some((3, 8)))),
        );
        state.cache_member_event_identified(
            "a2",
            &AgentEvent::ReasoningDelta {
                text: "re".to_owned(),
            },
            Some(identity(reasoning, None, Some((0, 2)))),
        );

        assert_eq!(state.agents.live_order.get("a1"), Some(&2));
        assert_eq!(state.agents.live_order.get("a2"), Some(&2));
        let a1 = state.agents.live_text.get("a1").expect("a1 text");
        assert_eq!(a1.len(), 1);
        assert_eq!(a1[0].text, "onethree");
        assert_eq!(a1[0].bytes, 8);
        assert_eq!(
            state.agents.live_text.get("a2").expect("a2 text")[0].text,
            "two"
        );
        assert_eq!(
            state.agents.live_reasoning.get("a2").expect("a2 reasoning")[0].text,
            "re"
        );

        state.cache_member_event_identified(
            "a1",
            &AgentEvent::TextCompleted {
                text: "onethree".to_owned(),
            },
            Some(identity(text, None, None)),
        );
        assert!(
            !state.agents.live_text.contains_key("a1"),
            "completed block clears only its own cached text"
        );
        assert_eq!(
            state
                .agents
                .live_text
                .get("a2")
                .expect("a2 keeps streaming")[0]
                .text,
            "two"
        );
        assert!(
            state
                .agents
                .live_reasoning
                .get("a2")
                .is_some_and(|blocks| blocks.len() == 1)
        );
    }

    #[test]
    fn history_marks_skip_message_text_clones_without_pending_inputs() {
        let notice = history(HistoryRole::Info, &two_post_notice());
        let mut delivered = history(HistoryRole::Message, "delivered text");
        delivered.delivery_id = Some("delivery-1".to_owned());
        let plain = history(HistoryRole::Message, "plain text");

        let mut without_messages = super::HistoryMarks::new();
        without_messages.record(&notice, false);
        without_messages.record(&delivered, false);
        without_messages.record(&plain, false);
        assert_eq!(without_messages.posts.len(), 2);
        assert!(without_messages.deliveries.contains("delivery-1"));
        assert!(
            without_messages.messages.is_empty(),
            "message text was copied with no pending input to match"
        );

        let mut with_messages = super::HistoryMarks::new();
        with_messages.record(&notice, true);
        with_messages.record(&delivered, true);
        with_messages.record(&plain, true);
        with_messages.record(&plain, true);
        assert_eq!(with_messages.messages.get("plain text"), Some(&2));
        assert_eq!(with_messages.messages.get("delivered text"), None);
    }

    #[test]
    fn large_member_history_preserves_rows_and_merges_pending_inputs() {
        const COUNT: u64 = 200;
        let mut state = state();
        state.open_member(&member("a2", Some("worker"), ChildStatus::Working));

        // Two legacy deliveries race the history read: one matches a journaled
        // message by text and must be skipped, the other is new.
        state.apply_event(input_event(
            dx_core::event::UserMessageSource::Delivered,
            "already journaled",
        ));
        state.apply_event(input_event(
            dx_core::event::UserMessageSource::Delivered,
            "new delivery",
        ));

        let mut entries = Vec::new();
        for index in 1..=COUNT {
            let turn = index;
            entries.push(identified(
                HistoryRole::User,
                &format!("question {index}"),
                occurrence(turn, HistoryRole::User, 1),
                None,
            ));
            entries.push(identified(
                HistoryRole::Assistant,
                &format!("answer {index}"),
                occurrence(turn, HistoryRole::Assistant, 1),
                None,
            ));
            let call_id = format!("call-{index}");
            entries.push(tool_identified(
                &call_id,
                &format!("command {index}"),
                &format!("result {index}: {}", "payload ".repeat(16)),
                false,
                occurrence(turn, HistoryRole::Tool, 1),
                scope(turn, &call_id, 1),
            ));
        }
        entries.push(tool_identified(
            "running-call",
            "sleep",
            "",
            true,
            occurrence(COUNT + 1, HistoryRole::Tool, 1),
            scope(COUNT + 1, "running-call", 1),
        ));
        entries.push(identified(
            HistoryRole::Message,
            "already journaled",
            occurrence(COUNT + 1, HistoryRole::Message, 1),
            None,
        ));
        entries.push(HistoryEntry::member_failure("terminal failure"));

        let epoch = state.session_epoch();
        let generation = state.member.as_ref().expect("view").open_generation;
        apply_identified_history(&mut state, "a2", entries, Vec::new(), epoch, generation);

        let member = state.member.as_ref().expect("member view");
        assert!(!member.loading);
        let assistants = member
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Assistant(text) if text.starts_with("answer ") => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(assistants.len(), COUNT as usize);
        assert_eq!(assistants[0], "answer 1");
        assert_eq!(assistants[assistants.len() - 1], "answer 200");

        let tools = member
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Tool {
                    call_id,
                    content,
                    title,
                    ..
                } => Some((call_id.as_str(), content.as_str(), title.as_str())),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(tools.len(), COUNT as usize);
        let last = tools.last().expect("last tool");
        assert_eq!(last.0, "call-200");
        assert!(last.1.starts_with("result 200: payload "));
        assert_eq!(last.2, "command 200");
        assert!(member.tools.runs.iter().any(|run| {
            run.call_id == "running-call" && run.tool == "bash" && run.result.is_none()
        }));
        assert!(
            member
                .seen_occurrences
                .contains(&occurrence(1, HistoryRole::User, 1))
        );
        assert!(
            member
                .seen_occurrences
                .contains(&occurrence(COUNT, HistoryRole::Tool, 1))
        );
        assert!(
            member
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::MemberFailure { message, .. } if message == "terminal failure")),
            "terminal failure was lost"
        );
        assert_eq!(
            message_cards(&state),
            vec![
                (
                    "Message received".to_owned(),
                    "already journaled".to_owned()
                ),
                ("Message received".to_owned(), "new delivery".to_owned()),
            ],
            "large history did not merge pending deliveries once each"
        );
    }

    #[test]
    fn reopening_a_cached_suffix_keeps_the_prefix_before_the_tool() {
        let mut state = state();
        let view = member("a2", Some("worker"), ChildStatus::Working);
        let thought = occurrence(1, HistoryRole::Reasoning, 1);
        state.cache_member_event_identified(
            "a2",
            &AgentEvent::ReasoningDelta {
                text: "suffix".to_owned(),
            },
            Some(identity(thought, None, Some((6, 12)))),
        );
        state.open_member(&view);
        state.close_member();
        state.open_member(&view);
        let epoch = state.session_epoch();
        let generation = state.member.as_ref().unwrap().open_generation;
        apply_identified_history(
            &mut state,
            "a2",
            vec![
                identified(HistoryRole::Reasoning, "prefix", thought, None),
                tool_identified(
                    "c",
                    "ls",
                    "ok",
                    false,
                    occurrence(1, HistoryRole::Tool, 1),
                    scope(1, "c", 1),
                ),
            ],
            Vec::new(),
            epoch,
            generation,
        );
        let entries = &state.member.as_ref().unwrap().transcript.entries;
        assert_eq!(entries[0].body(), "prefixsuffix");
        assert_eq!(entries[1].placement().unwrap().anchor, 1);
        assert_eq!(
            markers(&mut state, &[("thought", "prefixsuffix"), ("tool", "ls")]),
            ["thought", "tool"]
        );
    }

    #[test]
    fn reopening_a_member_reuses_committed_markdown_renders() {
        crate::markdown::reset_render_cache_for_tests();
        let answer = "## Member report\n\n```rust\nfn checked() -> bool { true }\n```\n\n"
            .to_owned()
            + &"member body ".repeat(40);
        let mut entries = vec![
            identified(
                HistoryRole::Assistant,
                &answer,
                occurrence(1, HistoryRole::Assistant, 1),
                None,
            ),
            identified(
                HistoryRole::Assistant,
                "second answer with `inline` code",
                occurrence(1, HistoryRole::Assistant, 2),
                None,
            ),
        ];
        entries.extend((3..=400).map(|n| {
            identified(
                HistoryRole::Assistant,
                &format!("Step {n}: checked `cargo test`"),
                occurrence(1, HistoryRole::Assistant, n),
                None,
            )
        }));
        let draw = |state: &mut AppState| {
            let mut layout = crate::transcript::TranscriptLayout::default();

            layout.sync_member(state, 80);
            layout
                .visible_lines(0, layout.total_lines())
                .into_iter()
                .map(|(line, _)| line.to_string())
                .collect::<Vec<_>>()
        };
        let mut state = state();

        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        let epoch = state.session_epoch();
        let generation = state.member.as_ref().expect("view").open_generation;

        apply_identified_history(
            &mut state,
            "a2",
            entries.clone(),
            Vec::new(),
            epoch,
            generation,
        );
        let first_lines = draw(&mut state);
        let rendered = crate::markdown::render_cache_stats().renders;

        assert_eq!(rendered, entries.len());
        assert!(first_lines.iter().any(|line| line.contains("checked")));

        // Closing and reopening the same member rebuilds its view and replays
        // its history, but the committed markdown rows come from the cache.
        state.close_member();
        state.open_member(&member("a2", Some("verifier"), ChildStatus::Working));
        let epoch = state.session_epoch();
        let generation = state.member.as_ref().expect("view").open_generation;

        apply_identified_history(
            &mut state,
            "a2",
            entries.clone(),
            Vec::new(),
            epoch,
            generation,
        );
        assert_eq!(draw(&mut state), first_lines);
        assert_eq!(
            crate::markdown::render_cache_stats().renders,
            rendered,
            "reopening the member reparsed committed markdown"
        );

        // Replacing the member's history with different content renders that
        // content; replaying the original history reuses its cached rows.
        apply_identified_history(
            &mut state,
            "a2",
            vec![identified(
                HistoryRole::Assistant,
                "## Replacement\n\nnew member content",
                occurrence(1, HistoryRole::Assistant, 1),
                None,
            )],
            Vec::new(),
            epoch,
            generation,
        );
        let replaced = draw(&mut state);

        assert!(replaced.iter().any(|line| line.contains("Replacement")));
        assert_eq!(crate::markdown::render_cache_stats().renders, rendered + 1);

        apply_identified_history(
            &mut state,
            "a2",
            entries.clone(),
            Vec::new(),
            epoch,
            generation,
        );
        assert_eq!(draw(&mut state), first_lines);
        assert_eq!(
            crate::markdown::render_cache_stats().renders,
            rendered + 1,
            "restoring the original history reparsed committed markdown"
        );
    }
}
