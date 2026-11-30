//! Mode switches.
//!
//! A switch is a session transition, not a display setting: it replaces the
//! MCP generation, changes what the policy gate and sandbox allow, and is
//! recorded in the journal. The cutover is refused while work that the new mode
//! cannot govern is still running, so plan mode never inherits a live coding
//! process.

use dx_core::event::AgentEvent;
use dx_core::policy::Mode;
use dx_tools::ManagedProcesses;

use super::events::Events;
use super::lifecycle;
use super::mcp::McpRun;
use crate::compose::Session;

/// `TuiCommand::SetMode`: apply an idle or turn-boundary mode switch.
pub(super) async fn switch(session: &mut Session, mode: Mode, mcp: &mut McpRun, events: &Events) {
    // A mid-turn request stopped dispatch; it did not authorize the switch.
    session.agent.set_mode(session.mode);
    if session.mode == mode {
        return;
    }

    let replaces_hub = mcp.recipe.is_some() || !session.mcp.states().is_empty();
    if blocked_for_session(session, mode, replaces_hub, events) {
        return;
    }

    if replaces_hub {
        mcp.retire(session, events).await;
    }
    if mcp.report_retirement_failure(events) {
        return;
    }
    if let Some(recipe) = mcp.recipe.clone() {
        let mut context = session.agent.tool_context().clone();
        context.mode = mode;
        mcp.restart(recipe, context);
    }

    lifecycle::commit_mode(session, mode, events).await;
}

/// Whether the switch has to wait for work the new mode cannot govern.
pub(super) fn blocked_for_session(
    session: &Session,
    mode: Mode,
    replaces_hub: bool,
    events: &Events,
) -> bool {
    if session.mode == mode {
        return false;
    }
    let message = if mode == Mode::Plan && running_processes(&session.processes) {
        "stop the managed coding process(es), then retry entering plan mode"
    } else if (mode == Mode::Plan || replaces_hub)
        && session
            .agents
            .as_ref()
            .is_some_and(|state| state.registry.working() != 0)
    {
        "wait for the working child agents to end their turns (or pause them), then retry \
         switching modes"
    } else {
        return false;
    };
    events.send(AgentEvent::Warning {
        message: message.into(),
    });
    true
}

fn running_processes(processes: &ManagedProcesses) -> bool {
    processes
        .list()
        .iter()
        .any(|process| matches!(process.state, dx_tools::ProcessState::Running))
}
