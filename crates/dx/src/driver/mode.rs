//! Mode switches.
//!
//! A switch is a session transition, not a display setting: it replaces the
//! MCP generation, changes what the policy gate and sandbox allow, and is
//! recorded in the journal. The cutover is refused while work that the new mode
//! cannot govern is still running, so plan mode never inherits a live coding
//! process. A swarm locks the mode outright: its members were started in the
//! swarm's mode and the swarm is retired before the mode may change again.

use dx_core::event::AgentEvent;
use dx_core::policy::Mode;
use dx_core::subagent::{ChildStatus, RestoredMember};
use dx_core::swarm::Swarm;
use dx_tools::ManagedProcesses;

use super::events::Events;
use super::lifecycle;
use super::mcp::McpRun;
use crate::compose::Session;

/// What a loaded journal's live swarm says about the mode it may restore.
pub(crate) enum RestoredSwarm {
    /// The root and every member recorded the same mode.
    Locked { swarm: String, mode: Mode },
    /// The journal holds a root in one mode over members started in another:
    /// the breach the lock exists to prevent, written by a build that bypassed
    /// it. There is no mode that can restore it safely.
    Inconsistent { swarm: String },
}

/// The mode lock a journal being opened imposes, if its swarm is live.
///
/// The runtime lock compares against the session being left. A journal has to
/// be judged before it is adopted too, or `/resume` from a plan session into a
/// coding swarm, or `--mode plan` at startup over one, would change the mode
/// while the members keep the mode they were started in.
pub(crate) fn restored_swarm(
    mode: Mode,
    swarm: Option<&Swarm>,
    members: &[RestoredMember],
) -> Option<RestoredSwarm> {
    let swarm = swarm.filter(|swarm| swarm.is_active())?;
    let name = swarm.name().to_owned();
    // A removed member is history from an earlier swarm that happened to use
    // the same name: it is not running under this lock.
    let consistent = members
        .iter()
        .filter(|member| member.request.swarm.as_deref() == Some(swarm.name()))
        .filter(|member| member.status != ChildStatus::Removed)
        .all(|member| member.request.mode == mode);

    if consistent {
        Some(RestoredSwarm::Locked { swarm: name, mode })
    } else {
        Some(RestoredSwarm::Inconsistent { swarm: name })
    }
}

/// The refusal every mode-lock path shows, so the message has one spelling.
pub(crate) fn lock_message(swarm: &str) -> String {
    format!("mode is locked while swarm `{swarm}` is active; `/swarm finish` first")
}

/// The mode `/resume` may adopt from a loaded journal, or the lock refusal.
///
/// Resume may tighten toward plan, never widen a plan session. A live swarm
/// overrides that only when its own mode is the stricter one; otherwise the
/// journal would restore a plan root over coding members.
pub(crate) fn resume_target(
    mode: Mode,
    swarm: Option<&Swarm>,
    members: &[RestoredMember],
    current: Mode,
) -> Result<Mode, String> {
    let target = current.most_restrictive(mode);

    match restored_swarm(mode, swarm, members) {
        None => Ok(target),
        Some(RestoredSwarm::Inconsistent { swarm }) => Err(format!(
            "cannot resume the session: {}; its members were started in a different mode, so \
             no single mode can restore the swarm",
            lock_message(&swarm)
        )),
        Some(RestoredSwarm::Locked { swarm, mode }) if mode != target => Err(format!(
            "cannot resume the session in {} mode: {}; the swarm runs in {} mode",
            target.label(),
            lock_message(&swarm),
            mode.label()
        )),
        Some(RestoredSwarm::Locked { .. }) => Ok(target),
    }
}

/// The mode a startup may adopt from a loaded journal, or the lock refusal.
///
/// A stricter restored mode is kept with a warning by the caller; widening a
/// requested plan mode to the swarm's coding mode is refused, because plan is
/// a ceiling and a startup may tighten it but never lift it.
pub(crate) fn startup_target(
    mode: Mode,
    swarm: Option<&Swarm>,
    members: &[RestoredMember],
    requested: Mode,
) -> Result<Mode, String> {
    match restored_swarm(mode, swarm, members) {
        None => Ok(requested),
        Some(RestoredSwarm::Inconsistent { swarm }) => Err(format!(
            "cannot resume the session: {}; its members were started in a different mode",
            lock_message(&swarm)
        )),
        Some(RestoredSwarm::Locked { mode, .. }) if mode == requested => Ok(mode),
        Some(RestoredSwarm::Locked {
            mode: Mode::Plan, ..
        }) => Ok(Mode::Plan),
        Some(RestoredSwarm::Locked { swarm, .. }) => Err(format!(
            "cannot start in plan mode: {}; the swarm's members were started in coding mode, \
             and plan is a ceiling this startup may tighten but not lift",
            lock_message(&swarm)
        )),
    }
}

/// The swarm whose mode lock is in force, if one is active.
pub(crate) fn active_swarm(session: &Session) -> Option<String> {
    session
        .agents
        .as_ref()
        .and_then(|state| state.swarm.active_name())
}

/// `TuiCommand::SetMode`: apply an idle or turn-boundary mode switch.
pub(super) async fn switch(session: &mut Session, mode: Mode, mcp: &mut McpRun, events: &Events) {
    // A mid-turn request stopped dispatch; it did not authorize the switch.
    session.agent.set_mode(session.mode);
    if session.mode == mode {
        return;
    }

    let replaces_hub = super::mcp::replaces_hub(mcp.recipe.as_ref(), session);
    if blocked_for_session(session, mode, replaces_hub, events).await {
        return;
    }

    if replaces_hub {
        mcp.retire(session, events).await;
    }
    if mcp.report_retirement_failure(events).await {
        return;
    }
    if let Some(recipe) = mcp.recipe.clone() {
        let mut context = session.agent.tool_context().clone();
        context.mode = mode;
        mcp.restart(recipe, context);
    }

    lifecycle::commit_mode(session, mode, events).await;
}

/// Whether the switch has to be refused.
///
/// Three things block it, and each is about work the new mode would leave
/// ungoverned rather than about members following the parent:
///
/// - an active swarm started in one mode and is finished before the mode can
///   change, so every member runs under one mode for its whole life;
/// - entering plan mode leaves a running managed process outside the planning
///   sandbox;
/// - replacing the MCP hub stops servers a working child is holding tools for.
///   A child holds the parent's tool objects, so the servers are shared and
///   cannot be swapped under a turn that is still running.
///
/// A child that is merely sleeping or paused blocks nothing: it keeps the mode
/// it was spawned in, whatever the parent switches to.
pub(crate) fn switch_refusal(session: &Session, mode: Mode, replaces_hub: bool) -> Option<String> {
    if session.mode == mode {
        return None;
    }

    if let Some(swarm) = active_swarm(session) {
        Some(lock_message(&swarm))
    } else if mode == Mode::Plan && running_processes(&session.processes) {
        Some("stop the managed coding process(es), then retry entering plan mode".to_owned())
    } else if replaces_hub
        && session
            .agents
            .as_ref()
            .is_some_and(|state| state.registry.working() != 0)
    {
        Some(
            "wait for the working child agents to end their turns (or pause them), then retry \
             switching modes: the switch replaces the MCP servers they share"
                .to_owned(),
        )
    } else {
        None
    }
}

pub(super) async fn blocked_for_session(
    session: &Session,
    mode: Mode,
    replaces_hub: bool,
    events: &Events,
) -> bool {
    if let Some(message) = switch_refusal(session, mode, replaces_hub) {
        events.send(AgentEvent::Warning { message }).await;
        true
    } else {
        false
    }
}

pub(crate) fn running_processes(processes: &ManagedProcesses) -> bool {
    processes
        .list()
        .iter()
        .any(|process| matches!(process.state, dx_tools::ProcessState::Running))
}

#[cfg(test)]
mod tests {
    use dx_core::policy::Mode;
    use dx_core::provider::{ReasoningEffort, ReasoningProfile};
    use dx_core::subagent::{
        AgentId, ChildProfile, ChildStatus, Isolation, RestoredMember, SpawnRequest,
    };
    use dx_core::swarm::Swarm;
    use dx_core::usage::Decimal;

    use super::{RestoredSwarm, restored_swarm, resume_target, startup_target};

    fn live(name: &str) -> Swarm {
        Swarm::start(
            name,
            "audit the parser",
            Decimal::parse("5").expect("a budget"),
            1,
        )
    }

    fn member(mode: Mode) -> RestoredMember {
        RestoredMember {
            request: SpawnRequest {
                id: AgentId::new("a1"),
                role: "worker".to_owned(),
                name: Some("worker-1".to_owned()),
                group: None,
                prompt: "work".to_owned(),
                swarm: Some("audit".to_owned()),
                brief: None,
                system_prompt: None,
                isolation: Isolation::Shared,
                tools: None,
                profile: ChildProfile {
                    route: None,
                    model: "vendor/model".to_owned(),
                    context_limit: 128_000,
                    max_output_tokens: None,
                    supports_images: None,
                    supports_reasoning: None,
                    reasoning_effort: ReasoningEffort::Default,
                    reasoning_profile: ReasoningProfile::unknown(),
                },
                mode,
                session_id: "s1".to_owned(),
                worktree: None,
            },
            status: ChildStatus::Sleeping,
            report: None,
            turns: 1,
        }
    }

    #[test]
    fn a_finished_swarm_does_not_lock_the_mode() {
        let mut swarm = live("audit");

        swarm.finish();

        // A finished swarm is history: the ordinary plan ceiling applies.
        assert!(restored_swarm(Mode::Coding, Some(&swarm), &[member(Mode::Coding)]).is_none());
        assert_eq!(
            resume_target(Mode::Coding, Some(&swarm), &[], Mode::Plan),
            Ok(Mode::Plan)
        );
        assert_eq!(
            startup_target(Mode::Coding, Some(&swarm), &[], Mode::Plan),
            Ok(Mode::Plan)
        );
    }

    #[test]
    fn a_live_swarm_locks_resume_to_the_mode_its_members_share() {
        let swarm = live("audit");
        let members = [member(Mode::Coding)];

        assert_eq!(
            resume_target(Mode::Coding, Some(&swarm), &members, Mode::Coding),
            Ok(Mode::Coding)
        );

        // A plan session resuming a coding swarm must not restore a plan root
        // over the coding members.
        let error = resume_target(Mode::Coding, Some(&swarm), &members, Mode::Plan)
            .expect_err("a plan session cannot adopt a coding swarm");

        assert!(
            error.contains("mode is locked while swarm `audit` is active"),
            "{error}"
        );
        assert!(error.contains("/swarm finish"), "{error}");
        assert!(error.contains("coding mode"), "{error}");
    }

    #[test]
    fn startup_keeps_a_stricter_swarm_mode_and_refuses_to_lift_plan() {
        let swarm = live("audit");
        let members = [member(Mode::Coding)];

        assert_eq!(
            startup_target(Mode::Coding, Some(&swarm), &members, Mode::Coding),
            Ok(Mode::Coding)
        );
        assert!(
            startup_target(Mode::Coding, Some(&swarm), &members, Mode::Plan).is_err(),
            "plan is a ceiling: startup may tighten it but never lift it"
        );

        let plan_members = [member(Mode::Plan)];

        assert_eq!(
            startup_target(Mode::Plan, Some(&swarm), &plan_members, Mode::Coding),
            Ok(Mode::Plan),
            "a stricter restored mode is kept"
        );
    }

    #[test]
    fn a_removed_member_from_an_older_swarm_does_not_invalidate_the_lock() {
        let swarm = live("audit");
        let mut removed = member(Mode::Plan);

        removed.status = ChildStatus::Removed;

        assert!(matches!(
            restored_swarm(Mode::Coding, Some(&swarm), &[member(Mode::Coding), removed]),
            Some(RestoredSwarm::Locked { .. })
        ));
    }

    #[test]
    fn a_journal_that_already_holds_the_breach_has_no_mode_to_restore() {
        let swarm = live("audit");
        let members = [member(Mode::Coding)];

        assert!(matches!(
            restored_swarm(Mode::Plan, Some(&swarm), &members),
            Some(RestoredSwarm::Inconsistent { .. })
        ));
        assert!(resume_target(Mode::Plan, Some(&swarm), &members, Mode::Plan).is_err());
        assert!(startup_target(Mode::Plan, Some(&swarm), &members, Mode::Plan).is_err());
    }
}
