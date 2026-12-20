//! Temporary binary-side adapter from the terminal bridge to the session runtime.
//!
//! The terminal frontend still speaks its own [`TuiCommand`]/[`UiEvent`] types.
//! This module translates those actions into typed [`SessionHandle`] requests
//! and translates the ordered runtime stream and watches back into the
//! terminal's display state until the runtime moves to its own crate.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::sync::{mpsc, watch};

use dx_core::Secret;
use dx_core::event::{AgentEvent, ProcessState};
use dx_core::policy::Mode;
use dx_tui::bridge::{
    AgentsSnapshot as TuiAgentsSnapshot, AuthKind as TuiAuthKind, AuthSnapshot as TuiAuthSnapshot,
    BtwUpdate, CatalogSnapshot as TuiCatalogSnapshot, ContextSnapshot as TuiContextSnapshot,
    LimitStatus as TuiLimitStatus, LimitUnit as TuiLimitUnit, LimitWindow as TuiLimitWindow,
    LimitsSnapshot as TuiLimitsSnapshot, LimitsView as TuiLimitsView,
    McpServerRow as TuiMcpServerRow, McpSnapshot as TuiMcpSnapshot, ModelRow,
    ProcessDetail as TuiProcessDetail, ProcessReply, ProcessSnapshot as TuiProcessSnapshot,
    ProcessView, ReasoningSnapshot as TuiReasoningSnapshot, SessionSnapshot as TuiSessionSnapshot,
    SessionSummary as TuiSessionSummary, SkillView, SkillsSnapshot as TuiSkillsSnapshot,
    TasksSnapshot as TuiTasksSnapshot, TuiCommand, UiControl, UiEvent, Versioned as TuiVersioned,
};
use dx_tui::clipboard::{ClipboardImageSource, SystemClipboard};
use dx_tui::state::PostView;

use crate::model_select::ModelPin;
use crate::runtime::SessionEvents;
use crate::runtime::handle::SessionHandle;
use crate::runtime::requests::{
    AttachmentInput, MemberHistory, ProcessDetail, ProcessOutput, SessionSummary, SkillSummary,
    SwarmView, UsageSnapshotReply,
};
use crate::runtime::stream::{EventKind, SessionEvent, SessionTransition};
use crate::runtime::subscriptions::{
    AgentSnapshot, AgentsSnapshot, AuthKind, AuthSnapshot, CatalogSnapshot, ContextSnapshot,
    LimitStatus, LimitUnit, LimitWindow, LimitsSnapshot, LimitsView, McpServerRow, McpSnapshot,
    ProcessesSnapshot, ReasoningSnapshot, SideAnswerSnapshot, TasksSnapshot, Versioned,
};
use crate::session::SessionId;

/// Maximum typed commands awaiting a runtime reply at once. Additional terminal
/// actions are refused explicitly instead of piling up in memory.
const MAX_IN_FLIGHT: usize = 16;

/// Adapter-local translation state that is not part of the ordered stream.
struct AdapterState {
    /// The mode the terminal currently shows, used to label user switches.
    last_mode: Mode,
    /// A resume or new-session sync follows its `SessionChanged`, so its mode
    /// sync must not draw a user-switch divider.
    suppress_mode_previous: bool,
    /// The startup session announcement is not a switch.
    first_session_changed: bool,
}

/// The state watches the adapter forwards into the terminal bridge.
struct Watches {
    processes: watch::Receiver<Versioned<ProcessesSnapshot>>,
    agents: watch::Receiver<Versioned<AgentsSnapshot>>,
    tasks: watch::Receiver<Versioned<TasksSnapshot>>,
    context: watch::Receiver<Versioned<ContextSnapshot>>,
    reasoning: watch::Receiver<Versioned<ReasoningSnapshot>>,
    catalog: watch::Receiver<Versioned<CatalogSnapshot>>,
    mcp: watch::Receiver<Versioned<McpSnapshot>>,
    auth: watch::Receiver<Versioned<AuthSnapshot>>,
    chatgpt_login: watch::Receiver<Versioned<Option<Secret>>>,
    limits: watch::Receiver<Versioned<LimitsSnapshot>>,
    btw: watch::Receiver<Versioned<SideAnswerSnapshot>>,
}

impl Watches {
    fn subscribe(handle: &SessionHandle) -> Self {
        Self {
            processes: handle.watch_processes(),
            agents: handle.watch_agents(),
            tasks: handle.watch_tasks(),
            context: handle.watch_context(),
            reasoning: handle.watch_reasoning(),
            catalog: handle.watch_catalog(),
            mcp: handle.watch_mcp(),
            auth: handle.watch_auth(),
            chatgpt_login: handle.watch_chatgpt_login(),
            limits: handle.watch_limits(),
            btw: handle.watch_btw(),
        }
    }
}

/// Spawn the adapter loop and return its task.
pub(crate) fn spawn(
    handle: SessionHandle,
    events: SessionEvents,
    endpoints: dx_tui::TuiEndpoints,
    max_image_encoded_bytes: usize,
) -> tokio::task::JoinHandle<Result<(), crate::runtime::SessionError>> {
    let watches = Watches::subscribe(&handle);
    let handle = Arc::new(handle);
    tokio::spawn(async move {
        let mut signals = endpoints.signal_rx.clone();
        let mut seen = dx_tui::bridge::TerminalSignals::default();
        let forward = run(
            Arc::clone(&handle),
            events,
            endpoints,
            watches,
            max_image_encoded_bytes,
            Arc::new(SystemClipboard),
        );
        tokio::pin!(forward);
        // Keep polling the ordered stream while a cancel-all settles, and
        // keep polling control even if the display queue stops draining.
        let mut pause = None;
        let mut pause_requested = false;
        loop {
            if pause_requested && pause.is_none() {
                pause = Some(Box::pin(handle.cancel_all()));
                pause_requested = false;
            }
            tokio::select! {
                changed = signals.changed() => {
                    let next = *signals.borrow_and_update();
                    if changed.is_err() || next.quit { break; }
                    if next.cancel != seen.cancel { handle.cancel().await?; }
                    pause_requested |= next.cancel_all != seen.cancel_all;
                    seen = next;
                }
                result = async { pause.as_mut().expect("pause in progress").await }, if pause.is_some() => {
                    pause = None;
                    if let Err(error) = result {
                        handle.shutdown().await?;
                        return Err(error);
                    }
                }
                () = &mut forward => break,
            }
        }
        handle.shutdown().await
    })
}

async fn run(
    handle: Arc<SessionHandle>,
    mut events: SessionEvents,
    endpoints: dx_tui::TuiEndpoints,
    mut watches: Watches,
    max_image_encoded_bytes: usize,
    clipboard: Arc<dyn ClipboardImageSource>,
) {
    let dx_tui::TuiEndpoints {
        mut command_rx,
        signal_rx: _,
        event_tx,
        session_epoch,
        catalog_tx,
        mcp_tx,
        btw_tx,
        limits_tx,
        reasoning_tx,
        auth_tx,
        chatgpt_login_tx,
        sessions_tx,
        skills_tx,
        files_tx,
        history_tx,
        process_tx,
        process_detail_tx,
        agents_tx,
        tasks_tx,
        context_tx,
    } = endpoints;

    let mut in_flight: FuturesUnordered<BoxFuture<'static, CommandOutcome>> =
        FuturesUnordered::new();
    let mut epoch_number = 1u64;
    let mut file_scan_running = true;
    let mut adapter_state = AdapterState {
        last_mode: handle.startup_info().mode,
        suppress_mode_previous: false,
        first_session_changed: true,
    };

    // Use the same conversion and source epoch for initial and later values.
    watches.processes.mark_changed();
    watches.agents.mark_changed();
    watches.tasks.mark_changed();
    watches.context.mark_changed();
    watches.reasoning.mark_changed();
    watches.catalog.mark_changed();
    watches.mcp.mark_changed();
    watches.auth.mark_changed();
    if watches.chatgpt_login.borrow().value.is_some() {
        watches.chatgpt_login.mark_changed();
    }
    watches.limits.mark_changed();
    watches.btw.mark_changed();

    // The session list and skill list are published once, as they were before.
    let initial_handle = Arc::clone(&handle);
    in_flight.push(Box::pin(async move {
        CommandOutcome::Sessions(initial_handle.list_sessions().await)
    }));
    let initial_handle = Arc::clone(&handle);
    in_flight.push(Box::pin(async move {
        CommandOutcome::Skills(initial_handle.skills().await)
    }));

    let project_root = handle.startup_info().project_root.clone();
    let root = project_root.clone();
    in_flight.push(Box::pin(async move {
        CommandOutcome::Files(
            tokio::task::spawn_blocking(move || dx_tui::files::project_files(&root)).await,
        )
    }));

    loop {
        tokio::select! {

            event = events.recv() => {
                match event {
                    Some(record) => {
                        epoch_number = record.epoch;
                        let finished = matches!(
                            &record.kind,
                            EventKind::Agent { event, .. }
                                if matches!(event.as_ref(), AgentEvent::TurnFinished { .. })
                        );
                        sync_epoch(&session_epoch, record.epoch);
                        forward_record(&record, &event_tx, &mut adapter_state).await;
                        if matches!(
                            &record.kind,
                            EventKind::Transition(SessionTransition::SessionChanged { .. })
                        ) && in_flight.len() < MAX_IN_FLIGHT
                        {
                            let sessions_handle = Arc::clone(&handle);
                            in_flight.push(Box::pin(async move {
                                CommandOutcome::Sessions(sessions_handle.list_sessions().await)
                            }));
                        }
                        if finished && !file_scan_running {
                            file_scan_running = true;
                            let root = project_root.clone();
                            in_flight.push(Box::pin(async move {
                                CommandOutcome::Files(tokio::task::spawn_blocking(move || dx_tui::files::project_files(&root)).await)
                            }));
                        }
                    }
                    None => break,
                }
            }

            outcome = in_flight.next(), if !in_flight.is_empty() => {
                if let Some(outcome) = outcome {
                    apply_outcome(
                        outcome,
                        &event_tx,
                        &process_detail_tx,
                        &sessions_tx,
                        &skills_tx,
                        &history_tx,
                        &files_tx,
                        &process_tx,
                        &mut file_scan_running,
                        epoch_number,
                    ).await;
                }
            }

            command = command_rx.recv() => {
                let Some(command) = command else { break; };
                if matches!(command, TuiCommand::Quit) {
                    break;
                }
                if in_flight.len() >= MAX_IN_FLIGHT {
                    let admission = match command {
                        TuiCommand::Submit { admission, .. }
                        | TuiCommand::ActivateSkill { admission, .. } => admission,
                        _ => None,
                    };
                    let message = "the terminal action queue is full; command refused".to_owned();
                    let _ = event_tx.send(refusal(admission, message)).await;
                    continue;
                }
                let login_link = watches.chatgpt_login.borrow().value.clone();
                in_flight.push(dispatch(
                    Arc::clone(&handle),
                    command,
                    max_image_encoded_bytes,
                    Arc::clone(&clipboard),
                    login_link,
                    epoch_number,
                ));
            }

            () = watch_changed(&mut watches.processes) => {
                let version = watches.processes.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let views = version.value.processes.iter().map(process_view).collect::<Vec<_>>();
                let _ = process_tx.send_at(
                    version.epoch,
                    TuiProcessSnapshot::Loaded { processes: views },
                );

            }
            () = watch_changed(&mut watches.agents) => {
                let version = watches.agents.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let agents = version
                    .value
                    .agents
                    .into_iter()
                    .map(agent_view)
                    .collect::<Vec<_>>();
                let _ = agents_tx.send_at(version.epoch, TuiAgentsSnapshot { agents });
            }
            () = watch_changed(&mut watches.tasks) => {
                let version = watches.tasks.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let tasks = version
                    .value
                    .tasks
                    .into_iter()
                    .map(|row| dx_tui::bridge::TaskView {
                        id: row.id.to_string(),
                        title: row.title,
                        state: row.state,
                        blocked: row.blocked,
                        deps: row.deps.iter().map(ToString::to_string).collect(),
                    })
                    .collect::<Vec<_>>();
                let _ = tasks_tx.send_at(version.epoch, TuiTasksSnapshot { tasks });
            }
            () = watch_changed(&mut watches.context) => {
                let version = watches.context.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let route = version
                    .value
                    .route
                    .as_deref()
                    .and_then(dx_core::route::resolve);
                let _ = context_tx.send_at(
                    version.epoch,
                    TuiContextSnapshot {
                        limit: version.value.context_limit,
                        route,
                    },
                );
            }
            () = watch_changed(&mut watches.reasoning) => {
                let version = watches.reasoning.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let snapshot = match version.value {
                    ReasoningSnapshot::Pending => TuiReasoningSnapshot::Pending,
                    ReasoningSnapshot::Loaded { levels } => {
                        TuiReasoningSnapshot::Loaded { levels }
                    }
                };
                let _ = reasoning_tx.send_at(version.epoch, snapshot);
            }
            () = watch_changed(&mut watches.catalog) => {
                let version = watches.catalog.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let _ = catalog_tx.send(catalog_snapshot(version.value));
            }
            () = watch_changed(&mut watches.mcp) => {
                let version = watches.mcp.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let _ = mcp_tx.send(mcp_snapshot(version.value));
            }
            () = watch_changed(&mut watches.auth) => {
                let version = watches.auth.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let _ = auth_tx.send(auth_snapshot(version.value));
            }
            () = watch_changed(&mut watches.chatgpt_login) => {
                let version = watches.chatgpt_login.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let _ = chatgpt_login_tx.send(version.value);
            }
            () = watch_changed(&mut watches.limits) => {
                let version = watches.limits.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let _ = limits_tx.send(limits_snapshot(version.value));
            }
            () = watch_changed(&mut watches.btw) => {
                let version = watches.btw.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let update = version.value.map(|update| match update {
                    crate::runtime::requests::SideAnswerUpdate::Delta { id, answer } => {
                        BtwUpdate::Delta { id, answer }
                    }
                    crate::runtime::requests::SideAnswerUpdate::Finished { id, answer } => {
                        BtwUpdate::Finished { id, answer }
                    }
                    crate::runtime::requests::SideAnswerUpdate::Failed { id, message } => {
                        BtwUpdate::Failed { id, message }
                    }
                });
                let _ = btw_tx.send(update);
            }
        }
    }
}

fn sync_epoch(session_epoch: &dx_tui::bridge::SessionEpoch, target: u64) {
    while session_epoch.current() < target {
        session_epoch.advance();
    }
}

async fn watch_changed<T>(rx: &mut watch::Receiver<T>) {
    if rx.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

async fn forward_record(
    record: &SessionEvent,
    event_tx: &mpsc::Sender<UiEvent>,
    state: &mut AdapterState,
) {
    match &record.kind {
        EventKind::Agent {
            event,
            origin,
            failure,
        } => {
            let mut event = (**event).clone();
            if let Some(failure) = failure
                && let AgentEvent::Error { message } = &mut event
            {
                *message = provider_failure_message(failure.route(), failure.category());
            }
            let _ = origin;
            let _ = event_tx.send(UiEvent::Agent(event)).await;
        }
        EventKind::Transition(transition) => {
            if let Some(control) = transition_control(transition, state) {
                let _ = event_tx.send(control.into()).await;
            }
        }
    }
}

fn transition_control(
    transition: &SessionTransition,
    state: &mut AdapterState,
) -> Option<UiControl> {
    Some(match transition {
        SessionTransition::SessionChanged { session_id } => {
            if state.first_session_changed {
                state.first_session_changed = false;
            } else {
                state.suppress_mode_previous = true;
            }
            UiControl::SessionChanged {
                session_id: session_id.clone(),
            }
        }
        SessionTransition::HistoryRestored { entries } => UiControl::HistoryRestored {
            entries: entries.clone(),
        },
        SessionTransition::Rewound { entries, prompt } => UiControl::Rewound {
            entries: entries.clone(),
            prompt: prompt.clone(),
        },
        SessionTransition::ModeChanged { mode } => {
            let previous = if state.suppress_mode_previous {
                state.suppress_mode_previous = false;
                None
            } else if state.last_mode != *mode {
                Some(state.last_mode)
            } else {
                None
            };
            state.last_mode = *mode;
            UiControl::ModeChanged {
                mode: *mode,
                previous,
            }
        }
        SessionTransition::ModelChanged {
            model,
            supports_reasoning,
        } => UiControl::ModelChanged {
            model: model.clone(),
            supports_reasoning: *supports_reasoning,
        },
        SessionTransition::ReasoningEffortChanged { effort } => {
            UiControl::ReasoningEffortChanged { effort: *effort }
        }
        SessionTransition::QueueUpdated { items, paused } => UiControl::QueueUpdated {
            items: items.clone(),
            paused: *paused,
        },
        SessionTransition::SkillLoaded {
            name,
            content,
            truncated,
        } => UiControl::SkillLoaded {
            name: name.clone(),
            content: content.clone(),
            truncated: *truncated,
        },
        SessionTransition::AttachmentAdded {
            path,
            media_type,
            width,
            height,
            bytes,
            ..
        } => UiControl::AttachmentAdded {
            path: path.clone(),
            media_type: media_type.clone(),
            width: *width,
            height: *height,
            bytes: *bytes,
        },
        SessionTransition::AttachmentRemoved { path } => {
            UiControl::AttachmentRemoved { path: path.clone() }
        }
        SessionTransition::PendingInputRetracted {
            steering,
            follow_ups,
        } => UiControl::PendingInputRetracted {
            steering: steering.clone(),
            follow_ups: follow_ups.clone(),
        },
        SessionTransition::MemberMessage { target, text } => UiControl::MemberMessage {
            target: target.clone(),
            text: text.clone(),
        },
        SessionTransition::SwarmCard { name, task } => UiControl::SwarmCard {
            name: name.clone(),
            task: task.clone(),
        },
        SessionTransition::SwarmSnapshot { view } => swarm_control(view),
        SessionTransition::ProcessProgress {
            process_id,
            chunk,
            truncated,
            reset,
        } => UiControl::ProcessProgress {
            process_id: process_id.clone(),
            chunk: chunk.clone(),
            truncated: *truncated,
            reset: *reset,
        },
        SessionTransition::Processes { processes } => UiControl::ProcessSnapshot {
            entries: processes
                .iter()
                .filter(|process| matches!(process.state, ProcessState::Running))
                .map(|process| {
                    format!(
                        "{} {} {}",
                        process.id,
                        process.state.as_str(),
                        process.command
                    )
                })
                .collect(),
        },
    })
}

fn swarm_control(view: &SwarmView) -> UiControl {
    UiControl::SwarmSnapshot {
        name: view.name.clone(),
        phase: view.phase,
        budget_usd: view.budget_usd.clone(),
        spent_usd: view.spent_usd.clone(),
        posts: view
            .posts
            .iter()
            .map(|post| PostView {
                id: post.id,
                from: post.from.clone(),
                to: post.to.clone(),
                text: post.text.clone(),
                at_ms: post.at_ms,
                done: post.done,
            })
            .collect(),
        integration_branch: view.integration_branch.clone(),
    }
}

fn process_view(process: &dx_tools::ProcessSnapshot) -> ProcessView {
    ProcessView {
        id: process.id.clone(),
        command: process.command.clone(),
        state: process.state,
        exit_code: process.exit_code,
        signal: process.signal,
        elapsed_ms: process.elapsed_ms,
        total_bytes: process.total_bytes,
        truncated: process.truncated,
        output_incomplete: process.output_incomplete,
        cleanup_error: process.cleanup_error.clone(),
    }
}

fn agent_view(agent: AgentSnapshot) -> dx_tui::bridge::AgentView {
    dx_tui::bridge::AgentView {
        id: agent.id,
        name: agent.name,
        group: agent.group,
        role: agent.role,
        model: agent.model,
        turns: agent.turns,
        queued: agent.queued,
        status: agent.status,
        elapsed_ms: agent.elapsed_ms,
        steps: agent.steps,
        swarm: agent.swarm,
        worktree: agent.worktree,
        branch: agent.branch,
        report: agent.report,
    }
}

fn catalog_snapshot(snapshot: CatalogSnapshot) -> TuiCatalogSnapshot {
    match snapshot {
        CatalogSnapshot::Pending => TuiCatalogSnapshot::Pending,
        CatalogSnapshot::Loaded { models } => TuiCatalogSnapshot::Loaded {
            models: models
                .into_iter()
                .map(|model| ModelRow {
                    id: model.id,
                    name: model.name,
                    provider: model.provider,
                })
                .collect(),
        },
        CatalogSnapshot::Failed { message } => TuiCatalogSnapshot::Failed { message },
    }
}

fn mcp_snapshot(snapshot: McpSnapshot) -> TuiMcpSnapshot {
    match snapshot {
        McpSnapshot::Pending => TuiMcpSnapshot::Pending,
        McpSnapshot::Ready { servers } => TuiMcpSnapshot::Ready {
            servers: servers.into_iter().map(mcp_row).collect(),
        },
    }
}

fn mcp_row(row: McpServerRow) -> TuiMcpServerRow {
    TuiMcpServerRow {
        name: row.name,
        state: row.state,
        tools: row.tools,
        detail: row.detail,
    }
}

fn auth_kind(kind: AuthKind) -> TuiAuthKind {
    match kind {
        AuthKind::Missing => TuiAuthKind::Missing,
        AuthKind::Environment => TuiAuthKind::Environment,
        AuthKind::Stored => TuiAuthKind::Stored,
    }
}

fn auth_snapshot(snapshot: AuthSnapshot) -> TuiAuthSnapshot {
    TuiAuthSnapshot {
        openrouter: auth_kind(snapshot.openrouter),
        opencode_go: auth_kind(snapshot.opencode_go),
        chatgpt: auth_kind(snapshot.chatgpt),
    }
}

fn limits_snapshot(snapshot: LimitsSnapshot) -> TuiLimitsSnapshot {
    TuiLimitsSnapshot {
        panel_generation: snapshot.request_id,
        route: snapshot.route,
        view: match snapshot.view {
            LimitsView::Loading => TuiLimitsView::Loading,
            LimitsView::Available { windows } => TuiLimitsView::Available {
                windows: windows.into_iter().map(limit_window).collect(),
            },
            LimitsView::Unavailable { reason } => TuiLimitsView::Unavailable { reason },
            LimitsView::Failed { message } => TuiLimitsView::Failed { message },
        },
    }
}

fn limit_window(window: LimitWindow) -> TuiLimitWindow {
    TuiLimitWindow {
        name: window.name,
        unit: match window.unit {
            LimitUnit::Percent => TuiLimitUnit::Percent,
        },
        used_percent: window.used_percent,
        remaining_percent: window.remaining_percent,
        status: match window.status {
            LimitStatus::Ok => TuiLimitStatus::Ok,
            LimitStatus::RateLimited => TuiLimitStatus::RateLimited,
            LimitStatus::Unknown => TuiLimitStatus::Unknown,
        },
        reset_at: window.reset_at,
        fetched_at: window.fetched_at,
    }
}

fn session_summary(summary: SessionSummary) -> TuiSessionSummary {
    TuiSessionSummary {
        id: summary.id,
        title: summary.title,
        last_message_at: summary.last_message_at,
        project: summary.project,
        resumable: summary.resumable,
    }
}

fn skill_view(skill: SkillSummary) -> SkillView {
    SkillView {
        name: skill.name,
        description: skill.description,
        source: skill.source,
        commit: skill.commit,
        accepts_value: skill.accepts_value,
    }
}

enum CommandOutcome {
    None,
    Warning(String),
    Rejected(u64, String),
    Error(String),
    ProcessDetail {
        epoch: u64,
        id: String,
        request: u64,
        result: Result<ProcessDetail, crate::runtime::SessionError>,
    },
    ProcessStop {
        epoch: u64,
        id: String,
        result: Result<Option<ProcessState>, crate::runtime::SessionError>,
    },
    ProcessList(u64, Result<ProcessesSnapshot, crate::runtime::SessionError>),
    ProcessOutput {
        epoch: u64,
        result: Result<ProcessOutput, crate::runtime::SessionError>,
    },
    MemberHistory {
        result: Result<MemberHistory, crate::runtime::SessionError>,
    },
    UsageSnapshot {
        panel_generation: u64,
        request_generation: u64,
        result: Result<UsageSnapshotReply, crate::runtime::SessionError>,
    },
    Sessions(Result<Vec<SessionSummary>, crate::runtime::SessionError>),
    Skills(Result<Vec<SkillSummary>, crate::runtime::SessionError>),
    History(Result<Vec<String>, crate::runtime::SessionError>),
    Files(Result<Vec<String>, tokio::task::JoinError>),
}

fn dispatch(
    handle: Arc<SessionHandle>,
    command: TuiCommand,
    max_image_encoded_bytes: usize,
    clipboard: Arc<dyn ClipboardImageSource>,
    login_link: Option<Secret>,
    epoch: u64,
) -> BoxFuture<'static, CommandOutcome> {
    Box::pin(async move {
        match command {
            TuiCommand::Quit => CommandOutcome::None,
            TuiCommand::Cancel => outcome_unit(handle.cancel().await),
            TuiCommand::CancelAll => outcome_unit(handle.cancel_all().await),
            TuiCommand::Submit {
                admission,
                prompt,
                attachments,
            } => outcome_admission(
                admission,
                handle
                    .submit(crate::runtime::Prompt {
                        text: prompt,
                        attachments,
                    })
                    .await
                    .map(|_ticket| ()),
            ),
            TuiCommand::RemoveAttachment { id } => outcome_unit(handle.remove_attachment(id).await),
            TuiCommand::Steer(text) => outcome_unit(handle.steer(text).await),
            TuiCommand::Queue(text) => outcome_unit(handle.queue(text).await),
            TuiCommand::Dequeue => outcome_unit(handle.dequeue().await),
            TuiCommand::SaveApiKey { provider, key } => {
                outcome_unit(handle.save_api_key(provider, key).await)
            }
            TuiCommand::ChatGptLogin => outcome_unit(handle.chatgpt_login().await),
            TuiCommand::ChatGptOpenBrowser => match login_link {
                Some(url) => {
                    if crate::chatgpt_auth::open_browser(url.expose())
                        .await
                        .is_err()
                    {
                        CommandOutcome::Warning(
                            "could not launch the browser; open the sign-in link manually."
                                .to_owned(),
                        )
                    } else {
                        CommandOutcome::None
                    }
                }
                None => CommandOutcome::None,
            },
            TuiCommand::ChatGptPaste(key) => outcome_unit(handle.chatgpt_paste(key).await),
            TuiCommand::ChatGptCancel => outcome_unit(handle.chatgpt_cancel().await),
            TuiCommand::Logout { provider } => outcome_unit(handle.logout(provider).await),
            TuiCommand::SelectModel(row) => {
                match ModelPin::saved(row.provider.as_deref(), Some(&row.id)) {
                    Ok(pin) => match handle.set_model(pin).await {
                        Ok(()) => CommandOutcome::None,
                        Err(error) => CommandOutcome::Error(session_error_message(&error)),
                    },
                    Err(error) => CommandOutcome::Error(error),
                }
            }
            TuiCommand::SetReasoningEffort(effort) => {
                outcome_unit(handle.set_reasoning_effort(effort).await)
            }
            TuiCommand::SetMode(mode) => outcome_unit(handle.set_mode(mode).await),
            TuiCommand::Attach {
                path,
                bytes,
                media_type,
            } => {
                let input = match (path, bytes) {
                    (Some(path), _) => Some(AttachmentInput::Path(path.into())),
                    (None, Some(bytes)) => Some(AttachmentInput::Bytes { bytes, media_type }),
                    (None, None) => None,
                };
                match input {
                    Some(input) => match handle.attach(epoch, input).await {
                        Ok(_) => CommandOutcome::None,
                        Err(error) => CommandOutcome::Warning(error.to_string()),
                    },
                    None => CommandOutcome::Warning("no image data was provided".to_owned()),
                }
            }
            TuiCommand::PasteClipboard => {
                let read = tokio::task::spawn_blocking(move || {
                    clipboard.read_image(max_image_encoded_bytes)
                })
                .await;
                match read {
                    Ok(Ok(image)) => match handle
                        .attach(
                            epoch,
                            AttachmentInput::Bytes {
                                bytes: image.bytes,
                                media_type: Some(image.media_type),
                            },
                        )
                        .await
                    {
                        Ok(_) => CommandOutcome::None,
                        Err(error) => CommandOutcome::Warning(error.to_string()),
                    },
                    Ok(Err(error)) => {
                        if error.is_silent() {
                            CommandOutcome::None
                        } else {
                            CommandOutcome::Warning(error.to_string())
                        }
                    }
                    Err(error) => {
                        CommandOutcome::Warning(format!("clipboard read failed: {error}"))
                    }
                }
            }
            TuiCommand::NewSession { mode, seed } => {
                outcome_unit(handle.new_session(mode, seed).await)
            }
            TuiCommand::ResumeSession(id) => match SessionId::parse(&id) {
                Ok(id) => match handle.resume(id).await {
                    Ok(()) => CommandOutcome::None,
                    Err(error) => CommandOutcome::Error(session_error_message(&error)),
                },
                Err(error) => CommandOutcome::Warning(error.to_string()),
            },
            TuiCommand::LoadHistory => CommandOutcome::History(handle.prompt_history().await),
            TuiCommand::Fork => outcome_unit(handle.fork().await),
            TuiCommand::Handoff => outcome_unit(handle.handoff().await),
            TuiCommand::Btw { id, question } => outcome_unit(handle.btw(id, question).await),
            TuiCommand::BtwCancel(id) => outcome_unit(handle.btw_cancel(id).await),
            TuiCommand::ListSessions => CommandOutcome::Sessions(handle.list_sessions().await),
            TuiCommand::ActivateSkill {
                admission,
                name,
                value,
            } => outcome_admission(admission, handle.activate_skill(name, value).await),
            TuiCommand::ProcessList => {
                CommandOutcome::ProcessList(epoch, handle.processes_snapshot().await)
            }
            TuiCommand::ProcessView(id) => {
                let result = handle.process_output(id).await;
                CommandOutcome::ProcessOutput { epoch, result }
            }
            TuiCommand::InspectProcess { request, id } => CommandOutcome::ProcessDetail {
                epoch,
                id: id.clone(),
                request,
                result: handle.inspect_process(id).await,
            },
            TuiCommand::ProcessStop(id) => {
                let result = handle.stop_process(id.clone()).await;
                match result {
                    Ok(()) => {
                        let state = handle.processes_snapshot().await.ok().and_then(|snapshot| {
                            snapshot
                                .processes
                                .into_iter()
                                .find(|process| process.id == id)
                                .map(|process| process.state)
                        });
                        CommandOutcome::ProcessStop {
                            epoch,
                            id,
                            result: Ok(state),
                        }
                    }
                    Err(error) => CommandOutcome::ProcessStop {
                        epoch,
                        id,
                        result: Err(error),
                    },
                }
            }
            TuiCommand::OpenMember { agent } => {
                let result = handle.member_history(agent).await;
                CommandOutcome::MemberHistory { result }
            }
            TuiCommand::UsageLimits { panel_generation } => {
                outcome_unit(handle.open_usage_limits(panel_generation).await)
            }
            TuiCommand::UsageLimitsClosed { panel_generation } => {
                outcome_unit(handle.close_usage_limits(panel_generation).await)
            }
            TuiCommand::UsageSnapshot {
                panel_generation,
                request_generation,
                scope,
            } => CommandOutcome::UsageSnapshot {
                panel_generation,
                request_generation,
                result: handle.usage_snapshot(scope).await,
            },
            TuiCommand::Swarm(command) => outcome_unit(handle.swarm(command).await),
            TuiCommand::MessageMember { target, text } => {
                outcome_unit(handle.message_member(target, text).await)
            }
            TuiCommand::Rewind { user_index } => outcome_unit(handle.rewind(user_index).await),
        }
    })
}

fn refusal(admission: Option<u64>, message: String) -> UiEvent {
    match admission {
        Some(admission) => UiControl::TurnRejected { admission, message }.into(),
        None => UiEvent::Agent(AgentEvent::Warning { message }),
    }
}

fn outcome_admission(
    admission: Option<u64>,
    result: Result<(), crate::runtime::SessionError>,
) -> CommandOutcome {
    match (admission, result) {
        (Some(id), Err(error)) => CommandOutcome::Rejected(id, session_error_message(&error)),
        (_, result) => outcome_unit(result),
    }
}

fn outcome_unit(result: Result<(), crate::runtime::SessionError>) -> CommandOutcome {
    match result {
        Ok(()) => CommandOutcome::None,
        Err(error) => CommandOutcome::Warning(session_error_message(&error)),
    }
}

/// The domain message a command failure reports without the typed error's
/// storage-facing prefix.
fn session_error_message(error: &crate::runtime::SessionError) -> String {
    use crate::runtime::SessionError;

    match error {
        SessionError::InvalidInput(message)
        | SessionError::Busy(message)
        | SessionError::Locked(message)
        | SessionError::Storage(message)
        | SessionError::Failed(message) => message.clone(),
        other => other.to_string(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_outcome(
    outcome: CommandOutcome,
    event_tx: &mpsc::Sender<UiEvent>,
    process_detail_tx: &mpsc::Sender<TuiVersioned<ProcessReply>>,
    sessions_tx: &watch::Sender<TuiSessionSnapshot>,
    skills_tx: &watch::Sender<TuiSkillsSnapshot>,
    history_tx: &watch::Sender<dx_tui::bridge::HistorySnapshot>,
    files_tx: &watch::Sender<dx_tui::bridge::ProjectFilesSnapshot>,
    process_tx: &dx_tui::bridge::ScopedSender<TuiProcessSnapshot>,
    file_scan_running: &mut bool,
    current_epoch: u64,
) {
    match outcome {
        CommandOutcome::None => {}
        CommandOutcome::Rejected(id, message) => {
            let _ = event_tx.send(refusal(Some(id), message)).await;
        }
        CommandOutcome::Warning(message) => {
            let _ = event_tx
                .send(UiEvent::Agent(AgentEvent::Warning { message }))
                .await;
        }
        CommandOutcome::Error(message) => {
            let _ = event_tx
                .send(UiEvent::Agent(AgentEvent::Error { message }))
                .await;
        }
        CommandOutcome::ProcessDetail {
            epoch,
            id,
            request,
            result,
        } => {
            let text = match result {
                Ok(detail) if detail.epoch == epoch => detail.text,
                Ok(_) => return,
                Err(error) => error.to_string(),
            };
            let reply = ProcessReply::Detail(TuiProcessDetail { request, id, text });
            let _ = process_detail_tx
                .send(TuiVersioned::new(epoch, reply))
                .await;
        }
        CommandOutcome::ProcessStop { epoch, id, result } => {
            let (state, error) = match result {
                Ok(state) => (state, None),
                Err(error) => (None, Some(error.to_string())),
            };
            let _ = process_detail_tx
                .send(TuiVersioned::new(
                    epoch,
                    ProcessReply::Stop { id, state, error },
                ))
                .await;
        }
        CommandOutcome::ProcessList(epoch, _) | CommandOutcome::ProcessOutput { epoch, .. }
            if epoch != current_epoch => {}
        CommandOutcome::ProcessList(epoch, result) => match result {
            Ok(snapshot) => {
                let views = snapshot
                    .processes
                    .iter()
                    .map(process_view)
                    .collect::<Vec<_>>();
                let _ = process_tx.send_at(epoch, TuiProcessSnapshot::Loaded { processes: views });
            }
            Err(error) => {
                let _ = event_tx
                    .send(UiEvent::Agent(AgentEvent::Warning {
                        message: error.to_string(),
                    }))
                    .await;
            }
        },
        CommandOutcome::ProcessOutput { result, .. } => match result {
            Ok(output) => {
                let _ = event_tx
                    .send(
                        UiControl::ProcessOutput {
                            process_id: output.process_id,
                            chunk: output.chunk,
                            truncated: output.truncated,
                        }
                        .into(),
                    )
                    .await;
            }
            Err(error) => {
                let _ = event_tx
                    .send(UiEvent::Agent(AgentEvent::Warning {
                        message: error.to_string(),
                    }))
                    .await;
            }
        },
        CommandOutcome::MemberHistory { result } => match result {
            Ok(history) => {
                let _ = event_tx
                    .send(
                        UiControl::MemberHistory {
                            session_id: history.session_id,
                            agent: history.agent,
                            entries: history.entries,
                            usage: history.usage,
                        }
                        .into(),
                    )
                    .await;
            }
            Err(error) => {
                let _ = event_tx
                    .send(UiEvent::Agent(AgentEvent::Warning {
                        message: error.to_string(),
                    }))
                    .await;
            }
        },
        CommandOutcome::UsageSnapshot {
            panel_generation,
            request_generation,
            result,
        } => match result {
            Ok(reply) => {
                let _ = event_tx
                    .send(
                        UiControl::UsageSnapshot {
                            panel_generation,
                            request_generation,
                            scope: reply.scope,
                            result: reply.result,
                        }
                        .into(),
                    )
                    .await;
            }
            Err(error) => {
                let _ = event_tx
                    .send(UiEvent::Agent(AgentEvent::Warning {
                        message: error.to_string(),
                    }))
                    .await;
            }
        },
        CommandOutcome::Sessions(result) => match result {
            Ok(sessions) => {
                let _ = sessions_tx.send(TuiSessionSnapshot::Loaded {
                    sessions: sessions.into_iter().map(session_summary).collect(),
                });
            }
            Err(error) => {
                let _ = event_tx
                    .send(UiEvent::Agent(AgentEvent::Warning {
                        message: error.to_string(),
                    }))
                    .await;
            }
        },
        CommandOutcome::Skills(result) => match result {
            Ok(skills) => {
                let _ = skills_tx.send(TuiSkillsSnapshot {
                    loaded: true,
                    skills: skills.into_iter().map(skill_view).collect(),
                });
            }
            Err(error) => {
                let _ = event_tx
                    .send(UiEvent::Agent(AgentEvent::Warning {
                        message: error.to_string(),
                    }))
                    .await;
            }
        },
        CommandOutcome::History(result) => match result {
            Ok(prompts) => {
                let _ = history_tx.send(dx_tui::bridge::HistorySnapshot {
                    loaded: true,
                    prompts,
                });
            }
            Err(error) => {
                let _ = event_tx
                    .send(UiEvent::Agent(AgentEvent::Warning {
                        message: error.to_string(),
                    }))
                    .await;
            }
        },
        CommandOutcome::Files(result) => {
            *file_scan_running = false;
            match result {
                Ok(files) => {
                    let _ = files_tx.send(dx_tui::bridge::ProjectFilesSnapshot {
                        loaded: true,
                        files,
                    });
                }
                Err(error) => {
                    let _ = event_tx
                        .send(UiEvent::Agent(AgentEvent::Warning {
                            message: format!("project file scan failed: {error}"),
                        }))
                        .await;
                }
            }
        }
    }
}

/// How a provider failure the agent reported verbatim is shown to the user.
fn provider_failure_message(route: &str, category: dx_core::error::ProviderFailure) -> String {
    use dx_core::error::ProviderFailure;
    let (headline, explanation, next) = match category {
        ProviderFailure::QuotaExhausted => (
            "Quota exhausted",
            "The provider reported a usage or capacity limit.",
            "Check the route's usage limits.",
        ),
        ProviderFailure::CreditsExhausted => (
            "Credits exhausted",
            "The provider reported that the account is out of credits.",
            "Check the route's credit balance.",
        ),
        ProviderFailure::PolicyBlocked => (
            "Policy blocked",
            "The provider blocked this request under its policy or eligibility rules.",
            "Review the route's policy or account settings.",
        ),
        ProviderFailure::ContextOverflow => (
            "Context overflow",
            "The provider rejected the request because it exceeds the model context window.",
            "Compact or start a new session, or choose a model with a larger window.",
        ),
    };

    format!("{headline} · {route}\n{explanation} {next}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{
        OpenTarget, open,
        tests::{
            Fixture,
            migrated::{create_journal, fork_png},
        },
    };
    use dx_openai::test_support::{FakeServer, Reply};
    use std::time::Duration;

    struct GatedClipboard {
        entered: tokio::sync::Semaphore,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl ClipboardImageSource for GatedClipboard {
        fn read_image(&self, _: usize) -> Result<dx_tui::ClipboardImage, dx_tui::ClipboardError> {
            self.entered.add_permits(1);
            let _ = self.release.lock().unwrap().recv();
            Ok(dx_tui::ClipboardImage {
                bytes: fork_png(),
                media_type: "image/png".into(),
            })
        }
    }

    async fn next_session(bridge: &mut dx_tui::TuiBridge) -> String {
        loop {
            if let UiEvent::Control(UiControl::SessionChanged { session_id }) =
                bridge.event_rx.recv().await.unwrap()
            {
                return session_id;
            }
        }
    }

    enum Case {
        Clipboard { resume: bool },
        Admission { saturated: bool, skill: bool },
    }

    async fn adapter_case(case: Case) {
        let server =
            FakeServer::start(vec![Reply::json(r#"{"data":[{"id":"vendor/model-a"}]}"#)]).await;
        let fixture = Fixture::new();
        let target = create_journal(&fixture, Vec::new()).await;
        let settings = fixture.settings(server.base_url(), Mode::Coding);
        let (handle, events) = open(fixture.options(&settings, OpenTarget::New { lazy: true }))
            .await
            .unwrap();
        let handle = Arc::new(handle);
        let (mut bridge, endpoints) = dx_tui::bridge();
        let (release, rx) = std::sync::mpsc::channel();
        let source = Arc::new(GatedClipboard {
            entered: tokio::sync::Semaphore::new(0),
            release: std::sync::Mutex::new(rx),
        });
        let adapter = tokio::spawn(run(
            Arc::clone(&handle),
            events,
            endpoints,
            Watches::subscribe(&handle),
            1024 * 1024,
            source.clone(),
        ));
        let first = next_session(&mut bridge).await;
        match case {
            Case::Clipboard { resume } => {
                bridge.command_tx.send(TuiCommand::PasteClipboard).unwrap();
                source.entered.acquire().await.unwrap().forget();
                bridge
                    .command_tx
                    .send(if resume {
                        TuiCommand::ResumeSession(target.to_string())
                    } else {
                        TuiCommand::NewSession {
                            mode: None,
                            seed: None,
                        }
                    })
                    .unwrap();
                let next = next_session(&mut bridge).await;
                let dir = fixture.paths.attachment_dir(&next);
                let existed = dir.exists();
                let journal = fixture.paths.journal_path(&next);
                let read_journal = || {
                    journal
                        .try_exists()
                        .unwrap()
                        .then(|| std::fs::read(&journal).unwrap())
                };
                let before = read_journal();
                drop(release);
                loop {
                    match bridge.event_rx.recv().await.unwrap() {
                        UiEvent::Control(UiControl::AttachmentAdded { .. }) => {
                            panic!("clipboard attached to replacement session")
                        }
                        UiEvent::Agent(AgentEvent::Warning { message })
                            if message.contains("session changed") =>
                        {
                            break;
                        }
                        _ => {}
                    }
                }
                assert_eq!(read_journal(), before);
                assert_eq!(dir.exists(), existed);
                if existed {
                    assert!(std::fs::read_dir(dir).unwrap().next().is_none());
                }
            }
            Case::Admission { saturated, skill } => {
                if saturated {
                    bridge.skills_rx.changed().await.unwrap();
                    bridge.files_rx.changed().await.unwrap();
                    bridge.sessions_rx.changed().await.unwrap();
                    for _ in 0..MAX_IN_FLIGHT {
                        bridge.command_tx.send(TuiCommand::PasteClipboard).unwrap();
                        source.entered.acquire().await.unwrap().forget();
                    }
                }
                let mut state = dx_tui::AppState::new(dx_tui::Header {
                    model: "vendor/model-a".into(),
                    mode: Mode::Coding,
                    session_id: first,
                    project_root: settings.root.path.clone(),
                    launch_dir: settings.root.path.clone(),
                    version: "test".into(),
                    branch: None,
                });
                let draft = if skill {
                    "/skill absent value"
                } else {
                    "prompt"
                };
                if skill {
                    state.send_skill(
                        &bridge.command_tx,
                        "absent",
                        Some("value".into()),
                        "absent value",
                    );
                } else {
                    state.set_input(draft);
                    state.input.insert_attachment("stale");
                    state.send_prompt(&bridge.command_tx, draft.to_owned());
                }
                assert!(state.busy);
                loop {
                    let event = bridge.event_rx.recv().await.unwrap();
                    let refused =
                        if let UiEvent::Control(UiControl::TurnRejected { message, .. }) = &event {
                            assert_eq!(message.contains("queue is full"), saturated, "{message}");
                            true
                        } else {
                            false
                        };
                    state.apply_event(event);
                    if refused {
                        break;
                    }
                }
                assert!(!state.busy, "rejected admission left composer busy");
                assert_eq!(state.input(), draft);
                if !skill {
                    assert_eq!(state.input.attachment_ids(), ["stale"]);
                }
                drop(release);
            }
        }
        drop(bridge);
        adapter.await.unwrap();
        handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn clipboard_is_bound_to_source_across_new_and_resume() {
        for resume in [false, true] {
            tokio::time::timeout(
                Duration::from_secs(8),
                adapter_case(Case::Clipboard { resume }),
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn adapter_rejects_stale_prompt_and_failed_skill() {
        for skill in [false, true] {
            tokio::time::timeout(
                Duration::from_secs(8),
                adapter_case(Case::Admission {
                    saturated: false,
                    skill,
                }),
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn saturated_adapter_releases_awaiting() {
        for skill in [false, true] {
            tokio::time::timeout(
                Duration::from_secs(8),
                adapter_case(Case::Admission {
                    saturated: true,
                    skill,
                }),
            )
            .await
            .unwrap();
        }
    }
}
