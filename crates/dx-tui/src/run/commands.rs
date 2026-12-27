//! The slash-command table: one handler per command group, routed from a single
//! thin match so the composer's command surface reads as one list.

use crate::bridge::AgentViewExt;
use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use dx_core::route;
use dx_core::subagent::ChildStatus;

use crate::bridge::{SkillsSnapshot, TuiCommand};
use crate::commands::CommandDecision;
use crate::state::{AppState, DownView, SkillTarget};
use dx_session::runtime::SkillDelivery;

use super::modals::{open_palette, set_reasoning_effort};

/// Run one slash command typed into the composer, for tests and local actions.
#[cfg(test)]
pub(super) fn run_command(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    text: &str,
) {
    let decision = crate::commands::resolve_command(state, text, None);

    activate_command(state, commands, decision);
}

/// Apply one resolved command decision shared by keyboard, palette and mouse
/// activation.
pub(super) fn activate_command(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    decision: CommandDecision,
) {
    activate_command_with_delivery(state, commands, decision, SkillDelivery::Enter);
}

/// Apply one resolved command decision with the delivery an explicit skill
/// activation requested.
pub(super) fn activate_command_with_delivery(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    decision: CommandDecision,
    delivery: SkillDelivery,
) {
    match decision {
        // Revalidate the canonical command at the dispatch boundary.
        CommandDecision::Run(command) => {
            match crate::commands::resolve_command(state, &command, None) {
                CommandDecision::Run(command) => {
                    for id in state.finish_prefill() {
                        let _ = commands.send(TuiCommand::RemoveAttachment { id });
                    }
                    state.clear_notice();
                    dispatch_command_with_delivery(state, commands, &command, delivery);
                }
                CommandDecision::Prefill(prefix) => prefill_command(state, &prefix),
                CommandDecision::Invalid { hint, .. } => state.refuse(hint),
            }
        }
        CommandDecision::Prefill(prefix) => prefill_command(state, &prefix),
        CommandDecision::Invalid { hint, .. } => state.refuse(hint),
    }
}

/// Put a canonical command prefix in the composer for its missing argument.
pub(super) fn prefill_command(state: &mut AppState, prefix: &str) {
    state.begin_prefill(prefix);
    state.set_input(prefix.to_owned());

    if let Some(spec) =
        crate::commands::canonical_spec(prefix.split_whitespace().next().unwrap_or_default())
    {
        state.refuse(format!("usage: {}", spec.usage));
    }
}

fn dispatch_command_with_delivery(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    text: &str,
    delivery: SkillDelivery,
) {
    let text = text.trim();
    let (command, rest) = crate::commands::split_slash_input(text);
    let argument = rest.unwrap_or("");

    if command == "/skill" || command.starts_with("/skill:") {
        activate_skill(state, commands, text, delivery);

        return;
    }

    let Some(spec) = crate::commands::canonical_spec(command) else {
        state.refuse(format!("unknown command {command}; try /help"));

        return;
    };

    match spec.name {
        "/plan" => set_mode(state, commands, Mode::Plan),
        "/code" => set_mode(state, commands, Mode::Coding),
        "/agents" => open_down_view(state, commands, DownView::Agents),
        "/tasks" => open_down_view(state, commands, DownView::Tasks),
        "/mcp" => open_down_view(state, commands, DownView::Mcp),
        "/btw" => ask_side_question(state, commands, argument),
        "/handoff" => write_handoff(state, commands),
        "/compact" => compact_context(state, commands),
        "/login" => log_in(state, commands, argument),
        "/logout" => log_out(state, commands, argument),
        "/onboarding" => open_onboarding(state),
        "/latest" => state.jump_to_latest(),
        "/model" => select_model(state, commands, argument),
        "/attach" => attach_file(state, commands, argument),
        "/new" => new_session(commands),
        "/fork" => fork_session(state, commands),
        "/resume" => resume_session(state, commands, argument),
        "/reasoning" => choose_reasoning(state, commands, argument),
        "/show-reasoning" => toggle_reasoning(state),
        "/process" => open_down_view(state, commands, DownView::Processes),
        "/usage" => state.open_usage_panel(commands),
        "/swarm" => swarm_command(state, commands, argument),
        "/quit" => state.should_quit = true,
        "/help" => open_palette(state, commands),
        other => state.refuse(format!("unknown command {other}; try /help")),
    }
}

/// Switch the coding mode, which the driver applies at the next turn boundary.
fn set_mode(state: &mut AppState, commands: &crate::bridge::TuiCommandSender, mode: Mode) {
    // A live swarm locks the mode in the driver; the interface does not ask.
    if let Some(message) = state.swarm_mode_lock() {
        state.refuse(message);
        return;
    }

    let _ = commands.send(TuiCommand::SetMode(mode));
    state.set_status(format!("{} mode requested", mode.label()));
}

fn ask_side_question(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    argument: &str,
) {
    if argument.is_empty() {
        state.refuse("usage: /btw <question>");
    } else {
        // Allowed mid-turn: the side request reads what the turn last
        // sent instead of competing for the conversation.
        let id = state.open_btw(argument);
        let _ = commands.send(TuiCommand::Btw {
            id,
            question: argument.to_owned(),
        });
    }
}

fn write_handoff(state: &mut AppState, commands: &crate::bridge::TuiCommandSender) {
    if state.busy {
        state.refuse("finish the current turn before handing off");
    } else if state.header.model.trim().is_empty() {
        let message = state.no_model_message();
        state.refuse(message);
    } else {
        let _ = commands.send(TuiCommand::Handoff);
        state.set_status("writing the handoff…".to_owned());
    }
}

fn compact_context(state: &mut AppState, commands: &crate::bridge::TuiCommandSender) {
    if let Some(member) = &state.member {
        if member.model.trim().is_empty() {
            state.refuse("this member has no model to compact with");
            return;
        }

        let _ = commands.send(TuiCommand::CompactMember {
            agent: member.agent.clone(),
        });
        state.set_status("compacting context…".to_owned());
    } else if state.header.model.trim().is_empty() {
        let message = state.no_model_message();
        state.refuse(message);
    } else {
        let _ = commands.send(TuiCommand::Compact);
        state.set_status("compacting context…".to_owned());
    }
}

pub(super) fn log_in(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    argument: &str,
) {
    if argument.is_empty() {
        if state.busy || state.login.modal.is_some() {
            state.refuse("Sign-in requires an idle session");
        } else {
            state.login.picker = Some(Default::default());
        }
        return;
    }
    if let Some(provider) = route::resolve(argument) {
        launch_login(state, commands, provider, crate::state::LoginOrigin::Direct);
    } else {
        state.refuse("usage: /login <litellm|openrouter|opencode-go|chatgpt>");
    }
}

/// Open one provider form from either `/login <provider>` or the picker.
pub(super) fn launch_login(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    provider: &'static str,
    origin: crate::state::LoginOrigin,
) {
    if state.busy || state.login.modal.is_some() {
        state.refuse(if provider == route::CHATGPT {
            "ChatGPT sign-in requires an idle session"
        } else {
            "API-key sign-in requires an idle session"
        });

        return;
    }
    if let Some(generation) = state.begin_login(provider, origin)
        && commands
            .send(TuiCommand::ChatGptLogin { generation })
            .is_err()
    {
        let _ = state.cancel_login();
    }
}

fn log_out(state: &mut AppState, commands: &crate::bridge::TuiCommandSender, argument: &str) {
    if let Some(provider) = route::resolve(argument) {
        if provider == route::CHATGPT && state.busy {
            state.refuse("ChatGPT sign-out requires an idle session");
        } else {
            let _ = commands.send(TuiCommand::Logout {
                provider: provider.to_owned(),
            });
            state.set_status("logging out…".to_owned());
        }
    } else {
        state.refuse(
            "usage: /logout <litellm|openrouter|opencode-go|chatgpt> (litellm removes its saved URL too)",
        );
    }
}

/// Reopen guided setup at the provider step.
fn open_onboarding(state: &mut AppState) {
    if state.busy {
        state.refuse("finish the current turn before opening onboarding");

        return;
    }
    if state.login.modal.is_some() || state.login.picker.is_some() {
        state.refuse("finish signing in before opening onboarding");

        return;
    }
    state.begin_onboarding();
}

/// Open the drawer `↓` opens for the state on screen.
///
pub(super) fn open_down_view(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    view: DownView,
) {
    state.clear_notice();
    match view {
        DownView::Board => crate::board::open_board(state),
        DownView::Agents | DownView::Tasks | DownView::Mcp => state.open_activity(view),
        DownView::Processes => {
            state.open_activity(view);
            let _ = commands.send(TuiCommand::ProcessList);
        }
    }
}

fn select_model(state: &mut AppState, commands: &crate::bridge::TuiCommandSender, argument: &str) {
    if argument.is_empty() {
        state.close_picker();

        if state.catalog.models.is_empty() && !state.catalog_pending() {
            state.refuse("no discovered models; use /model <id>");
        } else {
            state.catalog.picker = Some(0);

            if state.catalog.models.is_empty() {
                state.set_status("loading models…".to_owned());
            }
        }
    } else {
        // A typed id is not pinned to a provider: the driver resolves it
        // against the catalog, and falls back to the default provider.
        let _ = commands.send(TuiCommand::SelectModel(crate::bridge::ModelRow::new(
            argument.to_owned(),
            None,
        )));
        state.set_status("model change queued for the next turn boundary".to_owned());
    }
}

fn attach_file(state: &mut AppState, commands: &crate::bridge::TuiCommandSender, argument: &str) {
    if argument.is_empty() {
        state.refuse("usage: /attach <path>");
    } else {
        let _ = commands.send(TuiCommand::Attach {
            path: Some(argument.to_owned()),
            bytes: None,
            media_type: None,
        });
        state.set_status("validating attachment…".to_owned());
    }
}

fn new_session(commands: &crate::bridge::TuiCommandSender) {
    let _ = commands.send(TuiCommand::NewSession {
        mode: None,
        seed: None,
    });
}

fn fork_session(state: &mut AppState, commands: &crate::bridge::TuiCommandSender) {
    if state.busy {
        state.refuse("finish the current turn before forking");
        return;
    }

    if state.swarm.as_ref().is_some_and(|swarm| swarm.is_active()) {
        state.refuse("cannot fork while a swarm is active; finish it with /swarm finish");
        return;
    }

    if state.refuse_attachment_route() {
        return;
    }

    if !state.queue.items.is_empty() {
        state.refuse("cannot fork while follow-up messages are queued; dequeue them first");
        return;
    }

    if !state.pending_steering().is_empty() {
        state.refuse("wait for pending steering messages before forking");
        return;
    }

    let _ = commands.send(TuiCommand::Fork);
    state.set_status("forking session…");
}

fn resume_session(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    argument: &str,
) {
    if argument.is_empty() {
        let _ = commands.send(TuiCommand::ListSessions);
        state.open_session_picker();
        state.set_status("resume session".to_owned());
    } else {
        let _ = commands.send(TuiCommand::ResumeSession(argument.to_owned()));
    }
}

/// Shared refusal wording for `/skill:<name>` targets.
const SKILL_REMOVED_PREFIX: &str = "cannot invoke skill: @";
const SKILL_REMOVED_SUFFIX: &str = " is no longer available; nothing was sent";
const SKILL_FOLLOW_UP_PREFIX: &str = "follow-up queue is not supported for @";
const SKILL_FOLLOW_UP_SUFFIX: &str = "; press Enter to send the skill";

fn skill_target_removed_message(target: &str) -> String {
    format!("{SKILL_REMOVED_PREFIX}{target}{SKILL_REMOVED_SUFFIX}")
}

fn skill_follow_up_message(name: &str) -> String {
    format!("{SKILL_FOLLOW_UP_PREFIX}{name}{SKILL_FOLLOW_UP_SUFFIX}")
}

/// A member's name for refusal messages, falling back to its id when the
/// roster no longer carries a name.
fn skill_member_name(state: &AppState, id: &str) -> String {
    state
        .agents
        .views
        .iter()
        .find(|agent| agent.id == id)
        .and_then(|agent| agent.name.clone())
        .unwrap_or_else(|| id.to_owned())
}

/// Validate the destination of a `/skill:<name>` activation.
///
/// `captured_target` lets a deferred command validate the target it was
/// submitted for even after the view changed; `None` validates the current
/// view's target. Returns the target member id for a member, `None` for root.
pub(super) fn validate_skill_target(
    state: &AppState,
    delivery: SkillDelivery,
    captured_target: Option<SkillTarget>,
) -> Result<Option<String>, String> {
    let target = captured_target.unwrap_or_else(|| state.skill_target());

    match target {
        SkillTarget::Stale { target } => Err(skill_target_removed_message(&target)),
        SkillTarget::Member { name, .. } if delivery == SkillDelivery::FollowUp => {
            Err(skill_follow_up_message(&name))
        }
        SkillTarget::Member { id, .. } => Ok(Some(id)),
        SkillTarget::Root if state.header.model.trim().is_empty() => {
            Err(state.no_model_message().to_owned())
        }
        SkillTarget::Root => Ok(None),
    }
}

/// Apply the driver's skill snapshot, finishing a `/skill:<name>` command that
/// was typed before its target's snapshot arrived.
pub(super) fn apply_skill_snapshot(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    snapshot: SkillsSnapshot,
) {
    state.apply_skills(snapshot);

    while let Some(pending) = state.take_deferred_skill_command() {
        if pending.epoch != state.session_epoch() {
            continue;
        }
        let current = state.view_key() == pending.view;
        let captured_target = match pending.target.as_deref() {
            None => SkillTarget::Root,
            Some(id) => {
                let live = state.agents.views.iter().any(|agent| {
                    agent.id == id
                        && agent.status != ChildStatus::Removed
                        && agent.status != ChildStatus::Failed
                });

                if live {
                    SkillTarget::Member {
                        id: id.to_owned(),
                        name: skill_member_name(state, id),
                    }
                } else {
                    SkillTarget::Stale {
                        target: skill_member_name(state, id),
                    }
                }
            }
        };

        if let Err(message) = validate_skill_target(state, pending.delivery, Some(captured_target))
        {
            if current {
                state.restore_skill_draft(pending.draft);
            }
            state.refuse(message);
            continue;
        }
        let skills = state.skills_for_target(pending.target.as_deref()).to_vec();
        match crate::commands::resolve_deferred_skill(&skills, &pending.text) {
            Ok(invocation) => {
                let command = invocation.label();
                let accepted = state.send_skill_in_view(
                    commands,
                    pending.view,
                    invocation,
                    &command,
                    pending.delivery,
                );
                if accepted {
                    state.clear_deferred_skill_draft(&pending.draft);
                }
            }
            Err(hint) => {
                if current {
                    state.restore_skill_draft(pending.draft);
                }
                state.refuse(hint);
            }
        }
    }
}

fn activate_skill(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    text: &str,
    delivery: SkillDelivery,
) {
    if let Err(message) = validate_skill_target(state, delivery, None) {
        state.refuse(message);

        return;
    }

    if !state.skills_loaded() {
        state.defer_skill_command(text, delivery);

        return;
    }

    match crate::commands::parse_skill_invocation(state, text) {
        Ok(invocation) => {
            let command = invocation.label();
            state.send_skill(commands, invocation, &command, delivery);
        }
        Err(hint) => state.refuse(hint),
    }
}

fn choose_reasoning(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    argument: &str,
) {
    if argument.is_empty() {
        state.reasoning.picker = Some(state.reasoning_index());
        state.set_status("reasoning level".to_owned());
    } else if let Some(effort) = ReasoningEffort::parse(argument) {
        set_reasoning_effort(state, commands, effort);
    } else {
        state.refuse(format!(
            "invalid reasoning level; this model offers {}",
            state
                .reasoning_options()
                .iter()
                .map(|level| level.label())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
}

fn toggle_reasoning(state: &mut AppState) {
    state.toggle_reasoning();
    state.set_status(if state.reasoning.show_reasoning {
        "reasoning shown".to_owned()
    } else {
        "reasoning hidden".to_owned()
    });
}

/// `/swarm`: start, budget, and finish travel to the driver; the board and the
/// status report are drawn from state the TUI already holds.
fn swarm_command(state: &mut AppState, commands: &crate::bridge::TuiCommandSender, argument: &str) {
    use crate::bridge::SwarmCommand;

    let parsed = match crate::commands::parse_swarm(argument) {
        Ok(parsed) => parsed,
        Err(message) => {
            state.refuse(message);

            return;
        }
    };

    match parsed {
        SwarmCommand::Board => {
            state.board.pane = crate::board::Pane::Feed;
            crate::board::open_board(state);
        }
        SwarmCommand::Status => report_swarm(state),
        SwarmCommand::Start { task, budget_usd } => {
            start_swarm(state, commands, task, budget_usd.as_deref())
        }
        SwarmCommand::Budget { usd } => raise_budget(state, commands, &usd),
        SwarmCommand::Finish => finish_swarm(state, commands),
    }
}

/// What `/swarm status` reports: the header, the members, and the branch their
/// work lands on.
fn report_swarm(state: &mut AppState) {
    let Some(swarm) = &state.swarm else {
        state.refuse("no swarm in this session");

        return;
    };

    let members = state
        .agents
        .views
        .iter()
        .filter(|agent| agent.swarm.as_deref() == Some(swarm.name.as_str()))
        .map(|agent| (agent.address(), agent.status_label().to_owned()))
        .collect::<Vec<_>>();
    let report = swarm.status_report(&members);
    let status = format!("swarm · {}", swarm.phase_label());

    state.push_info(report);
    state.set_status(status);
}

fn start_swarm(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    task: String,
    budget_usd: Option<&str>,
) {
    // A budget the user named is checked here, so a typo is answered at once
    // instead of opening a swarm with a budget dx invented.
    let budget_usd = match budget_usd {
        Some(usd) => match dx_core::swarm::parse_usd(usd) {
            Ok(amount) => Some(amount.render()),
            Err(error) => {
                state.refuse(format!("usage: /swarm --budget <usd> <task> ({error})"));

                return;
            }
        },
        None => None,
    };

    if state.swarm.as_ref().is_some_and(|swarm| swarm.is_active()) {
        state.refuse("a swarm is active; finish it with /swarm finish first");
    } else if state.busy {
        state.refuse("finish the current turn before starting a swarm");
    } else {
        let _ = commands.send(TuiCommand::Swarm(crate::bridge::SwarmCommand::Start {
            task,
            budget_usd,
        }));
        state.set_status("starting the swarm…".to_owned());
    }
}

fn raise_budget(state: &mut AppState, commands: &crate::bridge::TuiCommandSender, usd: &str) {
    let amount = match dx_core::swarm::parse_usd(usd) {
        Ok(amount) => amount,
        Err(error) => {
            state.refuse(format!("usage: /swarm budget <usd> ({error})"));

            return;
        }
    };

    let Some(swarm) = state.swarm.as_ref().filter(|swarm| swarm.is_active()) else {
        state.refuse("no active swarm to budget");

        return;
    };

    // The hub refuses this too; saying it here answers the command at once.
    if let Some(spent) = dx_core::usage::Decimal::parse(&swarm.spent_usd)
        && amount < spent
    {
        state.refuse(format!(
            "the swarm already spent {}; the budget cannot go below that",
            dx_core::usage::format_usd(spent)
        ));

        return;
    }

    let _ = commands.send(TuiCommand::Swarm(crate::bridge::SwarmCommand::Budget {
        usd: amount.render(),
    }));
    state.set_status(format!(
        "swarm budget → {}",
        dx_core::usage::format_usd(amount)
    ));
}

fn finish_swarm(state: &mut AppState, commands: &crate::bridge::TuiCommandSender) {
    match state.swarm.as_ref().filter(|swarm| swarm.is_active()) {
        Some(_) => {
            let _ = commands.send(TuiCommand::Swarm(crate::bridge::SwarmCommand::Finish));
            state.set_status("finishing swarm…".to_owned());
        }
        None => state.refuse("no active swarm to finish"),
    }
}

#[cfg(test)]
mod tests {
    use crate::bridge::UiControl;
    use dx_core::event::{AgentEvent, ProcessState};
    use dx_core::policy::Mode;
    use dx_core::provider::ReasoningEffort;

    use super::{apply_skill_snapshot, run_command};
    use crate::bridge::{SkillsSnapshot, TaskView, TuiCommand};
    use crate::run::test_support::{
        live_swarm, load_sessions, load_skills, session, skill, state, value_skill,
    };
    use crate::state::Entry;
    use dx_core::task::TaskState;

    #[test]
    fn mode_and_model_commands_wait_for_the_driver_before_updating_the_header() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/plan");
        assert_eq!(state.header.mode, Mode::Coding);
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SetMode(Mode::Plan))
        ));

        run_command(&mut state, &commands, "/model vendor/other");
        assert_eq!(state.header.model, "vendor/model");
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SelectModel(model)) if model.id == "vendor/other"
        ));
    }

    #[test]
    fn plan_and_code_are_refused_while_a_swarm_is_active() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        live_swarm(&mut state);

        for command in ["/plan", "/code"] {
            run_command(&mut state, &commands, command);

            assert!(
                received.try_recv().is_err(),
                "{command} requested a mode change while the mode was locked"
            );
            assert!(
                state.status.contains("mode is locked"),
                "{command}: {}",
                state.status
            );
            assert!(
                !state.status.contains("audit"),
                "{command} leaked the generated swarm name: {}",
                state.status
            );
        }
    }

    #[test]
    fn the_help_command_opens_the_overlay() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/help");

        assert!(state.help);
    }

    #[test]
    fn btw_requires_a_question() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/btw");

        assert_eq!(state.status, "usage: /btw <question>");
        assert!(state.btw.panel.is_none());
        assert!(received.try_recv().is_err(), "a side request was sent");
    }

    #[test]
    fn btw_sends_what_follows_the_command_word() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/btw is the sandbox still on?");

        assert_eq!(
            state
                .btw
                .panel
                .as_ref()
                .map(|panel| panel.question.as_str()),
            Some("is the sandbox still on?")
        );
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Btw { id, question })
                if question == "is the sandbox still on?" && state.btw.panel.as_ref().is_some_and(|panel| panel.id == id)
        ));
    }

    #[test]
    fn btw_is_allowed_while_a_turn_is_running() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.busy = true;
        run_command(&mut state, &commands, "/btw what is six times seven?");

        assert!(matches!(received.try_recv(), Ok(TuiCommand::Btw { .. })));
    }

    #[test]
    fn handoff_is_refused_while_a_turn_is_running() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.busy = true;
        run_command(&mut state, &commands, "/handoff");

        assert!(received.try_recv().is_err(), "a handoff was requested");

        let told = state.status.contains("finish the current turn")
        || state.transcript.entries.iter().any(
            |entry| matches!(entry, Entry::Info(text) if text.contains("finish the current turn")),
        );

        assert!(
            told,
            "the user was not told why: {:?}",
            state.transcript.entries
        );
    }

    #[test]
    fn handoff_asks_the_driver_when_idle() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/handoff");

        assert!(matches!(received.try_recv(), Ok(TuiCommand::Handoff)));
        assert!(state.status.contains("handoff"), "{}", state.status);
    }

    #[test]
    fn handoff_is_refused_without_a_model() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.header.model.clear();
        run_command(&mut state, &commands, "/handoff");

        assert!(received.try_recv().is_err(), "a handoff was requested");
        assert!(state.status.contains("no model"), "{}", state.status);
    }

    #[test]
    fn compact_asks_the_driver_when_idle_and_takes_no_argument() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/compact extra");
        assert_eq!(state.status, "usage: /compact");
        assert!(received.try_recv().is_err(), "arguments were accepted");

        run_command(&mut state, &commands, "/compact");

        assert!(matches!(received.try_recv(), Ok(TuiCommand::Compact)));
        assert!(state.status.contains("compact"), "{}", state.status);
    }

    #[test]
    fn compact_is_sent_while_a_turn_is_running() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.busy = true;
        run_command(&mut state, &commands, "/compact");

        assert!(matches!(received.try_recv(), Ok(TuiCommand::Compact)));
        assert!(state.status.contains("compact"), "{}", state.status);
    }

    #[test]
    fn compact_is_refused_without_a_model() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.header.model.clear();
        run_command(&mut state, &commands, "/compact");

        assert!(received.try_recv().is_err(), "a compaction was requested");
        assert!(state.status.contains("no model"), "{}", state.status);
    }

    #[test]
    fn compact_in_a_member_view_targets_the_viewed_member() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.open_member(&crate::bridge::AgentView {
            id: "a2".to_owned(),
            name: Some("verifier".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status: dx_core::subagent::ChildStatus::Sleeping,
            elapsed_ms: 1,
            steps: 1,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        });

        // The member's own model is enough even when the root has none.
        state.header.model.clear();
        run_command(&mut state, &commands, "/compact");

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::CompactMember { agent }) if agent == "a2"
        ));
        assert!(state.status.contains("compact"), "{}", state.status);

        state.member.as_mut().expect("member view").model.clear();
        run_command(&mut state, &commands, "/compact");

        assert!(received.try_recv().is_err(), "a compaction was requested");
        assert!(state.status.contains("no model"), "{}", state.status);
    }

    #[test]
    fn fork_asks_the_driver_when_idle_and_takes_no_argument() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/fork extra");
        assert_eq!(state.status, "usage: /fork");
        assert!(received.try_recv().is_err(), "arguments were accepted");

        run_command(&mut state, &commands, "/fork");

        assert!(matches!(received.try_recv(), Ok(TuiCommand::Fork)));
        assert!(state.status.contains("fork"), "{}", state.status);
    }

    #[test]
    fn fork_is_refused_while_a_turn_is_running() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.busy = true;
        run_command(&mut state, &commands, "/fork");

        assert!(received.try_recv().is_err(), "a fork was requested");
        assert!(
            state
                .status
                .contains("finish the current turn before forking"),
            "{}",
            state.status
        );
        assert!(
            state
                .refusal_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("finish the current turn before forking")),
            "{:?}",
            state.refusal_notice
        );
    }

    #[test]
    fn fork_is_refused_while_a_swarm_is_active() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        live_swarm(&mut state);
        run_command(&mut state, &commands, "/fork");

        assert!(received.try_recv().is_err(), "a fork was requested");
        let reason = state.refusal_notice.clone().expect("the user was told why");

        assert!(
            reason.contains("swarm is active"),
            "the user was not told why: {reason}"
        );
        assert!(
            !reason.contains("audit"),
            "the generated swarm name leaked into the refusal: {reason}"
        );
    }

    #[test]
    fn fork_is_refused_for_draft_images_queue_and_steering() {
        // A draft image would be dropped by the session reset, so the command
        // refuses and keeps the draft instead.
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.apply_event(UiControl::AttachmentAdded {
            path: "/state/dx/sessions/session-1/attachments/image-a.png".to_owned(),
            media_type: "image/png".to_owned(),
            width: 2,
            height: 2,
            bytes: 64,
        });

        run_command(&mut state, &commands, "/fork");
        assert!(received.try_recv().is_err(), "a fork was requested");
        assert!(
            state
                .refusal_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("normal coordinator prompt")),
            "the user was not told why: {:?}",
            state.refusal_notice
        );
        assert!(!state.input_editor().attachments().is_empty());

        // A queued follow-up belongs to the session being forked, so it must
        // be dequeued first rather than silently discarded.
        let mut state = crate::run::test_support::state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.queue.items = vec!["later".to_owned()];

        run_command(&mut state, &commands, "/fork");
        assert!(received.try_recv().is_err(), "a fork was requested");
        assert!(
            state
                .refusal_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("follow-up messages are queued")),
            "the user was not told why: {:?}",
            state.refusal_notice
        );

        // Steering not yet delivered is still pending input for the source.
        let mut state = crate::run::test_support::state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.remember_steering("pending steer".to_owned());

        run_command(&mut state, &commands, "/fork");
        assert!(received.try_recv().is_err(), "a fork was requested");
        assert!(
            state
                .refusal_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("pending steering")),
            "the user was not told why: {:?}",
            state.refusal_notice
        );
    }

    #[test]
    fn the_mcp_command_opens_the_drawer_without_a_transcript_report() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.apply_mcp(crate::bridge::McpSnapshot::Ready {
            servers: vec![
                crate::bridge::McpServerRow {
                    name: "github".to_owned(),
                    state: crate::bridge::McpLifecycle::Running,
                    tools: vec!["mcp__github__create_issue".to_owned()],
                    detail: String::new(),
                    generation: 1,
                    actions: crate::bridge::McpActions {
                        stop: true,
                        resume: false,
                    },
                },
                crate::bridge::McpServerRow {
                    name: "slow".to_owned(),
                    state: crate::bridge::McpLifecycle::Failed,
                    tools: Vec::new(),
                    detail: "start timed out after 12s".to_owned(),
                    generation: 1,
                    actions: crate::bridge::McpActions::default(),
                },
            ],
        });

        run_command(&mut state, &commands, "/mcp");

        assert!(state.activity.open);
        assert_eq!(state.activity.view, crate::state::DownView::Mcp);
        assert!(
            state.transcript.entries.is_empty(),
            "/mcp wrote a transcript report: {:?}",
            state.transcript.entries
        );
        assert!(
            received.try_recv().is_err(),
            "/mcp sent an unsolicited command"
        );
    }

    #[test]
    fn the_mcp_command_reports_startup_in_progress() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.apply_mcp(crate::bridge::McpSnapshot::Pending);
        run_command(&mut state, &commands, "/mcp");

        assert!(state.activity.open);
        assert_eq!(state.activity.view, crate::state::DownView::Mcp);
        assert!(state.mcp_pending());
        assert!(
            state.transcript.entries.is_empty(),
            "/mcp reported before startup settled"
        );
        assert!(
            received.try_recv().is_err(),
            "/mcp sent an unsolicited command"
        );
    }

    #[test]
    fn reasoning_levels_and_navigation_stay_inside_the_models_own_levels() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/reasoning high");

        assert_eq!(state.reasoning.effort, ReasoningEffort::High);
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SetReasoningEffort(ReasoningEffort::High))
        ));

        run_command(&mut state, &commands, "/reasoning louder");

        assert!(
            state.status.contains("invalid reasoning level"),
            "{}",
            state.status
        );

        state.reasoning.levels = vec![ReasoningEffort::Default, ReasoningEffort::Off];
        state.reasoning.picker = Some(0);
        state.move_reasoning_picker(true);
        assert_eq!(state.reasoning.picker, Some(1));
        state.move_reasoning_picker(true);
        assert_eq!(state.reasoning.picker, Some(1), "the last row is the end");

        state.reasoning.levels = vec![
            ReasoningEffort::Default,
            ReasoningEffort::High,
            ReasoningEffort::Max,
        ];
        state.reasoning.picker = Some(0);
        state.move_reasoning_picker(true);
        assert_eq!(state.reasoning.picker, Some(1));
        state.move_reasoning_picker(false);
        assert_eq!(state.reasoning.picker, Some(0));
    }

    #[test]
    fn an_unsupported_level_is_refused_but_extra_levels_are_accepted() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        // A model without reasoning offers only default and off.
        state.reasoning.levels = vec![ReasoningEffort::Default, ReasoningEffort::Off];
        run_command(&mut state, &commands, "/reasoning high");

        assert_eq!(state.reasoning.effort, ReasoningEffort::Default);
        assert!(received.try_recv().is_err());
        assert!(
            state.status.contains("does not offer `high`"),
            "{}",
            state.status
        );

        state.reasoning.levels = vec![
            ReasoningEffort::Default,
            ReasoningEffort::Low,
            ReasoningEffort::High,
            ReasoningEffort::Max,
        ];
        run_command(&mut state, &commands, "/reasoning max");

        assert_eq!(state.reasoning.effort, ReasoningEffort::Max);
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SetReasoningEffort(ReasoningEffort::Max))
        ));
    }

    #[test]
    fn login_and_logout_resolve_the_shared_route_aliases() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        for typed in ["opencode", "opencode_go", " OpenCode-Go "] {
            run_command(&mut state, &commands, &format!("/login {typed}"));

            let login = state.login.modal.as_ref().expect("the key prompt opened");
            assert_eq!(login.api_key_provider, Some("opencode-go"), "{typed:?}");
            state.login.modal = None;

            run_command(&mut state, &commands, &format!("/logout {typed}"));

            assert!(
                matches!(received.try_recv(), Ok(TuiCommand::Logout { provider }) if provider == "opencode-go"),
                "{typed:?}"
            );
        }

        for typed in ["litellm", "LiteLLM", "  litellm  "] {
            run_command(&mut state, &commands, &format!("/login {typed}"));

            let login = state.login.modal.as_ref().expect("the URL prompt opened");
            assert_eq!(login.api_key_provider, Some("litellm"), "{typed:?}");
            assert_eq!(
                login.litellm_stage,
                Some(crate::state::LitellmLoginStage::Url),
                "{typed:?}"
            );
            state.login.modal = None;

            run_command(&mut state, &commands, &format!("/logout {typed}"));

            assert!(
                matches!(received.try_recv(), Ok(TuiCommand::Logout { provider }) if provider == "litellm"),
                "{typed:?}"
            );
        }

        for typed in ["unknown", "openai", "opencode go"] {
            run_command(&mut state, &commands, &format!("/login {typed}"));

            assert!(state.login.modal.is_none(), "{typed:?}");
            assert!(
                state.status.starts_with("usage: /login"),
                "{typed:?}: {}",
                state.status
            );
            assert!(received.try_recv().is_err(), "{typed:?}");

            run_command(&mut state, &commands, &format!("/logout {typed}"));

            assert!(
                state.status.starts_with("usage: /logout"),
                "{} ({typed:?})",
                state.status
            );
            assert!(received.try_recv().is_err(), "{typed:?}");
        }
    }

    #[test]
    fn queue_and_paste_are_no_longer_commands() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        for removed in ["/queue hello", "/paste"] {
            run_command(&mut state, &commands, removed);

            assert!(state.status.contains("unknown command"), "{}", state.status);
            assert!(received.try_recv().is_err(), "{removed}");
        }
    }

    #[test]
    fn commands_reject_stray_tokens_with_a_visible_usage_and_send_nothing() {
        let cases = [
            ("/model a b", "usage: /model [route:model-id]"),
            ("/resume id extra", "usage: /resume [session-id]"),
            ("/process list", "usage: /process"),
            ("/process view id extra", "usage: /process"),
            ("/process stop id extra", "usage: /process"),
            ("/reasoning high extra", "usage: /reasoning [level]"),
            ("/plan foo", "usage: /plan"),
            ("/compact extra", "usage: /compact"),
            ("/coding alias policy", "usage: /code"),
            ("/help extra", "usage: /help"),
            ("/attach", "usage: /attach <path>"),
        ];

        for (typed, expected) in cases {
            let mut state = state();
            let (commands, mut received) = crate::bridge::command_channel();

            run_command(&mut state, &commands, typed);

            assert_eq!(state.status, expected, "{typed}");
            assert!(received.try_recv().is_err(), "{typed}: sent a command");
        }
    }

    #[test]
    fn whitespace_between_a_command_and_its_single_argument_is_one_separator() {
        let cases = [
            ("/reasoning\thigh", "reasoning"),
            ("/reasoning  high", "reasoning"),
            ("/model\tvendor/other", "model"),
        ];

        for (typed, expected) in cases {
            let mut state = state();
            let (commands, mut received) = crate::bridge::command_channel();

            run_command(&mut state, &commands, typed);

            let sent = received.try_recv().expect("a command");
            let matched = match expected {
                "reasoning" => {
                    matches!(&sent, TuiCommand::SetReasoningEffort(ReasoningEffort::High))
                }
                _ => matches!(
                    &sent,
                    TuiCommand::SelectModel(model) if model.id == "vendor/other"
                ),
            };

            assert!(matched, "{typed}: {sent:?}");
        }
    }

    #[test]
    fn sessions_is_removed_but_resume_still_refreshes_the_picker() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        load_sessions(
            &mut state,
            vec![session("session-old", "write the docs", now - 90)],
        );

        run_command(&mut state, &commands, "/sessions");

        assert!(state.status.starts_with("unknown command /sessions"));
        assert!(state.transcript.entries.is_empty());
        assert!(received.try_recv().is_err());

        run_command(&mut state, &commands, "/resume");

        assert_eq!(state.sessions.picker, Some(0));
        assert_eq!(state.status, "resume session");
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ListSessions)));
        assert!(state.transcript.entries.is_empty());
    }

    #[test]
    fn skill_activation_defers_the_card_to_the_driver_event() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
        run_command(&mut state, &commands, "/skill:review");

        assert_eq!(state.status, "loading skill review…");
        assert!(state.transcript.entries.is_empty());
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::ActivateSkill { invocation, .. })
                if invocation == dx_core::event::SkillInvocation::new("review", None)
        ));
    }

    #[test]
    fn skill_without_a_placeholder_rejects_a_value_before_sending() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
        run_command(&mut state, &commands, "/skill:review check the diff");

        assert!(
            state.status.starts_with("usage: /skill:review"),
            "{}",
            state.status
        );
        assert!(state.status.contains("takes no value"), "{}", state.status);
        assert!(!state.busy, "a rejected value started a turn");
        assert!(state.transcript.entries.is_empty());
        assert!(
            received.try_recv().is_err(),
            "a skill without a placeholder received a value"
        );
    }

    #[test]
    fn skill_with_a_placeholder_sends_its_value_without_a_plain_prompt() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        load_skills(
            &mut state,
            vec![value_skill("review", "Review a change.", None)],
        );
        run_command(&mut state, &commands, "/skill:review check the diff");

        assert_eq!(state.status, "loading skill review…");
        assert!(state.busy);
        assert!(state.transcript.entries.is_empty());
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::ActivateSkill { invocation, .. })
                if invocation
                    == dx_core::event::SkillInvocation::new(
                        "review",
                        Some("check the diff".into())
                    )
        ));

        state.apply_event(UiControl::SkillLoaded {
            invocation: dx_core::event::SkillInvocation::new(
                "review",
                Some("check the diff".into()),
            ),
            occurrence: dx_core::event::OccurrenceId::new(0, dx_core::event::HistoryRole::Skill, 1),
            content: "SKILL-BODY: check the diff".to_owned(),
            truncated: false,
        });

        assert!(matches!(state.transcript.entries[0], Entry::Skill { .. }));
        assert_eq!(state.transcript.entries.len(), 1);
        assert!(
            state
                .transcript
                .entries
                .iter()
                .all(|entry| !matches!(entry, Entry::User(..)))
        );
    }

    #[test]
    fn a_failed_value_skill_activation_abandons_the_awaiting_turn() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        load_skills(
            &mut state,
            vec![value_skill("review", "Review a change.", None)],
        );
        run_command(&mut state, &commands, "/skill:review check the diff");
        state.apply_event(AgentEvent::Error {
            message: "skill failed to load".to_owned(),
        });

        assert!(!state.busy);
        assert!(
            state
                .transcript
                .entries
                .iter()
                .all(|entry| !matches!(entry, Entry::User(..)))
        );
        assert_eq!(state.status, "error");
    }

    #[test]
    fn skill_rejects_an_unknown_name_without_sending_a_command() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
        run_command(&mut state, &commands, "/skill:missing");

        assert!(
            state.status.contains("unknown skill missing"),
            "{}",
            state.status
        );
        assert!(
            state.status.contains("usage: /skill:<name>"),
            "{}",
            state.status
        );
        assert!(state.transcript.entries.is_empty());
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn skill_steers_during_a_turn() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
        state.busy = true;
        run_command(&mut state, &commands, "/skill:review");

        assert!(
            matches!(
                received.try_recv(),
                Ok(TuiCommand::ActivateSkill { invocation, delivery, .. })
                    if invocation == dx_core::event::SkillInvocation::new("review", None)
                        && delivery == dx_session::runtime::SkillDelivery::Enter
            ),
            "busy skill activation must reach the actor to steer"
        );
        assert_eq!(state.pending_steering(), ["/skill:review"]);
        assert!(
            state.transcript.entries.is_empty(),
            "no refusal line: {:?}",
            state.transcript.entries
        );
    }

    #[test]
    fn process_opens_the_drawer_and_rejects_slash_arguments() {
        let mut open = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut open, &commands, "/process");

        assert!(open.activity.open);
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ProcessList)));

        for typed in [
            "/process list",
            "/process view process-1",
            "/process stop process-1",
        ] {
            let mut refused = state();
            let (commands, mut received) = crate::bridge::command_channel();

            run_command(&mut refused, &commands, typed);

            assert_eq!(refused.status, "usage: /process", "{typed}");
            assert!(!refused.activity.open, "{typed}");
            assert!(refused.transcript.entries.is_empty(), "{typed}");
            assert!(received.try_recv().is_err(), "{typed}: sent a request");
        }
    }

    #[test]
    fn drawer_slash_commands_open_drawers_without_reports() {
        use crate::state::DownView;

        for (command, view, sends_list) in [
            ("/agents", DownView::Agents, false),
            ("/process", DownView::Processes, true),
            ("/tasks", DownView::Tasks, false),
            ("/mcp", DownView::Mcp, false),
        ] {
            let mut state = state();
            let (commands, mut received) = crate::bridge::command_channel();

            run_command(&mut state, &commands, command);

            assert!(state.activity.open, "{command}");
            assert_eq!(state.activity.view, view, "{command}");
            assert!(
                state.transcript.entries.is_empty(),
                "{command} appended a transcript report: {:?}",
                state.transcript.entries
            );
            if sends_list {
                assert!(
                    matches!(received.try_recv(), Ok(TuiCommand::ProcessList)),
                    "{command} did not request the live process list"
                );
            } else {
                assert!(
                    received.try_recv().is_err(),
                    "{command} sent an unsolicited command"
                );
            }
        }
    }

    /// A drawer stop is confirmed by the stop's own reply: a process that had
    /// already ended and been reported gets no second terminal status.
    #[test]
    fn a_process_stop_is_confirmed_by_its_reply() {
        let cases = [
            (
                "a confirmed stop",
                Some(ProcessState::Exited),
                None,
                "process-1 stopped (exited)",
            ),
            (
                "a failed stop",
                None,
                Some("no such process"),
                "could not stop process-1: no such process",
            ),
        ];

        for (name, stopped, error, expected) in cases {
            let mut state = state();

            state.expect_process_stop("process-1");
            state.process_stop_replied("process-1", stopped, error);

            assert_eq!(
                state.transcript.entries.last(),
                Some(&Entry::Info(expected.to_owned())),
                "{name}"
            );

            // A later status for the same process is not a second confirmation.
            let entries = state.transcript.entries.len();

            state.apply_event(AgentEvent::ProcessStatus {
                process_id: "process-1".to_owned(),
                state: ProcessState::Exited,
                exit_code: Some(0),
            });

            assert_eq!(state.transcript.entries.len(), entries, "{name}");
        }
    }

    #[test]
    fn skill_activation_waits_for_the_catalog_then_sends_the_command() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/skill:review");

        assert_eq!(state.status, "loading skills…");
        assert!(
            received.try_recv().is_err(),
            "an empty catalog must not activate anything"
        );

        apply_skill_snapshot(
            &mut state,
            &commands,
            SkillsSnapshot {
                loaded: true,
                epoch: 1,
                target: None,
                generation: 1,
                skills: vec![skill("review", "Review a change.", None)],
            },
        );

        assert_eq!(state.status, "loading skill review…");
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::ActivateSkill { invocation, .. })
                if invocation == dx_core::event::SkillInvocation::new("review", None)
        ));
    }

    #[test]
    fn bare_skill_prefix_without_a_match_is_blocked_without_listing() {
        for installed in [Vec::new(), vec![skill("review", "Review a change.", None)]] {
            let mut state = state();
            let (commands, mut received) = crate::bridge::command_channel();

            load_skills(&mut state, installed);
            run_command(&mut state, &commands, "/skill");

            assert!(
                state.status.starts_with("usage: /skill:<name>"),
                "{}",
                state.status
            );
            assert!(state.transcript.entries.is_empty(), "no list report");
            assert!(received.try_recv().is_err());
        }
    }

    #[test]
    fn tasks_opens_the_drawer_without_writing_a_report() {
        let mut state = state();

        state.agents.tasks = vec![
            TaskView {
                id: "t4".to_owned(),
                title: "Run tests".to_owned(),
                state: TaskState::Pending,
                blocked: true,
                deps: vec!["t2".to_owned(), "t3".to_owned()],
            },
            TaskView {
                id: "t1".to_owned(),
                title: "Write parser".to_owned(),
                state: TaskState::InProgress,
                blocked: false,
                deps: Vec::new(),
            },
        ];
        let entries = state.transcript.entries.clone();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/tasks");

        assert!(state.activity.open);
        assert_eq!(state.activity.view, crate::state::DownView::Tasks);
        assert_eq!(state.transcript.entries, entries, "/tasks wrote a report");
        assert!(received.try_recv().is_err(), "/tasks sent a command");
    }

    #[test]
    fn usage_opens_the_panel_and_requests_local_snapshot_and_limits() {
        use crate::state::UsagePanelScope;
        use dx_core::metrics::UsageScope;

        let mut panel_state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        let entries = panel_state.transcript.entries.clone();

        run_command(&mut panel_state, &commands, "/usage");

        assert!(panel_state.usage_panel_open());
        assert_eq!(
            panel_state.usage_panel_scope(),
            Some(UsagePanelScope::Session)
        );
        assert_eq!(
            panel_state.transcript.entries, entries,
            "/usage wrote to the transcript"
        );

        let mut requests = Vec::new();
        while let Ok(command) = received.try_recv() {
            requests.push(command);
        }

        assert_eq!(requests.len(), 2, "{requests:?}");
        let limits = requests
            .iter()
            .find_map(|command| match command {
                TuiCommand::UsageLimits { panel_generation } => Some(*panel_generation),
                _ => None,
            })
            .expect("the limits request");
        let (snapshot_generation, snapshot_scope) = requests
            .iter()
            .find_map(|command| match command {
                TuiCommand::UsageSnapshot {
                    panel_generation,
                    request_generation,
                    scope,
                } => Some(((*panel_generation, *request_generation), scope.clone())),
                _ => None,
            })
            .expect("the snapshot request");

        assert_eq!(snapshot_generation.0, limits);
        assert_eq!(
            snapshot_scope,
            UsageScope::Session {
                session_id: "session-1".to_owned()
            }
        );
        assert!(snapshot_generation.1 > 0);

        // The command takes no arguments; a stray word is refused before any
        // panel opens or request is sent.
        let mut refused = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut refused, &commands, "/usage extra");

        assert!(!refused.usage_panel_open());
        assert!(
            refused.status.starts_with("usage: /usage"),
            "{}",
            refused.status
        );
        assert!(received.try_recv().is_err(), "a request was sent");
    }
}
