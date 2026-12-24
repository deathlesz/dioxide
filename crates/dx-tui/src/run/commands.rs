//! The slash-command table: one handler per command group, routed from a single
//! thin match so the composer's command surface reads as one list.

use crate::bridge::AgentViewExt;
use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use dx_core::route;

use crate::bridge::{SkillsSnapshot, TuiCommand};
use crate::state::{AppState, DownView};

use super::modals::{open_palette, set_reasoning_effort};

/// Run one slash command typed into the composer.
///
/// The preamble resolves the command and validates its argument against the
/// shared argument rule, then the match routes every documented command to
/// the handler that owns it. Only a name that is not a command reaches the
/// unknown-command arm.
pub(super) fn run_command(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    text: &str,
) {
    let text = text.trim();
    let (command, rest) = crate::commands::split_slash_input(text);
    let argument = rest.unwrap_or("");

    let Some(spec) = crate::commands::canonical_spec(command) else {
        state.set_status(format!("unknown command {command}; try /help"));
        return;
    };

    if let Err(message) = crate::commands::validate_command_argument(spec, argument) {
        state.set_status(message);
        return;
    }

    match spec.name {
        "/plan" => set_mode(state, commands, Mode::Plan),
        "/code" => set_mode(state, commands, Mode::Coding),
        "/agents" => open_down_view(state, commands, DownView::Agents),
        "/tasks" => report_tasks(state),
        "/mcp" => report_mcp(state),
        "/btw" => ask_side_question(state, commands, argument),
        "/handoff" => write_handoff(state, commands),
        "/login" => log_in(state, commands, argument),
        "/logout" => log_out(state, commands, argument),
        "/sidebar" => state.sidebar_visible = !state.sidebar_visible,
        "/latest" => state.jump_to_latest(),
        "/model" => select_model(state, commands, argument),
        "/attach" => attach_file(state, commands, argument),
        "/new" => new_session(commands),
        "/fork" => fork_session(state, commands),
        "/sessions" => list_sessions(state, commands),
        "/resume" => resume_session(state, commands, argument),
        "/skill" => load_skill(state, commands, argument),
        "/reasoning" => choose_reasoning(state, commands, argument),
        "/show-reasoning" => toggle_reasoning(state),
        "/process" => process_command(state, commands, argument),
        "/usage" => state.open_usage_panel(commands),
        "/swarm" => swarm_command(state, commands, argument),
        "/quit" => state.should_quit = true,
        "/help" => open_palette(state),
        other => state.set_status(format!("unknown command {other}; try /help")),
    }
}

/// Switch the coding mode, which the driver applies at the next turn boundary.
fn set_mode(state: &mut AppState, commands: &crate::bridge::TuiCommandSender, mode: Mode) {
    // A live swarm locks the mode in the driver; the interface does not ask.
    if let Some(message) = state.swarm_mode_lock() {
        state.set_status(message);
        return;
    }

    let _ = commands.send(TuiCommand::SetMode(mode));
    state.set_status(format!("{} mode requested", mode.label()));
}

fn report_tasks(state: &mut AppState) {
    if state.agents.tasks.is_empty() {
        state.push_info("no tasks have been recorded in this session");
    } else {
        let lines = state
            .agents
            .tasks
            .iter()
            .map(|task| {
                let (icon, _) = crate::ui::task_icon(task, &state.theme);
                let blocked = if task.blocked { " [blocked]" } else { "" };
                let deps = if task.deps.is_empty() {
                    String::new()
                } else {
                    format!(" after {}", task.deps.join(", "))
                };

                format!("{icon} {} {}{}{}", task.id, task.title, deps, blocked)
            })
            .collect::<Vec<_>>()
            .join("\n");

        state.push_info(lines);
    }
}

fn report_mcp(state: &mut AppState) {
    if state.mcp_pending() {
        state.set_status("starting MCP servers…".to_owned());
    } else {
        state.push_info(state.mcp_report());
        state.set_status(format!("{} MCP server(s)", state.discovery.mcp.len()));
    }
}

fn ask_side_question(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    argument: &str,
) {
    if argument.is_empty() {
        state.set_status("usage: /btw <question>".to_owned());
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
        state.push_info("finish the current turn before handing off");
    } else if state.header.model.trim().is_empty() {
        let message = state.no_model_message();
        state.set_status(message);
    } else {
        let _ = commands.send(TuiCommand::Handoff);
        state.set_status("writing the handoff…".to_owned());
    }
}

pub(super) fn log_in(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    argument: &str,
) {
    if argument.is_empty() {
        if state.busy || state.login.modal.is_some() {
            state.push_info("Sign-in requires an idle session");
        } else {
            state.login.picker = Some(Default::default());
        }
        return;
    }
    if let Some(provider) = route::resolve(argument) {
        if state.busy || state.login.modal.is_some() {
            state.push_info(if provider == route::CHATGPT {
                "ChatGPT sign-in requires an idle session"
            } else {
                "API-key sign-in requires an idle session"
            });
        } else if provider == route::LITELLM {
            state.login.modal = Some(crate::state::LoginModal {
                api_key_provider: Some(provider),
                litellm_stage: Some(crate::state::LitellmLoginStage::Url),
                ..Default::default()
            });
        } else {
            state.login.modal = Some(crate::state::LoginModal {
                api_key_provider: (provider != route::CHATGPT).then_some(provider),
                ..Default::default()
            });
            if provider == route::CHATGPT {
                let _ = commands.send(TuiCommand::ChatGptLogin);
            }
        }
    } else {
        state.set_status("usage: /login <litellm|openrouter|opencode-go|chatgpt>".to_owned());
    }
}

fn log_out(state: &mut AppState, commands: &crate::bridge::TuiCommandSender, argument: &str) {
    if let Some(provider) = route::resolve(argument) {
        if provider == route::CHATGPT && state.busy {
            state.push_info("ChatGPT sign-out requires an idle session");
        } else {
            let _ = commands.send(TuiCommand::Logout {
                provider: provider.to_owned(),
            });
            state.set_status("logging out…".to_owned());
        }
    } else {
        state.set_status(
            "usage: /logout <litellm|openrouter|opencode-go|chatgpt> (litellm removes its saved URL too)"
                .to_owned(),
        );
    }
}

/// Open the drawer `↓` opens for the state on screen.
///
pub(super) fn open_down_view(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    view: DownView,
) {
    match view {
        DownView::Board => crate::board::open_board(state),
        DownView::Agents => crate::activity::Activity::open(state, false),
        DownView::Processes => {
            crate::activity::Activity::open(state, true);
            let _ = commands.send(TuiCommand::ProcessList);
        }
    }
}

fn select_model(state: &mut AppState, commands: &crate::bridge::TuiCommandSender, argument: &str) {
    if argument.is_empty() {
        state.close_picker();

        if state.catalog.models.is_empty() && !state.catalog_pending() {
            state.set_status("no discovered models; use /model <id>".to_owned());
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
        state.set_status("usage: /attach <path>".to_owned());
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
        state.push_info("finish the current turn before forking");
        return;
    }

    if let Some(swarm) = state.swarm.as_ref().filter(|swarm| swarm.is_active()) {
        state.push_info(format!(
            "cannot fork while swarm `{}` is active; finish it with /swarm finish",
            swarm.name
        ));
        return;
    }

    if state.refuse_attachment_route() {
        return;
    }

    if !state.queue.items.is_empty() {
        state.push_info("cannot fork while follow-up messages are queued; dequeue them first");
        return;
    }

    if !state.pending_steering().is_empty() {
        state.push_info("wait for pending steering messages before forking");
        return;
    }

    let _ = commands.send(TuiCommand::Fork);
    state.set_status("forking session…");
}

fn list_sessions(state: &mut AppState, commands: &crate::bridge::TuiCommandSender) {
    // Print the snapshot immediately, then refresh it for the next call.
    if state.sessions_loaded() {
        state
            .transcript
            .entries
            .push(crate::state::Entry::Info(state.session_report()));
        state.set_status(format!("{} saved session(s)", state.sessions.items.len()));
    } else {
        state.set_status("loading sessions…".to_owned());
    }

    let _ = commands.send(TuiCommand::ListSessions);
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

/// Apply the driver's skill snapshot, finishing a `/skill` command that was
/// typed before the snapshot arrived.
pub(super) fn apply_skill_snapshot(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    snapshot: SkillsSnapshot,
) {
    state.apply_skills(snapshot);

    if let Some(argument) = state.take_deferred_skill_command() {
        load_skill(state, commands, &argument);
    }
}

fn load_skill(state: &mut AppState, commands: &crate::bridge::TuiCommandSender, argument: &str) {
    if state.busy {
        state.push_info("finish the current turn before loading a skill");
    } else if !state.skills_loaded() {
        state.defer_skill_command(argument);
    } else if argument.is_empty() {
        state
            .transcript
            .entries
            .push(crate::state::Entry::Info(state.skill_report()));
        state.set_status(format!("{} skill(s)", state.discovery.skills.len()));
    } else {
        let (name, rest) = crate::commands::split_slash_input(argument);
        let value = rest
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let Some(accepts_value) = state
            .discovery
            .skills
            .iter()
            .find(|skill| skill.name == name)
            .map(|skill| skill.accepts_value)
        else {
            state.push_info(format!(
                "unknown skill {name}; use /skill to list the installed skills"
            ));

            return;
        };

        if value.is_some() && !accepts_value {
            state.set_status(format!(
                "usage: /skill <skill> [value] — skill `{name}` takes no value (no $ARGUMENTS placeholder)"
            ));

            return;
        }

        state.send_skill(commands, name, value, argument);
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
        state.set_status(format!(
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
            state.set_status(message);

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
        state.set_status("no swarm in this session".to_owned());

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
    let status = format!("swarm {} · {}", swarm.name, swarm.phase_label());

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
                state.set_status(format!("usage: /swarm --budget <usd> <task> ({error})"));

                return;
            }
        },
        None => None,
    };

    if let Some(active) = state.swarm.as_ref().filter(|swarm| swarm.is_active()) {
        state.set_status(format!(
            "swarm {} is active; finish it with /swarm finish first",
            active.name
        ));
    } else if state.busy {
        state.push_info("finish the current turn before starting a swarm");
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
            state.set_status(format!("usage: /swarm budget <usd> ({error})"));

            return;
        }
    };

    let Some(swarm) = state.swarm.as_ref().filter(|swarm| swarm.is_active()) else {
        state.set_status("no active swarm to budget".to_owned());

        return;
    };

    // The hub refuses this too; saying it here answers the command at once.
    if let Some(spent) = dx_core::usage::Decimal::parse(&swarm.spent_usd)
        && amount < spent
    {
        state.set_status(format!(
            "the swarm already spent ${}; the budget cannot go below that",
            swarm.spent_usd
        ));

        return;
    }

    let _ = commands.send(TuiCommand::Swarm(crate::bridge::SwarmCommand::Budget {
        usd: amount.render(),
    }));
    state.set_status(format!("swarm budget → ${}", amount.render()));
}

fn finish_swarm(state: &mut AppState, commands: &crate::bridge::TuiCommandSender) {
    match state.swarm.as_ref().filter(|swarm| swarm.is_active()) {
        Some(swarm) => {
            let name = swarm.name.clone();

            let _ = commands.send(TuiCommand::Swarm(crate::bridge::SwarmCommand::Finish));
            state.set_status(format!("finishing swarm {name}…"));
        }
        None => state.set_status("no active swarm to finish".to_owned()),
    }
}

fn process_command(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    argument: &str,
) {
    let (action, rest) = crate::commands::split_slash_input(argument);
    let id = rest.unwrap_or("");

    match action {
        "" => open_down_view(state, commands, DownView::Processes),
        "list" => {
            if !id.is_empty() {
                state.set_status("usage: /process list".to_owned());
                return;
            }

            if state.processes_loaded() {
                state
                    .transcript
                    .entries
                    .push(crate::state::Entry::Info(state.process_report()));
                state.set_status(format!(
                    "{} background process(es)",
                    state.processes.views.len()
                ));
            } else {
                state.set_status("loading processes…".to_owned());
            }

            let _ = commands.send(TuiCommand::ProcessList);
        }
        "view" | "stop" => {
            if id.split_whitespace().count() != 1 {
                state.set_status(format!("usage: /process {action} <id>"));

                return;
            }

            if action == "view" {
                let _ = commands.send(TuiCommand::ProcessView(id.to_owned()));
                state.set_status(format!("reading {id}…"));
            } else {
                state.expect_process_stop(id);
                let _ = commands.send(TuiCommand::ProcessStop(id.to_owned()));
                state.set_status(format!("stopping {id}…"));
            }
        }
        other => {
            state.set_status(format!(
                "unknown /process action {other}; use list, view, or stop"
            ));
        }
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
    use crate::state::{AppState, Entry};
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
            state.transcript.entries.iter().any(
                |entry| matches!(entry, Entry::Info(text) if text.contains("finish the current turn before forking"))
            ),
            "the user was not told why: {:?}",
            state.transcript.entries
        );
    }

    #[test]
    fn fork_is_refused_while_a_swarm_is_active() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        live_swarm(&mut state);
        run_command(&mut state, &commands, "/fork");

        assert!(received.try_recv().is_err(), "a fork was requested");
        assert!(
            state.transcript.entries.iter().any(
                |entry| matches!(entry, Entry::Info(text) if text.contains("swarm `audit` is active"))
            ),
            "the user was not told why: {:?}",
            state.transcript.entries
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
            state.transcript.entries.iter().any(
                |entry| matches!(entry, Entry::Info(text) if text.contains("normal coordinator prompt"))
            ),
            "the user was not told why: {:?}",
            state.transcript.entries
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
            state.transcript.entries.iter().any(
                |entry| matches!(entry, Entry::Info(text) if text.contains("follow-up messages are queued"))
            ),
            "the user was not told why: {:?}",
            state.transcript.entries
        );

        // Steering not yet delivered is still pending input for the source.
        let mut state = crate::run::test_support::state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.remember_steering("pending steer".to_owned());

        run_command(&mut state, &commands, "/fork");
        assert!(received.try_recv().is_err(), "a fork was requested");
        assert!(
            state.transcript.entries.iter().any(
                |entry| matches!(entry, Entry::Info(text) if text.contains("pending steering"))
            ),
            "the user was not told why: {:?}",
            state.transcript.entries
        );
    }

    #[test]
    fn the_mcp_command_prints_the_report() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        state.apply_mcp(crate::bridge::McpSnapshot::Ready {
            servers: vec![
                crate::bridge::McpServerRow {
                    name: "github".to_owned(),
                    state: "ready".to_owned(),
                    tools: vec!["mcp__github__create_issue".to_owned()],
                    detail: String::new(),
                },
                crate::bridge::McpServerRow {
                    name: "slow".to_owned(),
                    state: "failed".to_owned(),
                    tools: Vec::new(),
                    detail: "start timed out after 12s".to_owned(),
                },
            ],
        });

        let expected = state.mcp_report();
        run_command(&mut state, &commands, "/mcp");

        let infos = state
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Info(text) => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(infos, vec![expected]);
        assert!(state.status.contains('2'), "{}", state.status);
    }

    #[test]
    fn the_mcp_command_reports_startup_in_progress() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        state.apply_mcp(crate::bridge::McpSnapshot::Pending);
        run_command(&mut state, &commands, "/mcp");

        assert_eq!(state.status, "starting MCP servers…");
        assert!(
            !state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Info(_))),
            "/mcp reported before startup settled"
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
            ("/resume id extra", "usage: /resume <session-id>"),
            ("/process list extra", "usage: /process list"),
            ("/process view id extra", "usage: /process view <id>"),
            ("/process stop id extra", "usage: /process stop <id>"),
            ("/reasoning high extra", "usage: /reasoning [level]"),
            ("/plan foo", "usage: /plan"),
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
    fn sessions_prints_the_snapshot_and_requests_a_refresh() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        load_sessions(
            &mut state,
            vec![
                session("session-1", "current session", now),
                session("session-old", "write the docs", now - 90),
            ],
        );
        run_command(&mut state, &commands, "/sessions");

        assert_eq!(state.status, "2 saved session(s)");
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ListSessions)));

        let Entry::Info(report) = state.transcript.entries.last().expect("report entry") else {
            panic!("not an info entry");
        };

        assert!(report.lines().next().unwrap().starts_with("→ session-1"));
        assert!(report.contains("write the docs"), "{report}");
        assert!(report.contains("project"), "{report}");
        assert!(report.contains(" just now"), "{report}");
    }

    #[test]
    fn sessions_report_shows_the_newest_message_age() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();

        load_sessions(
            &mut state,
            vec![
                // Three hours since the newest message, but only a minute since
                // the session started: the report shows the message age.
                session("session-quiet", "left it running", now - 3 * 3_600),
                session("session-chatty", "just wrote", now - 60),
            ],
        );
        run_command(&mut state, &commands, "/sessions");

        let Entry::Info(report) = state.transcript.entries.last().expect("report entry") else {
            panic!("not an info entry");
        };
        let rows = report.lines().collect::<Vec<_>>();

        assert!(rows[0].contains("session-chatty"), "{report}");
        assert!(rows[0].contains(" 1m "), "the age column: {}", rows[0]);
        assert!(rows[1].contains("session-quiet"), "{report}");
        assert!(rows[1].contains(" 3h "), "the age column: {}", rows[1]);
    }

    #[test]
    fn sessions_waits_for_the_first_scan() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/sessions");

        assert_eq!(state.status, "loading sessions…");
        assert!(state.transcript.entries.is_empty());
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ListSessions)));
    }

    #[test]
    fn skill_lists_the_catalog_with_source_and_commit() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        load_skills(
            &mut state,
            vec![skill(
                "review",
                "Review a change.",
                Some("0123456789abcdef"),
            )],
        );
        run_command(&mut state, &commands, "/skill");

        assert_eq!(state.status, "1 skill(s)");

        let Entry::Info(report) = state.transcript.entries.last().expect("report entry") else {
            panic!("not an info entry");
        };

        assert!(
            report.contains("review — Review a change. — user — 01234567"),
            "{report}"
        );
    }

    #[test]
    fn skill_activation_defers_the_card_to_the_driver_event() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
        run_command(&mut state, &commands, "/skill review");

        assert_eq!(state.status, "loading skill review…");
        assert!(state.transcript.entries.is_empty());
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::ActivateSkill { name, value: None, .. }) if name == "review"
        ));
    }

    #[test]
    fn skill_without_a_placeholder_rejects_a_value_before_sending() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
        run_command(&mut state, &commands, "/skill review check the diff");

        assert!(
            state.status.starts_with("usage: /skill"),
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
        run_command(&mut state, &commands, "/skill review check the diff");

        assert_eq!(state.status, "loading skill review…");
        assert!(state.busy);
        assert!(state.transcript.entries.is_empty());
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::ActivateSkill { name, value: Some(value), .. })
                if name == "review" && value == "check the diff"
        ));

        // Only the skill card is rendered: the value lives inside the skill
        // body rather than being echoed as a separate plain prompt.
        state.apply_event(UiControl::SkillLoaded {
            name: "review".to_owned(),
            content: "SKILL-BODY: check the diff".to_owned(),
            truncated: false,
        });

        assert!(matches!(state.transcript.entries[0], Entry::Tool { .. }));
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
        run_command(&mut state, &commands, "/skill review check the diff");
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
        run_command(&mut state, &commands, "/skill missing");

        assert!(
            state.transcript.entries.iter().any(
                |entry| matches!(entry, Entry::Info(text) if text.contains("unknown skill missing"))
            ),
            "{:?}",
            state.transcript.entries
        );
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn skill_is_refused_during_a_turn() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
        state.busy = true;
        run_command(&mut state, &commands, "/skill review");

        assert!(
            state.transcript.entries.iter().any(|entry| matches!(
                entry,
                Entry::Info(text) if text == "finish the current turn before loading a skill"
            )),
            "{:?}",
            state.transcript.entries
        );
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn process_reports_use_the_published_snapshot() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        let empty = state.clone();

        let none_yet = crate::bridge::ProcessSnapshot::Loaded {
            processes: Vec::new(),
        };

        state.apply_processes(crate::bridge::Versioned::new(0, none_yet));
        run_command(&mut state, &commands, "/process list");

        assert_eq!(
            state.transcript.entries.last(),
            Some(&Entry::Info(
                "no background processes have been started".to_owned()
            ))
        );
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ProcessList)));

        let running = crate::bridge::ProcessSnapshot::Loaded {
            processes: vec![crate::bridge::ProcessView {
                session_generation: 0,
                id: "process-1".to_owned(),
                command: "cargo test".to_owned(),
                state: ProcessState::Running,
                exit_code: None,
                signal: None,
                elapsed_ms: 1_500,
                total_bytes: 12,
                truncated: false,
                output_incomplete: false,
                cleanup_error: None,
            }],
        };

        let mut state = empty;
        state.apply_processes(crate::bridge::Versioned::new(0, running));
        run_command(&mut state, &commands, "/process list");
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ProcessList)));

        let Entry::Info(report) = state.transcript.entries.last().expect("report") else {
            panic!("not an info entry");
        };

        assert!(report.contains("process-1"), "{report}");
        assert!(report.contains("running"), "{report}");
        assert!(report.contains("cargo test"), "{report}");

        run_command(&mut state, &commands, "/process view process-1");
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::ProcessView(id)) if id == "process-1"
        ));

        run_command(&mut state, &commands, "/process stop process-1");
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::ProcessStop(id)) if id == "process-1"
        ));

        run_command(&mut state, &commands, "/process kill process-1");
        assert!(
            state.status.contains("unknown /process action kill"),
            "{}",
            state.status
        );

        run_command(&mut state, &commands, "/process view");
        assert_eq!(state.status, "usage: /process view <id>");

        run_command(&mut state, &commands, "/process dance");
        assert!(
            state.status.contains("unknown /process action dance"),
            "{}",
            state.status
        );
    }

    /// `/process stop` is confirmed by the stop's own reply: a process that had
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
            let (commands, _received) = crate::bridge::command_channel();

            run_command(&mut state, &commands, "/process stop process-1");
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
    fn skill_waits_for_the_catalog_before_listing_it() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/skill");

        assert_eq!(state.status, "loading skills…");
        assert!(state.transcript.entries.is_empty());

        apply_skill_snapshot(
            &mut state,
            &commands,
            SkillsSnapshot {
                loaded: true,
                skills: vec![skill("review", "Review a change.", None)],
            },
        );

        assert_eq!(state.status, "1 skill(s)");

        let Entry::Info(report) = state.transcript.entries.last().expect("report entry") else {
            panic!("not an info entry");
        };

        assert!(
            report.contains("review — Review a change. — user"),
            "{report}"
        );
    }

    #[test]
    fn skill_activation_waits_for_the_catalog_then_sends_the_command() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/skill review");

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
                skills: vec![skill("review", "Review a change.", None)],
            },
        );

        assert_eq!(state.status, "loading skill review…");
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::ActivateSkill { name, value: None, .. }) if name == "review"
        ));
    }

    #[test]
    fn a_delivered_empty_catalog_lists_no_skills_at_once() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        load_skills(&mut state, Vec::new());
        run_command(&mut state, &commands, "/skill");

        assert_eq!(state.status, "0 skill(s)");

        let Entry::Info(report) = state.transcript.entries.last().expect("report entry") else {
            panic!("not an info entry");
        };

        assert_eq!(report, "no skills installed");
    }

    fn screen(state: &mut AppState, width: u16, height: u16) -> String {
        let mut layout = crate::ui::TranscriptLayout::default();
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");

        terminal
            .draw(|frame| crate::ui::render(frame, state, &mut layout))
            .expect("draw succeeds");

        let buffer = terminal.backend().buffer();
        let mut screen = String::new();

        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                screen.push_str(buffer.cell((x, y)).map_or(" ", |cell| cell.symbol()));
            }

            screen.push('\n');
        }

        screen
    }

    /// The sidebar row leads with the state glyph, the task id, and the tasks
    /// it waits on; `/tasks` stays the complete listing when the column elides.
    #[test]
    fn task_sidebar_shows_ids_and_prerequisites_before_title() {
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
            TaskView {
                id: "t7".to_owned(),
                title: "Land the whole integration branch without losing commits".to_owned(),
                state: TaskState::Pending,
                blocked: true,
                deps: vec!["t2".to_owned(), "t3".to_owned()],
            },
        ];

        let screen = screen(&mut state, 110, 20);
        let row = |id: &str| {
            screen
                .lines()
                .find(|line| line.contains(id))
                .unwrap_or_else(|| panic!("no task row for {id}: {screen}"))
        };

        let linked = row("t4");
        let link = linked
            .find("⊘ t4 ← t2,t3")
            .expect("the link is missing from the row");
        let title = linked.find("Run tests").expect("the title is missing");

        assert!(
            link < title,
            "the link does not precede the title: {linked}"
        );

        let plain = row("t1");

        assert!(plain.contains("● t1 Write parser"), "{plain}");
        assert!(
            !plain.contains('←'),
            "a task without prerequisites has no arrow: {plain}"
        );

        // The 30-column sidebar leaves 28 cells: the long title elides after
        // the link, so what the task waits on survives the narrow column.
        let long = row("t7");

        assert!(
            long.contains("⊘ t7 ← t2,t3"),
            "the elision lost the link: {long}"
        );
        assert!(long.contains('…'), "the title was not elided: {long}");

        let (commands, _received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/tasks");

        let Entry::Info(report) = state.transcript.entries.last().expect("report entry") else {
            panic!("not an info entry");
        };

        assert!(
            report.contains("t4 Run tests after t2, t3 [blocked]"),
            "/tasks lost the prerequisite list: {report}"
        );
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
