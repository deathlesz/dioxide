//! MCP server lifecycles.
//!
//! Startup runs off the main loop for the same reason the catalog does: a
//! remote handshake must not delay the first frame. Nothing is installed until
//! it settles, and turns are gated meanwhile so no request sees a partial tool
//! list. A session switch and a mode switch both replace the generation, so
//! retirement is explicit rather than a drop.

use dx_core::event::AgentEvent;
use dx_tui::bridge::{McpServerRow, McpSnapshot};
use tokio::sync::{oneshot, watch};

use super::events::Events;
use crate::compose::{McpStartup, Session};

/// The answer to one wait on background discovery.
pub(super) type McpResult = Result<(dx_mcp::McpHub, Vec<String>), oneshot::error::RecvError>;

/// The MCP startup currently in flight, plus the channel that publishes it.
pub(super) struct McpRun {
    /// Names outlive startup and the live hub, including across session switches.
    configured: Vec<String>,
    pub(super) recipe: Option<McpStartup>,
    retirement_failed: bool,
    pub(super) pending: bool,
    pub(super) generation: u64,
    cancel: Option<watch::Sender<()>>,
    pub(super) task: Option<tokio::task::JoinHandle<()>>,
    pub(super) result: Option<oneshot::Receiver<(dx_mcp::McpHub, Vec<String>)>>,
    snapshot_tx: watch::Sender<McpSnapshot>,
}

impl McpRun {
    pub(super) fn new(snapshot_tx: watch::Sender<McpSnapshot>) -> Self {
        Self {
            configured: Vec::new(),
            recipe: None,
            retirement_failed: false,
            pending: false,
            generation: 0,
            cancel: None,
            task: None,
            result: None,
            snapshot_tx,
        }
    }

    /// Cancel and join startup without publishing its result. A completed but
    /// uninstalled hub still needs to be explicitly retired.
    pub(super) async fn retire_startup(&mut self) -> Vec<String> {
        self.generation += 1;
        self.pending = false;
        drop(self.cancel.take());
        let Some(task) = self.task.take() else {
            return Vec::new();
        };

        let joined = task.await;
        let result = self.result.take().expect("startup has a receiver").await;
        match (joined, result) {
            (Ok(()), Ok((mut hub, _))) => hub.stop_all().await,
            _ => vec!["could not confirm retirement of the pending MCP generation".into()],
        }
    }

    /// Start the configured servers off the main loop after retirement.
    pub(super) fn restart(&mut self, startup: McpStartup, context: dx_core::tool::ToolContext) {
        debug_assert!(self.task.is_none());
        self.recipe = Some(startup.clone());
        self.configured = startup
            .configs
            .iter()
            .map(|config| config.name.clone())
            .collect();
        self.configured.sort_unstable();
        self.configured.dedup();

        let (result_tx, result_rx) = oneshot::channel();
        let (cancel_tx, cancel_rx) = watch::channel(());

        self.pending = true;
        self.result = Some(result_rx);
        self.cancel = Some(cancel_tx);
        let _ = self.snapshot_tx.send(McpSnapshot::Pending);
        self.task = Some(tokio::spawn(async move {
            let McpStartup {
                configs,
                timeout,
                proxy,
            } = startup;
            let mut warnings = Vec::new();
            let hub = dx_mcp::McpHub::start_cancellable_with_proxy(
                configs,
                &context,
                timeout,
                cancel_rx,
                &proxy,
                &mut warnings,
            )
            .await;

            let _ = result_tx.send((hub, warnings));
        }));
    }

    /// Report the hub that was already live when the driver started.
    pub(super) fn publish_initial(&mut self, hub: &dx_mcp::McpHub) {
        self.configured = hub.states().keys().cloned().collect();
        let _ = self.snapshot_tx.send(McpSnapshot::Ready {
            servers: mcp_server_rows(hub),
        });
    }

    /// Settle startup and return the hub and warnings for installation.
    pub(super) fn finish(&mut self, result: McpResult) -> (dx_mcp::McpHub, Vec<String>) {
        self.result = None;
        self.pending = false;
        self.task = None;
        self.cancel = None;
        self.generation += 1;

        let (hub, warnings, servers) = match result {
            Ok((hub, warnings)) => {
                let servers = mcp_server_rows(&hub);
                (hub, warnings, servers)
            }
            Err(_) => {
                self.retirement_failed = true;
                let detail = "the MCP startup task stopped unexpectedly";
                (
                    dx_mcp::McpHub::new(),
                    vec![detail.to_owned()],
                    self.rows_without_tools("failed", detail),
                )
            }
        };
        let _ = self.snapshot_tx.send(McpSnapshot::Ready { servers });

        (hub, warnings)
    }

    pub(super) async fn stop_for_session_switch(&mut self, session: &mut Session, events: &Events) {
        self.recipe = None;
        self.retire(session, events).await;
        let servers = self.rows_without_tools("stopped", "stopped because the session switched");
        let _ = self.snapshot_tx.send(McpSnapshot::Ready { servers });
    }

    pub(super) async fn retire(&mut self, session: &mut Session, events: &Events) {
        let mut hub = std::mem::take(&mut session.mcp);
        let (mut errors, live_errors) = tokio::join!(self.retire_startup(), hub.stop_all());
        errors.extend(live_errors);
        self.retirement_failed |= !errors.is_empty();
        session
            .install_mcp(dx_mcp::McpHub::new(), &errors, Some(events.agent()))
            .await;
    }

    pub(super) async fn report_retirement_failure(&self, events: &Events) -> bool {
        if !self.retirement_failed {
            return false;
        }
        let detail = "could not confirm MCP server retirement; restart dx before switching modes";
        let _ = self.snapshot_tx.send(McpSnapshot::Ready {
            servers: self.rows_without_tools("failed", detail),
        });
        events
            .send(AgentEvent::Warning {
                message: detail.into(),
            })
            .await;
        true
    }

    fn rows_without_tools(&self, state: &str, detail: &str) -> Vec<McpServerRow> {
        self.configured
            .iter()
            .map(|name| McpServerRow {
                name: name.clone(),
                state: state.to_owned(),
                tools: Vec::new(),
                detail: detail.to_owned(),
            })
            .collect()
    }
}

/// One row per configured server, sorted by name, for the `/mcp` report.
fn mcp_server_rows(hub: &dx_mcp::McpHub) -> Vec<McpServerRow> {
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
