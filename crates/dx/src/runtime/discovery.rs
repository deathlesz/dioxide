//! Runtime-owned model and MCP discovery with explicit readiness.

use dx_core::policy::Mode;
use dx_mcp::McpHub;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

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
        };

        if session.has_credentials {
            if session.catalog_pending() {
                session.seed_catalog().await;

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
            }
        } else {
            let _ = session.apply_catalog(Err(NOT_CONNECTED.to_owned()));
        }

        if let Some(startup) = session.deferred_mcp.take() {
            discovery.mcp_recipe = Some(startup.clone());
            discovery.start_mcp_generation(startup, session.agent.tool_context().clone());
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
        let catalog = self.ready_catalog.take().map(|result| {
            self.catalog_gated = false;
            apply_catalog_result(session, result)
        });
        let mcp = self.ready_mcp.take().map(|result| {
            self.mcp_pending = false;
            self.mcp_cancel = None;
            let (hub, warnings) = result.unwrap_or_else(|detail| (McpHub::new(), vec![detail]));
            warnings.into_iter().chain(session.replace_mcp(hub))
        });
        (
            catalog_settled,
            catalog
                .into_iter()
                .flatten()
                .chain(mcp.into_iter().flatten()),
        )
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
) -> impl Iterator<Item = String> + use<> {
    let mut warnings = Vec::new();
    let extra = match result {
        Ok(mut catalog) => {
            warnings = std::mem::take(&mut catalog.warnings);
            session.apply_catalog(Ok(catalog)).unwrap_or_else(|error| {
                Some(format!(
                    "model metadata loaded, but its limits could not be applied: {error}"
                ))
            })
        }
        Err(message) => {
            let _ = session.apply_catalog(Err(message));
            tracing::warn!(target: "dx::runtime", "could not load model metadata; using configured fallback limits");
            None
        }
    };
    warnings.into_iter().chain(extra)
}
