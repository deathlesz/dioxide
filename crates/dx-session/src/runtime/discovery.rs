//! Runtime-owned model and MCP discovery with explicit readiness.

use dx_core::policy::Mode;
use dx_mcp::McpHub;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use super::requests::CatalogModel;
use super::subscriptions::{CatalogSnapshot, McpServerRow, McpSnapshot};
use crate::compose::{McpStartup, Session};
use crate::driver::mcp::McpStartupTask;
use crate::providers::Catalog;

pub(crate) const NOT_CONNECTED: &str = "not connected; run /login";

enum ReadyDiscovery {
    Catalog(Result<Result<Catalog, String>, oneshot::error::RecvError>),
    Mcp(Result<(McpHub, Vec<String>), oneshot::error::RecvError>),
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
    mcp_cancel: Option<tokio::sync::watch::Sender<()>>,
    mcp_pending: bool,
    mcp_recipe: Option<McpStartup>,
    mcp_retirement_failed: bool,
    catalog_snapshot: CatalogSnapshot,
    mcp_snapshot: McpSnapshot,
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
            mcp_snapshot: McpSnapshot::Pending,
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
            discovery.mcp_snapshot = McpSnapshot::Ready {
                servers: mcp_rows(&session.mcp),
            };
        }

        discovery
    }

    fn start_mcp_generation(&mut self, startup: McpStartup, context: dx_core::tool::ToolContext) {
        let McpStartupTask {
            cancel,
            task,
            result,
        } = crate::driver::mcp::start_generation(startup, context);
        self.mcp_task = Some(task);
        self.mcp_cancel = Some(cancel);
        self.mcp = Some(result);
        self.mcp_pending = true;
        self.mcp_snapshot = McpSnapshot::Pending;
    }

    /// Whether a mode cutover must replace the live MCP generation.
    pub(crate) fn replaces_hub(&self, session: &Session) -> bool {
        crate::driver::mcp::replaces_hub(self.mcp_recipe.as_ref(), session)
            || self.mcp_task.is_some()
            || self.ready_mcp.is_some()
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

        if let Some(ready) = self.ready_mcp.take()
            && let Ok((mut hub, _)) = ready
        {
            errors.extend(hub.stop_all().await);
        }

        let mut hub = std::mem::take(&mut session.mcp);
        errors.extend(hub.stop_all().await);
        self.mcp_retirement_failed |= !errors.is_empty();
        errors.into_iter().chain(session.replace_mcp(McpHub::new()))
    }

    pub(crate) fn retirement_failed(&self) -> bool {
        self.mcp_retirement_failed
    }

    pub(crate) fn catalog_snapshot(&self) -> CatalogSnapshot {
        self.catalog_snapshot.clone()
    }

    pub(crate) fn mcp_snapshot(&self) -> McpSnapshot {
        self.mcp_snapshot.clone()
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
        let mut servers = configured
            .into_iter()
            .map(|name| McpServerRow {
                name,
                state: "stopped".to_owned(),
                tools: Vec::new(),
                detail: "stopped because the session switched".to_owned(),
            })
            .collect::<Vec<_>>();
        servers.sort_by(|left, right| left.name.cmp(&right.name));
        self.mcp_snapshot = McpSnapshot::Ready { servers };
        errors
    }

    /// Start a fresh generation after a mode cutover, capturing the target mode
    /// so the settled hub matches the agent's policy.
    pub(crate) fn restart_for_mode(&mut self, session: &Session, mode: Mode) {
        let Some(recipe) = self.mcp_recipe.clone() else {
            return;
        };
        let mut context = session.agent.tool_context().clone();
        context.mode = mode;
        self.start_mcp_generation(recipe, context);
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
        self.catalog.is_some() || self.mcp.is_some()
    }

    /// Whether a resolved result is waiting for publication budget/application.
    pub(crate) fn has_ready(&self) -> bool {
        self.ready_catalog.is_some() || self.ready_mcp.is_some()
    }

    /// Wait for one pending result receiver to resolve or close.
    ///
    /// The receiver itself is the readiness signal: a task that panics or is
    /// aborted before sending closes its channel and wakes this wait.
    pub(crate) async fn wait_ready(&mut self) {
        let has_catalog = self.catalog.is_some();
        let has_mcp = self.mcp.is_some();

        if !has_catalog && !has_mcp {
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
        }
    }

    /// Move the original diagnostics into one cursor, not a second event buffer.
    pub(crate) fn apply_ready(
        &mut self,
        session: &mut Session,
    ) -> (bool, impl Iterator<Item = String> + use<>) {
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
            let (hub, mcp_warnings) = match result {
                Ok((hub, warnings)) => {
                    self.mcp_snapshot = McpSnapshot::Ready {
                        servers: mcp_rows(&hub),
                    };
                    (hub, warnings)
                }
                Err(detail) => {
                    self.mcp_snapshot = McpSnapshot::Ready {
                        servers: self.rows_without_tools("failed", &detail),
                    };
                    (McpHub::new(), vec![detail])
                }
            };
            warnings.extend(mcp_warnings);
            warnings.extend(session.replace_mcp(hub));
        }
        (catalog_settled, warnings.into_iter())
    }

    fn rows_without_tools(&self, state: &str, detail: &str) -> Vec<McpServerRow> {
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

        names
            .into_iter()
            .map(|name| McpServerRow {
                name,
                state: state.to_owned(),
                tools: Vec::new(),
                detail: detail.to_owned(),
            })
            .collect()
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

fn mcp_rows(hub: &McpHub) -> Vec<McpServerRow> {
    let tool_names = hub.tool_names();
    let mut servers = hub
        .states()
        .iter()
        .map(|(name, state)| {
            let mut tools = tool_names
                .iter()
                .filter(|tool| hub.server_of(tool) == Some(name.as_str()))
                .map(|tool| (*tool).to_owned())
                .collect::<Vec<_>>();
            tools.sort();

            McpServerRow {
                name: name.clone(),
                state: match state {
                    dx_mcp::ServerState::Ready { .. } => "ready",
                    dx_mcp::ServerState::Skipped { .. } => "skipped",
                    dx_mcp::ServerState::Failed { .. } => "failed",
                }
                .to_owned(),
                tools,
                detail: match state {
                    dx_mcp::ServerState::Ready { .. } => String::new(),
                    dx_mcp::ServerState::Skipped { reason } => reason.clone(),
                    dx_mcp::ServerState::Failed { message } => message.clone(),
                },
            }
        })
        .collect::<Vec<_>>();
    servers.sort_by(|left, right| left.name.cmp(&right.name));
    servers
}

#[cfg(test)]
mod tests {
    use super::RuntimeDiscovery;
    use crate::compose::McpStartup;
    use crate::runtime::subscriptions::CatalogSnapshot;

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
            mcp_snapshot: crate::runtime::subscriptions::McpSnapshot::Pending,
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
        let rows = discovery.rows_without_tools("failed", &detail);
        assert_eq!(
            rows.iter().map(|row| row.name.as_str()).collect::<Vec<_>>(),
            vec!["alpha", "zeta"]
        );
        for row in rows {
            assert_eq!(row.state, "failed");
            assert!(row.tools.is_empty());
            assert_eq!(row.detail, detail);
        }
    }
}
