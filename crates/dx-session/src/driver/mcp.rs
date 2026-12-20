//! MCP server lifecycles.
//!
//! Startup runs off the main loop for the same reason the catalog does: a
//! remote handshake must not delay the first frame. Nothing is installed until
//! it settles, and turns are gated meanwhile so no request sees a partial tool
//! list. A session switch and a mode switch both replace the generation, so
//! retirement is explicit rather than a drop.

use tokio::sync::{oneshot, watch};

use crate::compose::{McpStartup, Session};

/// The warning shown when retirement cannot be confirmed.
pub(crate) const RETIREMENT_FAILURE_WARNING: &str =
    "could not confirm MCP server retirement; restart dx before switching modes";

/// Whether a mode cutover must replace the live MCP generation.
///
/// Any configured recipe counts even before its startup settles, because a
/// skipped plan-mode server still needs a fresh generation when coding mode
/// becomes available again.
pub(crate) fn replaces_hub(recipe: Option<&McpStartup>, session: &Session) -> bool {
    recipe.is_some() || !session.mcp.states().is_empty()
}

/// One background MCP generation start shared by the driver and session actor.
pub(crate) struct McpStartupTask {
    pub(crate) cancel: watch::Sender<()>,
    pub(crate) task: tokio::task::JoinHandle<()>,
    pub(crate) result: oneshot::Receiver<(dx_mcp::McpHub, Vec<String>)>,
}

/// Start one MCP generation off the caller's loop.
pub(crate) fn start_generation(
    startup: McpStartup,
    context: dx_core::tool::ToolContext,
) -> McpStartupTask {
    let (result_tx, result_rx) = oneshot::channel();
    let (cancel_tx, cancel_rx) = watch::channel(());

    let task = tokio::spawn(async move {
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
    });

    McpStartupTask {
        cancel: cancel_tx,
        task,
        result: result_rx,
    }
}

/// Cancel and join one pending MCP generation, stopping any hub it already
/// produced. Returns retirement errors for the caller to publish and track.
pub(crate) async fn retire_generation(
    cancel: Option<watch::Sender<()>>,
    task: Option<tokio::task::JoinHandle<()>>,
    result: Option<oneshot::Receiver<(dx_mcp::McpHub, Vec<String>)>>,
) -> Vec<String> {
    drop(cancel);

    let Some(task) = task else {
        return Vec::new();
    };

    let joined = task.await;
    let result = match result {
        Some(result) => result.await,
        None => return vec!["could not confirm retirement of the pending MCP generation".into()],
    };

    match (joined, result) {
        (Ok(()), Ok((mut hub, _))) => hub.stop_all().await,
        _ => vec!["could not confirm retirement of the pending MCP generation".into()],
    }
}

#[cfg(test)]
mod tests {
    use super::retire_generation;

    #[tokio::test]
    async fn retirement_reports_a_stopped_startup_task() {
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _ = result_tx.send((dx_mcp::McpHub::new(), Vec::new()));
            std::future::pending::<()>().await;
        });
        task.abort();
        let (cancel, _) = tokio::sync::watch::channel(());

        let errors = retire_generation(Some(cancel), Some(task), Some(result_rx)).await;

        assert!(
            errors
                .iter()
                .any(|error| error.contains("could not confirm retirement")),
            "{errors:?}"
        );
    }

    #[tokio::test]
    async fn retirement_without_a_pending_task_is_empty() {
        let errors = retire_generation(None, None, None).await;
        assert!(errors.is_empty());
    }
}
