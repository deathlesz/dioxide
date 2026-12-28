//! The session runtime: one actor per live session, a non-cloneable handle, and
//! one ordered bounded event consumer behind frontend-neutral capability types.

use subscriptions::CatalogSnapshot;

/// Wait until model metadata and MCP discovery settle before admitting input.
pub async fn wait_discovery_ready(handle: &SessionHandle) {
    let mut catalog = handle.watch_catalog();
    let mut mcp = handle.watch_mcp();

    loop {
        let catalog_ready = !matches!(catalog.borrow_and_update().value, CatalogSnapshot::Pending);
        let mcp_ready = !matches!(mcp.borrow_and_update().value, McpSnapshot::Pending);

        if catalog_ready && mcp_ready {
            return;
        }

        tokio::select! {
            changed = catalog.changed(), if !catalog_ready => {
                if changed.is_err() {
                    return;
                }
            }
            changed = mcp.changed(), if !mcp_ready => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

/// Return 128 plus the first termination signal for foreground clients.
pub async fn termination_signal() -> i32 {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let Ok(mut interrupt) = signal(SignalKind::interrupt()) else {
            std::future::pending::<()>().await;
            unreachable!()
        };
        let Ok(mut terminate) = signal(SignalKind::terminate()) else {
            std::future::pending::<()>().await;
            unreachable!()
        };
        let Ok(mut hangup) = signal(SignalKind::hangup()) else {
            std::future::pending::<()>().await;
            unreachable!()
        };

        tokio::select! {
            _ = interrupt.recv() => 130,
            _ = terminate.recv() => 143,
            _ = hangup.recv() => 129,
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;

        130
    }
}

mod actor;
mod auth;
mod discovery;
mod handle;
mod open;
mod processes;
pub mod requests;
pub(crate) mod shutdown;
mod side;
pub mod stream;
pub mod subscriptions;

pub use handle::{
    Prompt, SessionEvents, SessionHandle, SkillDelivery, StartupInfo, TurnTicket, open,
};
pub use open::{
    Capabilities, IdleWake, OpenOptions, OpenTarget, ResumeRestrictions, Services, SessionError,
};
pub use subscriptions::{
    AgentSnapshot, AgentsSnapshot, ContextSnapshot, McpAction, McpActions, McpLifecycle,
    McpServerRow, McpSnapshot, ProcessesSnapshot, QueueSnapshot, TasksSnapshot, Versioned,
};

#[cfg(test)]
mod tests;
