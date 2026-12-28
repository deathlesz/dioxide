//! Terminal command admission, display projections and ordered session consumption.
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use futures_util::future::BoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use tokio::sync::{Notify, mpsc, watch};

use crate::bridge::{
    ContextSnapshot as TuiContextSnapshot, McpAction, ProcessDetail as TuiProcessDetail,
    ProcessReply, ProcessSnapshot as TuiProcessSnapshot, SessionSnapshot as TuiSessionSnapshot,
    SkillsSnapshot as TuiSkillsSnapshot, TasksSnapshot as TuiTasksSnapshot, TuiCommand, UiControl,
    UiEvent, Versioned as TuiVersioned,
};
use crate::clipboard::{ClipboardImageSource, SystemClipboard};
use crate::state::PostView;
use crate::state::ViewKey;
use dx_core::event::{AgentEvent, ProcessState};
use dx_core::policy::Mode;

use dx_session::SessionHandle;
use dx_session::SessionId;
use dx_session::model_select::ModelPin;
use dx_session::runtime::SessionEvents;
use dx_session::runtime::requests::{
    AttachmentInput, MemberHistory, ProcessDetail, SessionSummary, SkillCatalogSnapshot, SwarmView,
    UsageSnapshotReply,
};
use dx_session::runtime::stream::{EventKind, SessionEvent, SessionTransition};
use dx_session::runtime::subscriptions::{
    AgentsSnapshot, AuthSnapshot, CatalogSnapshot, ChatGptLoginSnapshot, ContextSnapshot,
    LimitsSnapshot, McpSnapshot, ProcessesSnapshot, ReasoningSnapshot, SideAnswerSnapshot,
    TasksSnapshot, Versioned,
};

fn browser_command(
    program: &str,
    url: &str,
    inherited: impl IntoIterator<Item = std::ffi::OsString>,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    command
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for variable in dx_core::CREDENTIAL_VARIABLES {
        command.env_remove(variable);
    }
    for name in inherited {
        if name.to_str().is_some_and(dx_core::is_credential_variable) {
            command.env_remove(name);
        }
    }
    command
}

pub async fn open_browser(url: &str) -> std::io::Result<()> {
    let mut command = browser_command("xdg-open", url, std::env::vars_os().map(|(name, _)| name));
    let mut child = command.spawn()?;
    match tokio::time::timeout(std::time::Duration::from_secs(1), child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(result) => result.and(Err(std::io::Error::other("browser helper failed"))),
        Err(_) => {
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
            Ok(())
        }
    }
}

/// Opens a trusted sign-in link, with an injectable implementation for tests.
#[async_trait::async_trait]
pub trait BrowserOpener: Send + Sync {
    async fn open(&self, url: &str) -> std::io::Result<()>;
}

/// Opens sign-in links through the system browser helper.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemBrowser;

#[async_trait::async_trait]
impl BrowserOpener for SystemBrowser {
    async fn open(&self, url: &str) -> std::io::Result<()> {
        open_browser(url).await
    }
}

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
    chatgpt_login: watch::Receiver<Versioned<Option<ChatGptLoginSnapshot>>>,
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

#[cfg(test)]
mod dispatch_gate {
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    use tokio::sync::oneshot;

    struct Gate {
        key: String,
        entered: Mutex<Option<oneshot::Sender<()>>>,
        release: Mutex<Option<oneshot::Receiver<()>>>,
    }

    static GATES: OnceLock<Mutex<Vec<Arc<Gate>>>> = OnceLock::new();

    /// Park the next dispatch whose session and command variant match `key`.
    pub(super) fn arm(key: String) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let gate = Arc::new(Gate {
            key,
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(Some(release_rx)),
        });
        GATES
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(gate);

        (entered_rx, release_tx)
    }

    pub(super) async fn wait(key: &str) {
        let gate = {
            let mut guard = GATES
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let position = guard.iter().position(|gate| gate.key == key);
            position.map(|position| guard.remove(position))
        };
        let Some(gate) = gate else {
            return;
        };
        if let Some(entered) = gate
            .entered
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
        {
            let _ = entered.send(());
        }
        let release = gate
            .release
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        if let Some(release) = release {
            let _ = tokio::time::timeout(Duration::from_secs(30), release).await;
        }
    }
}

#[cfg(test)]
fn dispatch_gate_key(session_id: &str, command: &TuiCommand) -> Option<String> {
    let label = match command {
        TuiCommand::Submit { .. } => "Submit",
        TuiCommand::Queue(_) => "Queue",
        TuiCommand::ActivateSkill { .. } => "ActivateSkill",
        TuiCommand::ChatGptLogin { .. } => "ChatGptLogin",
        TuiCommand::ChatGptCancel { .. } => "ChatGptCancel",
        TuiCommand::Cancel => "Cancel",
        _ => return None,
    };
    Some(format!("{session_id}:{label}"))
}

/// One terminal command waiting for its turn in submission order.
struct QueuedCommand {
    command: TuiCommand,
    epoch: u64,
}

/// Commands whose effects depend on earlier state changes must reach the
/// runtime in the order the terminal produced them. Queries and blocking
/// attachment reads stay concurrent so the interface never stalls behind them.
fn is_ordered_command(command: &TuiCommand) -> bool {
    match command {
        TuiCommand::Submit { .. }
        | TuiCommand::RemoveAttachment { .. }
        | TuiCommand::Steer(_)
        | TuiCommand::Queue(_)
        | TuiCommand::Dequeue
        | TuiCommand::SaveApiKey { .. }
        | TuiCommand::SaveLitellm { .. }
        | TuiCommand::ChatGptLogin { .. }
        | TuiCommand::ChatGptPaste { .. }
        | TuiCommand::ChatGptCancel { .. }
        | TuiCommand::Logout { .. }
        | TuiCommand::RetryCatalog
        | TuiCommand::RecordOnboarding { .. }
        | TuiCommand::Cancel
        | TuiCommand::CancelAll
        | TuiCommand::SelectModel(_)
        | TuiCommand::FinishOnboardingModel(_)
        | TuiCommand::SetReasoningEffort(_)
        | TuiCommand::SetMode(_)
        | TuiCommand::NewSession { .. }
        | TuiCommand::ResumeSession(_)
        | TuiCommand::DeleteSession { .. }
        | TuiCommand::Fork
        | TuiCommand::Compact
        | TuiCommand::CompactMember { .. }
        | TuiCommand::Handoff
        | TuiCommand::Btw { .. }
        | TuiCommand::BtwCancel(_)
        | TuiCommand::ActivateSkill { .. }
        | TuiCommand::ProcessStop(_)
        | TuiCommand::McpAction { .. }
        | TuiCommand::UsageLimits { .. }
        | TuiCommand::UsageLimitsClosed { .. }
        | TuiCommand::Swarm(_)
        | TuiCommand::MessageMember { .. }
        | TuiCommand::Rewind { .. } => true,
        TuiCommand::Attach { .. }
        | TuiCommand::PasteClipboard
        | TuiCommand::LoadHistory
        | TuiCommand::ListSessions
        | TuiCommand::ProcessList
        | TuiCommand::InspectProcess { .. }
        | TuiCommand::CancelMemberCompaction { .. }
        | TuiCommand::OpenMember { .. }
        | TuiCommand::UsageSnapshot { .. }
        | TuiCommand::Quit => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OrderedCompaction {
    Root,
    Member(String),
}

fn start_next_ordered(
    handle: &Arc<SessionHandle>,
    ordered: &mut VecDeque<QueuedCommand>,
    ordered_in_flight: &mut Option<BoxFuture<'static, CommandOutcome>>,
    max_image_encoded_bytes: usize,
    clipboard: &Arc<dyn ClipboardImageSource>,
    ordered_compaction: &mut Option<OrderedCompaction>,
) {
    if ordered_in_flight.is_some() {
        return;
    }
    let Some(next) = ordered.pop_front() else {
        *ordered_compaction = None;
        return;
    };
    *ordered_compaction = match &next.command {
        TuiCommand::Compact => Some(OrderedCompaction::Root),
        TuiCommand::CompactMember { agent } => Some(OrderedCompaction::Member(agent.clone())),
        _ => None,
    };
    *ordered_in_flight = Some(dispatch(
        Arc::clone(handle),
        next.command,
        max_image_encoded_bytes,
        Arc::clone(clipboard),
        next.epoch,
    ));
}

/// Shared cancellation ordering between the outer control loop and the adapter
/// loop. The adapter claims a cancellation and queues it behind earlier submitted
/// commands; the outer loop only bypasses that queue when display forwarding is
/// blocked and the adapter cannot poll control itself.
struct SignalControl {
    display_blocked: AtomicBool,
    display_blocked_notify: Notify,
    cancel_handled: AtomicU64,
    #[cfg(test)]
    display_gate_key: String,
    #[cfg(test)]
    outer_cancel_observed: AtomicU64,
}

impl SignalControl {
    fn new(session_id: &str) -> Self {
        #[cfg(not(test))]
        let _ = session_id;
        Self {
            display_blocked: AtomicBool::new(false),
            display_blocked_notify: Notify::new(),
            cancel_handled: AtomicU64::new(0),
            #[cfg(test)]
            display_gate_key: session_id.to_owned(),
            #[cfg(test)]
            outer_cancel_observed: AtomicU64::new(0),
        }
    }
}

impl Default for SignalControl {
    fn default() -> Self {
        Self::new("")
    }
}

async fn send_display_event(
    event_tx: &mpsc::Sender<UiEvent>,
    control: &SignalControl,
    event: UiEvent,
) {
    #[cfg(test)]
    dispatch_gate::wait(&format!("{}:display", control.display_gate_key)).await;
    match event_tx.try_send(event) {
        Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => {}
        Err(mpsc::error::TrySendError::Full(event)) => {
            control.display_blocked.store(true, Ordering::Release);
            control.display_blocked_notify.notify_one();
            let _ = event_tx.send(event).await;
            control.display_blocked.store(false, Ordering::Release);
        }
    }
}

/// Admission and dispatch for one received terminal command.
struct CommandAdmission<'a> {
    handle: &'a Arc<SessionHandle>,
    in_flight: &'a mut FuturesUnordered<BoxFuture<'static, CommandOutcome>>,
    ordered: &'a mut VecDeque<QueuedCommand>,
    ordered_in_flight: &'a mut Option<BoxFuture<'static, CommandOutcome>>,
    max_image_encoded_bytes: usize,
    clipboard: &'a Arc<dyn ClipboardImageSource>,
    event_tx: &'a mpsc::Sender<UiEvent>,
    control: &'a SignalControl,
    skills_generation: &'a mut u64,
    ordered_compaction: &'a mut Option<OrderedCompaction>,
}

impl CommandAdmission<'_> {
    /// Returns true when the command asks the adapter to exit.
    async fn accept(&mut self, command: TuiCommand, epoch_number: u64) -> bool {
        if matches!(command, TuiCommand::Quit) {
            return true;
        }
        let pending_actions = self.in_flight.len()
            + self.ordered.len()
            + usize::from(self.ordered_in_flight.is_some());
        if pending_actions >= MAX_IN_FLIGHT {
            let (admission, epoch, agent) = match &command {
                TuiCommand::Submit { admission, .. } => (*admission, epoch_number, None),
                TuiCommand::ActivateSkill {
                    admission,
                    epoch,
                    agent,
                    ..
                } => (*admission, *epoch, agent.clone()),
                _ => (None, epoch_number, None),
            };
            let message = "the terminal action queue is full; command refused".to_owned();
            send_display_event(
                self.event_tx,
                self.control,
                refusal(admission, epoch, agent, message),
            )
            .await;
            return false;
        }
        if let TuiCommand::OpenMember { view, .. } = &command
            && let Some(agent) = view.agent.clone()
            && view.epoch == epoch_number
            && self.in_flight.len() < MAX_IN_FLIGHT
        {
            *self.skills_generation = self.skills_generation.wrapping_add(1);
            let generation = *self.skills_generation;
            let epoch = view.epoch;
            let target = Some(agent.clone());
            let skills_handle = Arc::clone(self.handle);
            self.in_flight.push(Box::pin(async move {
                CommandOutcome::Skills {
                    epoch,
                    target,
                    generation,
                    result: skills_handle.skills(Some(agent), generation).await,
                }
            }));
        }
        if is_ordered_command(&command) {
            self.ordered.push_back(QueuedCommand {
                command,
                epoch: epoch_number,
            });
            start_next_ordered(
                self.handle,
                self.ordered,
                self.ordered_in_flight,
                self.max_image_encoded_bytes,
                self.clipboard,
                self.ordered_compaction,
            );
        } else {
            self.in_flight.push(dispatch(
                Arc::clone(self.handle),
                command,
                self.max_image_encoded_bytes,
                Arc::clone(self.clipboard),
                epoch_number,
            ));
        }
        false
    }

    async fn signal_cancel(&mut self, epoch_number: u64) {
        if let Some(target) = self.ordered_compaction.clone() {
            // A compaction dispatch awaits the summary and blocks the ordered
            // queue, so bypass it with the same direct cancellation Esc uses.
            match target {
                OrderedCompaction::Root => {
                    let _ = self.handle.cancel().await;
                }
                OrderedCompaction::Member(agent) => {
                    let _ = self.handle.cancel_member_compaction(agent).await;
                }
            }
            return;
        }
        self.ordered.push_back(QueuedCommand {
            command: TuiCommand::Cancel,
            epoch: epoch_number,
        });
        start_next_ordered(
            self.handle,
            self.ordered,
            self.ordered_in_flight,
            self.max_image_encoded_bytes,
            self.clipboard,
            self.ordered_compaction,
        );
    }
}

/// Spawn the adapter loop and return its task.
pub fn spawn_session(
    handle: SessionHandle,
    events: SessionEvents,
    endpoints: crate::TuiEndpoints,
    max_image_encoded_bytes: usize,
) -> tokio::task::JoinHandle<Result<(), dx_session::runtime::SessionError>> {
    let control = Arc::new(SignalControl::new(&handle.startup_info().session_id));
    spawn_session_with_control(
        Arc::new(handle),
        events,
        endpoints,
        max_image_encoded_bytes,
        control,
    )
}

fn spawn_session_with_control(
    handle: Arc<SessionHandle>,
    events: SessionEvents,
    endpoints: crate::TuiEndpoints,
    max_image_encoded_bytes: usize,
    control: Arc<SignalControl>,
) -> tokio::task::JoinHandle<Result<(), dx_session::runtime::SessionError>> {
    let watches = Watches::subscribe(&handle);
    tokio::spawn(async move {
        let mut signals = endpoints.signal_rx.clone();
        let cancel_probe = signals.clone();
        let mut seen = crate::bridge::TerminalSignals::default();
        let forward = run(
            Arc::clone(&handle),
            events,
            endpoints,
            watches,
            max_image_encoded_bytes,
            Arc::new(SystemClipboard),
            Arc::clone(&control),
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
                    if next.cancel != seen.cancel {
                        #[cfg(test)]
                        control
                            .outer_cancel_observed
                            .store(next.cancel, Ordering::Release);
                        if control.display_blocked.load(Ordering::Acquire) {
                            let previous =
                                control.cancel_handled.swap(next.cancel, Ordering::AcqRel);
                            if previous < next.cancel {
                                handle.cancel().await?;
                            }
                        }
                    }
                    pause_requested |= next.cancel_all != seen.cancel_all;
                    seen = next;
                }
                _ = control.display_blocked_notify.notified() => {
                    let next = *cancel_probe.borrow();
                    if next.quit {
                        break;
                    }
                    if control.display_blocked.load(Ordering::Acquire) {
                        let previous = control.cancel_handled.swap(next.cancel, Ordering::AcqRel);
                        if previous < next.cancel {
                            handle.cancel().await?;
                        }
                    }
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
    endpoints: crate::TuiEndpoints,
    mut watches: Watches,
    max_image_encoded_bytes: usize,
    clipboard: Arc<dyn ClipboardImageSource>,
    control: Arc<SignalControl>,
) {
    let crate::TuiEndpoints {
        mut command_rx,
        mut signal_rx,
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
    let mut ordered = VecDeque::new();
    let mut ordered_in_flight: Option<BoxFuture<'static, CommandOutcome>> = None;
    let mut ordered_compaction: Option<OrderedCompaction> = None;
    let mut epoch_number = 1u64;
    let mut pending_cancel_drain = false;
    let mut seen_cancel = crate::bridge::TerminalSignals::default();
    let mut skills_generation = 1u64;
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
        let generation = 1;
        CommandOutcome::Skills {
            epoch: 1,
            target: None,
            generation,
            result: initial_handle.skills(None, generation).await,
        }
    }));

    let project_root = handle.startup_info().project_root.clone();
    let root = project_root.clone();
    in_flight.push(Box::pin(async move {
        CommandOutcome::Files(
            tokio::task::spawn_blocking(move || crate::files::project_files(&root)).await,
        )
    }));

    loop {
        if pending_cancel_drain {
            pending_cancel_drain = false;
            let mut admission = CommandAdmission {
                handle: &handle,
                in_flight: &mut in_flight,
                ordered: &mut ordered,
                ordered_in_flight: &mut ordered_in_flight,
                max_image_encoded_bytes,
                clipboard: &clipboard,
                event_tx: &event_tx,
                control: &control,
                skills_generation: &mut skills_generation,
                ordered_compaction: &mut ordered_compaction,
            };
            let mut quit = false;
            while let Ok(command) = command_rx.try_recv() {
                if admission.accept(command, epoch_number).await {
                    quit = true;
                    break;
                }
            }
            if quit {
                break;
            }
            admission.signal_cancel(epoch_number).await;
            continue;
        }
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
                        forward_record(&record, &event_tx, &control, &mut adapter_state).await;
                        if matches!(
                            &record.kind,
                            EventKind::Transition(SessionTransition::SessionChanged { .. })
                        ) && in_flight.len() < MAX_IN_FLIGHT
                        {
                            skills_generation = skills_generation.wrapping_add(1);
                            let generation = skills_generation;
                            let epoch = epoch_number;
                            let skills_handle = Arc::clone(&handle);
                            in_flight.push(Box::pin(async move {
                                CommandOutcome::Skills {
                                    epoch,
                                    target: None,
                                    generation,
                                    result: skills_handle.skills(None, generation).await,
                                }
                            }));
                            let sessions_handle = Arc::clone(&handle);
                            in_flight.push(Box::pin(async move {
                                CommandOutcome::Sessions(sessions_handle.list_sessions().await)
                            }));
                        }
                        if finished && !file_scan_running {
                            file_scan_running = true;
                            let root = project_root.clone();
                            in_flight.push(Box::pin(async move {
                                CommandOutcome::Files(tokio::task::spawn_blocking(move || crate::files::project_files(&root)).await)
                            }));
                        }
                    }
                    None => break,
                }
            }

            outcome = in_flight.next(), if !in_flight.is_empty() => {
                if let Some(outcome) = outcome {
                    let current_mcp = watches.mcp.borrow().value.clone();
                    apply_outcome(
                        outcome,
                        OutcomeContext {
                            event_tx: &event_tx,
                            process_detail_tx: &process_detail_tx,
                            sessions_tx: &sessions_tx,
                            skills_tx: &skills_tx,
                            history_tx: &history_tx,
                            files_tx: &files_tx,
                            process_tx: &process_tx,
                            file_scan_running: &mut file_scan_running,
                            current_epoch: epoch_number,
                            current_mcp: &current_mcp,
                            control: &control,
                        },
                    )
                    .await;
                }
            }

            outcome = async {
                ordered_in_flight
                    .as_mut()
                    .expect("ordered future checked present")
                    .await
            }, if ordered_in_flight.is_some() => {
                ordered_in_flight = None;
                ordered_compaction = None;
                let current_mcp = watches.mcp.borrow().value.clone();
                apply_outcome(
                    outcome,
                    OutcomeContext {
                        event_tx: &event_tx,
                        process_detail_tx: &process_detail_tx,
                        sessions_tx: &sessions_tx,
                        skills_tx: &skills_tx,
                        history_tx: &history_tx,
                        files_tx: &files_tx,
                        process_tx: &process_tx,
                        file_scan_running: &mut file_scan_running,
                        current_epoch: epoch_number,
                        current_mcp: &current_mcp,
                        control: &control,
                    },
                )
                .await;
                start_next_ordered(
                    &handle,
                    &mut ordered,
                    &mut ordered_in_flight,
                    max_image_encoded_bytes,
                    &clipboard,
                    &mut ordered_compaction,
                );
            }

            command = command_rx.recv() => {
                let Some(command) = command else { break; };
                let mut admission = CommandAdmission {
                    handle: &handle,
                    in_flight: &mut in_flight,
                    ordered: &mut ordered,
                    ordered_in_flight: &mut ordered_in_flight,
                    max_image_encoded_bytes,
                    clipboard: &clipboard,
                    event_tx: &event_tx,
                    control: &control,
                    skills_generation: &mut skills_generation,
                    ordered_compaction: &mut ordered_compaction,
                };
                if admission.accept(command, epoch_number).await {
                    break;
                }
            }

            changed = signal_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let next = *signal_rx.borrow_and_update();
                if next.cancel != seen_cancel.cancel {
                    seen_cancel.cancel = next.cancel;
                    let previous = control.cancel_handled.swap(next.cancel, Ordering::AcqRel);
                    if previous < next.cancel {
                        pending_cancel_drain = true;
                    }
                }
            }

            () = watch_changed(&mut watches.processes) => {
                let version = watches.processes.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let views = version.value.processes;
                let _ = process_tx.send_at(
                    version.epoch,
                    TuiProcessSnapshot::Loaded { processes: views },
                );

            }
            () = watch_changed(&mut watches.agents) => {
                let version = watches.agents.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let _ = agents_tx.send_at(version.epoch,version.value);
            }
            () = watch_changed(&mut watches.tasks) => {
                let version = watches.tasks.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let tasks = version
                    .value
                    .tasks
                    .into_iter()
                    .map(|row| crate::bridge::TaskView {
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
                let _ = reasoning_tx.send_at(version.epoch,version.value);
            }
            () = watch_changed(&mut watches.catalog) => {
                let version = watches.catalog.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let _ = catalog_tx.send(version.value);
            }
            () = watch_changed(&mut watches.mcp) => {
                let version = watches.mcp.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                forward_mcp_snapshot(&version, epoch_number, &mcp_tx);
            }
            () = watch_changed(&mut watches.auth) => {
                let version = watches.auth.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let _ = auth_tx.send(version.value);
            }
            () = watch_changed(&mut watches.chatgpt_login) => {
                let version = watches.chatgpt_login.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let _ = chatgpt_login_tx.send(version.value);
            }
            () = watch_changed(&mut watches.limits) => {
                let version = watches.limits.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let _ = limits_tx.send(version.value);
            }
            () = watch_changed(&mut watches.btw) => {
                let version = watches.btw.borrow_and_update().clone();
                sync_epoch(&session_epoch, version.epoch);
                let _ = btw_tx.send(version.value);
            }
        }
    }
}

fn sync_epoch(session_epoch: &crate::bridge::SessionEpoch, target: u64) {
    while session_epoch.current() < target {
        session_epoch.advance();
    }
}

fn mcp_row_generation(snapshot: &McpSnapshot, server: &str) -> Option<u64> {
    match snapshot {
        McpSnapshot::Pending => None,
        McpSnapshot::Ready { servers } => servers
            .iter()
            .find(|row| row.name == server)
            .map(|row| row.generation),
    }
}

fn forward_mcp_snapshot(
    version: &Versioned<McpSnapshot>,
    epoch: u64,
    tx: &watch::Sender<McpSnapshot>,
) {
    if version.epoch >= epoch {
        let _ = tx.send(version.value.clone());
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
    control: &SignalControl,
    state: &mut AdapterState,
) {
    match &record.kind {
        EventKind::Agent {
            event,
            origin,
            failure,
        } => {
            let mut event = (**event).clone();
            if let Some(failure) = failure {
                let safe = provider_failure_message(failure.route(), failure.category());
                match &mut event {
                    AgentEvent::Error { message } => *message = safe,
                    AgentEvent::AgentEvent { event, .. } => {
                        if let AgentEvent::Error { message } = event.as_mut() {
                            *message = safe;
                        }
                    }
                    _ => {}
                }
            }
            let view = ViewKey {
                epoch: record.epoch,
                agent: match origin {
                    dx_session::runtime::stream::Origin::Root => None,
                    dx_session::runtime::stream::Origin::Member { agent } => {
                        Some(agent.as_ref().to_owned())
                    }
                },
            };
            send_display_event(
                event_tx,
                control,
                UiEvent::Scoped {
                    view,
                    identity: record.identity.clone(),
                    event,
                },
            )
            .await;
        }
        EventKind::Transition(transition) => {
            if let Some(update) = transition_control(transition, state) {
                send_display_event(event_tx, control, update.into()).await;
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
            invocation,
            occurrence,
            content,
            truncated,
        } => UiControl::SkillLoaded {
            invocation: invocation.clone(),
            occurrence: *occurrence,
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
                        process.name.as_ref().unwrap_or(&process.command)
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

enum CommandOutcome {
    None,
    CredentialSaved(u64),
    Compaction(Result<(), dx_session::runtime::SessionError>),
    Warning(String),
    Rejected {
        admission: u64,
        epoch: u64,
        agent: Option<String>,
        message: String,
    },
    Error(String),
    ProcessDetail {
        epoch: u64,
        id: String,
        request: u64,
        result: Result<ProcessDetail, dx_session::runtime::SessionError>,
    },
    ProcessStop {
        epoch: u64,
        id: String,
        result: Result<Option<ProcessState>, dx_session::runtime::SessionError>,
    },
    McpAction {
        epoch: u64,
        server: String,
        generation: u64,
        action: McpAction,
        result: Result<(), dx_session::runtime::SessionError>,
    },
    ProcessList(
        u64,
        Result<ProcessesSnapshot, dx_session::runtime::SessionError>,
    ),
    MemberHistory {
        agent: String,
        view: ViewKey,
        open_generation: u64,
        result: Result<MemberHistory, dx_session::runtime::SessionError>,
    },
    UsageSnapshot {
        panel_generation: u64,
        request_generation: u64,
        result: Result<UsageSnapshotReply, dx_session::runtime::SessionError>,
    },
    Sessions(Result<Vec<SessionSummary>, dx_session::runtime::SessionError>),
    DeleteSession {
        id: String,
        result: Result<(), dx_session::runtime::SessionError>,
    },
    Skills {
        epoch: u64,
        target: Option<String>,
        generation: u64,
        result: Result<SkillCatalogSnapshot, dx_session::runtime::SessionError>,
    },
    History(Result<Vec<String>, dx_session::runtime::SessionError>),
    Files(Result<Vec<String>, tokio::task::JoinError>),
    OnboardingModelSelected {
        selected: bool,
        message: Option<String>,
    },
}

fn dispatch(
    handle: Arc<SessionHandle>,
    command: TuiCommand,
    max_image_encoded_bytes: usize,
    clipboard: Arc<dyn ClipboardImageSource>,
    epoch: u64,
) -> BoxFuture<'static, CommandOutcome> {
    #[cfg(test)]
    let gate_key = dispatch_gate_key(&handle.startup_info().session_id, &command);
    Box::pin(async move {
        #[cfg(test)]
        if let Some(key) = &gate_key {
            dispatch_gate::wait(key).await;
        }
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
                epoch,
                None,
                handle
                    .submit(dx_session::runtime::Prompt {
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
            TuiCommand::SaveApiKey {
                generation,
                provider,
                key,
            } => credential_outcome(generation, handle.save_api_key(provider, key).await),
            TuiCommand::SaveLitellm {
                generation,
                url,
                key,
            } => credential_outcome(generation, handle.save_litellm(url, key).await),
            TuiCommand::ChatGptLogin { generation } => {
                outcome_unit(handle.chatgpt_login(generation).await)
            }
            TuiCommand::ChatGptPaste { generation, key } => {
                outcome_unit(handle.chatgpt_paste(generation, key).await)
            }
            TuiCommand::ChatGptCancel { generation } => {
                outcome_unit(handle.chatgpt_cancel(generation).await)
            }
            TuiCommand::Logout { provider } => outcome_unit(handle.logout(provider).await),
            TuiCommand::RetryCatalog => outcome_unit(handle.retry_catalog().await),
            TuiCommand::RecordOnboarding { status } => {
                outcome_unit(handle.record_onboarding(status).await)
            }
            TuiCommand::SelectModel(row) => {
                match ModelPin::saved(row.provider.as_deref(), Some(&row.id)) {
                    Ok(pin) => match handle.set_model(pin).await {
                        Ok(()) => CommandOutcome::None,
                        Err(error) => CommandOutcome::Error(session_error_message(&error)),
                    },
                    Err(error) => CommandOutcome::Error(error),
                }
            }
            TuiCommand::FinishOnboardingModel(row) => {
                match ModelPin::saved(row.provider.as_deref(), Some(&row.id)) {
                    Ok(pin) => match handle.set_model_with_persistence(pin).await {
                        Ok(false) => CommandOutcome::OnboardingModelSelected {
                            selected: false,
                            message: Some("default model was not saved".to_owned()),
                        },
                        Ok(true) => {
                            let warning = handle
                                .record_onboarding(
                                    dx_session::onboarding::OnboardingStatus::Completed,
                                )
                                .await
                                .err()
                                .map(|error| session_error_message(&error));
                            CommandOutcome::OnboardingModelSelected {
                                selected: true,
                                message: warning,
                            }
                        }
                        Err(error) => CommandOutcome::OnboardingModelSelected {
                            selected: false,
                            message: Some(session_error_message(&error)),
                        },
                    },
                    Err(error) => CommandOutcome::OnboardingModelSelected {
                        selected: false,
                        message: Some(error),
                    },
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
            TuiCommand::DeleteSession { id } => match SessionId::parse(&id) {
                Ok(parsed) => CommandOutcome::DeleteSession {
                    id,
                    result: handle.delete_session(parsed).await,
                },
                Err(error) => CommandOutcome::Warning(error.to_string()),
            },
            TuiCommand::LoadHistory => CommandOutcome::History(handle.prompt_history().await),
            TuiCommand::Fork => outcome_unit(handle.fork().await),
            TuiCommand::Compact => CommandOutcome::Compaction(handle.compact().await),
            TuiCommand::CompactMember { agent } => {
                CommandOutcome::Compaction(handle.compact_member(agent).await)
            }
            TuiCommand::CancelMemberCompaction { agent } => {
                outcome_unit(handle.cancel_member_compaction(agent).await)
            }
            TuiCommand::Handoff => outcome_unit(handle.handoff().await),
            TuiCommand::Btw { id, question } => outcome_unit(handle.btw(id, question).await),
            TuiCommand::BtwCancel(id) => outcome_unit(handle.btw_cancel(id).await),
            TuiCommand::ListSessions => CommandOutcome::Sessions(handle.list_sessions().await),
            TuiCommand::ActivateSkill {
                admission,
                epoch: target_epoch,
                agent,
                invocation,
                delivery,
            } => {
                let result = handle
                    .activate_skill(target_epoch, agent.clone(), invocation, delivery)
                    .await;
                outcome_admission(admission, target_epoch, agent, result)
            }
            TuiCommand::ProcessList => {
                CommandOutcome::ProcessList(epoch, handle.processes_snapshot().await)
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
            TuiCommand::McpAction {
                epoch,
                server,
                generation,
                action,
            } => {
                let result = handle
                    .mcp_action(epoch, server.clone(), generation, action)
                    .await;
                CommandOutcome::McpAction {
                    epoch,
                    server,
                    generation,
                    action,
                    result,
                }
            }
            TuiCommand::OpenMember {
                view,
                open_generation,
            } => {
                let agent = view.agent.clone().unwrap_or_default();
                let result = handle
                    .member_history(agent.clone(), view.epoch, open_generation)
                    .await;
                CommandOutcome::MemberHistory {
                    agent,
                    view,
                    open_generation,
                    result,
                }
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

fn refusal(admission: Option<u64>, epoch: u64, agent: Option<String>, message: String) -> UiEvent {
    match admission {
        Some(admission) => UiControl::TurnRejected {
            admission,
            epoch,
            agent,
            message,
        }
        .into(),
        None => UiEvent::Agent(AgentEvent::Warning { message }),
    }
}

fn outcome_admission(
    admission: Option<u64>,
    epoch: u64,
    agent: Option<String>,
    result: Result<(), dx_session::runtime::SessionError>,
) -> CommandOutcome {
    match (admission, result) {
        (Some(id), Err(error)) => CommandOutcome::Rejected {
            admission: id,
            epoch,
            agent,
            message: session_error_message(&error),
        },
        (_, result) => outcome_unit(result),
    }
}

fn credential_outcome(
    generation: u64,
    result: Result<(), dx_session::runtime::SessionError>,
) -> CommandOutcome {
    match result {
        Ok(()) => CommandOutcome::CredentialSaved(generation),
        Err(error) => CommandOutcome::Warning(session_error_message(&error)),
    }
}

fn outcome_unit(result: Result<(), dx_session::runtime::SessionError>) -> CommandOutcome {
    match result {
        Ok(()) => CommandOutcome::None,
        Err(error) => CommandOutcome::Warning(session_error_message(&error)),
    }
}

/// The domain message a command failure reports without the typed error's
/// storage-facing prefix.
fn session_error_message(error: &dx_session::runtime::SessionError) -> String {
    use dx_session::runtime::SessionError;

    match error {
        SessionError::InvalidInput(message)
        | SessionError::Busy(message)
        | SessionError::Locked(message)
        | SessionError::Storage(message)
        | SessionError::Failed(message) => message.clone(),
        other => other.to_string(),
    }
}

struct OutcomeContext<'a> {
    event_tx: &'a mpsc::Sender<UiEvent>,
    process_detail_tx: &'a mpsc::Sender<TuiVersioned<ProcessReply>>,
    sessions_tx: &'a watch::Sender<TuiSessionSnapshot>,
    skills_tx: &'a watch::Sender<TuiSkillsSnapshot>,
    history_tx: &'a watch::Sender<crate::bridge::HistorySnapshot>,
    files_tx: &'a watch::Sender<crate::bridge::ProjectFilesSnapshot>,
    process_tx: &'a crate::bridge::ScopedSender<TuiProcessSnapshot>,
    file_scan_running: &'a mut bool,
    current_epoch: u64,
    current_mcp: &'a McpSnapshot,
    control: &'a SignalControl,
}

async fn apply_outcome(outcome: CommandOutcome, context: OutcomeContext<'_>) {
    let OutcomeContext {
        event_tx,
        process_detail_tx,
        sessions_tx,
        skills_tx,
        history_tx,
        files_tx,
        process_tx,
        file_scan_running,
        current_epoch,
        current_mcp,
        control,
    } = context;

    match outcome {
        CommandOutcome::None => {}
        CommandOutcome::CredentialSaved(generation) => {
            send_display_event(
                event_tx,
                control,
                UiControl::CredentialSaved { generation }.into(),
            )
            .await;
        }
        CommandOutcome::OnboardingModelSelected { selected, message } => {
            send_display_event(
                event_tx,
                control,
                UiControl::OnboardingModelSelected { selected, message }.into(),
            )
            .await;
        }
        CommandOutcome::Rejected {
            admission,
            epoch,
            agent,
            message,
        } => {
            send_display_event(
                event_tx,
                control,
                refusal(Some(admission), epoch, agent, message),
            )
            .await;
        }
        CommandOutcome::Compaction(Err(error)) => {
            send_display_event(
                event_tx,
                control,
                UiEvent::Agent(AgentEvent::CompactionFailed {
                    message: session_error_message(&error),
                }),
            )
            .await;
        }
        CommandOutcome::Compaction(Ok(())) => {}
        CommandOutcome::Warning(message) => {
            send_display_event(
                event_tx,
                control,
                UiEvent::Agent(AgentEvent::Warning { message }),
            )
            .await;
        }
        CommandOutcome::Error(message) => {
            send_display_event(
                event_tx,
                control,
                UiEvent::Agent(AgentEvent::Error { message }),
            )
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
        CommandOutcome::McpAction {
            epoch,
            server,
            generation,
            action,
            result,
        } => {
            if epoch != current_epoch {
                return;
            }
            let Err(error) = result else {
                return;
            };
            if mcp_row_generation(current_mcp, &server) != Some(generation) {
                return;
            }
            let verb = match action {
                McpAction::Stop => "stop",
                McpAction::Resume => "resume",
            };
            let message = format!(
                "could not {verb} MCP server `{server}`: {}",
                session_error_message(&error)
            );
            send_display_event(
                event_tx,
                control,
                UiControl::McpActionFailed {
                    server,
                    generation,
                    message,
                }
                .into(),
            )
            .await;
        }
        CommandOutcome::ProcessList(epoch, _) if epoch != current_epoch => {}
        CommandOutcome::ProcessList(epoch, result) => match result {
            Ok(snapshot) => {
                let views = snapshot.processes;
                let _ = process_tx.send_at(epoch, TuiProcessSnapshot::Loaded { processes: views });
            }
            Err(error) => {
                send_display_event(
                    event_tx,
                    control,
                    UiEvent::Agent(AgentEvent::Warning {
                        message: error.to_string(),
                    }),
                )
                .await;
            }
        },
        CommandOutcome::MemberHistory {
            agent,
            view,
            open_generation,
            result,
        } => match result {
            Ok(history) => {
                send_display_event(
                    event_tx,
                    control,
                    UiControl::MemberHistory {
                        session_id: history.session_id,
                        agent: history.agent,
                        entries: history.entries,
                        usage: history.usage,
                        context: history.context,
                    }
                    .into(),
                )
                .await;
            }
            Err(error) => {
                let message = error.to_string();
                let entries = vec![dx_core::event::HistoryEntry::member_failure(
                    message.clone(),
                )];
                let boundary = dx_core::event::SnapshotBoundary::from_entries(0, &entries);
                send_display_event(
                    event_tx,
                    control,
                    UiControl::MemberHistory {
                        session_id: String::new(),
                        agent,
                        entries,
                        usage: Vec::new(),
                        context: dx_session::runtime::requests::MemberHistoryContext {
                            epoch: view.epoch,
                            open_generation,
                            boundary,
                            root_reason: Some(message),
                        },
                    }
                    .into(),
                )
                .await;
            }
        },
        CommandOutcome::UsageSnapshot {
            panel_generation,
            request_generation,
            result,
        } => match result {
            Ok(reply) => {
                send_display_event(
                    event_tx,
                    control,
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
                send_display_event(
                    event_tx,
                    control,
                    UiEvent::Agent(AgentEvent::Warning {
                        message: error.to_string(),
                    }),
                )
                .await;
            }
        },
        CommandOutcome::Sessions(result) => match result {
            Ok(sessions) => {
                let _ = sessions_tx.send(TuiSessionSnapshot::Loaded { sessions });
            }
            Err(error) => {
                send_display_event(
                    event_tx,
                    control,
                    UiEvent::Agent(AgentEvent::Warning {
                        message: error.to_string(),
                    }),
                )
                .await;
            }
        },
        CommandOutcome::DeleteSession { id, result } => match result {
            Ok(()) => {
                send_display_event(event_tx, control, UiControl::SessionDeleted { id }.into())
                    .await;
            }
            Err(error) => {
                send_display_event(
                    event_tx,
                    control,
                    UiEvent::Agent(AgentEvent::Warning {
                        message: format!(
                            "could not delete session {id}: {}",
                            session_error_message(&error)
                        ),
                    }),
                )
                .await;
            }
        },
        CommandOutcome::Skills {
            epoch,
            target,
            generation,
            result,
        } => match result {
            Ok(snapshot)
                if epoch == current_epoch
                    && snapshot.target == target
                    && snapshot.generation == generation =>
            {
                let _ = skills_tx.send(TuiSkillsSnapshot {
                    loaded: true,
                    epoch,
                    target: snapshot.target,
                    generation: snapshot.generation,
                    skills: snapshot.skills,
                });
            }
            Ok(_) => {}
            Err(error) => {
                send_display_event(
                    event_tx,
                    control,
                    UiEvent::Agent(AgentEvent::Warning {
                        message: error.to_string(),
                    }),
                )
                .await;
            }
        },
        CommandOutcome::History(result) => match result {
            Ok(prompts) => {
                let _ = history_tx.send(crate::bridge::HistorySnapshot {
                    loaded: true,
                    prompts,
                });
            }
            Err(error) => {
                let _ = history_tx.send(crate::bridge::HistorySnapshot {
                    loaded: false,
                    prompts: Vec::new(),
                });
                send_display_event(
                    event_tx,
                    control,
                    UiEvent::Agent(AgentEvent::Warning {
                        message: error.to_string(),
                    }),
                )
                .await;
            }
        },
        CommandOutcome::Files(result) => {
            *file_scan_running = false;
            match result {
                Ok(files) => {
                    let _ = files_tx.send(crate::bridge::ProjectFilesSnapshot {
                        loaded: true,
                        files,
                    });
                }
                Err(error) => {
                    send_display_event(
                        event_tx,
                        control,
                        UiEvent::Agent(AgentEvent::Warning {
                            message: format!("project file scan failed: {error}"),
                        }),
                    )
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

    format!(
        "{headline} · {}\n{explanation} {next}",
        dx_core::route::display_name(route)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use dx_openai::test_support::{FakeServer, Reply, sse_frame};
    use dx_session::{
        Capabilities, OpenOptions, OpenTarget, Services,
        config::{ConfigPaths, EnvSource, ProjectConfigSnapshot},
        open,
        root::{RootInfo, RootSource},
        state::StatePaths,
        trust::ProjectTrust,
    };
    use std::collections::BTreeMap;
    use std::time::Duration;

    struct GatedClipboard {
        entered: tokio::sync::Semaphore,
        release: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl ClipboardImageSource for GatedClipboard {
        fn read_image(&self, _: usize) -> Result<crate::ClipboardImage, crate::ClipboardError> {
            self.entered.add_permits(1);
            let _ = self.release.lock().unwrap().recv();
            Ok(crate::ClipboardImage {
                bytes:
                    b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x04\0\0\0\x04\x08\x06\0\0\0\0\0\0\0IEND"
                        .to_vec(),
                media_type: "image/png".into(),
            })
        }
    }

    async fn next_session(bridge: &mut crate::TuiBridge) -> String {
        loop {
            if let UiEvent::Control(UiControl::SessionChanged { session_id }) =
                bridge.event_rx.recv().await.unwrap()
            {
                return session_id;
            }
        }
    }

    enum Case {
        UnsafeResume,
        Clipboard { resume: bool },
        Admission { saturated: bool, skill: bool },
    }

    async fn adapter_case(case: Case) {
        let server = FakeServer::start(vec![Reply::json(
            r#"{"data":[{"model_group":"vendor/model-a","mode":"chat"}]}"#,
        )])
        .await;
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let env = EnvSource::Map(BTreeMap::from([
            ("LITELLM_API_KEY".to_owned(), "test-key".to_owned()),
            ("LITELLM_BASE_URL".to_owned(), server.base_url()),
        ]));
        let config_paths = ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let mut settings = dx_session::config::resolve(
            RootInfo {
                path: project.clone(),
                source: RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &dx_session::config::CliOverrides::default(),
            &env,
            false,
            (
                &ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                ProjectTrust::Restricted,
            ),
        )
        .expect("settings resolve");
        settings.model = Some("litellm:vendor/model-a".to_owned());
        settings.mode = Mode::Coding;
        let options = |lazy| OpenOptions {
            settings: settings.clone(),
            paths: paths.clone(),
            target: OpenTarget::New { lazy },
            explicit_model: true,
            explicit_mode: true,
            remember_model: true,
            capabilities: Capabilities::default(),
            services: Services {
                auth_sources: dx_session::AuthSources {
                    litellm: dx_session::auth::AuthSource::Environment,
                    ..Default::default()
                },
                instructions: Default::default(),
                catalog: None,
            },
        };
        let (initial, events) = open(options(false)).await.unwrap();
        let target = initial.startup_info().session_id.clone();
        drop(events);
        initial.shutdown().await.unwrap();
        let (handle, events) = open(options(true)).await.unwrap();
        let handle = Arc::new(handle);
        let (mut bridge, endpoints) = crate::bridge();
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
            Arc::new(SignalControl::default()),
        ));
        let first = next_session(&mut bridge).await;
        match case {
            Case::UnsafeResume => {
                use std::os::unix::fs::{PermissionsExt, symlink};

                for leaf in ["journal.jsonl", "lock"] {
                    let path = paths.session_dir(target.as_str()).join(leaf);
                    let victim = temp.path().join(leaf);
                    std::fs::rename(&path, &victim).unwrap();
                    std::fs::set_permissions(&victim, std::fs::Permissions::from_mode(0o644))
                        .unwrap();
                    let before = std::fs::read(&victim).unwrap();
                    symlink(&victim, &path).unwrap();
                    bridge
                        .command_tx
                        .send(TuiCommand::ResumeSession(target.to_string()))
                        .unwrap();
                    loop {
                        match bridge.event_rx.recv().await.unwrap() {
                            UiEvent::Agent(AgentEvent::Error { message }) => {
                                assert!(message.contains("unsafe session storage"), "{message}");
                                break;
                            }
                            UiEvent::Control(UiControl::SessionChanged { .. }) => {
                                panic!("switched through symlinked {leaf}")
                            }
                            _ => {}
                        }
                    }
                    assert_eq!(std::fs::read(&victim).unwrap(), before);
                    assert_eq!(
                        std::fs::metadata(&victim).unwrap().permissions().mode() & 0o777,
                        0o644
                    );
                    std::fs::rename(victim, path).unwrap();
                }
            }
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
                let dir = paths.attachment_dir(&next);
                let existed = dir.exists();
                let journal = paths.journal_path(&next);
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
                let mut state = crate::AppState::new(crate::Header {
                    model: "vendor/model-a".into(),
                    mode: Mode::Coding,
                    session_id: first,
                    project_root: settings.root.path.clone(),
                    launch_dir: settings.root.path.clone(),
                    version: "test".into(),
                    branch: None,
                });
                let draft = if skill {
                    "/skill:absent value"
                } else {
                    "prompt"
                };
                if skill {
                    state.send_skill(
                        &bridge.command_tx,
                        dx_core::event::SkillInvocation::new("absent", Some("value".into())),
                        draft,
                        dx_session::runtime::SkillDelivery::Enter,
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

    fn test_text_reply(text: &str) -> Reply {
        let delta = serde_json::json!({
            "id": "gen-1",
            "choices": [{ "index": 0, "delta": { "content": text } }]
        });
        let finish = serde_json::json!({
            "id": "gen-1",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        });
        let body = format!(
            "{}{}{}",
            sse_frame(&delta.to_string()),
            sse_frame(&finish.to_string()),
            sse_frame("[DONE]")
        );
        Reply::sse(vec![body.into_bytes()])
    }

    struct AdapterHarness {
        _temp: tempfile::TempDir,
        paths: StatePaths,
        handle: Arc<SessionHandle>,
        bridge: crate::TuiBridge,
        adapter: tokio::task::JoinHandle<()>,
        _server: FakeServer,
        session_id: String,
    }

    async fn adapter_harness(replies: Vec<Reply>, skill: Option<&str>) -> AdapterHarness {
        let mut scripted = vec![Reply::json(
            r#"{"data":[{"model_group":"vendor/model-a","mode":"chat"}]}"#,
        )];
        scripted.extend(replies);
        let server = FakeServer::start(scripted).await;
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let env = EnvSource::Map(BTreeMap::from([
            ("LITELLM_API_KEY".to_owned(), "test-key".to_owned()),
            ("LITELLM_BASE_URL".to_owned(), server.base_url()),
        ]));
        let config_paths = ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let mut settings = dx_session::config::resolve(
            RootInfo {
                path: project.clone(),
                source: RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &dx_session::config::CliOverrides::default(),
            &env,
            false,
            (
                &ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                ProjectTrust::Restricted,
            ),
        )
        .expect("settings resolve");
        settings.model = Some("litellm:vendor/model-a".to_owned());
        settings.mode = Mode::Coding;
        if let Some(name) = skill {
            let root = temp.path().join("skills");
            let directory = root.join(name);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join("SKILL.md"),
                format!("---\ndescription: {name}\n---\nReview $ARGUMENTS for issues.\n"),
            )
            .unwrap();
            settings.skill_roots = vec![dx_session::config::SkillRoot {
                path: root,
                source: dx_session::config::SkillSource::Extra,
            }];
        }
        let options = |lazy| OpenOptions {
            settings: settings.clone(),
            paths: paths.clone(),
            target: OpenTarget::New { lazy },
            explicit_model: true,
            explicit_mode: true,
            remember_model: true,
            capabilities: Capabilities::default(),
            services: Services {
                auth_sources: dx_session::AuthSources {
                    litellm: dx_session::auth::AuthSource::Environment,
                    ..Default::default()
                },
                instructions: Default::default(),
                catalog: None,
            },
        };
        let (initial, events) = open(options(false)).await.unwrap();
        drop(events);
        initial.shutdown().await.unwrap();
        let (handle, events) = open(options(true)).await.unwrap();
        let handle = Arc::new(handle);
        let (mut bridge, endpoints) = crate::bridge();
        let adapter = tokio::spawn(run(
            Arc::clone(&handle),
            events,
            endpoints,
            Watches::subscribe(&handle),
            1024 * 1024,
            Arc::new(crate::clipboard::SystemClipboard),
            Arc::new(SignalControl::default()),
        ));
        let session_id = handle.startup_info().session_id.clone();
        let _ = next_session(&mut bridge).await;
        AdapterHarness {
            _temp: temp,
            paths,
            handle,
            bridge,
            adapter,
            _server: server,
            session_id,
        }
    }

    async fn mark_sessions_seen_and_wait_next(
        sessions_rx: &mut tokio::sync::watch::Receiver<crate::bridge::SessionSnapshot>,
    ) {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if matches!(
                    &*sessions_rx.borrow(),
                    crate::bridge::SessionSnapshot::Loaded { .. }
                ) {
                    break;
                }
                sessions_rx
                    .changed()
                    .await
                    .expect("session snapshot watch stays open");
            }
        })
        .await
        .expect("initial session list loads");
        let _ = sessions_rx.borrow_and_update();
    }

    async fn wait_catalog_settled(catalog_rx: &mut tokio::sync::watch::Receiver<CatalogSnapshot>) {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if !matches!(&*catalog_rx.borrow(), CatalogSnapshot::Pending) {
                    return;
                }
                catalog_rx
                    .changed()
                    .await
                    .expect("catalog watch stays open");
            }
        })
        .await
        .expect("model catalog settles");
        let _ = catalog_rx.borrow_and_update();
    }

    async fn wait_onboarding_outcome(bridge: &mut crate::TuiBridge) -> (bool, Option<String>) {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let UiEvent::Control(UiControl::OnboardingModelSelected { selected, message }) =
                    bridge.event_rx.recv().await.unwrap()
                {
                    return (selected, message);
                }
            }
        })
        .await
        .expect("onboarding model outcome arrives")
    }

    #[tokio::test]
    async fn onboarding_does_not_count_busy_commands_as_saves() {
        let gate = Arc::new(tokio::sync::Notify::new());
        let mut harness = adapter_harness(
            vec![test_text_reply("done").with_gate(Arc::clone(&gate))],
            None,
        )
        .await;
        wait_catalog_settled(&mut harness.bridge.catalog_rx).await;
        let _ticket = harness
            .handle
            .submit(dx_session::runtime::Prompt::new("busy"))
            .await
            .unwrap();
        tokio::time::timeout(
            Duration::from_secs(30),
            harness._server.wait_for_requests(2),
        )
        .await
        .unwrap();

        assert!(matches!(
            harness
                .handle
                .save_litellm(None, dx_core::Secret::new("replacement"))
                .await,
            Err(dx_session::runtime::SessionError::Busy(_))
        ));
        let pin = dx_session::ModelPin::parse("litellm:vendor/model-a").unwrap();
        assert!(
            !harness
                .handle
                .set_model_with_persistence(pin)
                .await
                .unwrap()
        );
        gate.notify_one();
    }

    #[tokio::test]
    async fn onboarding_acknowledges_only_the_successful_credential_save() {
        let mut harness = adapter_harness(vec![Reply::json(r#"{"data":[]}"#)], None).await;
        for (generation, key) in [(1, ""), (2, "replacement")] {
            harness
                .bridge
                .command_tx
                .send(TuiCommand::SaveLitellm {
                    generation,
                    url: None,
                    key: dx_core::Secret::new(key),
                })
                .unwrap();
        }

        let saved = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if let UiEvent::Control(UiControl::CredentialSaved { generation }) =
                    harness.bridge.event_rx.recv().await.unwrap()
                {
                    return generation;
                }
            }
        })
        .await
        .expect("successful save acknowledged");
        assert_eq!(saved, 2);
    }

    #[tokio::test]
    async fn finish_onboarding_model_records_completion_only_after_success() {
        let mut harness = adapter_harness(vec![], None).await;
        let file = harness.paths.root.join("onboarding.json");

        harness
            .bridge
            .command_tx
            .send(TuiCommand::FinishOnboardingModel(crate::bridge::ModelRow {
                id: "vendor/model-a".to_owned(),
                name: None,
                provider: Some("unknown-route".to_owned()),
            }))
            .unwrap();
        let (selected, message) = wait_onboarding_outcome(&mut harness.bridge).await;
        assert!(!selected, "an invalid provider selection succeeded");
        assert!(
            message
                .as_deref()
                .is_some_and(|message| message.contains("unsupported billing route")),
            "{message:?}"
        );
        assert!(
            !file.exists(),
            "a failed model selection recorded onboarding completion"
        );

        let last_model = harness.paths.root.join("last_model.json");
        std::fs::create_dir(&last_model).unwrap();
        let model = crate::bridge::ModelRow {
            id: "vendor/model-a".to_owned(),
            name: None,
            provider: Some("litellm".to_owned()),
        };
        harness
            .bridge
            .command_tx
            .send(TuiCommand::FinishOnboardingModel(model.clone()))
            .unwrap();
        let (selected, message) = wait_onboarding_outcome(&mut harness.bridge).await;
        assert!(!selected, "an unpersisted default completed setup");
        assert!(message.is_some());
        assert!(!file.exists());

        std::fs::remove_dir(&last_model).unwrap();
        harness
            .bridge
            .command_tx
            .send(TuiCommand::FinishOnboardingModel(model))
            .unwrap();
        let (selected, message) = wait_onboarding_outcome(&mut harness.bridge).await;
        assert!(last_model.is_file());
        assert!(selected, "a valid selection failed: {message:?}");
        assert!(message.is_none(), "{message:?}");
        let document = std::fs::read_to_string(&file).expect("completion is recorded");
        assert!(document.contains("completed"), "{document}");
    }

    #[tokio::test]
    async fn adapter_serializes_mutating_commands_behind_delayed_skill_reply() {
        let skill = "adapter-ordered-skill";
        let mut harness = adapter_harness(
            vec![
                test_text_reply("skill turn reply"),
                test_text_reply("follow-up reply"),
            ],
            Some(skill),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let catalog = harness
                    .handle
                    .skills(None, 1)
                    .await
                    .expect("skill catalog query");
                if catalog.skills.iter().any(|row| row.name == skill) {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("skill catalog settles");
        mark_sessions_seen_and_wait_next(&mut harness.bridge.sessions_rx).await;
        let mut queue_rx = harness.handle.watch_queue();
        let (entered, release) =
            dispatch_gate::arm(format!("{}:ActivateSkill", harness.session_id));
        harness
            .bridge
            .command_tx
            .send(TuiCommand::ActivateSkill {
                admission: None,
                epoch: harness.handle.startup_info().epoch,
                agent: None,
                invocation: dx_core::event::SkillInvocation::new(skill, None),
                delivery: dx_session::runtime::SkillDelivery::Enter,
            })
            .unwrap();
        harness
            .bridge
            .command_tx
            .send(TuiCommand::Queue("after activation".to_owned()))
            .unwrap();
        harness
            .bridge
            .command_tx
            .send(TuiCommand::ListSessions)
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), entered)
            .await
            .expect("delayed activation dispatch entered")
            .expect("dispatch gate signal");
        tokio::time::timeout(
            Duration::from_secs(30),
            harness.bridge.sessions_rx.changed(),
        )
        .await
        .expect("adapter processed the queued commands and the concurrent query")
        .expect("session snapshot watch stays open");
        assert!(
            queue_rx.borrow().value.items.is_empty(),
            "queue command reached the actor ahead of the delayed activation"
        );

        release
            .send(())
            .expect("release delayed activation dispatch");
        tokio::time::timeout(Duration::from_secs(30), async {
            queue_rx
                .wait_for(|snapshot| snapshot.value.items == ["after activation"])
                .await
                .expect("queue watcher stays open")
        })
        .await
        .expect("queue command applied after the activation reply");

        let _ = harness.handle.cancel().await;
        let bridge = harness.bridge;
        drop(bridge);
        harness.adapter.await.unwrap();
        harness.handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn adapter_orders_login_start_before_cancel() {
        let mut harness = adapter_harness(Vec::new(), None).await;
        mark_sessions_seen_and_wait_next(&mut harness.bridge.sessions_rx).await;
        let mut login_rx = harness.bridge.chatgpt_login_rx.clone();
        let (entered, release) = dispatch_gate::arm(format!("{}:ChatGptLogin", harness.session_id));
        harness
            .bridge
            .command_tx
            .send(TuiCommand::ChatGptLogin { generation: 1 })
            .unwrap();
        harness
            .bridge
            .command_tx
            .send(TuiCommand::ChatGptCancel { generation: 1 })
            .unwrap();
        harness
            .bridge
            .command_tx
            .send(TuiCommand::ListSessions)
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), entered)
            .await
            .expect("delayed login dispatch entered")
            .expect("dispatch gate signal");
        tokio::time::timeout(
            Duration::from_secs(30),
            harness.bridge.sessions_rx.changed(),
        )
        .await
        .expect("adapter processed the queued cancel and the concurrent query")
        .expect("session snapshot watch stays open");
        release.send(()).expect("release delayed login dispatch");
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                {
                    let current = login_rx.borrow_and_update();
                    if let Some(snapshot) = current.as_ref()
                        && snapshot.attempt.generation == 1
                        && matches!(
                            snapshot.update,
                            crate::bridge::ChatGptLoginUpdate::Cancelled
                        )
                    {
                        return;
                    }
                }
                login_rx.changed().await.expect("login watch stays open");
            }
        })
        .await
        .expect("login start ran before its cancellation");

        drop(harness.bridge);
        harness.adapter.await.unwrap();
        harness.handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn adapter_orders_submit_before_cancel() {
        let model_gate = Arc::new(tokio::sync::Notify::new());
        let mut harness = adapter_harness(
            vec![test_text_reply("cancelled reply").with_gate(Arc::clone(&model_gate))],
            None,
        )
        .await;
        mark_sessions_seen_and_wait_next(&mut harness.bridge.sessions_rx).await;
        wait_catalog_settled(&mut harness.bridge.catalog_rx).await;
        let (submit_entered, submit_release) =
            dispatch_gate::arm(format!("{}:Submit", harness.session_id));
        let (cancel_entered, cancel_release) =
            dispatch_gate::arm(format!("{}:Cancel", harness.session_id));
        harness
            .bridge
            .command_tx
            .send(TuiCommand::Submit {
                admission: Some(1),
                prompt: "cancel this prompt".to_owned(),
                attachments: Vec::new(),
            })
            .unwrap();
        harness.bridge.command_tx.send(TuiCommand::Cancel).unwrap();
        harness
            .bridge
            .command_tx
            .send(TuiCommand::ListSessions)
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), submit_entered)
            .await
            .expect("delayed submit dispatch entered")
            .expect("dispatch gate signal");
        tokio::time::timeout(
            Duration::from_secs(30),
            harness.bridge.sessions_rx.changed(),
        )
        .await
        .expect("adapter processed the cancel signal and the concurrent query")
        .expect("session snapshot watch stays open");
        let mut cancel_entered = cancel_entered;
        assert!(
            cancel_entered.try_recv().is_err(),
            "cancel dispatch ran while the earlier submit was still in flight"
        );

        submit_release
            .send(())
            .expect("release delayed submit dispatch");
        tokio::time::timeout(Duration::from_secs(30), cancel_entered)
            .await
            .expect("cancel dispatch started only after the submit admission")
            .expect("cancel gate signal");
        tokio::time::timeout(
            Duration::from_secs(30),
            harness._server.wait_for_requests(2),
        )
        .await
        .expect("submit turn reaches the gated provider before cancel is applied");
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match harness
                    .bridge
                    .event_rx
                    .recv()
                    .await
                    .expect("event stream stays open")
                {
                    UiEvent::Scoped {
                        event: AgentEvent::TurnStarted { .. },
                        ..
                    }
                    | UiEvent::Agent(AgentEvent::TurnStarted { .. }) => return,
                    _ => {}
                }
            }
        })
        .await
        .expect("ordered turn starts before cancel is applied");
        cancel_release
            .send(())
            .expect("release delayed cancel dispatch");
        let settled = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match harness
                    .bridge
                    .event_rx
                    .recv()
                    .await
                    .expect("event stream stays open")
                {
                    UiEvent::Scoped {
                        event: AgentEvent::TurnFinished { reason, .. },
                        ..
                    }
                    | UiEvent::Agent(AgentEvent::TurnFinished { reason, .. }) => return reason,
                    _ => {}
                }
            }
        })
        .await;
        model_gate.notify_one();
        assert_eq!(
            settled.expect("turn settles after ordered cancel"),
            dx_core::TurnFinishReason::Cancelled
        );

        drop(harness.bridge);
        harness.adapter.await.unwrap();
        harness.handle.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn adapter_blocked_display_cancel_fallback_wakes_when_display_blocks() {
        let model_gate = Arc::new(Notify::new());
        let server = FakeServer::start(vec![
            Reply::json(r#"{"data":[{"model_group":"vendor/model-a","mode":"chat"}]}"#),
            test_text_reply("cancelled while display blocked").with_gate(Arc::clone(&model_gate)),
        ])
        .await;
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let env = EnvSource::Map(BTreeMap::from([
            ("LITELLM_API_KEY".to_owned(), "test-key".to_owned()),
            ("LITELLM_BASE_URL".to_owned(), server.base_url()),
        ]));
        let config_paths = ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let mut settings = dx_session::config::resolve(
            RootInfo {
                path: project.clone(),
                source: RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &dx_session::config::CliOverrides::default(),
            &env,
            false,
            (
                &ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                ProjectTrust::Restricted,
            ),
        )
        .expect("settings resolve");
        settings.model = Some("litellm:vendor/model-a".to_owned());
        settings.mode = Mode::Coding;
        let options = |lazy| OpenOptions {
            settings: settings.clone(),
            paths: paths.clone(),
            target: OpenTarget::New { lazy },
            explicit_model: true,
            explicit_mode: true,
            remember_model: true,
            capabilities: Capabilities::default(),
            services: Services {
                auth_sources: dx_session::AuthSources {
                    litellm: dx_session::auth::AuthSource::Environment,
                    ..Default::default()
                },
                instructions: Default::default(),
                catalog: None,
            },
        };
        let (initial, events) = open(options(false)).await.unwrap();
        drop(events);
        initial.shutdown().await.unwrap();
        let (handle, events) = open(options(true)).await.unwrap();
        let handle = Arc::new(handle);
        let session_id = handle.startup_info().session_id.clone();
        let (mut bridge, endpoints) = crate::bridge();
        let event_tx_fill = endpoints.event_tx.clone();
        let control = Arc::new(SignalControl::new(&session_id));
        let adapter = spawn_session_with_control(
            Arc::clone(&handle),
            events,
            endpoints,
            1024 * 1024,
            Arc::clone(&control),
        );
        let _ = next_session(&mut bridge).await;
        wait_catalog_settled(&mut bridge.catalog_rx).await;

        let (display_entered, display_release) =
            dispatch_gate::arm(format!("{session_id}:display"));
        loop {
            match event_tx_fill.try_send(UiEvent::Agent(AgentEvent::Warning {
                message: "filler".to_owned(),
            })) {
                Ok(()) => {}
                Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => break,
                Err(error) => panic!("fill display channel: {error:?}"),
            }
        }
        let ticket = handle
            .submit(dx_session::runtime::Prompt::new(
                "cancel while display is full",
            ))
            .await
            .expect("prompt admitted");
        tokio::time::timeout(Duration::from_secs(30), display_entered)
            .await
            .expect("display send reached its gate")
            .expect("display gate signal");
        tokio::time::timeout(Duration::from_secs(30), server.wait_for_requests(2))
            .await
            .expect("active turn reaches the gated provider");

        bridge.command_tx.send(TuiCommand::Cancel).unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if control.outer_cancel_observed.load(Ordering::Acquire) >= 1 {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("outer loop observed the cancel signal before display blocked");
        assert!(
            !control.display_blocked.load(Ordering::Acquire),
            "display gate must pause before marking forwarding blocked"
        );
        display_release
            .send(())
            .expect("release display gate into a full unread channel");
        let outcome = tokio::time::timeout(Duration::from_secs(30), ticket.finish())
            .await
            .expect("blocked-display cancel fallback cancels the active turn");
        let error = outcome.expect_err("cancelled turn reports no outcome");
        assert!(
            matches!(
                error,
                dx_session::runtime::SessionError::Agent(dx_core::AgentError::Cancelled)
            ),
            "unexpected cancellation error: {error:?}"
        );

        model_gate.notify_one();
        drop(event_tx_fill);
        drop(bridge);
        let result = tokio::time::timeout(Duration::from_secs(30), adapter)
            .await
            .expect("adapter exits after the display channel closes")
            .expect("adapter task joined");
        result.expect("adapter shutdown succeeds");
        handle.shutdown().await.expect("handle shutdown");
    }

    #[tokio::test]
    async fn adapter_normal_display_event_keeps_cancel_behind_slow_ordered_command() {
        let model_gate = Arc::new(Notify::new());
        let server = FakeServer::start(vec![
            Reply::json(r#"{"data":[{"model_group":"vendor/model-a","mode":"chat"}]}"#),
            test_text_reply("cancelled after slow ordered command")
                .with_gate(Arc::clone(&model_gate)),
        ])
        .await;
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let env = EnvSource::Map(BTreeMap::from([
            ("LITELLM_API_KEY".to_owned(), "test-key".to_owned()),
            ("LITELLM_BASE_URL".to_owned(), server.base_url()),
        ]));
        let config_paths = ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let mut settings = dx_session::config::resolve(
            RootInfo {
                path: project.clone(),
                source: RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &dx_session::config::CliOverrides::default(),
            &env,
            false,
            (
                &ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                ProjectTrust::Restricted,
            ),
        )
        .expect("settings resolve");
        settings.model = Some("litellm:vendor/model-a".to_owned());
        settings.mode = Mode::Coding;
        let options = |lazy| OpenOptions {
            settings: settings.clone(),
            paths: paths.clone(),
            target: OpenTarget::New { lazy },
            explicit_model: true,
            explicit_mode: true,
            remember_model: true,
            capabilities: Capabilities::default(),
            services: Services {
                auth_sources: dx_session::AuthSources {
                    litellm: dx_session::auth::AuthSource::Environment,
                    ..Default::default()
                },
                instructions: Default::default(),
                catalog: None,
            },
        };
        let (initial, events) = open(options(false)).await.unwrap();
        drop(events);
        initial.shutdown().await.unwrap();
        let (handle, events) = open(options(true)).await.unwrap();
        let handle = Arc::new(handle);
        let session_id = handle.startup_info().session_id.clone();
        let (mut bridge, endpoints) = crate::bridge();
        let control = Arc::new(SignalControl::new(&session_id));
        let adapter = spawn_session_with_control(
            Arc::clone(&handle),
            events,
            endpoints,
            1024 * 1024,
            Arc::clone(&control),
        );
        let _ = next_session(&mut bridge).await;
        wait_catalog_settled(&mut bridge.catalog_rx).await;
        let ticket = handle
            .submit(dx_session::runtime::Prompt::new(
                "active turn with slow ordered command",
            ))
            .await
            .expect("prompt admitted");
        tokio::time::timeout(Duration::from_secs(30), server.wait_for_requests(2))
            .await
            .expect("active turn reaches the gated provider");

        let (queue_entered, queue_release) = dispatch_gate::arm(format!("{session_id}:Queue"));
        bridge
            .command_tx
            .send(TuiCommand::Queue("slow ordered queue".to_owned()))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), queue_entered)
            .await
            .expect("slow ordered queue dispatch entered its gate")
            .expect("queue gate signal");
        bridge.command_tx.send(TuiCommand::Cancel).unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if control.outer_cancel_observed.load(Ordering::Acquire) >= 1 {
                    return;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("outer loop observed the pending cancel");

        bridge
            .command_tx
            .send(TuiCommand::Attach {
                path: None,
                bytes: None,
                media_type: None,
            })
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                match bridge
                    .event_rx
                    .recv()
                    .await
                    .expect("event stream stays open")
                {
                    UiEvent::Agent(AgentEvent::Warning { message })
                        if message.contains("no image data was provided") =>
                    {
                        return;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("normal-capacity display event is forwarded");
        assert!(
            !control.display_blocked.load(Ordering::Acquire),
            "an immediately accepted event must not mark display forwarding blocked"
        );
        let mut ticket_finish = Box::pin(ticket.finish());
        assert!(
            futures_util::poll!(ticket_finish.as_mut()).is_pending(),
            "cancel bypassed the slow ordered command while display had capacity"
        );

        queue_release.send(()).expect("release slow ordered queue");
        let outcome = tokio::time::timeout(Duration::from_secs(30), ticket_finish)
            .await
            .expect("ordered cancel settles after the slow command");
        let error = outcome.expect_err("cancelled turn reports no outcome");
        assert!(
            matches!(
                error,
                dx_session::runtime::SessionError::Agent(dx_core::AgentError::Cancelled)
            ),
            "unexpected cancellation error: {error:?}"
        );

        model_gate.notify_one();
        drop(bridge);
        let result = tokio::time::timeout(Duration::from_secs(30), adapter)
            .await
            .expect("adapter exits after the bridge closes")
            .expect("adapter task joined");
        result.expect("adapter shutdown succeeds");
        handle.shutdown().await.expect("handle shutdown");
    }

    #[tokio::test]
    async fn session_switch_refuses_symlinked_journal_and_lock() {
        tokio::time::timeout(Duration::from_secs(30), adapter_case(Case::UnsafeResume))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn clipboard_is_bound_to_source_across_new_and_resume() {
        for resume in [false, true] {
            tokio::time::timeout(
                Duration::from_secs(30),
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
                Duration::from_secs(30),
                adapter_case(Case::Admission {
                    saturated: false,
                    skill,
                }),
            )
            .await
            .unwrap();
        }
    }

    #[test]
    fn browser_command_removes_inherited_synthetic_credentials() {
        let command = super::browser_command(
            "xdg-open",
            "https://example.invalid/login",
            [
                std::ffi::OsString::from("DX_CHATGPT_SAMPLE_TOKEN"),
                std::ffi::OsString::from("DX_CHATGPT_SAMPLE_KEY"),
                std::ffi::OsString::from("PATH"),
            ],
        );
        let removed = command
            .as_std()
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert!(removed.iter().any(|name| name == "DX_CHATGPT_SAMPLE_TOKEN"));
        assert!(removed.iter().any(|name| name == "OPENROUTER_API_KEY"));
        assert!(!removed.iter().any(|name| name == "DX_CHATGPT_SAMPLE_KEY"));
        assert!(!removed.iter().any(|name| name == "PATH"));
    }

    #[test]
    fn mcp_watch_rejects_snapshot_from_stale_epoch() {
        let (tx, mut rx) = watch::channel(McpSnapshot::Pending);
        let stale = Versioned::new(
            1,
            McpSnapshot::Ready {
                servers: Vec::new(),
            },
        );

        forward_mcp_snapshot(&stale, 2, &tx);
        assert_eq!(*rx.borrow_and_update(), McpSnapshot::Pending);

        let current = Versioned::new(
            2,
            McpSnapshot::Ready {
                servers: Vec::new(),
            },
        );
        forward_mcp_snapshot(&current, 2, &tx);
        assert_eq!(
            *rx.borrow_and_update(),
            McpSnapshot::Ready {
                servers: Vec::new()
            }
        );

        let next = Versioned::new(3, McpSnapshot::Pending);
        forward_mcp_snapshot(&next, 2, &tx);
        assert_eq!(*rx.borrow_and_update(), McpSnapshot::Pending);
    }

    #[tokio::test]
    async fn saturated_adapter_releases_awaiting() {
        for skill in [false, true] {
            tokio::time::timeout(
                Duration::from_secs(30),
                adapter_case(Case::Admission {
                    saturated: true,
                    skill,
                }),
            )
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn display_event_with_available_capacity_does_not_signal_blocked() {
        let (event_tx, mut event_rx) = mpsc::channel::<UiEvent>(4);
        let control = SignalControl::default();
        let mut notified = std::pin::pin!(control.display_blocked_notify.notified());
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(std::future::Future::poll(notified.as_mut(), &mut cx).is_pending());

        send_display_event(
            &event_tx,
            &control,
            UiEvent::Agent(AgentEvent::Warning {
                message: "probe".to_owned(),
            }),
        )
        .await;

        assert!(event_rx.try_recv().is_ok());
        assert!(!control.display_blocked.load(Ordering::Acquire));
        assert!(
            std::future::Future::poll(notified.as_mut(), &mut cx).is_pending(),
            "a display event sent without blocking must not wake the cancel fallback"
        );
    }
}
