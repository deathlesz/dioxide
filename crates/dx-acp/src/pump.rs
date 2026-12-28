//! Per-session event pump, history replay, and watch-driven config updates.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use dx_core::agent::TurnFinishReason;
use dx_core::event::{
    AgentEvent, EventIdentity, HistoryEntry, HistoryRole, OccurrenceId, ScopedCallId,
    UserMessageSource,
};
use dx_core::tool::{ToolDisplayFacts, ToolStatus};
use dx_session::runtime::SessionEvents;
use dx_session::runtime::stream::{
    EventKind, Origin, ProviderFailureMetadata, SessionEvent, SessionTransition,
};
use dx_session::runtime::subscriptions::{
    CatalogSnapshot, ContextSnapshot, ReasoningSnapshot, Versioned,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::content::encode_image_file;
use crate::protocol::Version;
use crate::session::SessionState;
use crate::updates::{
    OutContent, OutStopReason, OutToolKind, OutToolStatus, OutUpdate, ToolCallData, ToolCallPatch,
    mapping_status, provider_failure_message, send_update, status_note, tool_friendly_name,
    tool_kind, tool_locations,
};

pub(crate) enum PumpStart {
    Paused {
        release: oneshot::Receiver<()>,
    },
    ReplayThenPause {
        ready: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CallKey {
    Scoped {
        turn: u64,
        occurrence: u64,
        parent_occurrence: Option<u64>,
    },
    Raw {
        turn: u64,
        parent: Option<String>,
        call_id: String,
    },
}

#[derive(Debug, Clone)]
struct TrackedToolCall {
    tool_call_id: String,
    call_id: String,
    title: String,
    name: String,
    kind: OutToolKind,
    arguments: Option<serde_json::Value>,
    plan_markdown: Option<String>,
}

#[derive(Default)]
struct ToolCalls {
    calls: HashMap<CallKey, TrackedToolCall>,
    processes: HashMap<String, String>,
}

impl ToolCalls {
    fn insert(&mut self, key: CallKey, call: TrackedToolCall) {
        self.calls.insert(key, call);
    }

    fn progress_id(&self, key: &CallKey, call_id: &str) -> Option<&str> {
        self.calls
            .get(key)
            .or_else(|| self.calls.values().find(|call| call.call_id == call_id))
            .map(|call| call.tool_call_id.as_str())
    }

    fn take_result(&mut self, key: &CallKey, call_id: &str) -> Option<TrackedToolCall> {
        if let Some(call) = self.calls.remove(key) {
            return Some(call);
        }

        let fallback = self
            .calls
            .iter()
            .find_map(|(key, call)| (call.call_id == call_id).then(|| key.clone()))?;
        self.calls.remove(&fallback)
    }

    fn clear_active(&mut self) {
        self.calls.clear();
    }

    fn track_process(&mut self, process_id: String, tool_call_id: String) {
        self.processes.insert(process_id, tool_call_id);
    }

    fn process_call(&self, process_id: &str) -> Option<&str> {
        self.processes.get(process_id).map(String::as_str)
    }

    fn finish_process_call(&mut self, process_id: &str, final_update: bool) -> Option<String> {
        if final_update {
            self.processes.remove(process_id)
        } else {
            self.processes.get(process_id).cloned()
        }
    }
}

struct PumpRun {
    session: Arc<SessionState>,
    events: SessionEvents,
    barriers: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
    version: Version,
    replay_enabled: bool,
    replayed: bool,
    ready: Option<oneshot::Sender<()>>,
    release: Option<oneshot::Receiver<()>>,
    tools: ToolCalls,
    current_turn: u64,
    fallback_text_id: Option<String>,
    fallback_reasoning_id: Option<String>,
    streamed_text: HashSet<OccurrenceId>,
    fallback_text_streamed: bool,
}

pub(crate) fn spawn_pump(
    session: Arc<SessionState>,
    events: SessionEvents,
    barriers: mpsc::UnboundedReceiver<oneshot::Sender<()>>,
    start: PumpStart,
) -> JoinHandle<()> {
    let version = session.version;

    tokio::spawn(async move {
        let run = PumpRun {
            session: session.clone(),
            events,
            barriers,
            version,
            replay_enabled: false,
            replayed: false,
            ready: None,
            release: None,
            tools: ToolCalls::default(),
            current_turn: 0,
            fallback_text_id: None,
            fallback_reasoning_id: None,
            streamed_text: HashSet::new(),
            fallback_text_streamed: false,
        };

        run.run(start).await;
        session.mark_pump_stopped();
    })
}

pub(crate) fn spawn_config_watch(
    session: Arc<SessionState>,
    mut context: watch::Receiver<Versioned<ContextSnapshot>>,
    mut catalog: watch::Receiver<Versioned<CatalogSnapshot>>,
    mut reasoning: watch::Receiver<Versioned<ReasoningSnapshot>>,
) -> JoinHandle<()> {
    let initial_epoch = session.startup.epoch;

    tokio::spawn(async move {
        let mut closed = session.closed.subscribe();

        loop {
            tokio::select! {
                changed = context.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let (epoch, value) = {
                        let snapshot = context.borrow_and_update();
                        (snapshot.epoch, snapshot.value.clone())
                    };
                    if epoch != initial_epoch {
                        continue;
                    }
                    if value
                        .session_id
                        .as_deref()
                        .is_some_and(|id| id != session.id)
                    {
                        continue;
                    }
                    session.apply_context_snapshot(&value);
                    session.notify_config_options().await;
                }
                changed = catalog.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let (epoch, value) = {
                        let snapshot = catalog.borrow_and_update();
                        (snapshot.epoch, snapshot.value.clone())
                    };
                    if epoch != initial_epoch {
                        continue;
                    }
                    if let CatalogSnapshot::Loaded { models } = value {
                        session.apply_catalog(models);
                        session.notify_config_options().await;
                    }
                }
                changed = reasoning.changed() => {
                    if changed.is_err() {
                        break;
                    }
                    let (epoch, value) = {
                        let snapshot = reasoning.borrow_and_update();
                        (snapshot.epoch, snapshot.value.clone())
                    };
                    if epoch != initial_epoch {
                        continue;
                    }
                    if let ReasoningSnapshot::Loaded { levels } = value {
                        session.apply_reasoning_levels(Some(levels));
                        session.notify_config_options().await;
                    }
                }
                changed = closed.changed() => {
                    if changed.is_err() || *closed.borrow() {
                        break;
                    }
                }
            }
        }
    })
}

impl PumpRun {
    async fn run(mut self, start: PumpStart) {
        match start {
            PumpStart::Paused { mut release } => {
                let mut closed = self.session.closed.subscribe();
                tokio::select! {
                    _ = &mut release => {}
                    changed = closed.changed() => {
                        let _ = changed;
                    }
                }
            }
            PumpStart::ReplayThenPause { ready, release } => {
                self.replay_enabled = true;
                self.ready = Some(ready);
                self.release = Some(release);
            }
        }

        let mut barriers_open = true;

        loop {
            tokio::select! {
                biased;
                record = self.events.recv() => {
                    let Some(record) = record else {
                        break;
                    };
                    self.handle_record(record).await;
                }
                callback = self.barriers.recv(), if barriers_open => {
                    match callback {
                        Some(done) => {
                            let _ = done.send(());
                        }
                        None => barriers_open = false,
                    }
                }
            }
        }

        if let Some(ready) = self.ready.take() {
            let _ = ready.send(());
        }
    }

    async fn send(&self, update: OutUpdate) {
        let _guard = self.session.update_gate.lock().await;
        let _ = send_update(&self.session.connection, &self.session.id, update);
    }

    async fn handle_record(&mut self, record: SessionEvent) {
        let SessionEvent {
            kind,
            identity,
            turn,
            ..
        } = record;

        match kind {
            EventKind::Agent {
                event,
                origin,
                failure,
            } => {
                if !matches!(origin, Origin::Root) {
                    return;
                }
                self.handle_agent_event(*event, failure, identity.as_ref(), turn)
                    .await;
            }
            EventKind::Transition(transition) => {
                self.handle_transition(transition).await;
            }
        }
    }

    async fn handle_transition(&mut self, transition: SessionTransition) {
        match transition {
            SessionTransition::HistoryRestored { entries } => {
                if self.replay_enabled && !self.replayed {
                    self.replayed = true;
                    self.replay_history(&entries).await;

                    if self.version == Version::V2 {
                        self.send(OutUpdate::ReplayComplete).await;
                        self.send(OutUpdate::StateIdle {
                            stop_reason: None,
                            error: None,
                        })
                        .await;
                    }

                    if let Some(ready) = self.ready.take() {
                        let _ = ready.send(());
                    }

                    if let Some(mut release) = self.release.take() {
                        let mut closed = self.session.closed.subscribe();
                        tokio::select! {
                            _ = &mut release => {}
                            changed = closed.changed() => {
                                let _ = changed;
                            }
                        }
                    }
                }
            }
            SessionTransition::ModeChanged { mode } => {
                self.session.apply_mode(mode);
                if self.version == Version::V1 {
                    self.send(OutUpdate::CurrentMode {
                        mode_id: mode.label().to_owned(),
                    })
                    .await;
                }
                self.session.notify_config_options().await;
            }
            SessionTransition::ModelChanged { model, .. } => {
                self.session.apply_model(model);
                self.session.notify_config_options().await;
            }
            SessionTransition::ReasoningEffortChanged { effort } => {
                self.session.apply_reasoning_effort(effort);
                self.session.notify_config_options().await;
            }
            SessionTransition::ProcessProgress {
                process_id,
                chunk,
                truncated,
                reset,
            } => {
                if !chunk.is_empty()
                    && let Some(call_id) = self.tools.process_call(&process_id).map(str::to_owned)
                {
                    self.send(OutUpdate::tool_progress(call_id, chunk, truncated, reset))
                        .await;
                }
            }
            SessionTransition::SessionChanged { .. }
            | SessionTransition::Rewound { .. }
            | SessionTransition::QueueUpdated { .. }
            | SessionTransition::SkillLoaded { .. }
            | SessionTransition::AttachmentAdded { .. }
            | SessionTransition::AttachmentRemoved { .. }
            | SessionTransition::PendingInputRetracted { .. }
            | SessionTransition::MemberMessage { .. }
            | SessionTransition::SwarmCard { .. }
            | SessionTransition::SwarmSnapshot { .. }
            | SessionTransition::Processes { .. } => {}
        }
    }

    async fn handle_agent_event(
        &mut self,
        event: AgentEvent,
        failure: Option<ProviderFailureMetadata>,
        identity: Option<&EventIdentity>,
        record_turn: Option<dx_session::runtime::stream::TurnId>,
    ) {
        let turn = record_turn
            .map(|turn| turn.value())
            .unwrap_or(self.current_turn);

        match event {
            AgentEvent::TurnStarted { turn } => {
                self.current_turn = turn;
                self.tools.clear_active();
                self.streamed_text.clear();
                self.fallback_text_id = None;
                self.fallback_reasoning_id = None;
                self.fallback_text_streamed = false;
                self.session.clear_last_error();

                if self.version == Version::V2 {
                    self.send(OutUpdate::StateRunning).await;
                }

                if self.session.is_active_cancelled() {
                    let _ = self.session.handle.cancel().await;
                }
            }
            AgentEvent::UserMessage {
                text,
                source,
                images,
                skill,
                ..
            } => {
                if matches!(source, UserMessageSource::Swarm) {
                    return;
                }

                let message_id = if matches!(source, UserMessageSource::Submitted) {
                    self.session.pop_expected_user_message().unwrap_or_else(|| {
                        identity
                            .and_then(|identity| identity.occurrence)
                            .map(|occurrence| occurrence_message_id("user-message", &occurrence))
                            .unwrap_or_else(|| self.session.allocate_message_id("user-message"))
                    })
                } else {
                    identity
                        .and_then(|identity| identity.occurrence)
                        .map(|occurrence| occurrence_message_id("user-message", &occurrence))
                        .unwrap_or_else(|| self.session.allocate_message_id("user-message"))
                };

                let mut content = Vec::new();
                let mut text = text;
                if text.is_empty()
                    && let Some(skill) = &skill
                {
                    text = skill.label();
                }
                if !text.is_empty() {
                    content.push(OutContent::Text(text));
                }
                self.push_images(&mut content, &images);

                if !content.is_empty() {
                    self.send(OutUpdate::UserMessage {
                        message_id,
                        content,
                    })
                    .await;
                }
            }
            AgentEvent::ReasoningDelta { text } => {
                if text.is_empty() {
                    return;
                }
                let message_id = match identity.and_then(|identity| identity.occurrence) {
                    Some(occurrence) => occurrence_message_id("reasoning", &occurrence),
                    None => self
                        .fallback_reasoning_id
                        .get_or_insert_with(|| self.session.allocate_message_id("reasoning"))
                        .clone(),
                };
                self.send(OutUpdate::AgentThoughtChunk {
                    message_id,
                    content: OutContent::Text(text),
                })
                .await;
            }
            AgentEvent::TextDelta { text } => {
                if text.is_empty() {
                    return;
                }
                let message_id = match identity.and_then(|identity| identity.occurrence) {
                    Some(occurrence) => {
                        self.streamed_text.insert(occurrence);
                        occurrence_message_id("assistant", &occurrence)
                    }
                    None => {
                        self.fallback_text_streamed = true;
                        self.fallback_text_id
                            .get_or_insert_with(|| self.session.allocate_message_id("assistant"))
                            .clone()
                    }
                };
                self.send(OutUpdate::AgentMessageChunk {
                    message_id,
                    content: OutContent::Text(text),
                })
                .await;
            }
            AgentEvent::TextCompleted { text } => {
                if text.is_empty() {
                    return;
                }

                let already_streamed = match identity.and_then(|identity| identity.occurrence) {
                    Some(occurrence) => self.streamed_text.remove(&occurrence),
                    None => {
                        let streamed = self.fallback_text_streamed;
                        self.fallback_text_streamed = false;
                        streamed
                    }
                };

                let message_id = match identity.and_then(|identity| identity.occurrence) {
                    Some(occurrence) => occurrence_message_id("assistant", &occurrence),
                    None => self
                        .fallback_text_id
                        .take()
                        .unwrap_or_else(|| self.session.allocate_message_id("assistant")),
                };

                if !already_streamed {
                    self.send(OutUpdate::AgentMessageChunk {
                        message_id,
                        content: OutContent::Text(text),
                    })
                    .await;
                }
            }
            AgentEvent::ToolCallStarted {
                call_id,
                parent_call_id,
                tool,
                arguments,
            } => {
                let identity_call = identity.and_then(|identity| identity.call.as_ref());
                let key = call_key(
                    identity_call,
                    identity,
                    turn,
                    &call_id,
                    parent_call_id.as_deref(),
                );
                let tool_call_id = tool_call_id_for(identity_call, &self.session);
                let title = tool_friendly_name(&tool);
                let kind = tool_kind(&tool);
                let plan_markdown = if tool == "present_plan" {
                    arguments
                        .get("plan")
                        .and_then(|plan| plan.as_str())
                        .map(str::to_owned)
                } else {
                    None
                };
                let locations =
                    tool_locations(&self.session.launch_dir, &tool, Some(&arguments), None);

                self.tools.insert(
                    key,
                    TrackedToolCall {
                        tool_call_id: tool_call_id.clone(),
                        call_id: call_id.clone(),
                        title: title.clone(),
                        name: tool.clone(),
                        kind,
                        arguments: Some(arguments.clone()),
                        plan_markdown,
                    },
                );

                self.send(OutUpdate::ToolCallStart(ToolCallData {
                    id: tool_call_id,
                    title,
                    name: tool,
                    kind,
                    status: OutToolStatus::InProgress,
                    content: Vec::new(),
                    locations,
                    raw_input: Some(arguments),
                    raw_output: None,
                }))
                .await;
            }
            AgentEvent::ToolProgress {
                call_id,
                chunk,
                truncated,
            } => {
                let key = call_key(
                    identity.and_then(|identity| identity.call.as_ref()),
                    identity,
                    turn,
                    &call_id,
                    None,
                );
                if chunk.is_empty() {
                    return;
                }
                let Some(tool_call_id) = self.tools.progress_id(&key, &call_id).map(str::to_owned)
                else {
                    return;
                };

                self.send(OutUpdate::tool_progress(
                    tool_call_id,
                    chunk,
                    truncated,
                    false,
                ))
                .await;
            }
            AgentEvent::ToolResult {
                call_id,
                parent_call_id,
                nested_arguments,
                tool,
                status,
                content,
                truncated,
                process_id,
                images,
                facts,
            } => {
                let identity_call = identity.and_then(|identity| identity.call.as_ref());
                let key = call_key(
                    identity_call,
                    identity,
                    turn,
                    &call_id,
                    parent_call_id.as_deref(),
                );
                let tracked = self.tools.take_result(&key, &call_id);
                let matched = tracked.is_some();

                let (tool_call_id, title, name, kind, arguments, plan_markdown) = match tracked {
                    Some(tracked) => (
                        tracked.tool_call_id,
                        tracked.title,
                        tracked.name,
                        tracked.kind,
                        tracked.arguments,
                        tracked.plan_markdown,
                    ),
                    None => (
                        tool_call_id_for(identity_call, &self.session),
                        tool_friendly_name(&tool),
                        tool.clone(),
                        tool_kind(&tool),
                        nested_arguments,
                        None,
                    ),
                };

                let mut content_blocks = Vec::new();
                let mut text = String::new();

                if tool == "present_plan"
                    && status == ToolStatus::Ok
                    && let Some(plan) = &plan_markdown
                    && !plan.trim().is_empty()
                {
                    text.push_str(plan);
                } else {
                    if let Some(note) = status_note(status) {
                        text.push_str(note);
                    }
                    if !content.is_empty() {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&content);
                    }
                }

                if truncated {
                    if !text.is_empty() {
                        text.push('\n');
                    }
                    text.push_str("(truncated)");
                }

                if !text.is_empty() {
                    content_blocks.push(OutContent::Text(text));
                }
                self.push_images(&mut content_blocks, &images);

                let locations = tool_locations(
                    &self.session.launch_dir,
                    &tool,
                    arguments.as_ref(),
                    facts.as_ref(),
                );
                let raw_output = result_raw_output(status, process_id.as_deref(), facts.as_ref());

                if let Some(process_id) = &process_id {
                    self.tools
                        .track_process(process_id.clone(), tool_call_id.clone());
                }

                if matched {
                    self.send(OutUpdate::ToolCallUpdate(ToolCallPatch {
                        id: tool_call_id,
                        status: Some(mapping_status(status)),
                        content: Some(content_blocks),
                        locations: (!locations.is_empty()).then_some(locations),
                        raw_output,
                        ..ToolCallPatch::default()
                    }))
                    .await;
                } else {
                    self.send(OutUpdate::ToolCallStart(ToolCallData {
                        id: tool_call_id,
                        title,
                        name,
                        kind,
                        status: mapping_status(status),
                        content: content_blocks,
                        locations,
                        raw_input: arguments,
                        raw_output,
                    }))
                    .await;
                }
            }
            AgentEvent::PlanPresented { plan } => {
                if self.version == Version::V1 && !self.session.plan_supported {
                    return;
                }
                self.send(OutUpdate::Plan { markdown: plan }).await;
            }
            AgentEvent::ProcessStatus {
                process_id,
                state,
                exit_code,
            } => {
                let final_update = !matches!(state, dx_core::event::ProcessState::Running);
                let Some(call_id) = self.tools.finish_process_call(&process_id, final_update)
                else {
                    return;
                };
                let status = match state {
                    dx_core::event::ProcessState::Running => OutToolStatus::InProgress,
                    dx_core::event::ProcessState::Exited => OutToolStatus::Completed,
                    dx_core::event::ProcessState::Signalled
                    | dx_core::event::ProcessState::Failed => OutToolStatus::Failed,
                };
                let mut note = format!("Process {}", state.as_str());
                if let Some(code) = exit_code {
                    note.push_str(&format!(" (exit code {code})"));
                }
                self.send(OutUpdate::ToolCallUpdate(ToolCallPatch {
                    id: call_id,
                    status: Some(status),
                    content: Some(vec![OutContent::Text(note)]),
                    ..ToolCallPatch::default()
                }))
                .await;
            }
            AgentEvent::Warning { message } => {
                eprintln!("dx: warning: {message}");
            }
            AgentEvent::CompactionFailed { message } => {
                eprintln!("dx: warning: compaction failed: {message}");
            }
            AgentEvent::Error { message } => {
                let safe = failure
                    .map(|failure| provider_failure_message(failure.route(), failure.category()))
                    .unwrap_or(message);
                self.session.set_last_error(safe);
            }
            AgentEvent::TurnFinished { turn: _, reason } => {
                let reason = if self.session.is_active_cancelled() {
                    TurnFinishReason::Cancelled
                } else {
                    reason
                };

                if self.version == Version::V2 {
                    let stop_reason = OutStopReason::from_turn_finish(reason);
                    let error = if reason == TurnFinishReason::Error {
                        Some(
                            self.session
                                .take_last_error()
                                .unwrap_or_else(|| "the turn failed".to_owned()),
                        )
                    } else {
                        None
                    };
                    self.send(OutUpdate::StateIdle {
                        stop_reason: Some(stop_reason),
                        error,
                    })
                    .await;
                }

                self.tools.clear_active();
                self.streamed_text.clear();
                self.fallback_text_id = None;
                self.fallback_reasoning_id = None;
                self.fallback_text_streamed = false;
                self.current_turn = 0;
                self.session.bump_settled();
            }
            AgentEvent::AgentEvent { .. }
            | AgentEvent::ModelStarted { .. }
            | AgentEvent::AgentSpawned { .. }
            | AgentEvent::AgentFinished { .. }
            | AgentEvent::MemberState { .. }
            | AgentEvent::MemberRemoved { .. }
            | AgentEvent::MemberModel { .. }
            | AgentEvent::AgentNoticeDelivered { .. }
            | AgentEvent::ProcessNoticeDelivered { .. }
            | AgentEvent::TaskChanged { .. }
            | AgentEvent::ProcessStarted { .. }
            | AgentEvent::UsageRecorded { .. }
            | AgentEvent::CompactionStarted { .. }
            | AgentEvent::CompactionFinished { .. }
            | AgentEvent::MemberFailure { .. }
            | AgentEvent::InputRequired { .. }
            | AgentEvent::BoardPosted { .. }
            | AgentEvent::SwarmStarted { .. }
            | AgentEvent::SwarmDone { .. }
            | AgentEvent::SwarmFinished { .. }
            | AgentEvent::SwarmBudget { .. }
            | AgentEvent::RunFinished { .. } => {}
        }
    }

    fn push_images(&self, content: &mut Vec<OutContent>, images: &[dx_core::content::ImageInput]) {
        for image in images {
            match encode_image_file(&image.path, self.session.max_image_encoded_bytes) {
                Ok(display) => content.push(OutContent::Image {
                    data: display.data,
                    media_type: if image.media_type.trim().is_empty() {
                        display.media_type
                    } else {
                        image.media_type.clone()
                    },
                }),
                Err(reason) => content.push(OutContent::Text(format!("(image omitted: {reason})"))),
            }
        }
    }

    async fn replay_history(&mut self, entries: &[HistoryEntry]) {
        for entry in entries {
            match entry.role {
                HistoryRole::User | HistoryRole::Skill => {
                    let message_id = history_message_id("user-message", entry);
                    let mut content = Vec::new();
                    let mut text = entry.text.clone();
                    if text.is_empty()
                        && let Some(skill) = &entry.skill
                    {
                        text = skill.label();
                    }
                    if !text.is_empty() {
                        content.push(OutContent::Text(text));
                    }
                    self.push_images(&mut content, &entry.images);

                    for block in content {
                        self.send(OutUpdate::UserMessageChunk {
                            message_id: message_id.clone(),
                            content: block,
                        })
                        .await;
                    }
                }
                HistoryRole::Assistant => {
                    let message_id = history_message_id("assistant", entry);
                    let mut content = Vec::new();
                    if !entry.text.is_empty() {
                        content.push(OutContent::Text(entry.text.clone()));
                    }
                    self.push_images(&mut content, &entry.images);
                    for block in content {
                        self.send(OutUpdate::AgentMessageChunk {
                            message_id: message_id.clone(),
                            content: block,
                        })
                        .await;
                    }
                }
                HistoryRole::Reasoning => {
                    if entry.text.is_empty() {
                        continue;
                    }
                    let message_id = history_message_id("reasoning", entry);
                    self.send(OutUpdate::AgentThoughtChunk {
                        message_id,
                        content: OutContent::Text(entry.text.clone()),
                    })
                    .await;
                }
                HistoryRole::Tool => {
                    let tool = entry.tool.clone().unwrap_or_default();
                    let tool_call_id = history_tool_call_id(entry, &self.session);
                    let status = match entry.status {
                        Some(status) => mapping_status(status),
                        None if entry.running => OutToolStatus::InProgress,
                        None => OutToolStatus::Pending,
                    };
                    let mut content = Vec::new();
                    let mut text = String::new();

                    let plan_markdown = if tool == "present_plan" {
                        entry
                            .arguments
                            .as_ref()
                            .and_then(|arguments| arguments.get("plan"))
                            .and_then(|plan| plan.as_str())
                            .map(str::to_owned)
                    } else {
                        None
                    };

                    if tool == "present_plan"
                        && entry.status == Some(ToolStatus::Ok)
                        && let Some(plan) = &plan_markdown
                    {
                        text.push_str(plan);
                    } else {
                        if let Some(status) = entry.status
                            && let Some(note) = status_note(status)
                        {
                            text.push_str(note);
                        }
                        if !entry.text.is_empty() {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(&entry.text);
                        }
                    }

                    if entry.truncated {
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str("(truncated)");
                    }

                    if !text.is_empty() {
                        content.push(OutContent::Text(text));
                    }
                    self.push_images(&mut content, &entry.images);

                    let locations = tool_locations(
                        &self.session.launch_dir,
                        &tool,
                        entry.arguments.as_ref(),
                        entry.facts.as_ref(),
                    );
                    let raw_output = result_raw_output(
                        entry.status.unwrap_or(ToolStatus::Ok),
                        None,
                        entry.facts.as_ref(),
                    );

                    self.send(OutUpdate::ToolCallStart(ToolCallData {
                        id: tool_call_id,
                        title: tool_friendly_name(&tool),
                        name: tool.clone(),
                        kind: tool_kind(&tool),
                        status,
                        content,
                        locations,
                        raw_input: entry.arguments.clone(),
                        raw_output,
                    }))
                    .await;
                }
                HistoryRole::Info
                | HistoryRole::Message
                | HistoryRole::Swarm
                | HistoryRole::Error => {}
            }
        }
    }
}

fn call_key(
    call: Option<&ScopedCallId>,
    identity: Option<&EventIdentity>,
    turn: u64,
    call_id: &str,
    parent: Option<&str>,
) -> CallKey {
    if let Some(call) = call {
        CallKey::Scoped {
            turn: call.turn,
            occurrence: call.occurrence,
            parent_occurrence: call.parent_occurrence,
        }
    } else {
        let turn = identity
            .and_then(|identity| identity.occurrence)
            .map(|occurrence| occurrence.turn)
            .unwrap_or(turn);
        CallKey::Raw {
            turn,
            parent: parent.map(str::to_owned),
            call_id: call_id.to_owned(),
        }
    }
}

fn scoped_tool_call_id(call: &ScopedCallId) -> String {
    match call.parent_occurrence {
        Some(parent_occurrence) => format!(
            "call-{}-{}-parent{parent_occurrence}",
            call.turn, call.occurrence
        ),
        None => format!("call-{}-{}-root", call.turn, call.occurrence),
    }
}

fn tool_call_id_for(call: Option<&ScopedCallId>, session: &SessionState) -> String {
    match call {
        Some(call) => scoped_tool_call_id(call),
        None => session.allocate_tool_id(),
    }
}

fn occurrence_message_id(prefix: &str, occurrence: &OccurrenceId) -> String {
    format!(
        "{prefix}-{}-{}-{}",
        occurrence.turn,
        role_key(occurrence.role),
        occurrence.ordinal
    )
}

fn role_key(role: HistoryRole) -> &'static str {
    match role {
        HistoryRole::User => "user",
        HistoryRole::Assistant => "assistant",
        HistoryRole::Reasoning => "reasoning",
        HistoryRole::Tool => "tool",
        HistoryRole::Info => "info",
        HistoryRole::Message => "message",
        HistoryRole::Swarm => "swarm",
        HistoryRole::Skill => "skill",
        HistoryRole::Error => "error",
    }
}

fn history_message_id(prefix: &str, entry: &HistoryEntry) -> String {
    occurrence_message_id(prefix, &entry.identity.occurrence)
}

fn history_tool_call_id(entry: &HistoryEntry, session: &SessionState) -> String {
    if let Some(call) = &entry.identity.call {
        return scoped_tool_call_id(call);
    }

    if let Some(call_id) = &entry.call_id
        && !call_id.is_empty()
    {
        return format!(
            "call-hist-{}-{}-{call_id}",
            entry.identity.occurrence.turn, entry.identity.occurrence.ordinal
        );
    }

    session.allocate_tool_id()
}

fn result_raw_output(
    status: ToolStatus,
    process_id: Option<&str>,
    facts: Option<&ToolDisplayFacts>,
) -> Option<serde_json::Value> {
    let mut map = serde_json::Map::new();
    map.insert(
        "status".to_owned(),
        serde_json::Value::String(tool_status_label(status).to_owned()),
    );
    if let Some(process_id) = process_id {
        map.insert(
            "process_id".to_owned(),
            serde_json::Value::String(process_id.to_owned()),
        );
    }
    if let Some(facts) = facts
        && let Ok(value) = serde_json::to_value(facts)
    {
        map.insert("facts".to_owned(), value);
    }
    Some(serde_json::Value::Object(map))
}

fn tool_status_label(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Ok => "ok",
        ToolStatus::Error => "error",
        ToolStatus::Denied => "denied",
        ToolStatus::Indeterminate => "indeterminate",
        ToolStatus::NotExecuted => "not_executed",
        ToolStatus::InputRequired => "input_required",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_key(turn: u64, call_id: &str) -> CallKey {
        CallKey::Raw {
            turn,
            parent: None,
            call_id: call_id.to_owned(),
        }
    }

    fn tracked(tool_call_id: &str, call_id: &str, argument_bytes: usize) -> TrackedToolCall {
        TrackedToolCall {
            tool_call_id: tool_call_id.to_owned(),
            call_id: call_id.to_owned(),
            title: "Write".to_owned(),
            name: "write_file".to_owned(),
            kind: OutToolKind::Edit,
            arguments: Some(serde_json::json!({"content": "x".repeat(argument_bytes)})),
            plan_markdown: None,
        }
    }

    #[test]
    fn completed_calls_release_payloads_and_reused_ids_route_to_active_call() {
        let mut calls = ToolCalls::default();
        let reuse_call_id = "reused";

        for turn in 1..=32 {
            let key = raw_key(turn, reuse_call_id);
            calls.insert(
                key.clone(),
                tracked(&format!("old-{turn}"), reuse_call_id, 64 * 1024),
            );
            let taken = calls
                .take_result(&key, reuse_call_id)
                .expect("the completed call is returned once");
            assert_eq!(taken.tool_call_id, format!("old-{turn}"));
            assert_eq!(
                calls.progress_id(&key, reuse_call_id),
                None,
                "a completed call must not answer later progress"
            );
        }

        let active = raw_key(33, reuse_call_id);
        calls.insert(active.clone(), tracked("active", reuse_call_id, 64 * 1024));
        assert_eq!(calls.progress_id(&active, reuse_call_id), Some("active"));
        assert_eq!(
            calls.calls.len(),
            1,
            "only active calls remain tracked after completed work"
        );
    }

    #[test]
    fn nested_results_release_only_their_own_call_identity() {
        let mut calls = ToolCalls::default();
        let parent_key = CallKey::Scoped {
            turn: 1,
            occurrence: 1,
            parent_occurrence: None,
        };
        let nested_key = CallKey::Scoped {
            turn: 1,
            occurrence: 2,
            parent_occurrence: Some(1),
        };
        calls.insert(parent_key.clone(), tracked("call-1-1-root", "parent", 1024));
        calls.insert(
            nested_key.clone(),
            tracked("call-1-2-parent1", "nested-1", 1024),
        );

        assert_eq!(
            calls.progress_id(&nested_key, "nested-1"),
            Some("call-1-2-parent1")
        );
        let nested = calls
            .take_result(&nested_key, "nested-1")
            .expect("nested result matches");
        assert_eq!(nested.tool_call_id, "call-1-2-parent1");
        assert_eq!(
            calls.progress_id(&parent_key, "parent"),
            Some("call-1-1-root"),
            "taking a nested result keeps its parent active"
        );
        assert_eq!(
            calls.progress_id(&raw_key(1, "nested-1"), "nested-1"),
            None,
            "a completed nested call must not answer a raw fallback"
        );

        let parent = calls
            .take_result(&parent_key, "parent")
            .expect("parent result matches");
        assert_eq!(parent.tool_call_id, "call-1-1-root");
        assert_eq!(calls.progress_id(&parent_key, "parent"), None);
    }

    #[test]
    fn process_updates_continue_after_tool_result_until_final_status() {
        let mut calls = ToolCalls::default();
        let key = raw_key(1, "bash-1");
        calls.insert(key.clone(), tracked("call-1", "bash-1", 1024));
        let result = calls
            .take_result(&key, "bash-1")
            .expect("tool result matches");
        calls.track_process("proc-1".to_owned(), result.tool_call_id);

        assert_eq!(
            calls.process_call("proc-1"),
            Some("call-1"),
            "process output routes after the initiating tool result"
        );
        calls.clear_active();
        assert_eq!(
            calls.process_call("proc-1"),
            Some("call-1"),
            "turn cleanup keeps late process output routable"
        );
        assert_eq!(
            calls.finish_process_call("proc-1", false).as_deref(),
            Some("call-1")
        );
        assert_eq!(calls.process_call("proc-1"), Some("call-1"));
        assert_eq!(
            calls.finish_process_call("proc-1", true).as_deref(),
            Some("call-1")
        );
        assert_eq!(
            calls.process_call("proc-1"),
            None,
            "the final process update retires the mapping"
        );
    }
}
