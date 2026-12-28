//! Per-connection ACP session state shared by handlers, event pumps, and workers.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use agent_client_protocol::Error;
use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use dx_session::runtime::requests::CatalogModel;
use dx_session::runtime::subscriptions::{
    CatalogSnapshot, ContextSnapshot, ReasoningSnapshot, Versioned,
};
use dx_session::runtime::{SessionHandle, StartupInfo};
use dx_session::{ModelPin, SessionId};
use tokio::sync::{Notify, Semaphore, mpsc, oneshot, watch};
use tokio::task::JoinHandle;

use crate::config_options::{ConfigOption, build_config_options};
use crate::content::PreparedPrompt;
use crate::errors::{internal_error, invalid_params, map_session_error, session_not_found};
use crate::prompts::{PromptResponder, spawn_prompt_worker};
use crate::protocol::{ConnectionHandle, Version};
use crate::pump::{PumpStart, spawn_config_watch, spawn_pump};
use crate::server::Server;
use crate::startup::OpenRuntime;

pub(crate) struct ConfigState {
    pub(crate) mode: Mode,
    pub(crate) model: String,
    pub(crate) route: Option<String>,
    pub(crate) reasoning_effort: ReasoningEffort,
    pub(crate) catalog: Vec<CatalogModel>,
    pub(crate) reasoning_levels: Option<Vec<ReasoningEffort>>,
    pub(crate) last_notified: Option<Vec<ConfigOption>>,
    last_menu_context: Option<MenuContext>,
    menu_dirty: bool,
    #[cfg(test)]
    menu_builds: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MenuContext {
    mode: Mode,
    model: String,
    route: Option<String>,
    reasoning_effort: ReasoningEffort,
}

impl ConfigState {
    fn view(&self) -> crate::config_options::ConfigView {
        crate::config_options::ConfigView {
            mode: self.mode,
            model: self.model.clone(),
            route: self.route.clone(),
            reasoning_effort: self.reasoning_effort,
            catalog: self.catalog.clone(),
            reasoning_levels: self.reasoning_levels.clone(),
        }
    }

    fn menu_context(&self) -> MenuContext {
        MenuContext {
            mode: self.mode,
            model: self.model.clone(),
            route: self.route.clone(),
            reasoning_effort: self.reasoning_effort,
        }
    }

    fn apply_context(&mut self, context: &ContextSnapshot) {
        self.mode = context.mode;
        self.model = context.model.clone();
        if let Some(route) = context.route.clone().or_else(|| self.route.clone()) {
            self.route = Some(route);
        }
        self.reasoning_effort = context.reasoning_effort;
    }

    fn apply_catalog(&mut self, models: Vec<CatalogModel>) {
        self.catalog = models;
        self.menu_dirty = true;
    }

    fn apply_reasoning_levels(&mut self, levels: Option<Vec<ReasoningEffort>>) {
        self.reasoning_levels = levels;
        self.menu_dirty = true;
    }

    fn rebuild_menu(&mut self, version: Version) -> Option<Vec<ConfigOption>> {
        let context = self.menu_context();
        if !self.menu_dirty && self.last_menu_context.as_ref() == Some(&context) {
            return None;
        }

        let options = build_config_options(version, &self.view());
        self.last_menu_context = Some(context);
        self.menu_dirty = false;
        #[cfg(test)]
        {
            self.menu_builds += 1;
        }

        if self.last_notified.as_deref() == Some(options.as_slice()) {
            return None;
        }
        self.last_notified = Some(options.clone());
        Some(options)
    }

    fn record_notified(&mut self, options: Vec<ConfigOption>) {
        self.last_notified = Some(options);
        self.last_menu_context = Some(self.menu_context());
        self.menu_dirty = false;
    }
}

#[derive(Debug)]
pub(crate) enum KeyedPrompt {
    Pending {
        inserted: watch::Sender<Option<String>>,
    },
    Inserted(String),
}

pub(crate) struct QueuedPrompt {
    pub(crate) prepared: PreparedPrompt,
    pub(crate) idempotency_key: Option<String>,
    pub(crate) responder: PromptResponder,
}

#[derive(Default)]
pub(crate) struct PromptState {
    pub(crate) queue: VecDeque<QueuedPrompt>,
    pub(crate) active: bool,
    pub(crate) active_cancelled: bool,
    pub(crate) idempotency: HashMap<String, KeyedPrompt>,
}

struct Lifecycle {
    closed: bool,
    last_error: Option<String>,
}

/// Coordinates the prompt worker with the event pump so every event for a
/// resolved turn has been translated before the prompt responds.
pub(crate) struct PumpBarrier {
    settled: watch::Sender<u64>,
    alive: watch::Sender<bool>,
    closed: watch::Receiver<bool>,
    callbacks: mpsc::UnboundedSender<oneshot::Sender<()>>,
}

impl PumpBarrier {
    fn new(closed: watch::Receiver<bool>) -> (Self, mpsc::UnboundedReceiver<oneshot::Sender<()>>) {
        let (settled, _) = watch::channel(0_u64);
        let (alive, _) = watch::channel(true);
        let (callbacks, barriers) = mpsc::unbounded_channel();

        (
            Self {
                settled,
                alive,
                closed,
                callbacks,
            },
            barriers,
        )
    }

    pub(crate) fn bump_settled(&self) {
        let next = self.settled.borrow().saturating_add(1);
        self.settled.send_replace(next);
    }

    pub(crate) fn baseline(&self) -> u64 {
        *self.settled.borrow()
    }

    fn settled_since(&self, baseline: u64) -> bool {
        *self.settled.borrow() > baseline
    }

    pub(crate) fn mark_stopped(&self) {
        self.alive.send_replace(false);
    }

    /// Enqueue a pump barrier and report whether a `TurnFinished` was
    /// translated since `baseline`. Never waits forever when the session
    /// closes or the pump stops.
    pub(crate) async fn flush(&self, baseline: u64) -> bool {
        if !*self.alive.borrow() || *self.closed.borrow() {
            return self.settled_since(baseline);
        }

        let (done, mut acknowledged) = oneshot::channel();
        if self.callbacks.send(done).is_err() {
            return self.settled_since(baseline);
        }

        let mut alive = self.alive.subscribe();
        let mut closed = self.closed.clone();

        loop {
            if !*alive.borrow_and_update() || *closed.borrow_and_update() {
                return self.settled_since(baseline);
            }

            tokio::select! {
                _ = &mut acknowledged => return self.settled_since(baseline),
                changed = alive.changed() => {
                    if changed.is_err() || !*alive.borrow_and_update() {
                        return self.settled_since(baseline);
                    }
                }
                changed = closed.changed() => {
                    if changed.is_err() || *closed.borrow_and_update() {
                        return self.settled_since(baseline);
                    }
                }
            }
        }
    }
}

pub(crate) struct SessionState {
    pub(crate) id: String,
    pub(crate) version: Version,
    pub(crate) connection: ConnectionHandle,
    pub(crate) handle: Arc<SessionHandle>,
    pub(crate) startup: StartupInfo,
    pub(crate) launch_dir: PathBuf,
    pub(crate) max_image_encoded_bytes: usize,
    pub(crate) plan_supported: bool,
    pub(crate) config: Mutex<ConfigState>,
    pub(crate) config_notify: tokio::sync::Mutex<()>,
    pub(crate) prompt: Mutex<PromptState>,
    pub(crate) pending_retry_slots: Arc<Semaphore>,
    pub(crate) queue_notify: Notify,
    pub(crate) update_gate: tokio::sync::Mutex<()>,
    pub(crate) submit_gate: tokio::sync::Mutex<()>,
    pub(crate) expected_user_messages: Mutex<VecDeque<String>>,
    lifecycle: Mutex<Lifecycle>,
    pump_barrier: PumpBarrier,
    pub(crate) closed: watch::Sender<bool>,
    pub(crate) notifications_enabled: AtomicBool,
    next_message: AtomicU64,
    next_tool: AtomicU64,
    tasks: Mutex<Vec<JoinHandle<()>>>,
}

impl SessionState {
    pub(crate) fn allocate_message_id(&self, kind: &str) -> String {
        let next = self.next_message.fetch_add(1, Ordering::Relaxed) + 1;
        format!("{kind}-{next}")
    }

    pub(crate) fn allocate_tool_id(&self) -> String {
        let next = self.next_tool.fetch_add(1, Ordering::Relaxed) + 1;
        format!("call-{next}")
    }

    pub(crate) fn push_expected_user_message(&self, id: String) {
        self.expected_user_messages
            .lock()
            .expect("expected messages lock")
            .push_back(id);
    }

    pub(crate) fn pop_expected_user_message(&self) -> Option<String> {
        self.expected_user_messages
            .lock()
            .expect("expected messages lock")
            .pop_front()
    }

    pub(crate) fn remove_expected_user_message(&self, id: &str) {
        let mut queue = self
            .expected_user_messages
            .lock()
            .expect("expected messages lock");
        if let Some(position) = queue.iter().position(|item| item == id) {
            let _ = queue.remove(position);
        }
    }

    pub(crate) fn clear_expected_user_messages(&self) {
        self.expected_user_messages
            .lock()
            .expect("expected messages lock")
            .clear();
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.lifecycle.lock().expect("lifecycle lock").closed
    }

    pub(crate) fn set_last_error(&self, message: String) {
        self.lifecycle.lock().expect("lifecycle lock").last_error = Some(message);
    }

    pub(crate) fn clear_last_error(&self) {
        self.lifecycle.lock().expect("lifecycle lock").last_error = None;
    }

    pub(crate) fn take_last_error(&self) -> Option<String> {
        self.lifecycle
            .lock()
            .expect("lifecycle lock")
            .last_error
            .take()
    }

    pub(crate) fn is_active_cancelled(&self) -> bool {
        self.prompt.lock().expect("prompt lock").active_cancelled
    }

    pub(crate) fn mark_pump_stopped(&self) {
        self.pump_barrier.mark_stopped();
    }

    pub(crate) fn bump_settled(&self) {
        self.pump_barrier.bump_settled();
    }

    pub(crate) fn settled_baseline(&self) -> u64 {
        self.pump_barrier.baseline()
    }

    /// Wait until the pump has drained every session event up to the actor's
    /// current position, then report whether a `TurnFinished` was translated
    /// since `baseline`.
    pub(crate) async fn flush_pump(&self, baseline: u64) -> bool {
        // Ticket resolution can precede the actor's queued publications. A
        // harmless actor command synchronizes with them because the idle loop
        // drains publications before commands.
        let _ = self.handle.catalog_snapshot().await;
        self.pump_barrier.flush(baseline).await
    }

    pub(crate) fn push_task(&self, handle: JoinHandle<()>) {
        self.tasks.lock().expect("tasks lock").push(handle);
    }

    fn take_tasks(&self) -> Vec<JoinHandle<()>> {
        std::mem::take(&mut *self.tasks.lock().expect("tasks lock"))
    }

    pub(crate) fn view(&self) -> crate::config_options::ConfigView {
        self.config.lock().expect("config lock").view()
    }

    pub(crate) fn set_config_options_notified(&self, options: Vec<ConfigOption>) {
        self.config
            .lock()
            .expect("config lock")
            .record_notified(options);
    }

    pub(crate) async fn notify_config_options(&self) {
        if !self.notifications_enabled.load(Ordering::Acquire) {
            return;
        }

        let _guard = self.config_notify.lock().await;
        let options = self
            .config
            .lock()
            .expect("config lock")
            .rebuild_menu(self.version);
        let Some(options) = options else {
            return;
        };

        let _ = crate::updates::send_update(
            &self.connection,
            &self.id,
            crate::updates::OutUpdate::ConfigOptions { options },
        );
    }

    pub(crate) fn apply_context_snapshot(&self, context: &ContextSnapshot) {
        self.config
            .lock()
            .expect("config lock")
            .apply_context(context);
    }

    pub(crate) fn apply_catalog(&self, models: Vec<CatalogModel>) {
        self.config
            .lock()
            .expect("config lock")
            .apply_catalog(models);
    }

    pub(crate) fn apply_reasoning_levels(&self, levels: Option<Vec<ReasoningEffort>>) {
        self.config
            .lock()
            .expect("config lock")
            .apply_reasoning_levels(levels);
    }

    pub(crate) fn apply_mode(&self, mode: Mode) {
        self.config.lock().expect("config lock").mode = mode;
    }

    pub(crate) fn apply_model(&self, model: String) {
        self.config.lock().expect("config lock").model = model;
    }

    pub(crate) fn apply_reasoning_effort(&self, effort: ReasoningEffort) {
        self.config.lock().expect("config lock").reasoning_effort = effort;
    }

    pub(crate) async fn cancel_session(&self) {
        let drained = self.begin_cancel(false);
        for job in drained {
            job.responder.respond_cancelled();
        }
        let _ = self.handle.cancel().await;
        let _ = self.handle.dequeue().await;
        self.queue_notify.notify_waiters();
    }

    pub(crate) async fn send_fallback_idle(
        &self,
        stop_reason: crate::updates::OutStopReason,
        error: Option<String>,
    ) {
        let _guard = self.update_gate.lock().await;
        let _ = crate::updates::send_update(
            &self.connection,
            &self.id,
            crate::updates::OutUpdate::StateIdle {
                stop_reason: Some(stop_reason),
                error,
            },
        );
    }

    fn begin_cancel(&self, close: bool) -> Vec<QueuedPrompt> {
        let mut lifecycle = self.lifecycle.lock().expect("lifecycle lock");
        if close {
            lifecycle.closed = true;
            let _ = self.closed.send(true);
        }
        drop(lifecycle);

        let drained = {
            let mut state = self.prompt.lock().expect("prompt lock");
            if state.active {
                state.active_cancelled = true;
            }
            let drained = state.queue.drain(..).collect::<Vec<_>>();
            for job in &drained {
                if let Some(key) = &job.idempotency_key {
                    state.idempotency.remove(key);
                }
            }
            drained
        };

        self.queue_notify.notify_waiters();
        drained
    }

    pub(crate) fn finish_active_prompt(&self) {
        let mut state = self.prompt.lock().expect("prompt lock");
        state.active = false;
        state.active_cancelled = false;
    }
}

pub(crate) struct OpenSessionInputs {
    pub(crate) server: Arc<Server>,
    pub(crate) runtime: OpenRuntime,
    pub(crate) version: Version,
    pub(crate) connection: ConnectionHandle,
    pub(crate) plan_supported: bool,
    pub(crate) init: SessionInitMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionInitMode {
    Fresh,
    ResumePaused,
    Replay,
}

pub(crate) struct WatchReceivers {
    context: watch::Receiver<Versioned<ContextSnapshot>>,
    catalog: watch::Receiver<Versioned<CatalogSnapshot>>,
    reasoning: watch::Receiver<Versioned<ReasoningSnapshot>>,
}

pub(crate) struct StartedSession {
    pub(crate) session: Arc<SessionState>,
    pub(crate) initial_options: Vec<ConfigOption>,
    pump_ready: Option<oneshot::Receiver<()>>,
    release_pump: Option<oneshot::Sender<()>>,
    watches: Option<WatchReceivers>,
}

impl StartedSession {
    pub(crate) async fn wait_replay_ready(&mut self) {
        if let Some(ready) = self.pump_ready.take() {
            let _ = ready.await;
        }
    }

    pub(crate) fn activate_after_response(&mut self) {
        self.session
            .notifications_enabled
            .store(true, Ordering::Release);

        if let Some(release) = self.release_pump.take() {
            let _ = release.send(());
        }

        if let Some(watches) = self.watches.take() {
            let handle = spawn_config_watch(
                self.session.clone(),
                watches.context,
                watches.catalog,
                watches.reasoning,
            );
            self.session.push_task(handle);
        }
    }
}

pub(crate) fn start_session(inputs: OpenSessionInputs) -> StartedSession {
    let OpenSessionInputs {
        server,
        runtime,
        version,
        connection,
        plan_supported,
        init,
    } = inputs;

    let OpenRuntime {
        handle,
        events,
        startup,
        launch_dir,
        max_image_encoded_bytes,
    } = runtime;

    let context_rx = handle.watch_context();
    let catalog_rx = handle.watch_catalog();
    let reasoning_rx = handle.watch_reasoning();

    let catalog = match &catalog_rx.borrow().value {
        CatalogSnapshot::Loaded { models } => models.clone(),
        CatalogSnapshot::Pending | CatalogSnapshot::Failed { .. } => Vec::new(),
    };
    let reasoning_levels = match &reasoning_rx.borrow().value {
        ReasoningSnapshot::Loaded { levels } => Some(levels.clone()),
        ReasoningSnapshot::Pending => None,
    };
    let context = context_rx.borrow().value.clone();
    let use_context = context.session_id.as_deref() == Some(startup.session_id.as_str());

    let config = ConfigState {
        mode: if use_context {
            context.mode
        } else {
            startup.mode
        },
        model: if use_context {
            context.model.clone()
        } else {
            startup.model.clone()
        },
        route: Some(startup.route.id().to_owned()),
        reasoning_effort: if use_context {
            context.reasoning_effort
        } else {
            startup.reasoning_effort
        },
        catalog,
        reasoning_levels,
        last_notified: None,
        last_menu_context: None,
        menu_dirty: false,
        #[cfg(test)]
        menu_builds: 0,
    };

    let (closed_tx, _) = watch::channel(false);
    let (pump_barrier, pump_barriers) = PumpBarrier::new(closed_tx.subscribe());

    let session = Arc::new(SessionState {
        id: startup.session_id.clone(),
        version,
        connection,
        handle,
        startup,
        launch_dir,
        max_image_encoded_bytes,
        plan_supported,
        config: Mutex::new(config),
        config_notify: tokio::sync::Mutex::new(()),
        prompt: Mutex::new(PromptState::default()),
        pending_retry_slots: Arc::new(Semaphore::new(64)),
        queue_notify: Notify::new(),
        update_gate: tokio::sync::Mutex::new(()),
        submit_gate: tokio::sync::Mutex::new(()),
        expected_user_messages: Mutex::new(VecDeque::new()),
        lifecycle: Mutex::new(Lifecycle {
            closed: false,
            last_error: None,
        }),
        pump_barrier,
        closed: closed_tx,
        notifications_enabled: AtomicBool::new(false),
        next_message: AtomicU64::new(0),
        next_tool: AtomicU64::new(0),
        tasks: Mutex::new(Vec::new()),
    });

    let initial_options = {
        let view = session.view();
        let options = build_config_options(version, &view);
        session.set_config_options_notified(options.clone());
        options
    };

    let (pump_start, pump_ready, release_pump) = match init {
        SessionInitMode::Fresh | SessionInitMode::ResumePaused => {
            let (release_tx, release_rx) = oneshot::channel();
            (
                PumpStart::Paused {
                    release: release_rx,
                },
                None,
                Some(release_tx),
            )
        }
        SessionInitMode::Replay => {
            let (ready_tx, ready_rx) = oneshot::channel();
            let (release_tx, release_rx) = oneshot::channel();
            (
                PumpStart::ReplayThenPause {
                    ready: ready_tx,
                    release: release_rx,
                },
                Some(ready_rx),
                Some(release_tx),
            )
        }
    };

    let pump_handle = spawn_pump(session.clone(), events, pump_barriers, pump_start);
    session.push_task(pump_handle);

    let worker_handle = spawn_prompt_worker(session.clone());
    session.push_task(worker_handle);

    let _ = server.insert_session(session.clone());

    StartedSession {
        session,
        initial_options,
        pump_ready,
        release_pump,
        watches: Some(WatchReceivers {
            context: context_rx,
            catalog: catalog_rx,
            reasoning: reasoning_rx,
        }),
    }
}

pub(crate) async fn close_session(session: &SessionState) -> Result<(), Error> {
    let drained = session.begin_cancel(true);
    for job in drained {
        job.responder.respond_cancelled();
    }

    let _ = session.handle.cancel().await;
    // Let in-flight admission roll back its pending images before shutting down the actor.
    let submit_gate = session.submit_gate.lock().await;
    let mut result = session
        .handle
        .shutdown()
        .await
        .map_err(|error| map_session_error(session.version, Some(&session.id), error));

    drop(submit_gate);

    for task in session.take_tasks() {
        if task.await.is_err() && result.is_ok() {
            result = Err(internal_error("session task failed during shutdown"));
        }
    }

    result
}

pub(crate) fn session_id_or_error(raw: &str) -> Result<SessionId, Error> {
    SessionId::parse(raw).map_err(|_| invalid_params("invalid session id"))
}

pub(crate) fn reject_if_active(server: &Server, session_id: &str) -> Result<(), Error> {
    if server.has_session(session_id) {
        return Err(invalid_params("session is already active"));
    }
    Ok(())
}

pub(crate) fn reject_unsupported_session_fields(
    additional_directories: usize,
    has_system_prompt: bool,
    config_options: usize,
) -> Result<(), Error> {
    if additional_directories > 0 {
        return Err(invalid_params(
            "additionalDirectories is not supported by this agent",
        ));
    }
    if has_system_prompt {
        return Err(invalid_params(
            "systemPrompt is not supported by this agent",
        ));
    }
    if config_options > 0 {
        return Err(invalid_params(
            "initial configOptions are not supported by this agent",
        ));
    }
    Ok(())
}

pub(crate) fn require_session(
    server: &Server,
    version: Version,
    session_id: &str,
) -> Result<Arc<SessionState>, Error> {
    server
        .get_session(session_id)
        .ok_or_else(|| session_not_found(version, session_id))
}

pub(crate) async fn close_session_by_id(server: &Server, session_id: &str) -> Result<(), Error> {
    match server.remove_session(session_id) {
        Some(session) => close_session(&session).await,
        None => Ok(()),
    }
}

pub(crate) struct ListedSession {
    pub(crate) id: String,
    pub(crate) cwd: PathBuf,
    pub(crate) title: Option<String>,
    pub(crate) updated_at: Option<String>,
}

pub(crate) async fn list_sessions(
    server: &Server,
    cwd: Option<&Path>,
    has_cursor: bool,
) -> Result<Vec<ListedSession>, Error> {
    if has_cursor {
        return Err(invalid_params("invalid session/list cursor"));
    }

    if let Some(cwd) = cwd
        && !cwd.is_absolute()
    {
        return Err(invalid_params("`cwd` must be an absolute path"));
    }

    let paths = server.options.paths.clone();
    let requested = cwd.map(Path::to_path_buf);
    let scanned = tokio::task::spawn_blocking(move || {
        let (rows, warnings) = dx_session::session_rows(&paths)?;
        let requested_cwd = requested.as_deref();
        let canonical_cwd = requested_cwd.and_then(|cwd| std::fs::canonicalize(cwd).ok());
        let rows = rows
            .into_iter()
            .filter(|row| match requested_cwd {
                Some(cwd) => paths_match(cwd, canonical_cwd.as_deref(), &row.project_root),
                None => true,
            })
            .map(|row| ListedSession {
                id: row.id.as_str().to_owned(),
                cwd: row.project_root,
                title: (!row.title.trim().is_empty()).then_some(row.title),
                updated_at: Some(iso8601(row.last_message_at)),
            })
            .collect();
        Ok::<_, std::io::Error>((rows, warnings))
    })
    .await
    .map_err(|error| internal_error(format!("cannot list sessions: {error}")))?;

    let (rows, warnings) = match scanned {
        Ok(result) => result,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (Vec::new(), Vec::new()),
        Err(error) => return Err(internal_error(format!("cannot list sessions: {error}"))),
    };
    server.print_warnings(&warnings);

    Ok(rows)
}

fn paths_match(cwd: &Path, canonical_cwd: Option<&Path>, right: &Path) -> bool {
    match canonical_cwd {
        Some(canonical_cwd) => match std::fs::canonicalize(right) {
            Ok(right) => canonical_cwd == right,
            Err(_) => cwd == right,
        },
        None => cwd == right,
    }
}

pub(crate) fn iso8601(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let rem = seconds % 86_400;
    let hours = rem / 3_600;
    let minutes = (rem % 3_600) / 60;
    let seconds = rem % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}Z")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (year + i64::from(month <= 2), month, day)
}

pub(crate) async fn set_session_mode(
    session: &Arc<SessionState>,
    raw_mode: &str,
) -> Result<(), Error> {
    let mode = Mode::parse(raw_mode)
        .ok_or_else(|| invalid_params(format!("unknown mode `{raw_mode}`")))?;
    let _submit_gate = session.submit_gate.lock().await;
    session
        .handle
        .set_mode(mode)
        .await
        .map_err(|error| map_session_error(session.version, Some(&session.id), error))?;
    session.apply_mode(mode);
    Ok(())
}

pub(crate) async fn set_config_option(
    session: &Arc<SessionState>,
    config_id: &str,
    value: &str,
) -> Result<Vec<ConfigOption>, Error> {
    match config_id {
        "mode" => {
            set_session_mode(session, value).await?;
        }
        "model" => {
            let pin = ModelPin::parse(value).map_err(invalid_params)?;
            let _submit_gate = session.submit_gate.lock().await;
            session
                .handle
                .set_model(pin.clone())
                .await
                .map_err(|error| map_session_error(session.version, Some(&session.id), error))?;
            session.apply_model(pin.model.clone());
            session.config.lock().expect("config lock").route = Some(pin.route.id().to_owned());
        }
        "reasoning_effort" => {
            let effort = ReasoningEffort::parse(value)
                .ok_or_else(|| invalid_params(format!("unknown reasoning effort `{value}`")))?;
            session
                .handle
                .set_reasoning_effort(effort)
                .await
                .map_err(|error| map_session_error(session.version, Some(&session.id), error))?;
            session.apply_reasoning_effort(effort);
        }
        other => {
            return Err(invalid_params(format!("unknown config option `{other}`")));
        }
    }

    Ok(build_config_options(session.version, &session.view()))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dx_core::policy::Mode;
    use dx_core::provider::ReasoningEffort;
    use dx_session::runtime::requests::CatalogModel;
    use dx_session::runtime::subscriptions::ContextSnapshot;
    use dx_session::state::StatePaths;
    use tokio::sync::watch;

    use crate::protocol::Version;
    use crate::server::{AcpOptions, Server};

    use super::{ConfigState, PumpBarrier, iso8601, list_sessions};

    #[test]
    fn unix_timestamps_render_as_iso8601_utc() {
        assert_eq!(iso8601(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(iso8601(951_782_400), "2000-02-29T00:00:00Z");
    }

    #[tokio::test]
    async fn pump_barrier_flush_completes_without_a_turn_finished() {
        let (_closed_tx, closed_rx) = watch::channel(false);
        let (barrier, mut callbacks) = PumpBarrier::new(closed_rx);
        let pump = tokio::spawn(async move {
            if let Some(done) = callbacks.recv().await {
                let _ = done.send(());
            }
        });
        let baseline = barrier.baseline();

        let settled = tokio::time::timeout(Duration::from_secs(2), barrier.flush(baseline))
            .await
            .expect("flush must not wait for a nonexistent TurnFinished");

        assert!(!settled);
        pump.await.expect("pump task");
    }

    #[tokio::test]
    async fn pump_barrier_flush_reports_a_settled_turn_finished() {
        let (_closed_tx, closed_rx) = watch::channel(false);
        let (barrier, mut callbacks) = PumpBarrier::new(closed_rx);
        let pump = tokio::spawn(async move {
            if let Some(done) = callbacks.recv().await {
                let _ = done.send(());
            }
        });
        let baseline = barrier.baseline();
        barrier.bump_settled();

        let settled = tokio::time::timeout(Duration::from_secs(2), barrier.flush(baseline))
            .await
            .expect("flush completes after acknowledgement");

        assert!(settled);
        pump.await.expect("pump task");
    }

    #[tokio::test]
    async fn pump_barrier_flush_returns_when_pump_stops_or_session_closes() {
        let (_closed_tx, closed_rx) = watch::channel(false);
        let (stopped, callbacks) = PumpBarrier::new(closed_rx);
        let baseline = stopped.baseline();
        stopped.mark_stopped();
        let settled = tokio::time::timeout(Duration::from_secs(2), stopped.flush(baseline))
            .await
            .expect("stopped pump does not block flush");
        assert!(!settled);
        drop(callbacks);

        let (closed_tx, closed_rx) = watch::channel(false);
        let (closed, _callbacks) = PumpBarrier::new(closed_rx);
        let baseline = closed.baseline();
        closed_tx.send_replace(true);
        let settled = tokio::time::timeout(Duration::from_secs(2), closed.flush(baseline))
            .await
            .expect("closed session does not block flush");
        assert!(!settled);

        let (_closed_tx, closed_rx) = watch::channel(false);
        let (dropped, callbacks) = PumpBarrier::new(closed_rx);
        drop(callbacks);
        let baseline = dropped.baseline();
        let settled = tokio::time::timeout(Duration::from_secs(2), dropped.flush(baseline))
            .await
            .expect("dropped pump receiver does not block flush");
        assert!(!settled);
    }

    #[test]
    fn context_only_updates_skip_menu_rebuilds_while_catalog_and_reasoning_rebuild() {
        let mut config = ConfigState {
            mode: Mode::Coding,
            model: "alpha".to_owned(),
            route: Some("litellm".to_owned()),
            reasoning_effort: ReasoningEffort::Default,
            catalog: vec![CatalogModel::new("alpha", Some("litellm".to_owned()))],
            reasoning_levels: Some(vec![ReasoningEffort::Default]),
            last_notified: None,
            last_menu_context: None,
            menu_dirty: false,
            menu_builds: 0,
        };

        assert!(config.rebuild_menu(Version::V2).is_some());

        config.apply_context(&ContextSnapshot {
            session_id: Some("session".to_owned()),
            model: "alpha".to_owned(),
            route: Some("litellm".to_owned()),
            mode: Mode::Coding,
            reasoning_effort: ReasoningEffort::Default,
            context_limit: Some(128_000),
        });
        assert!(config.rebuild_menu(Version::V2).is_none());

        config.apply_catalog(vec![CatalogModel::new(
            "beta",
            Some("openrouter".to_owned()),
        )]);
        let catalog_menu = config
            .rebuild_menu(Version::V2)
            .expect("catalog change rebuilds menu");
        assert!(
            catalog_menu
                .iter()
                .flat_map(|option| &option.choices)
                .any(|choice| choice.value == "openrouter:beta")
        );

        config.apply_reasoning_levels(Some(vec![ReasoningEffort::Low]));
        let reasoning_menu = config
            .rebuild_menu(Version::V2)
            .expect("reasoning change rebuilds menu");
        assert!(
            reasoning_menu
                .iter()
                .flat_map(|option| &option.choices)
                .any(|choice| choice.value == "low")
        );

        assert_eq!(config.menu_builds, 3);
    }

    fn write_journal(paths: &StatePaths, id: &str, project: &std::path::Path, at: u64, text: &str) {
        let dir = paths.sessions.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let header = serde_json::json!({
            "v": 1,
            "at": at,
            "kind": "header",
            "session_id": id,
            "project_root": project.to_string_lossy(),
            "created_at": at,
            "model": null,
            "mode": "coding"
        });
        let message = serde_json::json!({
            "v": 1,
            "at": at,
            "kind": "message",
            "message": {
                "role": "user",
                "content": [{"kind": "text", "text": text}]
            }
        });

        std::fs::write(dir.join("journal.jsonl"), format!("{header}\n{message}\n")).unwrap();
    }

    #[tokio::test]
    async fn list_sessions_preserves_order_warnings_and_canonical_cwd_filter() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let paths = StatePaths {
            root: state.clone(),
            sessions: state.join("sessions"),
            usage: state.join("usage"),
        };
        let server = Server::new(AcpOptions {
            paths: paths.clone(),
            config: None,
            model: None,
            mode: None,
            trust_project: false,
        });
        let project = dir.path().join("project");
        let other = dir.path().join("other");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&other).unwrap();

        write_journal(&paths, "session-old", &project, 10, "older");
        write_journal(&paths, "session-new", &project, 40, "newer");
        write_journal(&paths, "session-other", &other, 50, "other project");
        let broken = paths.sessions.join("session-broken");
        std::fs::create_dir_all(&broken).unwrap();
        std::fs::write(broken.join("journal.jsonl"), "{not json\n").unwrap();

        let listed = list_sessions(&server, Some(&project.join(".")), false)
            .await
            .unwrap();

        assert_eq!(
            listed.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(),
            ["session-new", "session-old"]
        );
        assert_eq!(listed[0].title.as_deref(), Some("newer"));
        assert!(
            server
                .printed_warnings()
                .iter()
                .any(|warning| warning.contains("session-broken"))
        );
    }
}
