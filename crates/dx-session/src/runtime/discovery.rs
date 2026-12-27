//! Runtime-owned model and MCP discovery with explicit readiness.

use std::collections::{BTreeMap, BTreeSet};
use std::future::{Future, poll_fn};
use std::pin::Pin;
use std::sync::Mutex;
use std::task::Poll;

use dx_core::policy::Mode;
use dx_core::tool::ToolContext;
use dx_mcp::{Admission, McpHub, PrepareError, PreparedServer, ServerConfig, ServerState};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use super::requests::CatalogModel;
use super::subscriptions::{
    CatalogSnapshot, McpAction, McpActions, McpLifecycle, McpServerRow, McpSnapshot,
};
use crate::compose::{McpStartup, Session};
use crate::driver::mcp::McpStartupTask;
use crate::providers::Catalog;

pub(crate) const NOT_CONNECTED: &str = "not connected; run /login";

enum ReadyDiscovery {
    Catalog(Result<Result<Catalog, String>, oneshot::error::RecvError>),
    Mcp(Result<(McpHub, Vec<String>), oneshot::error::RecvError>),
    Op(Option<Box<McpReadyOp>>),
}

enum McpOpResult {
    Stop(Option<String>),
    Resume(Box<Result<PreparedServer, PrepareError>>),
}

struct McpReadyOp {
    kind: McpAction,
    server: String,
    epoch: u64,
    generation: u64,
    result: McpOpResult,
    task: Option<JoinHandle<()>>,
}

struct McpOpTask {
    kind: McpAction,
    server: String,
    epoch: u64,
    generation: u64,
    cancel: Option<watch::Sender<()>>,
    task: JoinHandle<()>,
    result: oneshot::Receiver<McpOpResult>,
}

#[derive(Default)]
struct McpControl {
    next_generation: u64,
    generations: BTreeMap<String, u64>,
    /// Servers the user stopped in this session, across ordinary mode changes.
    user_stopped: BTreeSet<String>,
    /// Stop generation each draining server is waiting to publish.
    stopping: BTreeMap<String, u64>,
    /// Resume generation each candidate is preparing.
    resuming: BTreeMap<String, u64>,
    /// Admission gate kept for observing active calls while a server drains.
    admissions: BTreeMap<String, Admission>,
    /// Safe explicit failure detail for a stopped server (e.g. failed resume).
    errors: BTreeMap<String, String>,
    /// Safe configuration/trust skip detail for a user-stopped server.
    skip_reasons: BTreeMap<String, String>,
    /// Rows that stopped because the session switched; never resumable here.
    session_stopped: BTreeMap<String, String>,
    startup_failure: Option<String>,
    snapshot: McpSnapshot,
}

impl McpControl {
    fn bump_generation(&mut self, server: &str) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        let generation = self.next_generation;
        self.generations.insert(server.to_owned(), generation);
        generation
    }

    fn generation(&mut self, server: &str) -> u64 {
        if let Some(generation) = self.generations.get(server) {
            return *generation;
        }

        self.bump_generation(server)
    }
}

/// Discovery runs off the actor loop. Readiness is the result receiver
/// itself, including channel closure when a task stops before sending, so no
/// out-of-band notification can be missed.
pub(crate) struct RuntimeDiscovery {
    catalog: Option<oneshot::Receiver<Result<Catalog, String>>>,
    ready_catalog: Option<Result<Catalog, String>>,
    catalog_task: Option<JoinHandle<()>>,
    catalog_gated: bool,
    mcp: Option<oneshot::Receiver<(McpHub, Vec<String>)>>,
    ready_mcp: Option<Result<(McpHub, Vec<String>), String>>,
    mcp_task: Option<JoinHandle<()>>,
    mcp_cancel: Option<watch::Sender<()>>,
    mcp_pending: bool,
    mcp_recipe: Option<McpStartup>,
    mcp_retirement_failed: bool,
    catalog_snapshot: CatalogSnapshot,
    control: Mutex<McpControl>,
    ops: BTreeMap<u64, McpOpTask>,
    next_op_id: u64,
    ready_ops: Vec<McpReadyOp>,
}

impl RuntimeDiscovery {
    /// Start catalog and deferred MCP discovery for one session.
    pub(crate) async fn start(session: &mut Session) -> Self {
        let mut discovery = Self {
            catalog: None,
            ready_catalog: None,
            catalog_task: None,
            catalog_gated: false,
            mcp: None,
            ready_mcp: None,
            mcp_task: None,
            mcp_cancel: None,
            mcp_pending: false,
            mcp_recipe: None,
            mcp_retirement_failed: false,
            catalog_snapshot: CatalogSnapshot::Pending,
            control: Mutex::new(McpControl::default()),
            ops: BTreeMap::new(),
            next_op_id: 1,
            ready_ops: Vec::new(),
        };

        if session.has_credentials {
            if session.catalog_pending() {
                session.seed_catalog().await;
                discovery.catalog_snapshot = catalog_snapshot(session);

                let refresh = crate::compose::start_catalog(
                    session,
                    tokio::time::Instant::now() + session.catalog_timeout,
                );
                let (result_tx, result_rx) = oneshot::channel();
                discovery.catalog_task = Some(tokio::spawn(async move {
                    let result = refresh.await;
                    let _ = result_tx.send(result);
                }));
                discovery.catalog = Some(result_rx);
                discovery.catalog_gated = !session.catalog_warm();
            } else {
                discovery.catalog_snapshot = catalog_snapshot(session);
            }
        } else {
            let _ = session.apply_catalog(Err(NOT_CONNECTED.to_owned()));
            discovery.catalog_snapshot = CatalogSnapshot::Failed {
                message: NOT_CONNECTED.to_owned(),
            };
        }

        if let Some(startup) = session.deferred_mcp.take() {
            discovery.mcp_recipe = Some(startup.clone());
            discovery.start_mcp_generation(startup, session.agent.tool_context().clone());
        } else {
            discovery.refresh_mcp_snapshot(session);
        }

        discovery
    }

    fn start_mcp_generation(&mut self, startup: McpStartup, context: ToolContext) {
        let McpStartupTask {
            cancel,
            task,
            result,
        } = crate::driver::mcp::start_generation(startup, context);
        self.mcp_task = Some(task);
        self.mcp_cancel = Some(cancel);
        self.mcp = Some(result);
        self.mcp_pending = true;
        let mut control = self.lock();
        control.stopping.clear();
        control.resuming.clear();
        control.admissions.clear();
        control.generations.clear();
        control.startup_failure = None;
        control.snapshot = McpSnapshot::Pending;
    }

    /// Whether a mode cutover must replace the live MCP generation.
    pub(crate) fn replaces_hub(&self, session: &Session) -> bool {
        crate::driver::mcp::replaces_hub(self.mcp_recipe.as_ref(), session)
            || self.mcp_task.is_some()
            || self.ready_mcp.is_some()
    }

    /// Whether this session has MCP state a session switch must not inherit.
    pub(crate) fn has_control_state(&self) -> bool {
        let control = self.lock();
        !control.user_stopped.is_empty()
            || !control.stopping.is_empty()
            || !control.resuming.is_empty()
            || !self.ops.is_empty()
    }

    /// Retire the hub now and let the actor stream diagnostics after acknowledgment.
    pub(crate) async fn retire_for_mode(
        &mut self,
        session: &mut Session,
    ) -> impl Iterator<Item = String> + use<> {
        let mut errors = crate::driver::mcp::retire_generation(
            self.mcp_cancel.take(),
            self.mcp_task.take(),
            self.mcp.take(),
        )
        .await;
        self.mcp_pending = false;
        self.cancel_mcp_operations().await;

        if let Some(ready) = self.ready_mcp.take()
            && let Ok((mut hub, _)) = ready
        {
            errors.extend(hub.stop_all().await);
        }

        let mut hub = std::mem::take(&mut session.mcp);
        errors.extend(hub.stop_all().await);
        self.mcp_retirement_failed |= !errors.is_empty();
        {
            let mut control = self.lock();
            control.stopping.clear();
            control.resuming.clear();
            control.admissions.clear();
            control.errors.clear();
            control.skip_reasons.clear();
            control.generations.clear();
            control.startup_failure = None;
        }
        errors.extend(session.replace_mcp(McpHub::new()));
        errors.into_iter()
    }

    pub(crate) fn retirement_failed(&self) -> bool {
        self.mcp_retirement_failed
    }

    pub(crate) fn catalog_snapshot(&self) -> CatalogSnapshot {
        self.catalog_snapshot.clone()
    }

    pub(crate) fn mcp_snapshot(&self) -> McpSnapshot {
        self.lock().snapshot.clone()
    }

    /// Rebuild the MCP snapshot from the hub, recipe and session overrides.
    pub(crate) fn refresh_mcp_snapshot(&self, session: &Session) {
        let mut control = self.lock();
        let pending = self.mcp_pending;
        let snapshot = build_mcp_snapshot(session, self.mcp_recipe.as_ref(), &mut control, pending);
        control.snapshot = snapshot;
    }

    /// Abort the catalog fetch in flight and start one for the session's current
    /// credentials.
    pub(crate) fn restart_catalog(&mut self, session: &mut Session) {
        if let Some(task) = self.catalog_task.take() {
            task.abort();
        }
        self.catalog = None;
        self.ready_catalog = None;
        self.catalog_gated = false;

        if !session.has_credentials {
            self.publish_unauthenticated(session);
            return;
        }

        let refresh = crate::compose::start_catalog(
            session,
            tokio::time::Instant::now() + session.catalog_timeout,
        );
        let (result_tx, result_rx) = oneshot::channel();
        self.catalog_task = Some(tokio::spawn(async move {
            let result = refresh.await;
            let _ = result_tx.send(result);
        }));
        self.catalog = Some(result_rx);
        self.catalog_gated = !session.catalog_warm();
        self.catalog_snapshot = CatalogSnapshot::Pending;
    }

    /// Seed the cached catalog and snapshot before a credential change refetches.
    pub(crate) async fn seed_catalog(&mut self, session: &mut Session) {
        session.seed_catalog().await;
        self.catalog_snapshot = catalog_snapshot(session);
    }

    /// Report a session that cannot fetch a catalog at all.
    pub(crate) fn publish_unauthenticated(&mut self, session: &mut Session) {
        if let Some(task) = self.catalog_task.take() {
            task.abort();
        }
        self.catalog = None;
        self.ready_catalog = None;
        self.catalog_gated = false;
        let _ = session.apply_catalog(Err(NOT_CONNECTED.to_owned()));
        self.catalog_snapshot = CatalogSnapshot::Failed {
            message: NOT_CONNECTED.to_owned(),
        };
    }

    /// Stop every MCP server and report the configured rows as stopped.
    pub(crate) async fn stop_for_session_switch(&mut self, session: &mut Session) -> Vec<String> {
        let configured = self
            .mcp_recipe
            .as_ref()
            .map(|startup| {
                startup
                    .configs
                    .iter()
                    .map(|config| config.name.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_else(|| session.mcp.states().keys().cloned().collect());
        self.mcp_recipe = None;
        let errors = self.retire_for_mode(session).await.collect::<Vec<_>>();
        {
            let mut control = self.lock();
            control.user_stopped.clear();
            control.session_stopped.clear();
            control.errors.clear();
            control.skip_reasons.clear();
            control.generations.clear();
            for name in configured {
                control
                    .session_stopped
                    .insert(name, "stopped because the session switched".to_owned());
            }
        }
        self.refresh_mcp_snapshot(session);
        errors
    }

    /// Clear every per-server override and in-flight action on a session change.
    pub(crate) async fn clear_mcp_overrides(&mut self, session: &mut Session) {
        self.cancel_mcp_operations().await;
        {
            let mut control = self.lock();
            control.user_stopped.clear();
            control.stopping.clear();
            control.resuming.clear();
            control.admissions.clear();
            control.errors.clear();
            control.skip_reasons.clear();
            control.session_stopped.clear();
            control.startup_failure = None;
            control.generations.clear();
        }
        self.refresh_mcp_snapshot(session);
    }

    /// Start a fresh generation after a mode cutover, capturing the target mode
    /// so the settled hub matches the agent's policy.
    ///
    /// Servers stopped by the user are excluded: an ordinary mode change never
    /// restarts them.
    pub(crate) fn restart_for_mode(&mut self, session: &Session, mode: Mode) {
        let Some(recipe) = self.mcp_recipe.clone() else {
            return;
        };
        let stopped = self.lock().user_stopped.clone();
        let configs = recipe
            .configs
            .into_iter()
            .filter(|config| !stopped.contains(&config.name))
            .collect::<Vec<_>>();
        if configs.is_empty() {
            self.mcp_pending = false;
            self.refresh_mcp_snapshot(session);
            return;
        }
        let startup = McpStartup {
            configs,
            timeout: recipe.timeout,
            proxy: recipe.proxy,
        };
        let mut context = session.agent.tool_context().clone();
        context.mode = mode;
        self.start_mcp_generation(startup, context);
    }

    /// Validate one action against the row the caller captured before async work.
    pub(crate) fn validate_mcp_action(
        &self,
        server: &str,
        generation: u64,
        action: McpAction,
        epoch: u64,
        current_epoch: u64,
    ) -> Result<(), crate::runtime::open::SessionError> {
        use crate::runtime::open::SessionError;

        if epoch != current_epoch {
            return Err(SessionError::Locked(
                "the session changed before this MCP action".into(),
            ));
        }

        let control = self.lock();
        let row = match &control.snapshot {
            McpSnapshot::Ready { servers } => servers.iter().find(|row| row.name == server),
            McpSnapshot::Pending => None,
        };
        let Some(row) = row else {
            return Err(SessionError::InvalidInput(format!(
                "MCP server `{server}` is not configured in this session"
            )));
        };
        if row.generation != generation {
            return Err(SessionError::Locked(format!(
                "MCP server `{server}` changed before this action; retry from the current list"
            )));
        }

        let available = match action {
            McpAction::Stop => row.actions.stop,
            McpAction::Resume => row.actions.resume,
        };
        if available {
            return Ok(());
        }

        let message = match action {
            McpAction::Stop => format!("MCP server `{server}` is not running"),
            McpAction::Resume => match row.state {
                McpLifecycle::Skipped => format!(
                    "MCP server `{server}` cannot be resumed because it is skipped: {}",
                    row.detail
                ),
                McpLifecycle::Failed => format!(
                    "MCP server `{server}` cannot be resumed after a failed start: {}",
                    row.detail
                ),
                McpLifecycle::Stopping { .. } => {
                    format!("MCP server `{server}` is still stopping")
                }
                McpLifecycle::Starting => {
                    format!("MCP server `{server}` is already starting")
                }
                McpLifecycle::Running => format!("MCP server `{server}` is already running"),
                McpLifecycle::Stopped => format!(
                    "MCP server `{server}` is not resumable in this session: {}",
                    row.detail
                ),
            },
        };
        Err(SessionError::Busy(message))
    }

    /// Close admission for a running server and publish its stopping row.
    ///
    /// Works from `&Session` so the busy path can gate calls immediately without
    /// owning the root registry yet.
    pub(crate) fn mark_stopping(
        &self,
        session: &Session,
        server: &str,
        expected_generation: u64,
    ) -> Result<u64, crate::runtime::open::SessionError> {
        use crate::runtime::open::SessionError;

        let mut control = self.lock();
        check_row(&control, server, expected_generation, McpAction::Stop)?;
        let admission = session
            .mcp
            .admission(server)
            .ok_or_else(|| SessionError::Busy(format!("MCP server `{server}` is not running")))?;
        admission.close();

        let generation = control.bump_generation(server);
        control.user_stopped.insert(server.to_owned());
        control.stopping.insert(server.to_owned(), generation);
        control.resuming.remove(server);
        control.errors.remove(server);
        control.skip_reasons.remove(server);
        control.admissions.insert(server.to_owned(), admission);
        let pending = self.mcp_pending;
        let snapshot = build_mcp_snapshot(session, self.mcp_recipe.as_ref(), &mut control, pending);
        control.snapshot = snapshot;
        Ok(generation)
    }

    /// Publish a user-stopped row as starting before a resume is launched.
    pub(crate) fn mark_resuming(
        &self,
        session: &Session,
        server: &str,
        expected_generation: u64,
    ) -> Result<u64, crate::runtime::open::SessionError> {
        use crate::runtime::open::SessionError;

        let mut control = self.lock();
        check_row(&control, server, expected_generation, McpAction::Resume)?;
        let _config = server_config(self.mcp_recipe.as_ref(), server).ok_or_else(|| {
            SessionError::InvalidInput(format!(
                "MCP server `{server}` has no configuration to resume"
            ))
        })?;
        let generation = control.bump_generation(server);
        control.resuming.insert(server.to_owned(), generation);
        control.errors.remove(server);
        control.skip_reasons.remove(server);
        let pending = self.mcp_pending;
        let snapshot = build_mcp_snapshot(session, self.mcp_recipe.as_ref(), &mut control, pending);
        control.snapshot = snapshot;
        Ok(generation)
    }

    /// Run the immediate part of one stop: withdraw tools and detach drain wait.
    pub(crate) fn launch_stop(
        &mut self,
        server: &str,
        epoch: u64,
        generation: u64,
        draining: Option<dx_mcp::Draining>,
    ) {
        let Some(draining) = draining else {
            return;
        };
        let (result_tx, result) = oneshot::channel();
        let task = tokio::spawn(async move {
            let error = draining.wait().await;
            let _ = result_tx.send(McpOpResult::Stop(error));
        });
        let id = self.next_op_id;
        self.next_op_id = self.next_op_id.wrapping_add(1);
        self.ops.insert(
            id,
            McpOpTask {
                kind: McpAction::Stop,
                server: server.to_owned(),
                epoch,
                generation,
                cancel: None,
                task,
                result,
            },
        );
    }

    /// Complete a stop that had no live connection to drain.
    pub(crate) fn finish_stop_without_drain(
        &self,
        session: &Session,
        server: &str,
        generation: u64,
    ) {
        let mut control = self.lock();
        if control.stopping.get(server) != Some(&generation) {
            return;
        }
        control.stopping.remove(server);
        control.admissions.remove(server);
        let pending = self.mcp_pending;
        let snapshot = build_mcp_snapshot(session, self.mcp_recipe.as_ref(), &mut control, pending);
        control.snapshot = snapshot;
    }

    pub(crate) fn is_stopping_pending(&self, server: &str, generation: u64) -> bool {
        self.lock().stopping.get(server) == Some(&generation)
    }

    pub(crate) fn is_resuming_pending(&self, server: &str, generation: u64) -> bool {
        self.lock().resuming.get(server) == Some(&generation)
    }

    /// Publish a safe failure when a validated resume cannot even launch.
    pub(crate) fn fail_resume_launch(
        &self,
        session: &Session,
        server: &str,
        generation: u64,
        message: String,
    ) {
        let mut control = self.lock();
        if control.resuming.get(server) != Some(&generation) {
            return;
        }
        control.resuming.remove(server);
        control.errors.insert(server.to_owned(), message);
        let pending = self.mcp_pending;
        let snapshot = build_mcp_snapshot(session, self.mcp_recipe.as_ref(), &mut control, pending);
        control.snapshot = snapshot;
    }

    /// Start preparing a user-stopped server off the actor loop.
    pub(crate) fn launch_resume(
        &mut self,
        session: &Session,
        server: &str,
        generation: u64,
        epoch: u64,
    ) -> Result<(), crate::runtime::open::SessionError> {
        use crate::runtime::open::SessionError;

        let recipe = self.mcp_recipe.as_ref().ok_or_else(|| {
            SessionError::InvalidInput(format!("MCP server `{server}` is not configured"))
        })?;
        let config = recipe
            .configs
            .iter()
            .find(|config| config.name == server)
            .cloned()
            .ok_or_else(|| {
                SessionError::InvalidInput(format!("MCP server `{server}` is not configured"))
            })?;
        let timeout = recipe.timeout;
        let proxy = recipe.proxy.clone();
        let mut context = session.agent.tool_context().clone();
        context.mode = session.mode;

        let (cancel, cancel_rx) = watch::channel(());
        let (result_tx, result) = oneshot::channel();
        let task = tokio::spawn(async move {
            let prepared =
                McpHub::prepare_server(config, &context, timeout, Some(cancel_rx), &proxy).await;
            let _ = result_tx.send(McpOpResult::Resume(Box::new(prepared)));
        });

        let id = self.next_op_id;
        self.next_op_id = self.next_op_id.wrapping_add(1);
        self.ops.insert(
            id,
            McpOpTask {
                kind: McpAction::Resume,
                server: server.to_owned(),
                epoch,
                generation,
                cancel: Some(cancel),
                task,
                result,
            },
        );
        Ok(())
    }

    async fn cancel_mcp_operations(&mut self) {
        let ops = std::mem::take(&mut self.ops);
        for op in ops.values() {
            if let Some(cancel) = &op.cancel {
                let _ = cancel.send(());
            }
        }
        let mut stale = std::mem::take(&mut self.ready_ops);
        for (_, mut op) in ops {
            match op.kind {
                McpAction::Resume => {
                    let _ = op.task.await;
                }
                McpAction::Stop => {
                    op.task.abort();
                    let _ = op.task.await;
                }
            }
            if let Ok(result) = op.result.try_recv() {
                stale.push(McpReadyOp {
                    kind: op.kind,
                    server: op.server,
                    epoch: op.epoch,
                    generation: op.generation,
                    result,
                    task: None,
                });
            }
        }
        let mut tasks = Vec::new();
        for mut op in stale {
            if let Some(task) = op.task.take() {
                tasks.push(task);
            }
            self.retire_stale_op(op).await;
        }
        for task in tasks {
            let _ = task.await;
        }
    }

    async fn retire_stale_op(&self, op: McpReadyOp) {
        if let McpOpResult::Resume(prepared) = op.result
            && let Ok(prepared) = *prepared
        {
            let _ = prepared.retire().await;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, McpControl> {
        self.control
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Whether execution must wait for a discovery result.
    pub(crate) fn pending(&self) -> bool {
        self.catalog_gated || self.mcp_pending
    }

    /// The reason a prompt cannot run yet while discovery settles.
    pub(crate) fn pending_message(&self) -> Option<&'static str> {
        match (self.catalog_gated, self.mcp_pending) {
            (true, true) => {
                Some("waiting for model metadata and MCP servers before running this prompt")
            }
            (true, false) => Some("waiting for model metadata before running this prompt"),
            (false, true) => Some("waiting for MCP servers before running this prompt"),
            (false, false) => None,
        }
    }

    pub(crate) fn refreshing_catalog(&self) -> bool {
        !self.catalog_gated && (self.catalog.is_some() || self.ready_catalog.is_some())
    }

    /// Whether a background receiver is still waiting for its result.
    pub(crate) fn has_receivers(&self) -> bool {
        self.catalog.is_some() || self.mcp.is_some() || !self.ops.is_empty()
    }

    /// Whether a resolved result is waiting for publication budget/application.
    pub(crate) fn has_ready(&self) -> bool {
        self.ready_catalog.is_some() || self.ready_mcp.is_some() || !self.ready_ops.is_empty()
    }

    /// Wait for one pending result receiver to resolve or close.
    ///
    /// The receiver itself is the readiness signal: a task that panics or is
    /// aborted before sending closes its channel and wakes this wait.
    pub(crate) async fn wait_ready(&mut self) {
        let has_catalog = self.catalog.is_some();
        let has_mcp = self.mcp.is_some();
        let has_ops = !self.ops.is_empty();

        if !has_catalog && !has_mcp && !has_ops {
            std::future::pending::<()>().await;
        }

        let ready = tokio::select! {
            result = async {
                self.catalog
                    .as_mut()
                    .expect("a pending catalog has a receiver")
                    .await
            }, if has_catalog => ReadyDiscovery::Catalog(result),
            result = async {
                self.mcp
                    .as_mut()
                    .expect("a pending MCP startup has a receiver")
                    .await
            }, if has_mcp => ReadyDiscovery::Mcp(result),
            result = wait_any_op(&mut self.ops), if has_ops => result,
        };

        match ready {
            ReadyDiscovery::Catalog(result) => {
                self.catalog = None;
                let _ = self.catalog_task.take();
                self.ready_catalog = Some(match result {
                    Ok(result) => result,
                    Err(_) => Err("the model catalog task stopped unexpectedly".to_owned()),
                });
            }
            ReadyDiscovery::Mcp(result) => {
                self.mcp = None;
                let _ = self.mcp_task.take();
                self.mcp_cancel = None;
                self.ready_mcp = Some(match result {
                    Ok(result) => Ok(result),
                    Err(_) => Err("the MCP startup task stopped unexpectedly".to_owned()),
                });
            }
            ReadyDiscovery::Op(op) => {
                if let Some(op) = op {
                    self.ready_ops.push(*op);
                }
            }
        }
    }

    /// Move the original diagnostics into one cursor, not a second event buffer.
    pub(crate) async fn apply_ready(
        &mut self,
        session: &mut Session,
        epoch: u64,
    ) -> (bool, Vec<String>) {
        let catalog_settled = self.ready_catalog.is_some();
        let mut warnings = Vec::new();
        if let Some(result) = self.ready_catalog.take() {
            self.catalog_gated = false;
            let (catalog_warnings, snapshot) = apply_catalog_result(session, result);
            warnings.extend(catalog_warnings);
            self.catalog_snapshot = snapshot;
        }
        if let Some(result) = self.ready_mcp.take() {
            self.mcp_pending = false;
            self.mcp_cancel = None;
            match result {
                Ok((hub, mcp_warnings)) => {
                    {
                        let mut control = self.lock();
                        control.startup_failure = None;
                    }
                    warnings.extend(mcp_warnings);
                    warnings.extend(session.replace_mcp(hub));
                }
                Err(detail) => {
                    {
                        let mut control = self.lock();
                        control.startup_failure = Some(detail.clone());
                    }
                    warnings.push(detail);
                    let _ = session.replace_mcp(McpHub::new());
                }
            }
            self.refresh_mcp_snapshot(session);
        }

        let ready_ops = std::mem::take(&mut self.ready_ops);
        if !ready_ops.is_empty() {
            warnings.extend(self.apply_ops(session, epoch, ready_ops).await);
            self.refresh_mcp_snapshot(session);
        }
        (catalog_settled, warnings)
    }

    async fn apply_ops(
        &mut self,
        session: &mut Session,
        epoch: u64,
        ops: Vec<McpReadyOp>,
    ) -> Vec<String> {
        let mut warnings = Vec::new();
        let mut tasks = Vec::new();
        for mut op in ops {
            if let Some(task) = op.task.take() {
                tasks.push(task);
            }
            match op.kind {
                McpAction::Stop => {
                    if op.epoch != epoch {
                        continue;
                    }
                    let error = match op.result {
                        McpOpResult::Stop(error) => error,
                        McpOpResult::Resume(_) => None,
                    };
                    let mut control = self.lock();
                    if control.stopping.get(&op.server) != Some(&op.generation) {
                        continue;
                    }
                    control.stopping.remove(&op.server);
                    control.admissions.remove(&op.server);
                    if let Some(error) = error {
                        control.errors.insert(op.server.clone(), error.clone());
                        warnings.push(error);
                    }
                }
                McpAction::Resume => {
                    let current = op.epoch == epoch && {
                        let control = self.lock();
                        control.resuming.get(&op.server) == Some(&op.generation)
                            && control.user_stopped.contains(&op.server)
                    };
                    if !current {
                        self.retire_stale_op(op).await;
                        continue;
                    }
                    let prepared = match op.result {
                        McpOpResult::Resume(result) => *result,
                        McpOpResult::Stop(_) => continue,
                    };
                    match prepared {
                        Ok(prepared) => {
                            let mut context = session.agent.tool_context().clone();
                            context.mode = session.mode;
                            let mut install_warnings = Vec::new();
                            match session.mcp.install_server(
                                prepared,
                                &context,
                                &mut install_warnings,
                            ) {
                                Ok(_) => {
                                    warnings.extend(install_warnings);
                                    {
                                        let mut control = self.lock();
                                        control.resuming.remove(&op.server);
                                        control.user_stopped.remove(&op.server);
                                        control.errors.remove(&op.server);
                                        control.skip_reasons.remove(&op.server);
                                    }
                                    warnings.extend(session.publish_mcp_tools());
                                }
                                Err(rejected) => {
                                    let message = format!(
                                        "MCP server `{}` could not be installed because it is \
                                 stale or no longer allowed",
                                        op.server
                                    );
                                    if let Some(retirement) = rejected.retire().await {
                                        warnings.push(retirement);
                                    }
                                    {
                                        let mut control = self.lock();
                                        control.resuming.remove(&op.server);
                                        control.errors.insert(op.server.clone(), message.clone());
                                    }
                                    warnings.push(message);
                                }
                            }
                        }
                        Err(PrepareError::Skipped { reason }) => {
                            let mut control = self.lock();
                            control.resuming.remove(&op.server);
                            control.skip_reasons.insert(op.server.clone(), reason);
                        }
                        Err(PrepareError::Failed {
                            message,
                            retirement,
                        }) => {
                            let safe =
                                format!("could not resume MCP server `{}`: {message}", op.server);
                            {
                                let mut control = self.lock();
                                control.resuming.remove(&op.server);
                                control.errors.insert(op.server.clone(), safe.clone());
                            }
                            warnings.push(safe);
                            if let Some(retirement) = retirement {
                                warnings.push(retirement);
                            }
                        }
                    }
                }
            }
        }
        for task in tasks {
            let _ = task.await;
        }
        warnings
    }

    #[cfg(test)]
    pub(crate) fn abort_catalog_task_for_test(&mut self) {
        if let Some(task) = self.catalog_task.take() {
            task.abort();
        }
    }

    /// Cancel discovery and retire any hub that started but was never installed.
    pub(crate) async fn shutdown(&mut self) {
        if let Some(task) = self.catalog_task.take() {
            task.abort();
            let _ = task.await;
        }
        self.catalog = None;
        self.ready_catalog = None;
        self.cancel_mcp_operations().await;

        let _ = crate::driver::mcp::retire_generation(
            self.mcp_cancel.take(),
            self.mcp_task.take(),
            self.mcp.take(),
        )
        .await;
        self.mcp_pending = false;
        if let Some(Ok((mut hub, _))) = self.ready_mcp.take() {
            let _ = hub.stop_all().await;
        }
        self.ready_mcp = None;
    }
}

async fn wait_any_op(ops: &mut BTreeMap<u64, McpOpTask>) -> ReadyDiscovery {
    let (id, result) = poll_fn(|cx| {
        for (id, op) in ops.iter_mut() {
            match Pin::new(&mut op.result).poll(cx) {
                Poll::Pending => continue,
                Poll::Ready(result) => return Poll::Ready((*id, result)),
            }
        }
        Poll::Pending
    })
    .await;

    let Some(op) = ops.remove(&id) else {
        return ReadyDiscovery::Op(None);
    };
    let meta = (op.kind, op.server, op.epoch, op.generation);
    let result = match result {
        Ok(result) => result,
        Err(_) => match meta.0 {
            McpAction::Stop => McpOpResult::Stop(Some(format!(
                "MCP server `{}` retirement task ended before reporting a result",
                meta.1
            ))),
            McpAction::Resume => McpOpResult::Resume(Box::new(Err(PrepareError::Failed {
                message: format!(
                    "MCP server `{}` startup task ended before reporting a result",
                    meta.1
                ),
                retirement: None,
            }))),
        },
    };
    ReadyDiscovery::Op(Some(Box::new(McpReadyOp {
        kind: meta.0,
        server: meta.1,
        epoch: meta.2,
        generation: meta.3,
        result,
        task: Some(op.task),
    })))
}

fn check_row(
    control: &McpControl,
    server: &str,
    expected_generation: u64,
    action: McpAction,
) -> Result<(), crate::runtime::open::SessionError> {
    use crate::runtime::open::SessionError;

    let row = match &control.snapshot {
        McpSnapshot::Ready { servers } => servers.iter().find(|row| row.name == server),
        McpSnapshot::Pending => None,
    };
    let Some(row) = row else {
        return Err(SessionError::InvalidInput(format!(
            "MCP server `{server}` is not configured in this session"
        )));
    };
    if row.generation != expected_generation {
        return Err(SessionError::Locked(format!(
            "MCP server `{server}` changed before this action; retry from the current list"
        )));
    }
    let available = match action {
        McpAction::Stop => row.actions.stop,
        McpAction::Resume => row.actions.resume,
    };
    if !available {
        return Err(SessionError::Busy(match action {
            McpAction::Stop => format!("MCP server `{server}` is not running"),
            McpAction::Resume => format!("MCP server `{server}` cannot be resumed"),
        }));
    }
    Ok(())
}

fn server_config<'a>(recipe: Option<&'a McpStartup>, server: &str) -> Option<&'a ServerConfig> {
    recipe.and_then(|startup| startup.configs.iter().find(|config| config.name == server))
}

fn start_allowed(config: &ServerConfig, ctx: &ToolContext) -> bool {
    if ctx.mode != Mode::Plan {
        return true;
    }
    if config.plan != dx_mcp::PlanTrust::ReadOnly {
        return false;
    }
    match config.transport {
        dx_mcp::Transport::Stdio { .. } => ctx.sandbox.is_some(),
        dx_mcp::Transport::Http { .. } => true,
    }
}

fn start_denial(config: &ServerConfig, ctx: &ToolContext) -> String {
    if !config.plan.is_read_only() {
        return dx_mcp::untrusted_message(&config.name);
    }
    if matches!(config.transport, dx_mcp::Transport::Stdio { .. }) && ctx.sandbox.is_none() {
        return format!(
            "MCP server `{}` was not started in plan mode because the planning sandbox is \
             unavailable; refusing to run a planning server on the host",
            config.name
        );
    }
    String::new()
}

fn tools_for_server(hub: &McpHub, server: &str, disabled: &BTreeSet<String>) -> Vec<String> {
    let mut tools = hub
        .tool_names()
        .into_iter()
        .filter(|tool| hub.server_of(tool) == Some(server) && !disabled.contains(*tool))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    tools.sort();
    tools
}

fn build_mcp_snapshot(
    session: &Session,
    recipe: Option<&McpStartup>,
    control: &mut McpControl,
    pending: bool,
) -> McpSnapshot {
    if pending {
        return McpSnapshot::Pending;
    }

    let context = session.agent.tool_context();
    let disabled = &session.prompt_inputs.settings.tool_disabled;
    let mut names = BTreeSet::new();
    if let Some(recipe) = recipe {
        names.extend(recipe.configs.iter().map(|config| config.name.clone()));
    }
    names.extend(session.mcp.states().keys().cloned());
    names.extend(control.user_stopped.iter().cloned());
    names.extend(control.stopping.keys().cloned());
    names.extend(control.resuming.keys().cloned());
    names.extend(control.session_stopped.keys().cloned());
    names.extend(control.errors.keys().cloned());

    let mut servers = Vec::new();
    for name in names {
        let generation = control.generation(&name);
        let config = server_config(recipe, &name);
        let hub_state = session.mcp.state(&name);

        let (state, detail, tools, actions) = if control.stopping.contains_key(&name) {
            let active_calls = control.admissions.get(&name).map_or(0, Admission::active);
            (
                McpLifecycle::Stopping { active_calls },
                String::new(),
                Vec::new(),
                McpActions::default(),
            )
        } else if control.resuming.contains_key(&name) {
            (
                McpLifecycle::Starting,
                String::new(),
                Vec::new(),
                McpActions::default(),
            )
        } else if control.user_stopped.contains(&name) {
            match config {
                Some(config) if start_allowed(config, context) => {
                    let detail = control
                        .errors
                        .get(&name)
                        .cloned()
                        .unwrap_or_else(|| "stopped by user".to_owned());
                    (
                        McpLifecycle::Stopped,
                        detail,
                        Vec::new(),
                        McpActions {
                            stop: false,
                            resume: true,
                        },
                    )
                }
                Some(config) => {
                    let detail = control
                        .skip_reasons
                        .get(&name)
                        .cloned()
                        .unwrap_or_else(|| start_denial(config, context));
                    (
                        McpLifecycle::Skipped,
                        detail,
                        Vec::new(),
                        McpActions::default(),
                    )
                }
                None => (
                    McpLifecycle::Skipped,
                    "server is not configured".to_owned(),
                    Vec::new(),
                    McpActions::default(),
                ),
            }
        } else if let Some(hub_state) = hub_state {
            match hub_state {
                ServerState::Ready { .. } => (
                    McpLifecycle::Running,
                    String::new(),
                    tools_for_server(&session.mcp, &name, disabled),
                    McpActions {
                        stop: true,
                        resume: false,
                    },
                ),
                ServerState::Skipped { reason } => (
                    McpLifecycle::Skipped,
                    reason.clone(),
                    Vec::new(),
                    McpActions::default(),
                ),
                ServerState::Failed { message } => (
                    McpLifecycle::Failed,
                    message.clone(),
                    Vec::new(),
                    McpActions::default(),
                ),
            }
        } else if let Some(detail) = control.session_stopped.get(&name) {
            (
                McpLifecycle::Stopped,
                detail.clone(),
                Vec::new(),
                McpActions::default(),
            )
        } else if let Some(detail) = &control.startup_failure {
            (
                McpLifecycle::Failed,
                detail.clone(),
                Vec::new(),
                McpActions::default(),
            )
        } else if config.is_some() {
            (
                McpLifecycle::Starting,
                String::new(),
                Vec::new(),
                McpActions::default(),
            )
        } else {
            continue;
        };

        servers.push(McpServerRow {
            name,
            state,
            tools,
            detail,
            generation,
            actions,
        });
    }

    McpSnapshot::Ready { servers }
}

fn apply_catalog_result(
    session: &mut Session,
    result: Result<Catalog, String>,
) -> (Vec<String>, CatalogSnapshot) {
    let mut warnings = Vec::new();
    let snapshot = match result {
        Ok(mut catalog) => {
            warnings = std::mem::take(&mut catalog.warnings);
            for _ in &warnings {
                tracing::warn!(target: "dx::runtime", "provider catalog unavailable");
            }
            let models = catalog
                .models
                .iter()
                .map(|model| CatalogModel {
                    id: model.id.clone(),
                    name: model.name.clone(),
                    provider: model.provider.clone(),
                })
                .collect();
            if let Some(extra) = session.apply_catalog(Ok(catalog)).unwrap_or_else(|error| {
                Some(format!(
                    "model metadata loaded, but its limits could not be applied: {error}"
                ))
            }) {
                tracing::warn!(target: "dx::runtime", "model metadata warning");
                warnings.push(extra);
            }
            CatalogSnapshot::Loaded { models }
        }
        Err(message) => {
            let _ = session.apply_catalog(Err(message.clone()));
            tracing::warn!(target: "dx::runtime", "could not load model metadata; using configured fallback limits");
            CatalogSnapshot::Failed { message }
        }
    };
    (warnings, snapshot)
}

fn catalog_snapshot(session: &Session) -> CatalogSnapshot {
    if session.model_catalog.is_empty() {
        return CatalogSnapshot::Pending;
    }

    CatalogSnapshot::Loaded {
        models: session
            .model_catalog
            .iter()
            .map(|model| CatalogModel {
                id: model.id.clone(),
                name: model.name.clone(),
                provider: model.provider.clone(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::{McpAction, McpOpResult, McpOpTask, RuntimeDiscovery};
    use crate::compose::McpStartup;
    use crate::runtime::subscriptions::{CatalogSnapshot, McpLifecycle};

    fn configured(names: &[&str]) -> McpStartup {
        McpStartup {
            configs: names
                .iter()
                .map(|name| dx_mcp::ServerConfig {
                    name: (*name).to_owned(),
                    transport: dx_mcp::Transport::Stdio {
                        command: vec!["true".to_owned()],
                        cwd: std::env::temp_dir(),
                    },
                    pass_env: Vec::new(),
                    literal_env: Default::default(),
                    plan: dx_mcp::PlanTrust::ReadOnly,
                })
                .collect(),
            timeout: std::time::Duration::from_secs(1),
            proxy: dx_http::ProxyPolicy::default(),
        }
    }

    #[tokio::test]
    async fn mcp_startup_task_failure_reports_each_configured_server() {
        let (tx, rx) = tokio::sync::oneshot::channel();
        drop(tx);
        let mut discovery = RuntimeDiscovery {
            catalog: None,
            ready_catalog: None,
            catalog_task: None,
            catalog_gated: false,
            mcp: Some(rx),
            ready_mcp: None,
            mcp_task: None,
            mcp_cancel: None,
            mcp_pending: true,
            mcp_recipe: Some(configured(&["zeta", "alpha"])),
            mcp_retirement_failed: false,
            catalog_snapshot: CatalogSnapshot::Pending,
            control: Default::default(),
            ops: Default::default(),
            next_op_id: 1,
            ready_ops: Vec::new(),
        };

        discovery.wait_ready().await;

        let Err(detail) = discovery
            .ready_mcp
            .take()
            .expect("the stopped startup task resolves")
        else {
            panic!("the stopped task reports failure");
        };
        assert!(
            detail.contains("MCP startup task stopped unexpectedly"),
            "{detail}"
        );
        let rows = discovery.rows_without_tools_for_test("failed", &detail);
        assert_eq!(
            rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(),
            vec!["alpha", "zeta"]
        );
        for row in rows {
            assert_eq!(row.state, McpLifecycle::Failed);
            assert!(row.tools.is_empty());
            assert_eq!(row.detail, detail);
        }
    }

    #[tokio::test]
    async fn wait_ready_retains_op_result_when_future_is_dropped() {
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let (send_tx, send_rx) = tokio::sync::oneshot::channel::<()>();
        let (reported_tx, reported_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let finished = Arc::new(AtomicBool::new(false));
        let task_finished = Arc::clone(&finished);
        let task = tokio::spawn(async move {
            let _ = send_rx.await;
            let _ = result_tx.send(McpOpResult::Stop(Some("stop done".to_owned())));
            let _ = reported_tx.send(());
            let _ = release_rx.await;
            task_finished.store(true, Ordering::SeqCst);
        });
        let mut discovery = RuntimeDiscovery {
            catalog: None,
            ready_catalog: None,
            catalog_task: None,
            catalog_gated: false,
            mcp: None,
            ready_mcp: None,
            mcp_task: None,
            mcp_cancel: None,
            mcp_pending: false,
            mcp_recipe: None,
            mcp_retirement_failed: false,
            catalog_snapshot: CatalogSnapshot::Pending,
            control: Default::default(),
            ops: Default::default(),
            next_op_id: 1,
            ready_ops: Vec::new(),
        };
        discovery.ops.insert(
            7,
            McpOpTask {
                kind: McpAction::Stop,
                server: "A".to_owned(),
                epoch: 1,
                generation: 3,
                cancel: None,
                task,
                result: result_rx,
            },
        );

        // Cancelling the wait before the result arrives keeps the pending op.
        tokio::select! {
            biased;
            () = discovery.wait_ready() => panic!("wait_ready completed before the result"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(discovery.ops.len(), 1);
        assert!(discovery.ready_ops.is_empty());

        send_tx.send(()).expect("release the result send");
        reported_rx.await.expect("the task reports its result");

        // Poll wait_ready first while the completion task yields after sending
        // its result, then let a competing ready branch win if another await
        // still stood between consuming the result and retaining it.
        tokio::select! {
            biased;
            () = discovery.wait_ready() => {}
            () = std::future::ready(()) => {}
        }

        assert!(discovery.ops.is_empty(), "the op result was consumed once");
        assert_eq!(discovery.ready_ops.len(), 1, "the result must be retained");
        let op = &mut discovery.ready_ops[0];
        assert_eq!((op.server.as_str(), op.generation), ("A", 3));
        assert!(
            matches!(&op.result, McpOpResult::Stop(Some(message)) if message == "stop done"),
            "the completed result was lost"
        );
        let task = op.task.take().expect("the completion task is retained");
        release_tx.send(()).expect("release the task");
        task.await.expect("the completion task joins");
        assert!(finished.load(Ordering::SeqCst));
    }

    impl RuntimeDiscovery {
        fn rows_without_tools_for_test(
            &self,
            state: &str,
            detail: &str,
        ) -> Vec<crate::runtime::subscriptions::McpServerRow> {
            let mut names = self
                .mcp_recipe
                .as_ref()
                .map(|startup| {
                    startup
                        .configs
                        .iter()
                        .map(|config| config.name.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            names.sort_unstable();
            names.dedup();
            let lifecycle = match state {
                "failed" => McpLifecycle::Failed,
                "skipped" => McpLifecycle::Skipped,
                _ => McpLifecycle::Stopped,
            };
            names
                .into_iter()
                .map(|name| crate::runtime::subscriptions::McpServerRow {
                    name,
                    state: lifecycle,
                    tools: Vec::new(),
                    detail: detail.to_owned(),
                    generation: 0,
                    actions: Default::default(),
                })
                .collect()
        }
    }
}
