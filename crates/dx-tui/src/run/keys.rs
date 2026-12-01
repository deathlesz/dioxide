//! Composer and global key handling: the bindings that are not owned by a modal
//! surface, plus what `Enter` does with the composer's contents.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use tokio::sync::mpsc;

use crate::bridge::TuiCommand;
use crate::commands::COMMANDS;
use crate::question::PendingQuestion;
use crate::state::AppState;

use super::commands::run_command;
use super::modals::{
    handle_login_key, handle_palette_key, handle_picker_key, handle_plan_choice_key,
    handle_reasoning_picker_key, handle_session_picker_key, open_palette,
};

/// Apply one key press.
///
/// A modal surface that is up takes the key first; the bindings below it are
/// what the composer and the dashboard offer when nothing else is in front.
pub(super) fn handle_key(
    state: &mut AppState,
    key: KeyEvent,
    commands: &mpsc::UnboundedSender<TuiCommand>,
    question: &mut Option<PendingQuestion>,
) {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    if state.overlays.question.is_some() {
        crate::question::handle_key(state, key, question);

        return;
    }

    if state.overlays.plan_choice.is_some() {
        if handle_plan_choice_key(state, key, commands) {
            return;
        }
        // Unhandled keys dismiss the plan choice and keep their usual meaning.
        state.dismiss_plan_choice();
    }

    // A login prompt is raised by the driver while the dashboard is up, so it can
    // arrive over an open drawer: it takes the key, as it does over every other
    // panel.
    if state.login.modal.is_some() {
        handle_login_key(state, key, commands);

        return;
    }

    // The drawer takes the keyboard only while it is on screen. A drawer the
    // layout clipped away on a short terminal leaves the keys to the dashboard,
    // so `Tab` still reaches the mode switch the user can see it act on.
    if state.board.shown() {
        crate::board::Board::key(state, key.code, commands);
        return;
    }

    if state.activity.open {
        crate::activity::Activity::key(state, key.code, commands);
        return;
    }

    if state.help {
        handle_palette_key(state, key, commands);
        return;
    }

    if state.catalog.picker.is_some() {
        handle_picker_key(state, key, commands);

        return;
    }

    if state.sessions.picker.is_some() {
        handle_session_picker_key(state, key, commands);

        return;
    }

    if let Some(selected) = state.reasoning.picker {
        handle_reasoning_picker_key(state, selected, key, commands);

        return;
    }

    // Close the side answer before forwarding Escape to the running turn.
    if key.code == KeyCode::Esc
        && let Some(panel) = &state.btw.panel
    {
        let _ = commands.send(TuiCommand::BtwCancel(panel.id));
        state.close_btw();
        state.set_status("side answer closed".to_owned());
        return;
    }

    // Alt-Up must win over the completion popup and the editor's line motion.
    if key.code == KeyCode::Up && alt {
        let _ = commands.send(TuiCommand::Dequeue);

        return;
    }

    // ↑/↓ recall prompts on a one-line composer. An active recall keeps
    // cycling even once a restored multi-line prompt made the composer
    // multi-line, because otherwise one press would end the walk.
    if matches!(key.code, KeyCode::Up | KeyCode::Down)
        && (state.history.index.is_some() || !state.input().contains('\n'))
        && !state.completion_visible()
    {
        let moved = if key.code == KeyCode::Up {
            state.history_previous().map(Some)
        } else {
            state.history_next()
        };

        match moved {
            Some(Some((index, total))) => state.set_status(format!("history {index}/{total}")),
            Some(None) => state.set_status("history end".to_owned()),
            // Nothing recalled: a short ring, or nothing recorded yet. This is
            // the only case that falls through to the editor.
            None => {}
        }

        if moved.is_some() {
            return;
        }
    }

    // ↓ that recall did not take opens the drawer for the state on screen: the
    // swarm board while one is active, otherwise the small activity menu. A
    // multi-line draft keeps the press, like the recall block above, so the only
    // way down a line is not ctrl-n; with nothing to show, the editor keeps it
    // too.
    if key.code == KeyCode::Down
        && !state.input().contains('\n')
        && !state.completion_visible()
        && let Some(view) = state.down_view()
    {
        super::commands::open_down_view(state, commands, view);

        return;
    }

    if state.completion_visible() {
        match key.code {
            KeyCode::Up => {
                state.move_completion(false);

                return;
            }
            KeyCode::Down => {
                state.move_completion(true);

                return;
            }
            KeyCode::Tab => {
                state.complete_selected();

                return;
            }
            KeyCode::Esc => {
                state.dismiss_completions();
                state.set_status("completion dismissed".to_owned());

                return;
            }
            KeyCode::Enter => {
                let exact = COMMANDS.iter().any(|spec| spec.name == state.input());

                if !exact && let Some(completion) = state.selected_completion() {
                    if completion.is_mention() {
                        // A partial path is accepted into the composer; an
                        // exact one falls through and submits the prompt.
                        if completion.completed_input() != state.input() {
                            state.complete_selected();

                            return;
                        }
                    } else {
                        let text = completion.completed_input();

                        state.clear_input();
                        run_command(state, commands, text.trim_end());

                        return;
                    }
                }
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Char('o') if control => {
            state.toggle_expanded();
            state.set_status(if state.active_transcript().expanded {
                "tool output expanded".to_owned()
            } else {
                "tool output collapsed".to_owned()
            });
        }
        KeyCode::Char('r') if control => {
            state.toggle_reasoning();
            state.set_status(if state.reasoning.show_reasoning {
                "reasoning shown".to_owned()
            } else {
                "reasoning hidden".to_owned()
            });
        }
        KeyCode::Char('e') if alt => {
            state.reasoning.picker = Some(state.reasoning_index());
            state.set_status("reasoning level".to_owned());
        }
        KeyCode::Char('c') if control => {
            if state.busy {
                // Ctrl-C is the one interrupt that also stops the members: Esc
                // stops the coordinator's own turn and leaves them running.
                let _ = commands.send(TuiCommand::CancelAll);
                // "cancelling" is a request; `turn finished (cancelled)` from the
                // driver is what confirms it actually stopped.
                state.set_status("cancelling…".to_owned());
            } else {
                state.should_quit = true;
            }
        }
        KeyCode::Char('d') if control => {
            if state.input().is_empty() {
                state.should_quit = true;
            } else {
                state.edit_input(crate::edit::Edit::Delete);
            }
        }
        KeyCode::Char('v') if control => {
            let _ = commands.send(TuiCommand::PasteClipboard);
        }
        KeyCode::Char('q') if control && !state.input().trim().is_empty() => {
            let text = state.input.take();
            state.dismiss_plan_choice();
            state.refresh_completions();

            // A follow-up addressed to a member is that member's message, not a
            // prompt for the session's own agent, exactly as a submitted one is.
            if !deliver_member_message(state, commands, text.trim()) {
                let _ = commands.send(TuiCommand::Queue(text));
            }
        }
        KeyCode::Tab => {
            let next = match state.header.mode {
                dx_core::policy::Mode::Coding => dx_core::policy::Mode::Plan,
                dx_core::policy::Mode::Plan => dx_core::policy::Mode::Coding,
            };

            // A live swarm locks the mode in the driver. Saying so here keeps
            // the request from stopping the coordinator's running turn for a
            // switch that would be refused.
            if let Some(message) = state.swarm_mode_lock() {
                state.set_status(message);
            } else {
                let _ = commands.send(TuiCommand::SetMode(next));
                state.set_status(format!("{} mode requested", next.label()));
            }
        }
        KeyCode::Char('?') if !control && !alt => {
            if state.input().is_empty() {
                open_palette(state);
            } else {
                state.edit_input(crate::edit::Edit::Insert('?'));
            }
        }
        KeyCode::Esc => {
            if state.member.is_some() && (state.input().is_empty() || state.member_prefill_only()) {
                state.close_member();
            } else if state.active_transcript().selection.is_some() {
                state.active_transcript_mut().selection = None;
                state.set_status("selection cleared".to_owned());
            } else if state.busy {
                // Esc interrupts the coordinator's own turn only: the members
                // keep working, and Ctrl-C is how they are stopped with it.
                let _ = commands.send(TuiCommand::Cancel);
                state.set_status("cancelling…".to_owned());
            } else if !state.input().is_empty() {
                state.clear_input();
            }
        }
        KeyCode::Enter => {
            enter(state, commands);
        }
        // Paging pages whichever transcript is on screen; the session's own
        // keeps its position while a member is shown.
        KeyCode::PageUp => state.scroll_up(state.page_step()),
        KeyCode::PageDown => state.scroll_down(state.page_step()),
        _ => {
            if let Some(edit) = crate::edit::binding(&key) {
                state.edit_input(edit);
            }
        }
    }
}

/// Deliver a prompt that addresses a member, and answer whatever it asked.
///
/// Returns `true` when the text was handled — it was a member message, or a name
/// that addresses nobody — so it must not become a root prompt. A prompt that
/// begins with a member's address is a message to that member, not a turn for
/// the session's own agent, and a name that addresses nobody is refused instead
/// of sent: the user was writing to someone.
fn deliver_member_message(
    state: &mut AppState,
    commands: &mpsc::UnboundedSender<TuiCommand>,
    text: &str,
) -> bool {
    let swarm_live = state.swarm.as_ref().is_some_and(|swarm| swarm.is_active());

    match crate::state::route_prompt(text, &state.agents.views, swarm_live) {
        crate::state::PromptRoute::Prompt => false,
        crate::state::PromptRoute::Member {
            target,
            text: message,
        } => {
            state.clear_input();
            let _ = commands.send(TuiCommand::MessageMember {
                target: target.clone(),
                text: message,
            });
            state.set_status(format!("sending to @{target}…"));

            true
        }
        crate::state::PromptRoute::Unknown { token } => {
            state.set_status(format!(
                "no agent named @{token}; nothing was sent. Use /agents to see who exists"
            ));

            true
        }
        crate::state::PromptRoute::Empty { target } => {
            state.set_status(format!("nothing to send to @{target}"));

            true
        }
    }
}

fn enter(state: &mut AppState, commands: &mpsc::UnboundedSender<TuiCommand>) {
    let text = state.input().trim().to_owned();

    if text.is_empty() {
        state.clear_input();

        return;
    }

    if text.starts_with('/') {
        state.clear_input();
        run_command(state, commands, &text);

        return;
    }

    if deliver_member_message(state, commands, &text) {
        return;
    }

    // A session can start without a model (so `/model` and `/login` are
    // reachable), but a prompt must never be sent before one is selected.
    if state.header.model.trim().is_empty() {
        state.set_status("no model selected — use /model or /model <id>".to_owned());

        return;
    }

    if state.busy {
        // The steer is only a transcript line once the agent delivers it, so
        // the composer text moves to the pending list instead of the log.
        state.clear_input();
        state.dismiss_plan_choice();
        state.remember_steering(text.clone());
        state.record_prompt(&text);
        let _ = commands.send(TuiCommand::Steer(text));
        state.set_status("steering after the current step".to_owned());

        return;
    }

    if let Some(prompt) = state.submit() {
        state.record_prompt(&prompt);
        let _ = commands.send(TuiCommand::Submit(prompt));
    }
}

#[cfg(test)]
mod tests {
    use dx_core::event::AgentEvent;
    use dx_core::policy::Mode;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tokio::sync::mpsc;

    use super::handle_key;
    use crate::board::Pane;
    use crate::bridge::{TuiCommand, UiControl};
    use crate::run::commands::run_command;
    use crate::run::test_support::{
        draw, live_swarm, load_skills, press, press_with, row, skill, state, type_text,
    };
    use crate::state::{AppState, Entry};

    #[test]
    fn escape_closes_the_side_panel_before_cancelling_the_turn() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        state.busy = true;
        let id = state.open_btw("is the sandbox still on?");
        type_text(&mut state, &commands, "half typed");

        press(&mut state, &commands, KeyCode::Esc);

        assert!(state.btw.panel.is_none(), "the panel stayed open");
        assert_eq!(state.input(), "half typed");
        assert!(state.busy, "the turn was cancelled");
        assert!(
            matches!(received.try_recv(), Ok(TuiCommand::BtwCancel(cancelled)) if cancelled == id)
        );
        assert!(
            received.try_recv().is_err(),
            "the turn was cancelled as well"
        );
    }

    #[test]
    fn a_side_update_reaches_the_panel_from_the_run_loop() {
        let mut state = state();

        let id = state.open_btw("is the sandbox still on?");
        state.apply_btw(crate::bridge::BtwUpdate::Delta {
            id,
            answer: "No — coding mode is unsandboxed.".to_owned(),
        });

        assert_eq!(
            state.btw.panel.as_ref().map(|panel| panel.answer.as_str()),
            Some("No — coding mode is unsandboxed.")
        );
    }

    /// A live swarm locks the mode in the driver, and a request for a switch
    /// stops the coordinator's running turn before that refusal arrives. The
    /// interface keeps the turn and says why nothing changed.
    #[test]
    fn tab_does_not_ask_for_a_mode_change_while_a_swarm_is_active() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        live_swarm(&mut state);
        press(&mut state, &commands, KeyCode::Tab);

        assert!(
            received.try_recv().is_err(),
            "a mode change was requested while the mode was locked"
        );
        assert!(state.status.contains("mode is locked"), "{}", state.status);
    }

    #[test]
    fn arrows_recall_history_on_a_single_line_composer() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        state.record_prompt("earlier prompt");
        state.record_prompt("last prompt");

        press(&mut state, &commands, KeyCode::Up);

        assert_eq!(state.input(), "last prompt");
        assert!(state.status.contains("history"), "{}", state.status);

        press(&mut state, &commands, KeyCode::Up);

        assert_eq!(state.input(), "earlier prompt");

        press(&mut state, &commands, KeyCode::Down);

        assert_eq!(state.input(), "last prompt");
    }

    #[test]
    fn arrows_move_the_caret_on_a_multi_line_composer() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        state.record_prompt("a prompt");
        state.input.set_text("first line\nsecond line");

        press(&mut state, &commands, KeyCode::Up);

        // A multi-line draft with no recall active keeps the editor's own motion.
        assert_eq!(state.input(), "first line\nsecond line");
        assert!(state.history.index.is_none());
    }

    #[test]
    fn arrows_stay_with_the_completion_popup() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        state.record_prompt("a prompt");
        type_text(&mut state, &commands, "/re");

        assert!(state.completion_visible());

        // The leading slash list starts at the top, so Down is what can move.
        press(&mut state, &commands, KeyCode::Down);

        assert_eq!(state.input(), "/re", "the popup lost the arrow");
        assert!(state.history.index.is_none());
        assert_eq!(
            state
                .selected_completion()
                .and_then(|row| row.spec())
                .map(|spec| spec.name),
            Some("/resume"),
            "the popup selection did not move"
        );
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Drawer {
        None,
        Activity,
        Board,
    }

    /// Which drawer a `↓` press opened, if any.
    fn drawer(state: &AppState) -> Drawer {
        if state.board.open {
            return Drawer::Board;
        }

        if state.activity.open {
            return Drawer::Activity;
        }

        Drawer::None
    }

    fn sleeping_agent(state: &mut AppState) {
        state.agents.views.push(crate::bridge::AgentView {
            id: "a1".to_owned(),
            name: Some("worker".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            turns: 1,
            queued: false,
            status: dx_core::subagent::ChildStatus::Sleeping,
            elapsed_ms: 1_000,
            steps: 1,
            swarm: false,
            worktree: None,
            branch: None,
            report: None,
        });
    }

    /// A second member that is working: its row is chrome under the transcript,
    /// which is what a short terminal runs out of room for first.
    fn working_agent(state: &mut AppState, id: &str) {
        state.agents.views.push(crate::bridge::AgentView {
            id: id.to_owned(),
            name: Some(id.to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            turns: 1,
            queued: false,
            status: dx_core::subagent::ChildStatus::Working,
            elapsed_ms: 1_000,
            steps: 1,
            swarm: true,
            worktree: None,
            branch: None,
            report: None,
        });
    }

    fn swarm(state: &mut AppState, phase: dx_core::swarm::SwarmPhase) {
        state.apply_event(AgentEvent::SwarmStarted {
            name: "audit".to_owned(),
            budget_usd: "5".to_owned(),
        });

        if phase != dx_core::swarm::SwarmPhase::Live {
            state.apply_event(AgentEvent::SwarmDone {
                name: "audit".to_owned(),
            });
        }

        if phase == dx_core::swarm::SwarmPhase::Finished {
            state.apply_event(AgentEvent::SwarmFinished {
                name: "audit".to_owned(),
                spent_usd: "1".to_owned(),
                integration_branch: None,
            });
        }
    }

    #[test]
    fn the_down_press_opens_the_drawer_for_the_state_on_screen() {
        for (label, agents, phase, expected) in [
            ("nothing to show", false, None, Drawer::None),
            ("an agent and no swarm", true, None, Drawer::Activity),
            (
                "a live swarm",
                true,
                Some(dx_core::swarm::SwarmPhase::Live),
                Drawer::Board,
            ),
            (
                "a done swarm",
                true,
                Some(dx_core::swarm::SwarmPhase::Done),
                Drawer::Board,
            ),
            (
                "a finished swarm",
                true,
                Some(dx_core::swarm::SwarmPhase::Finished),
                Drawer::Activity,
            ),
        ] {
            let mut state = state();
            let (commands, _received) = mpsc::unbounded_channel();

            if agents {
                sleeping_agent(&mut state);
            }

            if let Some(phase) = phase {
                swarm(&mut state, phase);
            }

            press(&mut state, &commands, KeyCode::Down);

            assert_eq!(drawer(&state), expected, "{label}");
        }
    }

    #[test]
    fn a_down_press_moves_the_caret_on_a_multi_line_composer() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        // An agent is present, so the drawer would be reachable if ↓ claimed the
        // press: a multi-line draft keeps it, like the recall block above.
        sleeping_agent(&mut state);
        state.input.set_text("line one\nline two");

        // The caret starts at the end of the draft; one line up puts it where a
        // second line down is a real move.
        press(&mut state, &commands, KeyCode::Up);
        let before = state.input_editor().cursor();

        press(&mut state, &commands, KeyCode::Down);

        assert_eq!(drawer(&state), Drawer::None, "a drawer took the caret move");
        assert_eq!(state.input(), "line one\nline two");
        assert!(
            state.input_editor().cursor() > before,
            "the caret stayed at {before}"
        );
    }

    #[test]
    fn page_keys_scroll_the_member_view_and_leave_the_session_transcript_alone() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        for line in ["one", "two", "three", "four"] {
            state.push_info(line.to_owned());
        }

        sleeping_agent(&mut state);
        state.show_member("a1", &commands);
        state.transcript.max_scroll = 4;
        state.transcript.scroll = 1;
        state.transcript.detached_at_tail = false;

        let member = state.member.as_mut().expect("a member view");

        member.transcript.height = 2;
        member.transcript.max_scroll = 6;

        press(&mut state, &commands, KeyCode::PageUp);
        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .transcript
                .scroll,
            2,
            "PageUp paged the member's own transcript"
        );
        assert_eq!(state.transcript.scroll, 1, "PageUp scrolled the root");

        assert!(state.detached(), "the member view is scrolled up");

        press(&mut state, &commands, KeyCode::PageDown);
        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .transcript
                .scroll,
            0,
            "PageDown paged the member's own transcript"
        );
        assert_eq!(state.transcript.scroll, 1, "PageDown scrolled the root");
    }

    #[test]
    fn recall_and_the_completion_popup_keep_the_down_press() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();
        sleeping_agent(&mut state);

        state.record_prompt("the first prompt");
        state.record_prompt("the second prompt");

        // ↓ that walks the ring back is a recall, not a drawer.
        press(&mut state, &commands, KeyCode::Up);
        press(&mut state, &commands, KeyCode::Up);
        press(&mut state, &commands, KeyCode::Down);

        assert_eq!(state.input(), "the second prompt");
        assert_eq!(drawer(&state), Drawer::None, "recall opened a drawer");

        state.clear_input();
        type_text(&mut state, &commands, "/re");
        press(&mut state, &commands, KeyCode::Down);

        assert_eq!(
            drawer(&state),
            Drawer::None,
            "the completion popup opened a drawer"
        );
    }

    #[test]
    fn escape_leaves_a_member_view_once_the_composer_is_back_to_the_prefill() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        sleeping_agent(&mut state);
        state.show_member("a1", &commands);
        assert!(state.member.is_some());

        type_text(&mut state, &commands, "a draft");
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.member.is_some(), "a draft was thrown away");
        assert_eq!(state.input(), "");

        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.member.is_none(), "the composer prefill stayed open");
    }

    #[test]
    fn submitted_and_steered_prompts_join_the_ring() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        type_text(&mut state, &commands, "idle prompt");
        press(&mut state, &commands, KeyCode::Enter);

        assert_eq!(state.history.live, vec!["idle prompt".to_owned()]);

        state.busy = true;
        type_text(&mut state, &commands, "steered prompt");
        press(&mut state, &commands, KeyCode::Enter);

        assert_eq!(
            state.history.live,
            vec!["steered prompt".to_owned(), "idle prompt".to_owned()]
        );
    }

    #[test]
    fn tab_switches_the_board_pane_and_never_the_mode() {
        let (commands, mut received) = mpsc::unbounded_channel();

        for member_view in [false, true] {
            let mut state = state();

            sleeping_agent(&mut state);
            swarm(&mut state, dx_core::swarm::SwarmPhase::Live);

            if member_view {
                state.show_member("a1", &commands);
                let _ = received.try_recv();
            }

            crate::board::open_board(&mut state);
            // The frame draws the drawer and publishes where it landed; the keys
            // read that, so the test never hands the drawer a rect itself.
            draw(&mut state, 110, 30);
            assert!(state.board.shown(), "member={member_view}: no drawer");

            press(&mut state, &commands, KeyCode::Tab);
            assert_eq!(state.board.pane, Pane::Roster, "member={member_view}");

            press(&mut state, &commands, KeyCode::BackTab);
            assert_eq!(state.board.pane, Pane::Feed, "member={member_view}");

            assert_eq!(state.header.mode, Mode::Coding, "member={member_view}");
            assert!(
                received.try_recv().is_err(),
                "member={member_view}: tab reached the dashboard"
            );
        }
    }

    #[test]
    fn a_drawer_the_layout_clipped_away_leaves_tab_to_the_mode() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        sleeping_agent(&mut state);
        swarm(&mut state, dx_core::swarm::SwarmPhase::Live);
        crate::board::open_board(&mut state);
        // A short terminal gives the drawer no rows, so the user cannot see it:
        // the swarm row, two working members, and the composer take them all.
        working_agent(&mut state, "a2");
        working_agent(&mut state, "a3");
        draw(&mut state, 100, 11);
        assert!(
            state.board.area.is_some_and(|area| area.is_empty()),
            "the frame claimed rows for a clipped drawer: {:?}",
            state.board.area
        );
        assert!(!state.board.shown());

        press(&mut state, &commands, KeyCode::Tab);

        // Tab reached the mode toggle, which a live swarm locks: it answers with
        // the lock instead of asking the driver, and the drawer pane never moved.
        assert!(
            state.status.contains("mode is locked"),
            "the invisible drawer swallowed tab: {}",
            state.status
        );
        assert!(received.try_recv().is_err());
        assert_eq!(state.board.pane, Pane::Feed);
    }

    #[test]
    fn a_login_prompt_over_the_drawer_takes_the_keys() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        sleeping_agent(&mut state);
        swarm(&mut state, dx_core::swarm::SwarmPhase::Live);
        crate::board::open_board(&mut state);
        draw(&mut state, 110, 30);
        state.login.modal = Some(crate::state::LoginModal {
            buffer: dx_core::Secret::new(String::new()),
            authorization_url: None,
            api_key_provider: None,
        });

        type_text(&mut state, &commands, "sk-or-1");

        assert_eq!(
            state
                .login
                .modal
                .as_ref()
                .map(|modal| modal.buffer.expose().to_owned()),
            Some("sk-or-1".to_owned()),
            "the drawer kept the prompt's keys"
        );
        assert_eq!(state.board.pane, Pane::Feed);
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn tab_requests_the_opposite_mode() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        press(&mut state, &commands, KeyCode::Tab);

        assert_eq!(state.header.mode, Mode::Coding);
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SetMode(Mode::Plan))
        ));

        state.apply_event(UiControl::ModeChanged {
            mode: Mode::Plan,
            previous: None,
        });

        press(&mut state, &commands, KeyCode::Tab);

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SetMode(Mode::Coding))
        ));
    }

    #[test]
    fn ctrl_o_and_ctrl_r_toggle_display_only_layout() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();
        let mut question = None;

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL),
            &commands,
            &mut question,
        );
        assert!(state.transcript.expanded);

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
            &commands,
            &mut question,
        );
        assert!(state.reasoning.show_reasoning);
    }

    #[test]
    fn ctrl_o_expands_the_member_view_and_leaves_the_session_transcript_alone() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        sleeping_agent(&mut state);
        state.show_member("a1", &commands);

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        );

        assert!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .transcript
                .expanded,
            "ctrl+o did not expand the member's tool output"
        );
        assert!(
            !state.transcript.expanded,
            "ctrl+o expanded the session transcript behind the member"
        );
    }

    #[test]
    fn emacs_bindings_edit_every_text_field() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        state.set_input("alpha beta");
        state.input.set_cursor(5);

        // Ctrl-K kills to the end of the line, Ctrl-Y yanks it back.
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('k'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(state.input(), "alpha");
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('y'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(state.input(), "alpha beta");

        // Ctrl-W kills the word before the cursor.
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('w'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(state.input(), "alpha ");

        // Alt-B moves by a word and never inserts `b`.
        press_with(&mut state, &commands, KeyCode::Char('b'), KeyModifiers::ALT);
        assert_eq!(state.input(), "alpha ");
        assert_eq!(state.input_editor().cursor(), 0);

        press_with(&mut state, &commands, KeyCode::End, KeyModifiers::NONE);
        assert_eq!(state.input_editor().cursor(), 6);

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('h'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(state.input(), "alpha");

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(state.input(), "alpha");
        assert!(!state.should_quit, "ctrl-d deletes before it quits");

        state.clear_input();
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('d'),
            KeyModifiers::CONTROL,
        );
        assert!(state.should_quit, "ctrl-d on an empty composer quits");

        // The same bindings edit the model and session picker filters.
        state.should_quit = false;
        state.catalog.models = vec![row("vendor/large")];
        run_command(&mut state, &commands, "/model");
        type_text(&mut state, &commands, "lrg");

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('a'),
            KeyModifiers::CONTROL,
        );
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('k'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(
            state.picker_filter(),
            "",
            "ctrl-k kills from the line start"
        );

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('y'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(state.picker_filter(), "lrg", "ctrl-y restores the kill");

        state.close_picker();

        state.open_session_picker();
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('a'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(state.session_picker_filter(), "");
    }

    #[test]
    fn slash_completions_persist_until_tab_completes_or_esc_dismisses() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        press(&mut state, &commands, KeyCode::Char('/'));

        assert!(state.completion_visible());
        assert!(!state.completions.items.is_empty());

        press(&mut state, &commands, KeyCode::Char('p'));
        assert!(state.completion_visible());
        assert_eq!(
            state
                .selected_completion()
                .map(|completion| completion.spec().expect("command").name),
            Some("/plan")
        );

        state.set_input("/rea".to_owned());
        state.refresh_completions();
        press(&mut state, &commands, KeyCode::Tab);

        assert_eq!(state.input(), "/reasoning ");
        assert!(
            state.completion_visible(),
            "levels are offered after the space"
        );
        assert_eq!(state.completions.items.len(), state.reasoning.levels.len());

        press(&mut state, &commands, KeyCode::Esc);

        assert!(!state.completion_visible());

        state.set_input("/pl".to_owned());
        state.refresh_completions();
        press(&mut state, &commands, KeyCode::Esc);

        assert!(!state.completion_visible());
        assert_eq!(state.input(), "/pl");

        press(&mut state, &commands, KeyCode::Char('a'));

        assert!(state.completion_visible());
        assert_eq!(
            state
                .selected_completion()
                .map(|completion| completion.spec().expect("command").name),
            Some("/plan")
        );
    }

    #[test]
    fn enter_accepts_a_partial_command_and_submits_an_exact_one() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        for character in "/pla".chars() {
            press(&mut state, &commands, KeyCode::Char(character));
        }

        press(&mut state, &commands, KeyCode::Enter);

        assert!(state.input().is_empty());
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SetMode(Mode::Plan))
        ));

        for character in "/help".chars() {
            press(&mut state, &commands, KeyCode::Char(character));
        }

        assert!(state.completion_visible());

        press(&mut state, &commands, KeyCode::Enter);

        assert!(state.help);
    }

    #[test]
    fn enter_without_a_model_keeps_the_composer_and_sends_nothing() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        state.header.model.clear();
        state.set_input("hello".to_owned());
        state.refresh_completions();

        press(&mut state, &commands, KeyCode::Enter);

        assert_eq!(state.input(), "hello");
        assert!(received.try_recv().is_err());
        assert_eq!(
            state.status,
            "no model selected — use /model or /model <id>"
        );
    }

    #[test]
    fn commands_still_run_without_a_model() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        state.header.model.clear();
        state.set_input("/help".to_owned());
        state.refresh_completions();

        press(&mut state, &commands, KeyCode::Enter);

        assert!(state.help);
    }

    #[test]
    fn enter_with_arguments_submits_literally() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        state.set_input("/model vendor/other".to_owned());
        state.refresh_completions();

        press(&mut state, &commands, KeyCode::Enter);

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SelectModel(model)) if model.id == "vendor/other"
        ));
    }

    #[test]
    fn down_moves_the_completion_selection() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        press(&mut state, &commands, KeyCode::Char('/'));

        let first = state
            .selected_completion()
            .map(|completion| completion.spec().expect("command").name);

        press(&mut state, &commands, KeyCode::Down);

        assert_ne!(
            state
                .selected_completion()
                .map(|completion| completion.spec().expect("command").name),
            first
        );
    }

    #[test]
    fn alt_up_restores_pending_text_and_outranks_the_completion_popup() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();
        let mut question = None;

        state.set_input("draft".to_owned());

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
            &commands,
            &mut question,
        );

        assert_eq!(state.input(), "draft");
        assert!(matches!(received.try_recv(), Ok(TuiCommand::Dequeue)));

        state.remember_steering("steer".to_owned());
        state.queue.items = vec!["first".to_owned(), "second".to_owned()];
        state.queue.paused = true;
        state.set_input("draft".to_owned());

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
            &commands,
            &mut question,
        );

        assert_eq!(state.input(), "draft");
        assert_eq!(state.pending_steering(), ["steer"]);
        assert_eq!(state.queue.items, ["first", "second"]);
        assert!(state.queue.paused);
        assert!(matches!(received.try_recv(), Ok(TuiCommand::Dequeue)));

        // Alt-Up is handled before the completion popup's own Up binding.
        state.set_input("/re".to_owned());
        state.refresh_completions();
        state.queue.items = vec!["queued".to_owned()];

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Up, KeyModifiers::ALT),
            &commands,
            &mut question,
        );

        assert_eq!(state.input(), "/re");
        assert!(matches!(received.try_recv(), Ok(TuiCommand::Dequeue)));
    }

    #[test]
    fn at_completion_inserts_a_project_path_without_losing_the_prompt() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        state.discovery.files = vec!["src/main.rs".to_owned()];

        for character in "explain @src/ma".chars() {
            press(&mut state, &commands, KeyCode::Char(character));
        }

        assert!(state.completion_visible());
        assert_eq!(
            state.selected_completion().map(|row| row.label()),
            Some("src/main.rs".to_owned())
        );

        press(&mut state, &commands, KeyCode::Tab);

        assert_eq!(state.input(), "explain @src/main.rs");
        assert!(state.transcript.entries.is_empty());
    }

    #[test]
    fn enter_accepts_a_partial_mention_and_submits_an_exact_one() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        state.discovery.files = vec!["src/main.rs".to_owned()];

        for character in "read @src/ma".chars() {
            press(&mut state, &commands, KeyCode::Char(character));
        }

        press(&mut state, &commands, KeyCode::Enter);

        assert_eq!(state.input(), "read @src/main.rs");
        assert!(state.transcript.entries.is_empty());
        assert!(received.try_recv().is_err());

        press(&mut state, &commands, KeyCode::Enter);

        assert_eq!(state.input(), "");
        assert!(
            state.transcript.entries.is_empty(),
            "the driver echoes the prompt after journaling it"
        );
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Submit(prompt)) if prompt == "read @src/main.rs"
        ));

        state.apply_event(AgentEvent::UserMessage {
            text: "read @src/main.rs".to_owned(),
            source: dx_core::event::UserMessageSource::Submitted,
            images: Vec::new(),
        });

        assert_eq!(
            state.transcript.entries,
            vec![Entry::User(
                "read @src/main.rs".to_owned(),
                dx_core::policy::Mode::Coding
            )]
        );
    }

    #[test]
    fn tab_completes_a_skill_argument_from_the_catalog() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        load_skills(
            &mut state,
            vec![
                skill("review", "Review a change.", None),
                skill("release", "Prepare a release.", None),
            ],
        );
        type_text(&mut state, &commands, "/skill rev");

        assert!(state.completion_visible());

        press(&mut state, &commands, KeyCode::Tab);

        assert_eq!(state.input(), "/skill review");
    }

    #[test]
    fn process_command_completions_offer_the_three_actions() {
        let mut state = state();
        let (commands, _received) = mpsc::unbounded_channel();

        type_text(&mut state, &commands, "/process ");

        let labels = state
            .completions
            .items
            .iter()
            .map(crate::commands::Completion::label)
            .collect::<Vec<_>>();

        assert_eq!(
            labels,
            vec!["/process list", "/process view", "/process stop"]
        );
    }

    #[test]
    fn escape_interrupts_the_turn_and_ctrl_c_stops_the_members_with_it() {
        // (key, modifiers, the command the driver receives, what it means)
        let cases = [
            (KeyCode::Esc, KeyModifiers::NONE, TuiCommand::Cancel, "esc"),
            (
                KeyCode::Char('c'),
                KeyModifiers::CONTROL,
                TuiCommand::CancelAll,
                "ctrl-c",
            ),
        ];

        for (code, modifiers, expected, named) in cases {
            let mut state = state();
            let (commands, mut received) = mpsc::unbounded_channel();

            state.busy = true;
            press_with(&mut state, &commands, code, modifiers);

            assert_eq!(received.try_recv(), Ok(expected), "{named} while busy");
            assert!(state.busy, "{named} only asks; the driver confirms it");
        }

        // An idle ctrl-c still quits instead of sending anything.
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        );

        assert!(state.should_quit);
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn ctrl_q_still_queues_a_follow_up() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();
        let mut question = None;

        state.set_input("next".to_owned());

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &commands,
            &mut question,
        );

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Queue(text)) if text == "next"
        ));
    }

    /// `@name text` is a message to that member: the session's own agent never
    /// sees it, so nothing is submitted for a model turn.
    #[test]
    fn a_submitted_address_is_a_message_to_that_member_not_a_prompt() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        sleeping_agent(&mut state);
        type_text(&mut state, &commands, "@worker check the loader");
        press(&mut state, &commands, KeyCode::Enter);

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::MessageMember { target, text })
                if target == "worker" && text == "check the loader"
        ));
        assert_eq!(state.input(), "");
        assert!(
            state.transcript.entries.is_empty(),
            "the driver draws the card for a message it delivered"
        );
    }

    /// A name that addresses nobody is refused: it must not become a prompt for
    /// the session's agent, because the user was writing to someone else.
    #[test]
    fn an_unknown_address_is_refused_and_never_reaches_the_model() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        sleeping_agent(&mut state);
        type_text(&mut state, &commands, "@nobody check the loader");
        press(&mut state, &commands, KeyCode::Enter);

        assert!(received.try_recv().is_err(), "something was sent");
        assert!(
            state.status.contains("no agent named @nobody"),
            "{}",
            state.status
        );
        assert_eq!(
            state.input(),
            "@nobody check the loader",
            "the draft is kept so it can be corrected"
        );
    }

    #[test]
    fn an_address_with_no_text_sends_nothing() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        sleeping_agent(&mut state);
        type_text(&mut state, &commands, "@worker");
        press(&mut state, &commands, KeyCode::Enter);

        assert!(received.try_recv().is_err(), "something was sent");
        assert!(state.status.contains("nothing to send"), "{}", state.status);
    }

    /// A file mention keeps its meaning: `@src/main.rs` is a path, not a member.
    #[test]
    fn a_prompt_that_mentions_a_file_is_still_a_prompt() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        sleeping_agent(&mut state);
        type_text(&mut state, &commands, "@src/main.rs explain this");
        press(&mut state, &commands, KeyCode::Enter);

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Submit(prompt)) if prompt == "@src/main.rs explain this"
        ));
    }

    /// `/swarm` opens the board and the status report from state the TUI holds,
    /// and sends only the commands that change the swarm.
    #[test]
    fn the_swarm_command_draws_the_board_and_reports_the_status_locally() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        sleeping_agent(&mut state);
        // The status report lists the swarm's own members, which the roster flag
        // marks at spawn.
        state.agents.views.last_mut().expect("the member").swarm = true;
        swarm(&mut state, dx_core::swarm::SwarmPhase::Live);

        run_command(&mut state, &commands, "/swarm board");

        assert!(state.board.open, "the board did not open");
        assert!(
            !matches!(received.try_recv(), Ok(TuiCommand::Swarm(_))),
            "the board is drawn from the TUI's own state"
        );

        run_command(&mut state, &commands, "/swarm status");

        let report = state
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Info(text) => Some(text.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");

        assert!(report.contains("swarm audit · live"), "{report}");
        assert!(report.contains("@worker sleeping"), "{report}");
        assert!(report.contains("integration branch: none yet"), "{report}");
    }

    #[test]
    fn the_swarm_command_answers_a_malformed_command_with_its_usage() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        for text in [
            "/swarm",
            "/swarm start",
            "/swarm budget",
            "/swarm board now",
            "/swarm --budget free audit it",
        ] {
            run_command(&mut state, &commands, text);

            assert!(state.status.contains("/swarm"), "{text}: {}", state.status);
            assert!(received.try_recv().is_err(), "{text} sent a command");
        }
    }

    #[test]
    fn a_swarm_start_is_refused_while_one_is_live_and_while_a_turn_runs() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        swarm(&mut state, dx_core::swarm::SwarmPhase::Live);
        run_command(&mut state, &commands, "/swarm start audit the parser");

        assert!(received.try_recv().is_err(), "a second swarm was started");
        assert!(state.status.contains("is active"), "{}", state.status);

        // A finished swarm leaves the session free again, but a running turn does
        // not: starting a swarm submits a turn of its own.
        swarm(&mut state, dx_core::swarm::SwarmPhase::Finished);
        state.busy = true;
        run_command(&mut state, &commands, "/swarm start audit the parser");

        assert!(received.try_recv().is_err(), "a swarm started mid-turn");

        state.busy = false;
        run_command(&mut state, &commands, "/swarm audit the parser");

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Swarm(crate::bridge::SwarmCommand::Start {
                task,
                budget_usd: None,
            })) if task == "audit the parser"
        ));

        // A budget the user names travels with the task, and a malformed one is
        // answered here instead of opening a swarm with an invented budget.
        run_command(&mut state, &commands, "/swarm --budget 2.50 audit it");

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Swarm(crate::bridge::SwarmCommand::Start {
                task,
                budget_usd: Some(usd),
            })) if task == "audit it" && usd == "2.5"
        ));

        run_command(&mut state, &commands, "/swarm --budget free audit it");

        assert!(received.try_recv().is_err(), "a bad budget was sent");
        assert!(
            state.status.contains("not a dollar amount"),
            "{}",
            state.status
        );
    }

    /// Ctrl+Q queues a follow-up, but a follow-up addressed to a member is that
    /// member's message: the "never leak to the model" rule holds for both
    /// submit paths.
    #[test]
    fn a_queued_address_is_a_message_to_the_member_not_a_root_prompt() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();
        let mut question = None;

        sleeping_agent(&mut state);
        state.set_input("@worker check the loader".to_owned());

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &commands,
            &mut question,
        );

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::MessageMember { target, text })
                if target == "worker" && text == "check the loader"
        ));
        assert_eq!(state.input(), "");

        // An ordinary follow-up still queues, and a name that addresses nobody is
        // refused rather than queued for the model.
        state.set_input("next".to_owned());
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &commands,
            &mut question,
        );

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Queue(text)) if text == "next"
        ));

        state.set_input("@nobody look here".to_owned());
        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('q'), KeyModifiers::CONTROL),
            &commands,
            &mut question,
        );

        assert!(received.try_recv().is_err(), "an unknown name was queued");
        assert!(
            state.status.contains("no agent named @nobody"),
            "{}",
            state.status
        );
    }

    #[test]
    fn a_budget_below_the_spend_is_refused_and_a_raise_is_sent() {
        let mut state = state();
        let (commands, mut received) = mpsc::unbounded_channel();

        swarm(&mut state, dx_core::swarm::SwarmPhase::Live);
        state.apply_event(AgentEvent::SwarmBudget {
            name: "audit".to_owned(),
            budget_usd: "5".to_owned(),
            spent_usd: "3".to_owned(),
            exhausted: false,
        });

        run_command(&mut state, &commands, "/swarm budget 2");

        assert!(received.try_recv().is_err(), "a lower budget was sent");
        assert!(
            state.status.contains("already spent $3"),
            "{}",
            state.status
        );

        run_command(&mut state, &commands, "/swarm budget 7");

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Swarm(crate::bridge::SwarmCommand::Budget { usd })) if usd == "7"
        ));

        run_command(&mut state, &commands, "/swarm budget free");

        assert!(
            state.status.contains("not a dollar amount"),
            "{}",
            state.status
        );
    }
}
