//! Starting, tracking, and stopping every configured MCP server.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::{Future, poll_fn};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::Duration;

use dx_core::policy::Mode;
use dx_core::tool::{Tool, ToolContext, ToolRegistry};
use dx_http::ProxyPolicy;
use tokio::process::Child;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::admission::Admission;
use crate::client::ClientHandle;
use crate::config::{Env, PlanTrust, ProcessEnv, ServerConfig, Transport};
use crate::name;
use crate::tool::McpTool;
use crate::transport::{self, Client, SpawnMode};

/// How long a server gets to answer `close()` before it is killed.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

/// Monotonic ordering for hub creation, server preparation, and stops.
static NEXT_EPOCH: AtomicU64 = AtomicU64::new(1);

fn next_epoch() -> u64 {
    NEXT_EPOCH.fetch_add(1, Ordering::Relaxed)
}

/// What happened to one configured server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerState {
    /// Started and listed its tools.
    Ready { tools: usize },
    /// Configured, but not started in this run, with the reason.
    Skipped { reason: String },
    /// Start, handshake, or discovery failed.
    Failed { message: String },
}

/// A running server and everything needed to stop it.
struct Running {
    /// `None` once shutdown has taken it.
    client: Option<Client>,
    handle: ClientHandle,
    child: Option<Child>,
    /// How this generation was started. Every tool it contributes records the
    /// value, so a plan-mode agent can refuse a local server that a coding
    /// generation started on the host.
    spawn: SpawnMode,
    /// Admission for this connection generation, shared by its tools.
    admission: Admission,
}

impl Running {
    /// Withdraw the tools, then close the session and kill a stdio child that
    /// ignored the close.
    ///
    /// A remote server has no child; only its session close is left, and that
    /// one never delays the caller.
    async fn stop(mut self, server: &str) -> Result<(), String> {
        self.admission.close();
        self.handle.close();
        stop_connection(server, self.client.take(), self.child.take()).await
    }
}

/// Retire one connection, reporting only a local child whose exit could not be
/// confirmed.
///
/// A remote server has no process to reap, and terminating its session is a
/// network round trip whose result is discarded, so that close runs detached: a
/// mode switch must not wait for a server on the other side of the network to
/// answer. The handle is already closed by then, so no call can reach the server
/// meanwhile, and a close still in flight at process exit is simply dropped.
/// A local server is never detached: its child is killed and reaped here, so a
/// confirmed exit is what the caller returns on.
async fn stop_connection(
    server: &str,
    client: Option<Client>,
    child: Option<Child>,
) -> Result<(), String> {
    let Some(mut child) = child else {
        if let Some(mut client) = client {
            tokio::spawn(async move {
                let _ = client.close_with_timeout(SHUTDOWN_GRACE).await;
            });
        }

        return Ok(());
    };

    if let Some(mut client) = client {
        let _ = client.close_with_timeout(SHUTDOWN_GRACE).await;
    }

    // Even when signaling fails, wait may confirm it already exited.
    kill_owned_group(&child);
    let _ = child.start_kill();
    match tokio::time::timeout(SHUTDOWN_GRACE, child.wait()).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(error)) => Err(format!(
            "could not retire local MCP server `{server}`: {error}"
        )),
        Err(_) => Err(format!("timed out retiring local MCP server `{server}`")),
    }
}

/// Terminate the child's own process group so a launcher's descendants go too.
#[cfg(unix)]
fn kill_owned_group(child: &Child) {
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::{Pid, getpgid};

    let Some(pid) = child.id() else {
        return;
    };
    let pid = Pid::from_raw(pid as i32);

    if getpgid(Some(pid)).is_ok_and(|group| group == pid) {
        let _ = killpg(pid, Signal::SIGKILL);
    }
}

#[cfg(not(unix))]
fn kill_owned_group(_child: &Child) {}

/// One server connection that finished discovery but has not been published.
pub struct PreparedServer {
    config: ServerConfig,
    running: Running,
    definitions: Vec<rmcp::model::Tool>,
    /// Ordering token captured when this candidate started preparing.
    generation: u64,
}

impl fmt::Debug for PreparedServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PreparedServer")
            .field("server", &self.config.name)
            .field("tools", &self.definitions.len())
            .finish()
    }
}

impl PreparedServer {
    /// The configured server name.
    pub fn server(&self) -> &str {
        &self.config.name
    }

    /// Retire a candidate that will not be installed and return any local
    /// process retirement failure.
    pub async fn retire(self) -> Option<String> {
        let PreparedServer {
            config, running, ..
        } = self;

        running.admission.close();
        running.stop(&config.name).await.err()
    }
}

/// Why a configured server could not produce a ready connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrepareError {
    /// The current mode's trust rules refuse to start this server.
    Skipped { reason: String },
    /// Startup, handshake, or discovery failed.
    Failed {
        message: String,
        retirement: Option<String>,
    },
}

impl PrepareError {
    /// The user-facing reason this server was not prepared.
    pub fn message(&self) -> &str {
        match self {
            Self::Skipped { reason } => reason,
            Self::Failed { message, .. } => message,
        }
    }
}

/// A prepared connection that could not be installed into a hub.
///
/// The candidate is still owned here so the caller can retire it cleanly;
/// dropping this value also closes the handle and kills a local child.
#[derive(Debug)]
pub struct RejectedServer {
    prepared: Box<PreparedServer>,
}

impl RejectedServer {
    /// The configured server name.
    pub fn server(&self) -> &str {
        self.prepared.server()
    }

    /// Retire the rejected connection and return any local retirement error.
    pub async fn retire(self) -> Option<String> {
        self.prepared.retire().await
    }
}

/// The status of a detached drain task, shared with its [`Draining`] handle.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DrainStatus {
    Running,
    Finished(Option<String>),
}

/// Shared completion and observation state for one detached drain.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DrainRecord {
    status: DrainStatus,
    observed: bool,
}

/// A stopped server connection draining and retiring in the background.
///
/// Dropping this handle detaches only the observer: the hub still tracks the
/// task so shutdown can cancel and await it. Awaiting [`wait`](Self::wait)
/// observes its retirement result once. The admission gate was already closed
/// when the server was withdrawn, so old handles stay closed regardless.
pub struct Draining {
    server: String,
    record: Arc<Mutex<DrainRecord>>,
    changed: watch::Receiver<()>,
}

impl Draining {
    /// The server whose connection is draining.
    pub fn server(&self) -> &str {
        &self.server
    }

    /// Whether the background retirement task has finished.
    pub fn is_finished(&self) -> bool {
        matches!(
            self.record
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .status,
            DrainStatus::Finished(_)
        )
    }

    /// Wait for retirement to finish and report an unconfirmed local exit.
    ///
    /// The result is marked observed so a later hub shutdown does not replay an
    /// error the caller already received.
    pub async fn wait(mut self) -> Option<String> {
        loop {
            if let Some(result) = self.finished() {
                self.mark_observed();
                return result;
            }

            if self.changed.changed().await.is_err() {
                if let Some(result) = self.finished() {
                    self.mark_observed();
                    return result;
                }

                return Some(format!(
                    "MCP server `{}` retirement task ended before reporting a result",
                    self.server
                ));
            }
        }
    }

    fn finished(&self) -> Option<Option<String>> {
        match &self
            .record
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .status
        {
            DrainStatus::Running => None,
            DrainStatus::Finished(error) => Some(error.clone()),
        }
    }

    fn mark_observed(&self) {
        self.record
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .observed = true;
    }
}

/// The hub-owned owner of one detached drain task.
struct DrainTask {
    server: String,
    cancel: watch::Sender<bool>,
    record: Arc<Mutex<DrainRecord>>,
    task: JoinHandle<()>,
}

fn spawn_drain(server: String, running: Running) -> (Draining, DrainTask) {
    let (cancel, mut cancellation) = watch::channel(false);
    let record = Arc::new(Mutex::new(DrainRecord {
        status: DrainStatus::Running,
        observed: false,
    }));
    let (changed, changed_rx) = watch::channel(());
    let task_server = server.clone();
    let task_record = Arc::clone(&record);
    let task = tokio::spawn(async move {
        tokio::select! {
            biased;
            _ = cancellation.wait_for(|cancelled| *cancelled) => {}
            _ = running.admission.drained() => {}
        }

        let result = match running.stop(&task_server).await {
            Ok(()) => None,
            Err(error) => {
                tracing::warn!(target: "dx::mcp", "MCP server `{task_server}` retirement failed");
                Some(error)
            }
        };

        task_record
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .status = DrainStatus::Finished(result);
        changed.send_replace(());
    });

    (
        Draining {
            server: server.clone(),
            record: Arc::clone(&record),
            changed: changed_rx,
        },
        DrainTask {
            server,
            cancel,
            record,
            task,
        },
    )
}

/// Every configured server, plus the tools they contribute.
///
/// Dropping the hub shuts every server down, so a session switch or a failed
/// build cannot leave a server process behind.
pub struct McpHub {
    /// Ordering token created before any server preparation for this hub.
    created_epoch: u64,
    /// Per-server outcome, in server-name order.
    servers: BTreeMap<String, ServerState>,
    /// Per-server live state, for servers that started.
    running: BTreeMap<String, Running>,
    /// The tools this hub contributes, in discovery order.
    tool_list: Vec<McpTool>,
    /// Model-visible name to the server's own tool name.
    remote_names: BTreeMap<String, String>,
    /// Model-visible name to server name.
    owners: BTreeMap<String, String>,
    /// A local child whose exit could not be confirmed during failed startup.
    retirement_errors: Vec<String>,
    /// Per-server stop epoch; candidates prepared at or before it are stale.
    stopped_at: BTreeMap<String, u64>,
    /// Last `stop_all` epoch; candidates prepared before it are stale.
    stopped_all_at: u64,
    /// Detached per-server drains that shutdown must cancel and await.
    drains: Vec<DrainTask>,
}

impl Default for McpHub {
    fn default() -> Self {
        Self {
            created_epoch: next_epoch(),
            servers: BTreeMap::new(),
            running: BTreeMap::new(),
            tool_list: Vec::new(),
            remote_names: BTreeMap::new(),
            owners: BTreeMap::new(),
            retirement_errors: Vec::new(),
            stopped_at: BTreeMap::new(),
            stopped_all_at: 0,
            drains: Vec::new(),
        }
    }
}

impl Drop for McpHub {
    fn drop(&mut self) {
        for drain in self.drains.drain(..) {
            let _ = drain.cancel.send(true);
            drop(drain.task);
        }
    }
}

impl McpHub {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start one configured server without publishing its tools into a hub.
    ///
    /// The connection uses the current mode's trust rules and normal credential
    /// resolution. The returned candidate records a preparation epoch: it must
    /// be prepared after the target hub exists and after any stop it is meant
    /// to resume past, or [`McpHub::install_server`] rejects it as stale. Install
    /// it with [`McpHub::install_server`], or call [`PreparedServer::retire`]
    /// when it turns out to be stale.
    pub async fn prepare_server(
        config: ServerConfig,
        ctx: &ToolContext,
        startup_timeout: Duration,
        cancel: Option<watch::Receiver<()>>,
        proxy: &ProxyPolicy,
    ) -> Result<PreparedServer, PrepareError> {
        Self::prepare_server_with_env(config, ctx, startup_timeout, &ProcessEnv, cancel, proxy)
            .await
    }

    /// [`McpHub::prepare_server`] with an injected environment for tests.
    ///
    /// The same preparation-epoch ordering and install rules apply.
    pub async fn prepare_server_with_env(
        config: ServerConfig,
        ctx: &ToolContext,
        startup_timeout: Duration,
        env: &dyn Env,
        cancel: Option<watch::Receiver<()>>,
        proxy: &ProxyPolicy,
    ) -> Result<PreparedServer, PrepareError> {
        let mode = match spawn_mode(&config, ctx) {
            Ok(mode) => mode,
            Err(reason) => return Err(PrepareError::Skipped { reason }),
        };
        let (outcome, retirement) =
            prepare_one(&config, mode, ctx, startup_timeout, env, cancel, proxy).await;

        match outcome {
            Ok(prepared) => Ok(prepared),
            Err(message) => Err(PrepareError::Failed {
                message,
                retirement,
            }),
        }
    }

    /// Publish a prepared connection into this hub under its current naming
    /// and trust rules.
    ///
    /// The candidate must have been prepared after this hub was created and
    /// after this server's latest [`stop`](Self::stop) or any
    /// [`stop_all`](Self::stop_all); otherwise it is returned untouched as
    /// stale. It is also returned untouched when this hub already runs that
    /// server or the current context no longer permits its spawn mode. A
    /// rejected candidate can be retired with [`RejectedServer::retire`] or
    /// dropped, which closes its handle and kills any local child.
    pub fn install_server(
        &mut self,
        prepared: PreparedServer,
        ctx: &ToolContext,
        warnings: &mut Vec<String>,
    ) -> Result<usize, RejectedServer> {
        self.prune_drains();

        let stale = prepared.generation < self.created_epoch
            || prepared.generation <= self.stopped_all_at
            || self
                .stopped_at
                .get(&prepared.config.name)
                .is_some_and(|stopped| prepared.generation <= *stopped);

        if stale || spawn_mode(&prepared.config, ctx) != Ok(prepared.running.spawn) {
            return Err(RejectedServer {
                prepared: Box::new(prepared),
            });
        }

        if self.running.contains_key(&prepared.config.name) {
            return Err(RejectedServer {
                prepared: Box::new(prepared),
            });
        }

        let PreparedServer {
            config,
            running,
            definitions,
            ..
        } = prepared;
        let accepted = self.add_tools(&config, &running, definitions, warnings);

        self.servers
            .insert(config.name.clone(), ServerState::Ready { tools: accepted });
        self.running.insert(config.name, running);

        Ok(accepted)
    }

    /// Start every configured server concurrently and return once all settle.
    ///
    /// A server that fails becomes [`ServerState::Failed`]; the hub keeps the
    /// rest. `warnings` receives one line per server that did not start, so a
    /// frontend can show them in the transcript.
    pub async fn start(
        configs: Vec<ServerConfig>,
        ctx: &ToolContext,
        startup_timeout: Duration,
        warnings: &mut Vec<String>,
    ) -> Self {
        Self::start_with_proxy(
            configs,
            ctx,
            startup_timeout,
            &ProxyPolicy::default(),
            warnings,
        )
        .await
    }

    /// Start every configured server with a forward proxy for HTTP transports.
    pub async fn start_with_proxy(
        configs: Vec<ServerConfig>,
        ctx: &ToolContext,
        startup_timeout: Duration,
        proxy: &ProxyPolicy,
        warnings: &mut Vec<String>,
    ) -> Self {
        Self::start_inner(
            configs,
            ctx,
            startup_timeout,
            &ProcessEnv,
            None,
            proxy,
            warnings,
        )
        .await
    }

    /// [`McpHub::start`] with an injected environment.
    ///
    /// Credentials are read through `env`, so a test supplies a fixed map
    /// instead of mutating the process environment.
    pub async fn start_with_env(
        configs: Vec<ServerConfig>,
        ctx: &ToolContext,
        startup_timeout: Duration,
        env: Arc<dyn Env>,
        warnings: &mut Vec<String>,
    ) -> Self {
        Self::start_inner(
            configs,
            ctx,
            startup_timeout,
            env.as_ref(),
            None,
            &ProxyPolicy::default(),
            warnings,
        )
        .await
    }

    /// Start a generation that can be retired before discovery settles. The
    /// returned hub still owns any connections that completed before cancellation.
    pub async fn start_cancellable(
        configs: Vec<ServerConfig>,
        ctx: &ToolContext,
        startup_timeout: Duration,
        cancel: watch::Receiver<()>,
        warnings: &mut Vec<String>,
    ) -> Self {
        Self::start_cancellable_with_proxy(
            configs,
            ctx,
            startup_timeout,
            cancel,
            &ProxyPolicy::default(),
            warnings,
        )
        .await
    }

    /// Start a cancellable generation with a forward proxy for HTTP transports.
    pub async fn start_cancellable_with_proxy(
        configs: Vec<ServerConfig>,
        ctx: &ToolContext,
        startup_timeout: Duration,
        cancel: watch::Receiver<()>,
        proxy: &ProxyPolicy,
        warnings: &mut Vec<String>,
    ) -> Self {
        Self::start_inner(
            configs,
            ctx,
            startup_timeout,
            &ProcessEnv,
            Some(cancel),
            proxy,
            warnings,
        )
        .await
    }

    async fn start_inner(
        configs: Vec<ServerConfig>,
        ctx: &ToolContext,
        startup_timeout: Duration,
        env: &dyn Env,
        cancel: Option<watch::Receiver<()>>,
        proxy: &ProxyPolicy,
        warnings: &mut Vec<String>,
    ) -> Self {
        let mut hub = Self::new();

        if configs.is_empty() {
            return hub;
        }

        // Decide the spawn mode once, before starting anything: a refusal here
        // is a configuration or mode decision, not a startup failure. A
        // duplicate server name later in the list must not start a second
        // connection or overwrite the first configuration's outcome.
        let mut to_start = Vec::new();
        let mut seen = BTreeSet::new();

        for config in configs {
            if !seen.insert(config.name.clone()) {
                warnings.push(format!(
                    "MCP server `{}` is configured more than once; ignoring the duplicate",
                    config.name
                ));

                continue;
            }

            match spawn_mode(&config, ctx) {
                Ok(mode) => to_start.push((config, mode)),
                Err(reason) => {
                    warnings.push(reason.clone());
                    hub.servers
                        .insert(config.name.clone(), ServerState::Skipped { reason });
                }
            }
        }

        // The initialization and discovery timeouts are not multiplied by
        // the number of configured servers.
        let started = scoped_join(to_start.into_iter().map(|(config, mode)| {
            let cancel = cancel.clone();
            async move {
                let (outcome, retirement) =
                    prepare_one(&config, mode, ctx, startup_timeout, env, cancel, proxy).await;
                (config, outcome, retirement)
            }
        }))
        .await;

        for (config, outcome, retirement) in started {
            if let Some(message) = retirement {
                warnings.push(message.clone());
                hub.retirement_errors.push(message);
            }

            match outcome {
                Ok(prepared) => {
                    if let Err(rejected) = hub.install_server(prepared, ctx, warnings) {
                        let message = format!(
                            "MCP server `{}` could not be installed because it is already running \
                             or no longer allowed",
                            rejected.server()
                        );

                        warnings.push(message.clone());

                        if !hub.running.contains_key(&config.name) {
                            hub.servers
                                .insert(config.name.clone(), ServerState::Failed { message });
                        }

                        if let Some(message) = rejected.retire().await {
                            warnings.push(message.clone());
                            hub.retirement_errors.push(message);
                        }
                    }
                }
                Err(message) => {
                    warnings.push(message.clone());
                    hub.servers
                        .insert(config.name.clone(), ServerState::Failed { message });
                }
            }
        }

        hub
    }

    /// Register one server's tools and return how many were accepted.
    fn add_tools(
        &mut self,
        config: &ServerConfig,
        running: &Running,
        definitions: Vec<rmcp::model::Tool>,
        warnings: &mut Vec<String>,
    ) -> usize {
        let mut accepted = 0;

        for definition in definitions {
            let model_name = self.unique_name(&config.name, definition.name.as_ref(), warnings);
            let tool = McpTool::new(
                model_name.clone(),
                config,
                &definition,
                running.handle.clone(),
                running.admission.clone(),
                running.spawn,
            );

            self.remote_names
                .insert(model_name.clone(), tool.remote_name().to_owned());
            self.owners.insert(model_name, config.name.clone());
            self.tool_list.push(tool);
            accepted += 1;
        }

        accepted
    }

    /// A model-visible name no other tool has taken.
    fn unique_name(&self, server: &str, tool: &str, warnings: &mut Vec<String>) -> String {
        let base = name::model_name(server, tool);

        if self.is_free(&base) {
            return base;
        }

        let mut counter = 2u32;
        loop {
            let suffix = format!("_{counter}");
            let candidate = if base.len() + suffix.len() <= name::MAX_NAME_LEN {
                format!("{base}{suffix}")
            } else {
                let cut = name::MAX_NAME_LEN.saturating_sub(suffix.len());
                format!("{}{suffix}", &base[..cut])
            };

            if self.is_free(&candidate) {
                warnings.push(format!(
                    "MCP tool `{tool}` from server `{server}` collides with an existing tool name; \
                     it is offered as `{candidate}`"
                ));

                return candidate;
            }

            counter = counter
                .checked_add(1)
                .expect("MCP tool name suffix space exhausted");
        }
    }

    fn is_free(&self, candidate: &str) -> bool {
        !self.remote_names.contains_key(candidate)
    }

    /// The tools this hub contributes.
    pub fn tools(&self) -> Vec<Arc<dyn Tool>> {
        self.tool_list
            .iter()
            .map(|tool| Arc::new(tool.clone()) as Arc<dyn Tool>)
            .collect()
    }

    /// Register every server tool into a registry.
    ///
    /// `mcp__` names cannot collide with a builtin, because no builtin uses the
    /// namespace; the check is still made so a future builtin cannot be silently
    /// overwritten by a server that happened to pick the same name.
    pub fn register_into(&self, registry: &mut ToolRegistry) {
        for tool in self.tools() {
            let name = tool.spec().name;

            if registry.get(&name).is_some() {
                tracing::warn!(
                    target: "dx::mcp",
                    "MCP tool `{name}` would replace a registered tool of the same name; skipping it"
                );

                continue;
            }

            registry.register_arc(tool);
        }
    }

    pub fn state(&self, server: &str) -> Option<&ServerState> {
        self.servers.get(server)
    }

    /// The admission gate of one running server generation, when it is live.
    pub fn admission(&self, server: &str) -> Option<Admission> {
        self.running
            .get(server)
            .map(|running| running.admission.clone())
    }

    pub fn states(&self) -> &BTreeMap<String, ServerState> {
        &self.servers
    }

    /// The server's own tool name for a model-visible one.
    pub fn remote_name(&self, model_name: &str) -> Option<&str> {
        self.remote_names.get(model_name).map(String::as_str)
    }

    pub fn server_of(&self, model_name: &str) -> Option<&str> {
        self.owners.get(model_name).map(String::as_str)
    }

    /// Every model-visible name, for `[tools] disabled` validation.
    pub fn tool_names(&self) -> Vec<&str> {
        self.remote_names.keys().map(String::as_str).collect()
    }

    /// Stop one server immediately: close admission, withdraw its tools and
    /// remote names, and detach the drain and disconnect of the old connection.
    ///
    /// Admitted calls finish under their existing deadlines before the old
    /// transport and local child are retired. Old handles stay closed forever;
    /// a resumed generation gets a fresh admission gate.
    pub fn stop(&mut self, server: &str) -> Option<Draining> {
        self.prune_drains();
        self.stopped_at.insert(server.to_owned(), next_epoch());

        let running = self.running.remove(server);

        if let Some(running) = &running {
            running.admission.close();
        }

        self.tool_list.retain(|tool| tool.server() != server);
        self.owners.retain(|_, owner| owner != server);
        self.remote_names
            .retain(|model_name, _| self.owners.contains_key(model_name));

        if let Some(state) = self.servers.get_mut(server) {
            *state = ServerState::Skipped {
                reason: format!("server `{server}` was stopped"),
            };
        }

        running.map(|running| {
            let (draining, task) = spawn_drain(server.to_owned(), running);

            self.drains.push(task);
            draining
        })
    }

    /// Withdraw all handles and stop every server concurrently. Return each
    /// local process exit that could not be confirmed. Detached drains are
    /// cancelled first and awaited with the live connections, so shutdown does
    /// not leave them waiting for active calls or leave children behind.
    pub async fn stop_all(&mut self) -> Vec<String> {
        self.stopped_all_at = next_epoch();
        self.tool_list.clear();
        self.remote_names.clear();
        self.owners.clear();

        let running = std::mem::take(&mut self.running);
        for connection in running.values() {
            connection.admission.close();
            connection.handle.close();
        }

        let drains = std::mem::take(&mut self.drains);
        for drain in &drains {
            let _ = drain.cancel.send(true);
        }

        let running_results = scoped_join(
            running
                .into_iter()
                .map(|(name, running)| async move { running.stop(&name).await.err() }),
        );
        let drain_results = scoped_join(drains.into_iter().map(|drain| async move {
            let DrainTask {
                server,
                record,
                task,
                ..
            } = drain;
            let joined = task.await;
            let record = record
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone();

            match joined {
                Ok(()) => match record.status {
                    DrainStatus::Finished(error) if !record.observed => error,
                    DrainStatus::Finished(_) => None,
                    DrainStatus::Running => Some(format!(
                        "MCP server `{server}` retirement task ended before reporting a result"
                    )),
                },
                Err(error) => Some(format!(
                    "MCP server `{server}` retirement task failed: {error}"
                )),
            }
        }));

        let (running_results, drain_results) = tokio::join!(running_results, drain_results);

        self.retirement_errors
            .extend(running_results.into_iter().flatten());
        self.retirement_errors
            .extend(drain_results.into_iter().flatten());
        std::mem::take(&mut self.retirement_errors)
    }

    pub fn is_empty(&self) -> bool {
        self.tool_list.is_empty()
    }

    pub fn len(&self) -> usize {
        self.tool_list.len()
    }

    /// Drop completed drains that cannot produce a new shutdown error.
    ///
    /// Running tasks stay tracked; completed failures stay tracked until a
    /// caller observes them through [`Draining::wait`] or shutdown reports them.
    fn prune_drains(&mut self) {
        self.drains.retain(|drain| {
            let record = drain
                .record
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            match &record.status {
                DrainStatus::Running => true,
                DrainStatus::Finished(error) => !record.observed && error.is_some(),
            }
        });
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        // The client's drop guard cancels its transport. Even a tool clone
        // that outlives this generation must not be able to send new calls.
        self.admission.close();
        self.handle.close();
        if let Some(child) = self.child.as_mut() {
            kill_owned_group(child);
            let _ = child.start_kill();
        }
    }
}

/// One prepared connection plus its tool list.
type PrepareOutcome = Result<PreparedServer, String>;

/// Whether this server may start now, and how.
fn spawn_mode(config: &ServerConfig, ctx: &ToolContext) -> Result<SpawnMode, String> {
    if ctx.mode != Mode::Plan {
        return Ok(SpawnMode::Direct);
    }

    match &config.transport {
        Transport::Stdio { .. } => {
            // An untrusted local server is skipped exactly like an untrusted
            // remote one: spawning it under the sandbox would only offer tools
            // every call is denied for.
            if config.plan != PlanTrust::ReadOnly {
                return Err(untrusted_message(&config.name));
            }

            if ctx.sandbox.is_none() {
                return Err(format!(
                    "MCP server `{}` was not started in plan mode because the planning sandbox is \
                     unavailable; refusing to run a planning server on the host",
                    config.name
                ));
            }

            Ok(SpawnMode::Sandboxed)
        }
        Transport::Http { .. } => {
            if config.plan == PlanTrust::ReadOnly {
                Ok(SpawnMode::Direct)
            } else {
                Err(untrusted_message(&config.name))
            }
        }
    }
}

/// The actionable refusal shared by the gate and the plan-mode skip.
pub fn untrusted_message(server: &str) -> String {
    format!(
        "MCP server `{server}` is not trusted for plan mode; set `mcp.servers.{server}.plan = \
         \"read-only\"` in user configuration if its tools are safe to run while planning"
    )
}

/// Poll all server futures concurrently, keeping their results in config order.
/// Unlike spawned tasks, they (and any completed results) drop with the caller.
async fn scoped_join<F: Future>(futures: impl IntoIterator<Item = F>) -> Vec<F::Output> {
    let mut entries: Vec<_> = futures
        .into_iter()
        .map(|f| (Some(Box::pin(f)), None))
        .collect();

    poll_fn(|cx| {
        let mut pending = false;
        for (future, output) in &mut entries {
            if let Some(f) = future {
                match f.as_mut().poll(cx) {
                    Poll::Pending => pending = true,
                    Poll::Ready(value) => {
                        *output = Some(value);
                        *future = None;
                    }
                }
            }
        }

        if pending {
            Poll::Pending
        } else {
            Poll::Ready(
                entries
                    .iter_mut()
                    .map(|(_, output)| output.take().unwrap())
                    .collect(),
            )
        }
    })
    .await
}

async fn prepare_one(
    config: &ServerConfig,
    mode: SpawnMode,
    ctx: &ToolContext,
    startup_timeout: Duration,
    env: &dyn Env,
    mut cancel: Option<watch::Receiver<()>>,
    proxy: &ProxyPolicy,
) -> (PrepareOutcome, Option<String>) {
    let generation = next_epoch();
    let started = std::time::Instant::now();
    let mut child = None;
    let mut client = None;
    let discover = async {
        let initialized = tokio::time::timeout(
            startup_timeout,
            transport::connect(config, mode, ctx, env, proxy, &mut child),
        )
        .await
        .map_err(|_| {
            format!(
                "MCP server `{}` did not finish initializing within {} ms",
                config.name,
                startup_timeout.as_millis()
            )
        })??;
        let session = client.insert(initialized);
        tokio::time::timeout(startup_timeout, session.list_all_tools())
            .await
            .map_err(|_| {
                format!(
                    "MCP server `{}` did not answer `tools/list` within {} ms",
                    config.name,
                    startup_timeout.as_millis()
                )
            })?
            .map_err(|error| {
                format!(
                    "MCP server `{}` failed to list its tools: {error}",
                    config.name
                )
            })
    };

    let outcome = tokio::select! {
        biased;
        _ = async { cancel.as_mut().unwrap().changed().await }, if cancel.is_some() => {
            Err(format!("MCP server `{}` startup was cancelled", config.name))
        }
        result = discover => result,
    };

    tracing::debug!(
        elapsed_ms = started.elapsed().as_millis(),
        success = outcome.is_ok(),
        "MCP discovery finished"
    );

    match outcome {
        Ok(definitions) => {
            let handle = ClientHandle::new(client.as_ref().expect("discovery requires a client"));
            let admission = Admission::new();
            (
                Ok(PreparedServer {
                    config: config.clone(),
                    running: Running {
                        client,
                        handle,
                        child,
                        spawn: mode,
                        admission,
                    },
                    definitions,
                    generation,
                }),
                None,
            )
        }
        Err(message) => {
            let retirement = stop_connection(&config.name, client, child).await.err();
            (Err(message), retirement)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use async_trait::async_trait;
    use dx_core::policy::Mode;
    use dx_core::sandbox::{Sandbox, SandboxError, SandboxedCommand, SandboxedProcess};
    use dx_core::tool::ToolContext;

    use super::{DrainRecord, DrainStatus, DrainTask, Draining, McpHub, ServerState, spawn_mode};
    use crate::config::{Env, EnvName, PlanTrust, ServerConfig, Transport};
    use crate::name::MAX_NAME_LEN;
    use crate::transport::SpawnMode;

    /// Present so plan mode has a sandbox to hand a local server to; the spawn
    /// mode is all these tests decide, so the backend never runs a command.
    struct UnstartedSandbox;

    #[async_trait]
    impl Sandbox for UnstartedSandbox {
        fn name(&self) -> &'static str {
            "unstarted"
        }

        async fn spawn(
            &self,
            _command: SandboxedCommand,
        ) -> Result<SandboxedProcess, SandboxError> {
            Err(SandboxError::Unavailable(
                "these tests only decide the spawn mode".to_owned(),
            ))
        }
    }

    fn context(mode: Mode, sandboxed: bool) -> ToolContext {
        let project = PathBuf::from("/tmp/dx-plan-gate");

        let mut context = ToolContext::new(project.clone(), project);

        context.mode = mode;

        if sandboxed {
            context.sandbox = Some(Arc::new(UnstartedSandbox));
        }

        context
    }

    fn local_server(plan: PlanTrust) -> ServerConfig {
        ServerConfig {
            name: "fake".to_owned(),
            transport: Transport::Stdio {
                command: vec!["/bin/true".to_owned()],
                cwd: PathBuf::from("/tmp"),
            },
            pass_env: Vec::new(),
            literal_env: BTreeMap::new(),
            plan,
        }
    }

    fn remote_server(plan: PlanTrust) -> ServerConfig {
        ServerConfig {
            name: "fake".to_owned(),
            transport: Transport::Http {
                url: "https://example.invalid/mcp".to_owned(),
                bearer_token_env: None,
                headers: BTreeMap::new(),
            },
            pass_env: Vec::new(),
            literal_env: BTreeMap::new(),
            plan,
        }
    }

    /// An injected environment that records which names were read.
    ///
    /// Reading a credential is the only way a value can reach a server, so an
    /// unread name is a credential that was never even looked up.
    #[derive(Clone)]
    struct RecordingEnv {
        values: BTreeMap<String, String>,
        read: Arc<Mutex<Vec<String>>>,
    }

    impl RecordingEnv {
        fn new(pairs: &[(&str, &str)]) -> Self {
            Self {
                values: pairs
                    .iter()
                    .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                    .collect(),
                read: Arc::default(),
            }
        }

        fn read(&self) -> Vec<String> {
            self.read
                .lock()
                .expect("the read log is not poisoned")
                .clone()
        }
    }

    impl Env for RecordingEnv {
        fn get(&self, name: &str) -> Option<String> {
            self.read
                .lock()
                .expect("the read log is not poisoned")
                .push(name.to_owned());

            self.values.get(name).cloned()
        }
    }

    /// What [`spawn_mode`] must decide for one configuration.
    #[derive(Debug, PartialEq, Eq)]
    enum Expected {
        Direct,
        Sandboxed,
        /// Refused as untrusted, with the setting that would widen it.
        Untrusted,
        /// Trusted, but plan mode has no sandbox to run it in.
        NoSandbox,
    }

    #[test]
    fn the_spawn_mode_depends_on_plan_mode_transport_and_trust() {
        let cases = [
            (
                "coding, local, untrusted",
                Mode::Coding,
                false,
                false,
                PlanTrust::Mutating,
                Expected::Direct,
            ),
            (
                "coding, local, trusted",
                Mode::Coding,
                false,
                false,
                PlanTrust::ReadOnly,
                Expected::Direct,
            ),
            (
                "coding, sandboxed, local, untrusted",
                Mode::Coding,
                true,
                false,
                PlanTrust::Mutating,
                Expected::Direct,
            ),
            (
                "coding, remote, untrusted",
                Mode::Coding,
                false,
                true,
                PlanTrust::Mutating,
                Expected::Direct,
            ),
            (
                "plan, untrusted, remote, sandboxed",
                Mode::Plan,
                true,
                true,
                PlanTrust::Mutating,
                Expected::Untrusted,
            ),
            (
                "plan, untrusted, local, sandboxed",
                Mode::Plan,
                true,
                false,
                PlanTrust::Mutating,
                Expected::Untrusted,
            ),
            (
                "plan, untrusted, local, no sandbox",
                Mode::Plan,
                false,
                false,
                PlanTrust::Mutating,
                Expected::Untrusted,
            ),
            (
                "plan, trusted local, sandboxed",
                Mode::Plan,
                true,
                false,
                PlanTrust::ReadOnly,
                Expected::Sandboxed,
            ),
            (
                "plan, trusted local, no sandbox",
                Mode::Plan,
                false,
                false,
                PlanTrust::ReadOnly,
                Expected::NoSandbox,
            ),
            (
                "plan, trusted remote, sandboxed",
                Mode::Plan,
                true,
                true,
                PlanTrust::ReadOnly,
                Expected::Direct,
            ),
            (
                "plan, trusted remote, no sandbox",
                Mode::Plan,
                false,
                true,
                PlanTrust::ReadOnly,
                Expected::Direct,
            ),
        ];

        for (description, mode, sandboxed, remote, plan, expected) in cases {
            let config = if remote {
                remote_server(plan)
            } else {
                local_server(plan)
            };
            let decided = spawn_mode(&config, &context(mode, sandboxed));

            match expected {
                Expected::Direct => {
                    assert_eq!(decided, Ok(SpawnMode::Direct), "{description}")
                }
                Expected::Sandboxed => {
                    assert_eq!(decided, Ok(SpawnMode::Sandboxed), "{description}")
                }
                Expected::Untrusted => {
                    let error = decided.expect_err(description);

                    assert!(
                        error.contains("plan = \"read-only\""),
                        "{description}: {error}"
                    );
                    assert!(
                        !error.contains("sandbox"),
                        "{description}: trust decides before the sandbox does: {error}"
                    );
                }
                Expected::NoSandbox => {
                    let error = decided.expect_err(description);

                    assert!(error.contains("sandbox"), "{description}: {error}");
                }
            }
        }
    }

    #[test]
    fn only_a_taken_model_name_gets_a_numbered_suffix() {
        // Two tool names that sanitise to the same model-visible name: the
        // second one must stay reachable rather than replace the first.
        let cases: [(&[&str], &str); 3] = [
            (&[], "mcp__srv__t"),
            (&["mcp__srv__t"], "mcp__srv__t_2"),
            (
                &["mcp__srv__t", "mcp__srv__t_2", "mcp__srv__t_3"],
                "mcp__srv__t_4",
            ),
        ];

        for (taken, expected) in cases {
            let mut hub = McpHub::new();

            for name in taken {
                hub.remote_names.insert((*name).to_owned(), "t".to_owned());
            }

            let mut warnings = Vec::new();
            let chosen = hub.unique_name("srv", "t", &mut warnings);

            assert_eq!(chosen, expected, "taken: {taken:?}");
            assert_eq!(
                warnings.len(),
                usize::from(!taken.is_empty()),
                "{warnings:?}"
            );
        }
    }

    #[test]
    fn a_collision_after_999_names_still_gets_a_free_name() {
        let mut hub = McpHub::new();
        hub.remote_names.insert("mcp__srv__t".into(), "t".into());
        for n in 2..=999 {
            hub.remote_names
                .insert(format!("mcp__srv__t_{n}"), "t".into());
        }

        assert_eq!(
            hub.unique_name("srv", "t", &mut Vec::new()),
            "mcp__srv__t_1000"
        );
    }

    #[test]
    fn a_collision_warning_names_the_server_the_tool_and_the_chosen_name() {
        let mut hub = McpHub::new();
        let mut warnings = Vec::new();

        hub.remote_names
            .insert("mcp__srv__read_file".to_owned(), "read.file".to_owned());

        assert_eq!(
            hub.unique_name("srv", "read_file", &mut warnings),
            "mcp__srv__read_file_2"
        );
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("`read_file`"), "{warnings:?}");
        assert!(warnings[0].contains("`srv`"), "{warnings:?}");
        assert!(
            warnings[0].contains("mcp__srv__read_file_2"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_collision_on_a_full_length_name_stays_within_the_provider_limit() {
        let tool = "t".repeat(MAX_NAME_LEN - "mcp__srv__".len());
        let base = crate::name::model_name("srv", &tool);
        assert_eq!(base.len(), MAX_NAME_LEN, "{base}");

        let mut hub = McpHub::new();
        hub.remote_names.insert(base.clone(), tool.clone());

        let mut warnings = Vec::new();
        let chosen = hub.unique_name("srv", &tool, &mut warnings);

        assert_eq!(chosen.len(), MAX_NAME_LEN, "{chosen}");
        assert!(chosen.ends_with("_2"), "{chosen}");
        assert_ne!(chosen, base);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
    }

    #[tokio::test]
    async fn a_server_skipped_by_plan_mode_never_has_its_credential_read() {
        let env = RecordingEnv::new(&[("DX_TEST_PLAN_TOKEN", "plan-secret-value")]);
        let mut config = local_server(PlanTrust::Mutating);

        config.pass_env = vec![EnvName::new("DX_TEST_PLAN_TOKEN")];

        let mut warnings = Vec::new();
        let hub = McpHub::start_with_env(
            vec![config],
            &context(Mode::Plan, true),
            Duration::from_secs(1),
            Arc::new(env.clone()),
            &mut warnings,
        )
        .await;

        match hub.state("fake") {
            Some(ServerState::Skipped { reason }) => {
                assert!(reason.contains("plan = \"read-only\""), "{reason}")
            }
            other => panic!("expected a plan-mode skip, got {other:?}"),
        }

        // A server that will not start must not have its credentials resolved.
        assert!(
            !env.read().iter().any(|name| name == "DX_TEST_PLAN_TOKEN"),
            "{:?}",
            env.read()
        );
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.contains("plan-secret-value")),
            "{warnings:?}"
        );
    }

    #[tokio::test]
    async fn a_credential_is_read_by_name_and_never_reported_by_value() {
        let env = RecordingEnv::new(&[("DX_TEST_CODING_TOKEN", "coding-secret-value")]);
        let mut config = local_server(PlanTrust::Mutating);

        // A program that cannot exist: the environment is resolved first, so
        // this fails after the credential was read.
        config.transport = Transport::Stdio {
            command: vec!["/nonexistent/dx-mcp-server".to_owned()],
            cwd: PathBuf::from("/tmp"),
        };
        config.pass_env = vec![EnvName::new("DX_TEST_CODING_TOKEN")];

        let mut warnings = Vec::new();
        let hub = McpHub::start_with_env(
            vec![config],
            &context(Mode::Coding, false),
            Duration::from_secs(5),
            Arc::new(env.clone()),
            &mut warnings,
        )
        .await;

        let message = match hub.state("fake") {
            Some(ServerState::Failed { message }) => message.clone(),
            other => panic!("expected a startup failure, got {other:?}"),
        };

        assert!(message.contains("/nonexistent/dx-mcp-server"), "{message}");
        assert!(
            env.read().iter().any(|name| name == "DX_TEST_CODING_TOKEN"),
            "{:?}",
            env.read()
        );
        // Names reach the report; values never do.
        assert!(!message.contains("coding-secret-value"), "{message}");
        assert!(
            !warnings
                .iter()
                .any(|warning| warning.contains("coding-secret-value")),
            "{warnings:?}"
        );
    }

    fn finished_drain(server: &str, error: Option<&str>) -> (Draining, DrainTask) {
        let record = Arc::new(Mutex::new(DrainRecord {
            status: DrainStatus::Finished(error.map(str::to_owned)),
            observed: false,
        }));
        let (_changed, changed_rx) = tokio::sync::watch::channel(());
        let (cancel, _) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(async {});

        (
            Draining {
                server: server.to_owned(),
                record: Arc::clone(&record),
                changed: changed_rx,
            },
            DrainTask {
                server: server.to_owned(),
                cancel,
                record,
                task,
            },
        )
    }

    #[tokio::test]
    async fn drain_retirement_error_is_observed_once_and_pruned() {
        let mut hub = McpHub::new();

        // An observed failure is pruned by a later hub operation and is not
        // replayed by shutdown.
        let (draining, task) = finished_drain("fake", Some("retire failed"));
        hub.drains.push(task);
        assert_eq!(draining.wait().await.as_deref(), Some("retire failed"));
        assert_eq!(hub.drains.len(), 1);
        assert!(hub.stop("prune").is_none());
        assert!(
            hub.drains.is_empty(),
            "an observed completed drain must be pruned"
        );
        let errors = hub.stop_all().await;
        assert!(
            errors.is_empty(),
            "an observed drain error was replayed: {errors:?}"
        );

        // Even before pruning, shutdown skips a failure its caller already saw.
        let (draining, task) = finished_drain("fake", Some("already observed"));
        hub.drains.push(task);
        assert_eq!(draining.wait().await.as_deref(), Some("already observed"));
        let errors = hub.stop_all().await;
        assert!(
            errors.is_empty(),
            "shutdown replayed an observed drain error: {errors:?}"
        );

        // An unobserved failure survives pruning so shutdown reports it once.
        let (draining, task) = finished_drain("late", Some("unobserved failure"));
        drop(draining);
        hub.drains.push(task);
        assert!(hub.stop("prune").is_none());
        assert_eq!(hub.drains.len(), 1, "an unobserved error must be kept");
        let errors = hub.stop_all().await;
        assert_eq!(errors, ["unobserved failure"]);
        assert!(hub.drains.is_empty());

        // Completed successes are pruned even when no caller observes them,
        // so repeated stop cycles do not grow the tracked-drain list.
        for iteration in 0..8 {
            let (draining, task) = finished_drain("ok", None);
            drop(draining);
            hub.drains.push(task);
            assert!(hub.stop("prune").is_none());
            assert!(
                hub.drains.is_empty(),
                "completed success stayed tracked at iteration {iteration}"
            );
        }
    }
}
