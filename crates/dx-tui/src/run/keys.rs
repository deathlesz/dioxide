//! Composer and global key handling: the bindings that are not owned by a modal
//! surface, plus what `Enter` does with the composer's contents.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::bridge::TuiCommand;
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
/// Rewind selection owns the keyboard while it is open, after any overlay that
/// is already in front of it.
pub(super) fn handle_key(
    state: &mut AppState,
    key: KeyEvent,
    commands: &crate::bridge::TuiCommandSender,
    question: &mut Option<PendingQuestion>,
) {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    // Any handled key that is not the second consecutive idle `Esc` breaks the
    // arm, so the flag is consumed here and only the `Esc` branch below can
    // raise it again. A key a modal or popup takes never reaches that branch,
    // which is what keeps them out of rewind mode.
    let esc_armed = if state.rewind_active() {
        false
    } else {
        std::mem::take(&mut state.rewind.esc_armed)
    };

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

    if state.login.picker.is_some() {
        super::modals::handle_provider_key(state, key, commands);
        return;
    }

    // The drawer takes the keyboard only while it is on screen. A drawer the
    // layout clipped away on a short terminal leaves the keys to the dashboard,
    // so `Tab` still reaches the mode switch the user can see it act on.
    if state.board.shown() {
        crate::board::Board::key(state, key.code, commands);
        return;
    }

    if state.activity.shown() {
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

    if state.usage_panel_open() {
        handle_usage_key(state, key, commands);

        return;
    }

    // Overlays come first: a question or panel that opens while rewind
    // selection is up still takes its keys. With nothing in front of it, rewind
    // owns the keyboard and suspends the composer bindings.
    if state.rewind_active() {
        handle_rewind_key(state, key, commands);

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
        if key.code == KeyCode::Up && state.history_needs_load() {
            let _ = commands.send(TuiCommand::LoadHistory);
            state.mark_history_requested();
        }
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
                if let Some(completion) = state.selected_completion()
                    && completion.is_mention()
                    && completion.completed_input() != state.input()
                {
                    // A partial path is accepted into the composer; an exact
                    // one falls through and submits the prompt.
                    state.complete_selected();

                    return;
                }

                // Command and argument rows are never accepted or executed by
                // Enter: only the literal text the user typed is dispatched,
                // so a partial command or guessed value cannot run.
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
            if state.input_editor().is_empty() {
                state.should_quit = true;
            } else {
                apply_edit(state, commands, crate::edit::Edit::Delete);
            }
        }
        KeyCode::Char('v') if control => {
            let _ = commands.send(TuiCommand::PasteClipboard);
        }
        KeyCode::Char('q') if control && !state.input().trim().is_empty() => {
            deliver_composer(state, commands, ComposerIntent::Queue);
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
            if state.input_editor().is_empty() {
                open_palette(state);
            } else {
                apply_edit(state, commands, crate::edit::Edit::Insert('?'));
            }
        }
        KeyCode::Esc => {
            if state.member.is_some() && state.input().is_empty() {
                state.close_member();
            } else if state.active_transcript().selection.is_some() {
                state.active_transcript_mut().selection = None;
                state.set_status("selection cleared".to_owned());
            } else if state.busy {
                // Esc interrupts the coordinator's own turn only: the members
                // keep working, and Ctrl-C is how they are stopped with it.
                let _ = commands.send(TuiCommand::Cancel);
                state.set_status("cancelling…".to_owned());
            } else if !state.input_editor().is_empty() {
                clear_draft(state, commands);
            } else if esc_armed {
                // The previous handled key was an idle Esc too, so the second
                // one opens rewind selection.
                state.enter_rewind();
            } else {
                // Nothing here consumed the Esc: the composer is idle at this
                // point, so the next one may open rewind selection.
                state.rewind.esc_armed = true;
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
                apply_edit(state, commands, edit);
            }
        }
    }
}

/// Act on one key while rewind selection owns the keyboard.
///
/// Only the selection keys, `Enter`, `Esc`, and Ctrl-C mean anything: the
/// composer draft and the transcript bindings are suspended until the
/// selection is answered or cancelled.
fn handle_rewind_key(
    state: &mut AppState,
    key: KeyEvent,
    commands: &crate::bridge::TuiCommandSender,
) {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    if control && key.code == KeyCode::Char('c') {
        // Ctrl-C keeps its usual meaning and gives the keyboard back, so the
        // user is never left inside a mode they cannot type out of.
        state.exit_rewind();

        if state.busy {
            let _ = commands.send(TuiCommand::CancelAll);
            state.set_status("cancelling…".to_owned());
        } else {
            state.should_quit = true;
        }

        return;
    }

    // Modifier chords keep the meaning they have outside rewind selection;
    // they never walk the prompt list.
    if control || alt {
        return;
    }

    match key.code {
        KeyCode::Up | KeyCode::Char('k') => state.rewind_older(),
        KeyCode::Down | KeyCode::Char('j') => state.rewind_newer(),
        KeyCode::Enter => {
            let Some(user_index) = state.rewind_user_index() else {
                state.exit_rewind();

                return;
            };

            let _ = commands.send(TuiCommand::Rewind { user_index });
            state.exit_rewind();
            state.set_status("rewinding…".to_owned());
        }
        KeyCode::Esc => {
            state.exit_rewind();
            state.set_status("rewind cancelled".to_owned());
        }
        _ => {}
    }
}

/// Act on one key while the `/usage` panel owns the keyboard.
///
/// Browse the panel without editing the composer or interrupting the turn.
fn handle_usage_key(
    state: &mut AppState,
    key: KeyEvent,
    commands: &crate::bridge::TuiCommandSender,
) {
    if let Some(step) = crate::state::tab_step(key.code) {
        state.step_usage_section(step > 0);
        return;
    }
    match key.code {
        KeyCode::Esc => state.close_usage_panel(commands),
        KeyCode::Char('s') if key.modifiers.is_empty() => state.toggle_usage_scope(commands),
        KeyCode::Char('[') if key.modifiers.is_empty() => state.change_usage_week(1),
        KeyCode::Char(']') if key.modifiers.is_empty() => state.change_usage_week(-1),
        KeyCode::Char('t') if key.modifiers.is_empty() => state.change_usage_week(0),
        KeyCode::Up => state.scroll_usage_by(-1),
        KeyCode::Down => state.scroll_usage_by(1),
        KeyCode::PageUp => state.page_usage(false),
        KeyCode::PageDown => state.page_usage(true),
        KeyCode::Home => state.usage_scroll_edge(false),
        KeyCode::End => state.usage_scroll_edge(true),
        _ => {}
    }
}

/// Who the composer is sending for: Enter submits or steers, Ctrl-Q queues a
/// follow-up. Both take the same destination decision.
#[derive(Clone, Copy)]
enum ComposerIntent {
    Submit,
    Queue,
}

/// Deliver the composer's text to the destination its visible recipient and its
/// leading address decide.
///
/// A viewed member is the default for plain text, including while the
/// coordinator is busy; an explicit address overrides it. A refused address or
/// a member that has left the roster keeps the draft so it can be corrected.
fn deliver_composer(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    intent: ComposerIntent,
) {
    let active_swarm = state
        .swarm
        .as_ref()
        .filter(|swarm| swarm.is_active())
        .map(|swarm| swarm.name.as_str());
    let route = crate::state::route_composer(
        &state.input(),
        &state.agents.views,
        active_swarm,
        state.member.as_ref(),
    );

    match route {
        crate::state::ComposerRoute::Root { text } => match intent {
            ComposerIntent::Queue => {
                // A queued follow-up cannot carry images: keep the draft whole.
                if state.refuse_attachment_route() {
                    return;
                }

                clear_draft(state, commands);
                state.dismiss_plan_choice();
                let _ = commands.send(TuiCommand::Queue(text));
            }
            ComposerIntent::Submit => {
                // A submitted or steered prompt is the text without its
                // incidental edge whitespace; a queued one keeps the draft it
                // was taken from, as it always has.
                let text = text.trim().to_owned();

                // A session can start without a model (so `/model` and `/login`
                // are reachable), but a prompt must never be sent before one is
                // selected. Without any connected provider the refusal also
                // points at `/login`, since no `/model` choice could work yet.
                if state.header.model.trim().is_empty() {
                    let message = state.no_model_message();
                    state.set_status(message);

                    return;
                }

                if state.busy {
                    // Steering cannot carry images: take the draft only when it
                    // has none.
                    if state.refuse_attachment_route() {
                        return;
                    }

                    // The steer is only a transcript line once the agent delivers
                    // it, so the composer text moves to the pending list instead
                    // of the log.
                    clear_draft(state, commands);
                    state.dismiss_plan_choice();
                    state.remember_steering(text.clone());
                    state.record_prompt(&text);
                    let _ = commands.send(TuiCommand::Steer(text));
                    state.set_status("steering after the current step".to_owned());

                    return;
                }

                // A normal coordinator prompt is the only route that may
                // carry images, and a discovery gate must refuse before the
                // draft is touched.
                if state.refuse_attachment_submit() {
                    return;
                }

                state.send_prompt(commands, text);
            }
        },
        crate::state::ComposerRoute::Member { target, text } => {
            // A member message cannot carry images: take the draft only when it
            // has none.
            if state.refuse_attachment_route() {
                return;
            }

            clear_draft(state, commands);
            let _ = commands.send(TuiCommand::MessageMember {
                target: target.clone(),
                text,
            });
            state.set_status(format!("sending to @{target}…"));
        }
        crate::state::ComposerRoute::Unknown { token } => {
            refuse_route(
                state,
                format!(
                    "cannot send: no agent named @{token}; nothing was sent. Use /agents to see who exists"
                ),
            );
        }
        crate::state::ComposerRoute::Empty { target } => {
            refuse_route(state, format!("cannot send: nothing to send to @{target}"));
        }
        crate::state::ComposerRoute::Stale { target } => {
            refuse_route(
                state,
                format!("cannot send: @{target} is no longer available; nothing was sent"),
            );
        }
    }
}

/// Refuse a destination without taking its draft, and put the reason on screen.
fn refuse_route(state: &mut AppState, message: String) {
    state.set_status(message.clone());
    state
        .active_transcript_mut()
        .entries
        .push(crate::state::Entry::Info(message));
    state.active_transcript_mut().jump_to_latest();
}

/// Remove the draft and tell the driver to forget exactly the images it held.
fn clear_draft(state: &mut AppState, commands: &crate::bridge::TuiCommandSender) {
    for id in state.clear_input() {
        let _ = commands.send(TuiCommand::RemoveAttachment { id });
    }
}

/// Apply one editing command and report any image it removed.
fn apply_edit(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    edit: crate::edit::Edit,
) {
    for id in state.edit_input(edit) {
        let _ = commands.send(TuiCommand::RemoveAttachment { id });
    }
}

fn enter(state: &mut AppState, commands: &crate::bridge::TuiCommandSender) {
    let text = state.input().trim().to_owned();

    if text.is_empty() {
        if state.input_editor().attachments().is_empty() {
            clear_draft(state, commands);
        }

        return;
    }

    if text.starts_with('/') {
        // Slash commands do not submit a turn. Keep pending images in the
        // draft and clear only the typed command text; `/attach` can then
        // accumulate images and `/model` can switch to a vision route.
        state.set_input(String::new());
        run_command(state, commands, &text);

        return;
    }

    deliver_composer(state, commands, ComposerIntent::Submit);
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
    use crate::question::QuestionProgress;
    use crate::run::commands::run_command;
    use crate::run::test_support::{
        draw, live_swarm, load_skills, press, press_with, question_request, row, skill, state,
        type_text,
    };
    use crate::state::{AppState, Entry, PlanChoice, Point, Selection};

    #[test]
    fn full_ingress_keeps_prompt_and_skill_drafts_without_awaiting() {
        for draft in ["send this", "/skill review check this"] {
            let mut state = state();
            load_skills(
                &mut state,
                vec![crate::run::test_support::value_skill(
                    "review", "Review", None,
                )],
            );
            let (commands, _received) = crate::bridge::command_channel();
            while commands.send(TuiCommand::ListSessions).is_ok() {}
            state.set_input(draft);
            press(&mut state, &commands, KeyCode::Enter);
            assert!(!state.busy, "{draft}");
            assert_eq!(state.input(), draft);
        }
    }

    /// Whether a route refusal reached the visible transcript.
    fn refusal_is_visible(state: &AppState) -> bool {
        state.transcript.entries.iter().any(|entry| {
            matches!(entry, Entry::Info(text) if text.contains("normal coordinator prompt"))
        })
    }

    /// Seed alternating user prompts and assistant replies.
    fn seed_prompts(state: &mut AppState, prompts: &[&str]) {
        for prompt in prompts {
            state
                .transcript
                .entries
                .push(Entry::User((*prompt).to_owned(), Mode::Coding));
            state
                .transcript
                .entries
                .push(Entry::Assistant(format!("reply to {prompt}")));
        }
    }

    fn double_escape(state: &mut AppState, commands: &crate::bridge::TuiCommandSender) {
        press(state, commands, KeyCode::Esc);
        press(state, commands, KeyCode::Esc);
    }

    fn open_member(state: &mut AppState) {
        sleeping_agent(state);
        let agent = state.agents.views[0].clone();
        state.open_member(&agent);
    }

    #[test]
    fn escape_closes_the_side_panel_before_cancelling_the_turn() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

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
        let (commands, mut received) = crate::bridge::command_channel();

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
        let (commands, _received) = crate::bridge::command_channel();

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
        let (commands, _received) = crate::bridge::command_channel();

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
        let (commands, _received) = crate::bridge::command_channel();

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
            swarm: None,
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
            swarm: Some("audit".to_owned()),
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
            let (commands, _received) = crate::bridge::command_channel();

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
    fn login_picker_shows_only_matches_without_consuming_the_draft() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.set_input("/login");
        press(&mut state, &commands, KeyCode::Enter);
        let all = draw_screen(&mut state, 54, 16);
        for label in ["Sign in", "LiteLLM", "OpenRouter", "OpenCode Go", "ChatGPT"] {
            assert!(all.contains(label), "{all}");
        }

        for ch in "ocg".chars() {
            press(&mut state, &commands, KeyCode::Char(ch));
        }
        let filtered = draw_screen(&mut state, 36, 12);
        assert!(
            filtered.contains("OpenCode Go") && !filtered.contains("ChatGPT"),
            "{filtered}"
        );
        press(&mut state, &commands, KeyCode::Char('z'));
        assert!(draw_screen(&mut state, 36, 12).contains("No matches"));
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.input().is_empty());
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn drawer_routes_are_independent() {
        let mut state = state();
        let (commands, _) = crate::bridge::command_channel();
        state.processes.views.push(crate::bridge::ProcessView {
            session_generation: 0,
            id: "process-1".to_owned(),
            command: "watch".to_owned(),
            state: dx_core::event::ProcessState::Running,
            exit_code: None,
            signal: None,
            elapsed_ms: 0,
            total_bytes: 0,
            truncated: false,
            output_incomplete: false,
            cleanup_error: None,
        });

        press(&mut state, &commands, KeyCode::Down);
        assert!(draw_screen(&mut state, 48, 14).contains("No subagents"));
        press(&mut state, &commands, KeyCode::Esc);
        sleeping_agent(&mut state);
        swarm(&mut state, dx_core::swarm::SwarmPhase::Live);
        for (command, shown, hidden) in [
            ("/agents", "worker", "process-1"),
            ("/process", "process-1", "worker"),
        ] {
            run_command(&mut state, &commands, command);
            press(&mut state, &commands, KeyCode::Right);
            let screen = draw_screen(&mut state, 80, 20);
            assert!(
                screen.contains(shown) && !screen.contains(hidden),
                "{screen}"
            );
            press(&mut state, &commands, KeyCode::Esc);
        }
        run_command(&mut state, &commands, "/activity");
        assert!(state.status.contains("unknown command"));
    }

    #[test]
    fn a_down_press_moves_the_caret_on_a_multi_line_composer() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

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
        let (commands, _received) = crate::bridge::command_channel();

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
        let (commands, _received) = crate::bridge::command_channel();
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
    fn escape_leaves_a_member_view_once_the_composer_is_empty() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        sleeping_agent(&mut state);
        state.show_member("a1", &commands);
        assert!(state.member.is_some());

        type_text(&mut state, &commands, "a draft");
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.member.is_some(), "a draft was thrown away");
        assert_eq!(state.input(), "");

        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.member.is_none(), "the empty composer changed view");
    }

    #[test]
    fn submitted_and_steered_prompts_join_the_ring() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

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
        let (commands, mut received) = crate::bridge::command_channel();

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
        let (commands, mut received) = crate::bridge::command_channel();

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
        let (commands, mut received) = crate::bridge::command_channel();

        sleeping_agent(&mut state);
        swarm(&mut state, dx_core::swarm::SwarmPhase::Live);
        crate::board::open_board(&mut state);
        draw(&mut state, 110, 30);
        state.login.modal = Some(crate::state::LoginModal {
            buffer: dx_core::Secret::new(String::new()),
            authorization_url: None,
            api_key_provider: None,
            ..Default::default()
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
        let (commands, mut received) = crate::bridge::command_channel();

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
        let (commands, _received) = crate::bridge::command_channel();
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
        let (commands, _received) = crate::bridge::command_channel();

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
        let (commands, _received) = crate::bridge::command_channel();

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
        let (commands, _received) = crate::bridge::command_channel();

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
    fn enter_never_accepts_a_partial_command_or_guessed_value() {
        let cases = [
            ("/pla", "unknown command /pla"),
            ("/", "unknown command /"),
            ("/s", "unknown command /s"),
            ("/c", "unknown command /c"),
            ("/login o", "usage: /login"),
            ("/model a b", "usage: /model"),
            ("/resume id extra", "usage: /resume"),
            ("/reasoning high extra", "usage: /reasoning"),
            ("/process list extra", "usage: /process list"),
            ("/process view id extra", "usage: /process view"),
            ("/plan foo", "usage: /plan"),
            ("/coding alias policy", "usage: /code"),
            ("/skill review extra", "usage: /skill"),
        ];

        for (typed, expected) in cases {
            let mut state = state();
            let (commands, mut received) = crate::bridge::command_channel();

            load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
            type_text(&mut state, &commands, typed);
            press(&mut state, &commands, KeyCode::Enter);

            assert!(received.try_recv().is_err(), "{typed}: a command was sent");
            assert!(
                state.status.starts_with(expected),
                "{typed}: {}",
                state.status
            );
            assert!(!state.busy, "{typed}: a turn started");
            assert!(
                state
                    .transcript
                    .entries
                    .iter()
                    .all(|entry| !matches!(entry, Entry::User(..))),
                "{typed}: a prompt was echoed"
            );
        }
    }

    #[test]
    fn enter_on_a_partial_command_or_value_never_executes_the_selected_row() {
        let mut reasoning_state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        load_skills(
            &mut reasoning_state,
            vec![skill("review", "Review a change.", None)],
        );

        type_text(&mut reasoning_state, &commands, "/reasoning ");
        assert!(reasoning_state.completion_visible());
        press(&mut reasoning_state, &commands, KeyCode::Enter);

        assert!(
            reasoning_state.reasoning.picker.is_some(),
            "the picker did not open"
        );
        assert!(received.try_recv().is_err(), "a guessed level was sent");
        assert_eq!(reasoning_state.status, "reasoning level");

        let mut skill_state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        load_skills(
            &mut skill_state,
            vec![skill("review", "Review a change.", None)],
        );
        type_text(&mut skill_state, &commands, "/skill ");
        assert!(skill_state.completion_visible());
        press(&mut skill_state, &commands, KeyCode::Enter);

        assert_eq!(skill_state.status, "1 skill(s)");
        assert!(received.try_recv().is_err(), "a guessed skill was sent");
        assert!(!skill_state.busy);
    }

    #[test]
    fn tab_completes_a_partial_command_and_exact_enter_runs_it() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        type_text(&mut state, &commands, "/pla");
        press(&mut state, &commands, KeyCode::Tab);
        assert_eq!(state.input(), "/plan");

        press(&mut state, &commands, KeyCode::Enter);
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SetMode(Mode::Plan))
        ));

        type_text(&mut state, &commands, "/help");
        assert!(state.completion_visible());
        press(&mut state, &commands, KeyCode::Enter);
        assert!(state.help);
    }

    #[test]
    fn enter_without_a_model_keeps_the_composer_and_sends_nothing() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.header.model.clear();
        state.set_input("hello".to_owned());
        state.refresh_completions();

        state.set_auth(crate::bridge::AuthSnapshot {
            litellm: crate::bridge::AuthKind::Stored,
            ..Default::default()
        });
        press(&mut state, &commands, KeyCode::Enter);

        assert_eq!(state.input(), "hello");
        assert!(received.try_recv().is_err());
        assert_eq!(
            state.status,
            "no model selected — use /model or /model <id>"
        );

        // With no connected provider the refusal also points at `/login`.
        state.set_auth(crate::bridge::AuthSnapshot::default());
        press(&mut state, &commands, KeyCode::Enter);

        assert_eq!(state.input(), "hello");
        assert!(received.try_recv().is_err());
        assert!(
            state.status.contains("no model selected"),
            "{}",
            state.status
        );
        assert!(state.status.contains("/login"), "{}", state.status);
        assert!(state.status.contains("/model"), "{}", state.status);
    }

    #[test]
    fn enter_without_a_model_and_without_credentials_keeps_a_visible_notice() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.header.model.clear();
        state.set_input("hello".to_owned());
        state.refresh_completions();

        press(&mut state, &commands, KeyCode::Enter);

        assert!(received.try_recv().is_err());
        let screen = draw_screen(&mut state, 100, 30);
        assert!(screen.contains("no model selected"), "{screen}");
        assert!(screen.contains("/login"), "{screen}");
    }

    #[test]
    fn commands_still_run_without_a_model() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        state.header.model.clear();
        state.set_input("/help".to_owned());
        state.refresh_completions();

        press(&mut state, &commands, KeyCode::Enter);

        assert!(state.help);
    }

    #[test]
    fn enter_with_arguments_submits_literally() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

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
        let (commands, _received) = crate::bridge::command_channel();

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
        let (commands, mut received) = crate::bridge::command_channel();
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
        let (commands, _received) = crate::bridge::command_channel();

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
        let (commands, mut received) = crate::bridge::command_channel();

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
            Ok(TuiCommand::Submit { prompt, attachments, .. }) if prompt == "read @src/main.rs" && attachments.is_empty()
        ));

        state.apply_event(AgentEvent::UserMessage {
            text: "read @src/main.rs".to_owned(),
            source: dx_core::event::UserMessageSource::Submitted,
            images: Vec::new(),
            delivery_id: None,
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
        let (commands, _received) = crate::bridge::command_channel();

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
    fn ctrl_a_and_ctrl_e_move_within_the_visual_wrapped_row() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();
        let draft = "x".repeat(60);

        state.set_input(draft.clone());
        draw(&mut state, 40, 20);
        let width = state.composer_text_width;
        assert!(width > 5 && width < draft.len(), "width={width}");

        let last_row_start = ((draft.len() - 1) / width) * width;
        state.input.set_cursor(draft.len());
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('a'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(state.input_editor().cursor(), last_row_start);

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('e'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(state.input_editor().cursor(), draft.len());

        // A real newline still bounds the row.
        state.set_input("first line\nsecond line");
        draw(&mut state, 40, 20);
        let second = "first line\n".chars().count();
        state.input.set_cursor(second + 3);
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('a'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(state.input_editor().cursor(), second);

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('e'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(
            state.input_editor().cursor(),
            "first line\nsecond line".chars().count()
        );
    }

    #[test]
    fn process_command_completions_offer_the_three_actions() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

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
            let (commands, mut received) = crate::bridge::command_channel();

            state.busy = true;
            press_with(&mut state, &commands, code, modifiers);

            assert_eq!(received.try_recv(), Ok(expected), "{named} while busy");
            assert!(state.busy, "{named} only asks; the driver confirms it");
        }

        // An idle ctrl-c still quits instead of sending anything.
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        );

        assert!(state.should_quit);
        assert!(received.try_recv().is_err());
    }

    #[derive(Clone, Copy)]
    enum ComposerKey {
        Enter,
        Queue,
    }

    enum ComposerExpected {
        Message {
            target: &'static str,
            text: &'static str,
        },
        Submit(&'static str),
        Steer(&'static str),
        Queue(&'static str),
        Refused(&'static str),
    }

    struct ComposerCase {
        label: &'static str,
        key: ComposerKey,
        viewed: bool,
        stale: bool,
        busy: bool,
        empty_roster: bool,
        input: &'static str,
        expected: ComposerExpected,
    }

    fn composer_roster() -> Vec<crate::bridge::AgentView> {
        [("a1", "worker"), ("a2", "verifier")]
            .into_iter()
            .map(|(id, name)| crate::bridge::AgentView {
                id: id.to_owned(),
                name: Some(name.to_owned()),
                group: None,
                role: "worker".to_owned(),
                model: "vendor/model".to_owned(),
                turns: 1,
                queued: false,
                status: dx_core::subagent::ChildStatus::Sleeping,
                elapsed_ms: 1_000,
                steps: 1,
                swarm: Some("audit".to_owned()),
                worktree: None,
                branch: None,
                report: None,
            })
            .collect()
    }

    /// The composer has one destination decision: a viewed member's visible
    /// target is the default for plain text on Enter and Ctrl-Q, an explicit
    /// address overrides it, and every refusal keeps the draft.
    #[test]
    fn member_composer_routes_plain_text_and_explicit_overrides() {
        use ComposerExpected::{Message, Queue, Refused, Steer, Submit};
        use ComposerKey::{Enter, Queue as CtrlQ};

        let cases = [
            ComposerCase {
                label: "viewed worker, idle Enter",
                key: Enter,
                viewed: true,
                stale: false,
                busy: false,
                empty_roster: false,
                input: "check the loader",
                expected: Message {
                    target: "worker",
                    text: "check the loader",
                },
            },
            ComposerCase {
                label: "viewed worker, busy Enter",
                key: Enter,
                viewed: true,
                stale: false,
                busy: true,
                empty_roster: false,
                input: "check the loader",
                expected: Message {
                    target: "worker",
                    text: "check the loader",
                },
            },
            ComposerCase {
                label: "viewed worker, idle Ctrl-Q",
                key: CtrlQ,
                viewed: true,
                stale: false,
                busy: false,
                empty_roster: false,
                input: "check the loader",
                expected: Message {
                    target: "worker",
                    text: "check the loader",
                },
            },
            ComposerCase {
                label: "viewed worker, busy Ctrl-Q",
                key: CtrlQ,
                viewed: true,
                stale: false,
                busy: true,
                empty_roster: false,
                input: "check the loader",
                expected: Message {
                    target: "worker",
                    text: "check the loader",
                },
            },
            ComposerCase {
                label: "explicit other worker overrides the view",
                key: Enter,
                viewed: true,
                stale: false,
                busy: false,
                empty_roster: false,
                input: "@verifier review it",
                expected: Message {
                    target: "verifier",
                    text: "review it",
                },
            },
            ComposerCase {
                label: "explicit other worker overrides the view on Ctrl-Q",
                key: CtrlQ,
                viewed: true,
                stale: false,
                busy: true,
                empty_roster: false,
                input: "@verifier review it",
                expected: Message {
                    target: "verifier",
                    text: "review it",
                },
            },
            ComposerCase {
                label: "explicit coordinator on an idle Enter",
                key: Enter,
                viewed: true,
                stale: false,
                busy: false,
                empty_roster: false,
                input: "@coordinator take this",
                expected: Submit("take this"),
            },
            ComposerCase {
                label: "explicit coordinator steers a busy Enter",
                key: Enter,
                viewed: true,
                stale: false,
                busy: true,
                empty_roster: false,
                input: "@coordinator take this",
                expected: Steer("take this"),
            },
            ComposerCase {
                label: "explicit coordinator queues on Ctrl-Q",
                key: CtrlQ,
                viewed: true,
                stale: false,
                busy: true,
                empty_roster: false,
                input: "@coordinator take this",
                expected: Queue("take this"),
            },
            ComposerCase {
                label: "explicit coordinator outside a swarm",
                key: Enter,
                viewed: false,
                stale: false,
                busy: false,
                empty_roster: true,
                input: "@coordinator take this",
                expected: Submit("take this"),
            },
            ComposerCase {
                label: "unknown address",
                key: Enter,
                viewed: true,
                stale: false,
                busy: false,
                empty_roster: false,
                input: "@nobody look here",
                expected: Refused("no agent named @nobody"),
            },
            ComposerCase {
                label: "unknown address on Ctrl-Q",
                key: CtrlQ,
                viewed: true,
                stale: false,
                busy: true,
                empty_roster: false,
                input: "@nobody look here",
                expected: Refused("no agent named @nobody"),
            },
            ComposerCase {
                label: "empty address",
                key: Enter,
                viewed: true,
                stale: false,
                busy: false,
                empty_roster: false,
                input: "@verifier",
                expected: Refused("nothing to send to @verifier"),
            },
            ComposerCase {
                label: "empty address on Ctrl-Q",
                key: CtrlQ,
                viewed: true,
                stale: false,
                busy: true,
                empty_roster: false,
                input: "@verifier",
                expected: Refused("nothing to send to @verifier"),
            },
            ComposerCase {
                label: "empty coordinator address",
                key: Enter,
                viewed: false,
                stale: false,
                busy: false,
                empty_roster: true,
                input: "@coordinator",
                expected: Refused("nothing to send to @coordinator"),
            },
            ComposerCase {
                label: "stale viewed member refuses plain text",
                key: Enter,
                viewed: true,
                stale: true,
                busy: false,
                empty_roster: false,
                input: "check the loader",
                expected: Refused("no longer available"),
            },
            ComposerCase {
                label: "stale viewed member refuses a queued plain text",
                key: CtrlQ,
                viewed: true,
                stale: true,
                busy: true,
                empty_roster: false,
                input: "check the loader",
                expected: Refused("no longer available"),
            },
            ComposerCase {
                label: "stale view still lets an explicit coordinator through",
                key: Enter,
                viewed: true,
                stale: true,
                busy: false,
                empty_roster: false,
                input: "@coordinator take this",
                expected: Submit("take this"),
            },
            ComposerCase {
                label: "stale view still lets an explicit member through",
                key: Enter,
                viewed: true,
                stale: true,
                busy: false,
                empty_roster: false,
                input: "@verifier review it",
                expected: Message {
                    target: "verifier",
                    text: "review it",
                },
            },
            ComposerCase {
                label: "root file mention keeps its text",
                key: Enter,
                viewed: false,
                stale: false,
                busy: false,
                empty_roster: false,
                input: "@src/main.rs read this",
                expected: Submit("@src/main.rs read this"),
            },
            ComposerCase {
                label: "root file mention queues its text",
                key: CtrlQ,
                viewed: false,
                stale: false,
                busy: true,
                empty_roster: false,
                input: "@src/main.rs read this",
                expected: Queue("@src/main.rs read this"),
            },
            ComposerCase {
                label: "a file mention in a member view stays in the message",
                key: Enter,
                viewed: true,
                stale: false,
                busy: false,
                empty_roster: false,
                input: "@src/main.rs read this",
                expected: Message {
                    target: "worker",
                    text: "@src/main.rs read this",
                },
            },
        ];

        for case in cases {
            let mut state = state();
            let roster = composer_roster();
            state.agents.views = match case.empty_roster {
                true => Vec::new(),
                false => roster.clone(),
            };

            if case.viewed {
                state.open_member(&roster[0]);
                if case.stale {
                    state.agents.views.retain(|view| view.id != roster[0].id);
                }
            }

            state.busy = case.busy;
            state.set_input(case.input);
            let (commands, mut received) = crate::bridge::command_channel();

            match case.key {
                ComposerKey::Enter => press(&mut state, &commands, KeyCode::Enter),
                ComposerKey::Queue => press_with(
                    &mut state,
                    &commands,
                    KeyCode::Char('q'),
                    KeyModifiers::CONTROL,
                ),
            }

            match case.expected {
                Message { target, text } => {
                    assert_eq!(
                        received.try_recv(),
                        Ok(TuiCommand::MessageMember {
                            target: target.to_owned(),
                            text: text.to_owned(),
                        }),
                        "{}",
                        case.label
                    );
                    assert_eq!(state.input(), "", "{}: the draft was kept", case.label);
                }
                Submit(text) => {
                    assert_eq!(
                        received.try_recv(),
                        Ok(TuiCommand::Submit {
                            admission: Some(1),
                            prompt: text.to_owned(),
                            attachments: Vec::new(),
                        }),
                        "{}",
                        case.label
                    );
                    assert_eq!(state.input(), "", "{}: the draft was kept", case.label);
                }
                Steer(text) => {
                    assert_eq!(
                        received.try_recv(),
                        Ok(TuiCommand::Steer(text.to_owned())),
                        "{}",
                        case.label
                    );
                    assert_eq!(state.input(), "", "{}: the draft was kept", case.label);
                }
                Queue(text) => {
                    assert_eq!(
                        received.try_recv(),
                        Ok(TuiCommand::Queue(text.to_owned())),
                        "{}",
                        case.label
                    );
                    assert_eq!(state.input(), "", "{}: the draft was kept", case.label);
                }
                Refused(status) => {
                    assert!(
                        received.try_recv().is_err(),
                        "{}: something was sent",
                        case.label
                    );
                    assert_eq!(
                        state.input(),
                        case.input,
                        "{}: the draft changed",
                        case.label
                    );
                    assert!(
                        state.status.contains(status),
                        "{}: status was {:?}",
                        case.label,
                        state.status
                    );
                }
            }
        }

        // Slash commands are commands in a member view too: Enter runs one
        // instead of posting it to the visible member or the coordinator.
        let mut slash_state = state();
        let roster = composer_roster();
        slash_state.agents.views = roster.clone();
        slash_state.open_member(&roster[0]);
        slash_state.set_input("/help");
        let (commands, mut received) = crate::bridge::command_channel();

        press(&mut slash_state, &commands, KeyCode::Enter);

        assert!(slash_state.help, "the command did not run");
        assert_eq!(
            slash_state.input(),
            "",
            "a command left its text in the composer"
        );
        assert!(
            received.try_recv().is_err(),
            "a command was sent as a message"
        );

        // The destination is composer chrome: the recipient is visible, but the
        // editable draft is only what the user typed.
        let mut render_state = state();
        let roster = composer_roster();
        render_state.agents.views = roster.clone();
        render_state.open_member(&roster[0]);
        render_state.set_input("check the loader");

        let screen = draw_screen(&mut render_state, 100, 30);
        let destination = screen
            .lines()
            .find(|row| row.contains("→ @worker"))
            .unwrap_or_else(|| panic!("no visible recipient: {screen}"));
        let destination_at = destination.find("→ @worker").expect("the recipient");
        let draft_at = destination
            .find("check the loader")
            .unwrap_or_else(|| panic!("the draft is not beside the recipient: {screen}"));

        assert!(
            destination_at < draft_at,
            "the recipient is not ahead of the draft: {destination}"
        );
        assert_eq!(render_state.input(), "check the loader");
        assert!(
            !render_state.input().contains("@worker"),
            "the recipient was prefilled into the editable draft"
        );
    }

    /// A refused send must be visible, not only in hidden status state, and it
    /// must leave the draft untouched. The stale-view notice must not point at
    /// an Esc path that would clear that draft or cancel the coordinator.
    #[test]
    fn refused_member_composer_sends_keep_the_draft_and_show_their_notice() {
        for (label, stale, input, expected) in [
            (
                "unknown",
                false,
                "@nobody look here",
                "cannot send: no agent named @nobody",
            ),
            (
                "empty",
                false,
                "@verifier",
                "cannot send: nothing to send to @verifier",
            ),
            (
                "stale",
                true,
                "check the loader",
                "cannot send: @worker is no longer available",
            ),
        ] {
            let mut state = state();
            let roster = composer_roster();
            state.agents.views = roster.clone();
            state.open_member(&roster[0]);

            if stale {
                state.agents.views.retain(|view| view.id != roster[0].id);
            }

            state.set_input(input);
            let (commands, mut received) = crate::bridge::command_channel();

            press(&mut state, &commands, KeyCode::Enter);

            assert!(
                received.try_recv().is_err(),
                "{label}: a refused send was dispatched"
            );
            assert_eq!(state.input(), input, "{label}: the draft changed");
            assert!(
                state.status.starts_with(expected),
                "{label}: status was {:?}",
                state.status
            );

            if stale {
                assert!(
                    !state.status.contains("Esc"),
                    "{label}: the notice points at the draft-clearing Esc path: {}",
                    state.status
                );
            }

            let screen = draw_screen(&mut state, 100, 30);

            assert!(
                screen.contains(expected),
                "{label}: the refusal is not on screen: {screen}"
            );
        }
    }

    /// A failed plain child has no board publication: both keys must refuse
    /// before taking the draft, for the visible default and an explicit address.
    #[test]
    fn a_failed_plain_member_keeps_the_draft_on_enter_and_ctrl_q() {
        for (label, queue, input) in [
            ("default Enter", false, "check the loader"),
            ("default Ctrl-Q", true, "check the loader"),
            ("explicit Enter", false, "@verifier review it"),
            ("explicit Ctrl-Q", true, "@verifier review it"),
        ] {
            let mut state = state();
            let mut roster = composer_roster();

            for view in &mut roster {
                view.swarm = None;
                view.status = dx_core::subagent::ChildStatus::Failed;
            }

            state.agents.views = roster.clone();
            state.open_member(&roster[0]);
            state.set_input(input);
            let (commands, mut received) = crate::bridge::command_channel();

            if queue {
                press_with(
                    &mut state,
                    &commands,
                    KeyCode::Char('q'),
                    KeyModifiers::CONTROL,
                );
            } else {
                press(&mut state, &commands, KeyCode::Enter);
            }

            assert!(
                received.try_recv().is_err(),
                "{label}: a failed direct send was dispatched"
            );
            assert_eq!(state.input(), input, "{label}: the draft changed");
            assert!(
                state.status.contains("no longer available"),
                "{label}: status was {:?}",
                state.status
            );
            assert!(
                state.member.as_ref().is_some_and(|member| {
                    member.transcript.entries.iter().any(|entry| {
                        matches!(entry, Entry::Info(text) if text.contains("cannot send: @"))
                    })
                }),
                "{label}: the refusal is not visible"
            );
        }
    }

    /// The failed member belongs to the active swarm, so the send is a board
    /// publication that succeeds even though its wake is reported as failed.
    #[test]
    fn a_failed_active_swarm_member_still_publishes_on_enter_and_ctrl_q() {
        for (label, queue, input, target, text) in [
            (
                "default Enter",
                false,
                "check the loader",
                "worker",
                "check the loader",
            ),
            (
                "default Ctrl-Q",
                true,
                "check the loader",
                "worker",
                "check the loader",
            ),
            (
                "explicit Enter",
                false,
                "@verifier review it",
                "verifier",
                "review it",
            ),
            (
                "explicit Ctrl-Q",
                true,
                "@verifier review it",
                "verifier",
                "review it",
            ),
        ] {
            let mut state = state();
            let mut roster = composer_roster();

            for view in &mut roster {
                view.swarm = Some("audit".to_owned());
                view.status = dx_core::subagent::ChildStatus::Failed;
            }

            state.agents.views = roster.clone();
            swarm(&mut state, dx_core::swarm::SwarmPhase::Live);
            state.open_member(&roster[0]);
            state.set_input(input);
            let (commands, mut received) = crate::bridge::command_channel();

            if queue {
                press_with(
                    &mut state,
                    &commands,
                    KeyCode::Char('q'),
                    KeyModifiers::CONTROL,
                );
            } else {
                press(&mut state, &commands, KeyCode::Enter);
            }

            assert_eq!(
                received.try_recv(),
                Ok(TuiCommand::MessageMember {
                    target: target.to_owned(),
                    text: text.to_owned(),
                }),
                "{label}: the publication target was refused"
            );
            assert_eq!(state.input(), "", "{label}: the draft was kept");
        }
    }

    /// The whole rendered screen, for the composer destination assertion.
    fn draw_screen(state: &mut AppState, width: u16, height: u16) -> String {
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
                screen.push_str(buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "));
            }

            screen.push('\n');
        }

        screen
    }

    #[test]
    fn ctrl_q_still_queues_a_follow_up() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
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
        let (commands, mut received) = crate::bridge::command_channel();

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
        let (commands, mut received) = crate::bridge::command_channel();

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
        let (commands, mut received) = crate::bridge::command_channel();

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
        let (commands, mut received) = crate::bridge::command_channel();

        sleeping_agent(&mut state);
        type_text(&mut state, &commands, "@src/main.rs explain this");
        press(&mut state, &commands, KeyCode::Enter);

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Submit { prompt, attachments, .. }) if prompt == "@src/main.rs explain this" && attachments.is_empty()
        ));
    }

    /// `/swarm` opens the board and the status report from state the TUI holds,
    /// and sends only the commands that change the swarm.
    #[test]
    fn board_tabs_open_posts_and_report_status_locally() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        sleeping_agent(&mut state);
        // The status report lists the swarm's own members, which the roster flag
        // marks at spawn.
        state.agents.views.last_mut().expect("the member").swarm = Some("audit".to_owned());
        swarm(&mut state, dx_core::swarm::SwarmPhase::Live);

        for cmd in ["/swarm", "/swarm board"] {
            run_command(&mut state, &commands, cmd);
            assert!(state.board.open && state.board.pane == crate::board::Pane::Feed);
            press(&mut state, &commands, KeyCode::Tab);
            press(&mut state, &commands, KeyCode::Esc);
        }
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
        let (commands, mut received) = crate::bridge::command_channel();

        for text in [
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
        let (commands, mut received) = crate::bridge::command_channel();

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
        let (commands, mut received) = crate::bridge::command_channel();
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
        let (commands, mut received) = crate::bridge::command_channel();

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

    #[test]
    fn finish_swarm_sends_the_command_and_reports_when_none_is_active() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/swarm finish");
        assert!(received.try_recv().is_err(), "no swarm was active");
        assert!(
            state.status.contains("no active swarm to finish"),
            "{}",
            state.status
        );

        swarm(&mut state, dx_core::swarm::SwarmPhase::Live);
        run_command(&mut state, &commands, "/swarm finish");

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Swarm(crate::bridge::SwarmCommand::Finish))
        ));
        assert!(
            state.status.contains("finishing swarm audit"),
            "{}",
            state.status
        );
    }

    #[test]
    fn only_the_explicit_normal_submit_can_consume_its_attachment() {
        let directory = tempfile::tempdir().expect("temp images");
        let one = directory.path().join("one.png");
        let two = directory.path().join("two.png");
        let three = directory.path().join("three.png");
        for path in [&one, &two, &three] {
            std::fs::write(path, b"png").expect("write image");
        }

        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        fn attach(state: &mut AppState, path: &std::path::Path) {
            state.apply_event(UiControl::AttachmentAdded {
                path: path.display().to_string(),
                media_type: "image/png".to_owned(),
                width: 1,
                height: 1,
                bytes: 3,
            });
        }

        attach(&mut state, &one);
        attach(&mut state, &two);
        type_text(&mut state, &commands, "describe them");

        assert_eq!(state.input(), "describe them", "a token is not typed text");
        assert_eq!(state.input_editor().attachments().len(), 2);
        assert!(
            state
                .input_editor()
                .as_str()
                .contains("[image #1][image #2]describe them")
        );

        // Deleting one token tells the driver which identity went away and
        // leaves the other token's label and id alone.
        state
            .input
            .set_cursor("[image #1][image #2]".chars().count());
        press(&mut state, &commands, KeyCode::Backspace);

        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::RemoveAttachment {
                id: two.display().to_string(),
            })
        );
        assert_eq!(state.input_editor().attachments().len(), 1);
        assert_eq!(
            state.input_editor().attachments()[0].id,
            one.display().to_string()
        );
        assert_eq!(state.input_editor().attachments()[0].label, 1);
        assert_eq!(state.input(), "describe them");

        // A fresh image gets a distinct label and joins the ordinary
        // submission.
        attach(&mut state, &three);
        assert_eq!(state.input_editor().attachments()[1].label, 2);
        assert_eq!(state.input_editor().attachments().len(), 2);

        // Ctrl-Q, a busy Enter (steer), and a member send may not take the
        // draft while it carries images.
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        );
        assert!(received.try_recv().is_err(), "ctrl-q queued an image draft");
        assert_eq!(state.input(), "describe them");
        assert!(
            state.status.contains("normal coordinator prompt"),
            "{}",
            state.status
        );
        assert!(
            refusal_is_visible(&state),
            "the Ctrl-Q refusal was not visible"
        );

        state.busy = true;
        press(&mut state, &commands, KeyCode::Enter);

        assert!(
            received.try_recv().is_err(),
            "a busy enter steered an image draft"
        );
        assert_eq!(state.input(), "describe them");
        assert!(
            state.status.contains("normal coordinator prompt"),
            "{}",
            state.status
        );
        assert!(
            refusal_is_visible(&state),
            "the busy-Enter refusal was not visible"
        );
        assert!(state.pending_steering().is_empty());
        state.busy = false;

        sleeping_agent(&mut state);
        state.set_input("@worker look");
        press(&mut state, &commands, KeyCode::Enter);

        assert!(
            received.try_recv().is_err(),
            "a member send took an image draft"
        );
        assert_eq!(state.input(), "@worker look");
        assert!(
            state.status.contains("normal coordinator prompt"),
            "{}",
            state.status
        );
        assert!(
            refusal_is_visible(&state),
            "the member-send refusal was not visible"
        );

        // Only the ordinary coordinator submission carries the explicit,
        // ordered identities; the transcript stays empty until the driver
        // confirms the journaled message. The refusal explanations above are
        // transcript lines too, so start counting from an empty transcript.
        state.transcript.entries.clear();
        state.set_input("send both");
        press(&mut state, &commands, KeyCode::Enter);

        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::Submit {
                admission: Some(1),
                prompt: "send both".to_owned(),
                attachments: vec![one.display().to_string(), three.display().to_string()],
            })
        );
        assert!(state.transcript.entries.is_empty());
        assert_eq!(state.input(), "");
        assert!(state.input_editor().attachments().is_empty());

        let images = vec![
            dx_core::content::ImageInput::new("image/png", one.clone(), 1, 1, 3),
            dx_core::content::ImageInput::new("image/png", three.clone(), 1, 1, 3),
        ];

        state.apply_event(AgentEvent::UserMessage {
            text: "send both".to_owned(),
            source: dx_core::event::UserMessageSource::Submitted,
            images: images.clone(),
            delivery_id: None,
        });

        assert_eq!(
            state.transcript.entries,
            vec![
                Entry::User("send both".to_owned(), Mode::Coding),
                Entry::Images(images),
            ]
        );
    }

    #[test]
    fn slash_commands_keep_pending_images_and_attach_accumulates() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        let one = "/state/one.png";
        let two = "/state/two.png";

        state.apply_event(UiControl::AttachmentAdded {
            path: one.to_owned(),
            media_type: "image/png".to_owned(),
            width: 1,
            height: 1,
            bytes: 3,
        });

        type_text(&mut state, &commands, "/attach /state/two.png");
        press(&mut state, &commands, KeyCode::Enter);

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Attach { path: Some(path), .. }) if path == two
        ));
        assert_eq!(state.input_editor().attachments().len(), 1);
        assert_eq!(state.input_editor().attachments()[0].id, one);

        state.apply_event(UiControl::AttachmentAdded {
            path: two.to_owned(),
            media_type: "image/png".to_owned(),
            width: 1,
            height: 1,
            bytes: 3,
        });

        assert_eq!(state.input_editor().attachments().len(), 2);

        // A vision-model switch is another unrelated command: it must not
        // consume either pending image.
        type_text(&mut state, &commands, "/model vendor/vision");
        press(&mut state, &commands, KeyCode::Enter);

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SelectModel(model)) if model.id == "vendor/vision"
        ));
        assert_eq!(state.input_editor().attachments().len(), 2);
        assert!(received.try_recv().is_err(), "a command removed an image");
    }

    #[test]
    fn a_duplicate_attachment_event_keeps_one_token() {
        let mut state = state();

        for _ in 0..2 {
            state.apply_event(UiControl::AttachmentAdded {
                path: "/state/one.png".to_owned(),
                media_type: "image/png".to_owned(),
                width: 1,
                height: 1,
                bytes: 3,
            });
        }

        assert_eq!(state.input_editor().attachments().len(), 1);
        assert_eq!(
            state.input_editor().attachments()[0].label,
            1,
            "the duplicate was renumbered"
        );

        // A repeated removal acknowledgement after the token is gone is a
        // no-op, not a second deletion or a panic.
        for _ in 0..2 {
            state.apply_event(UiControl::AttachmentRemoved {
                path: "/state/one.png".to_owned(),
            });
        }

        assert!(state.input_editor().attachments().is_empty());
    }

    #[test]
    fn an_image_submit_waits_for_discovery_and_keeps_the_draft() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.discovery.mcp_pending = true;
        state.apply_event(UiControl::AttachmentAdded {
            path: "/state/one.png".to_owned(),
            media_type: "image/png".to_owned(),
            width: 1,
            height: 1,
            bytes: 3,
        });
        type_text(&mut state, &commands, "describe");

        press(&mut state, &commands, KeyCode::Enter);

        assert!(received.try_recv().is_err(), "a gated submit was sent");
        assert_eq!(state.input(), "describe");
        assert_eq!(state.input_editor().attachments().len(), 1);
        assert!(
            state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Info(text) if text.contains("still settling"))),
            "the deferred-submit refusal was not rendered"
        );
    }

    fn drain_usage_commands(received: &mut mpsc::Receiver<TuiCommand>) -> Vec<TuiCommand> {
        let mut commands = Vec::new();
        while let Ok(command) = received.try_recv() {
            commands.push(command);
        }
        commands
    }

    #[test]
    fn usage_tabs_scope_and_escape_leave_composer_unchanged() {
        use crate::state::UsagePanelScope;
        use dx_core::metrics::UsageScope;

        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.set_input("half typed draft");
        state.busy = true;
        state.open_usage_panel(&commands);
        let entries = state.transcript.entries.clone();
        let usage = state.active_usage().clone();
        let opened = drain_usage_commands(&mut received);
        let panel_generation = opened
            .iter()
            .find_map(|command| match command {
                TuiCommand::UsageLimits { panel_generation } => Some(*panel_generation),
                _ => None,
            })
            .expect("limits request");
        let session_request = opened
            .iter()
            .find_map(|command| match command {
                TuiCommand::UsageSnapshot {
                    request_generation,
                    scope,
                    ..
                } if *scope
                    == UsageScope::Session {
                        session_id: "session-1".to_owned(),
                    } =>
                {
                    Some(*request_generation)
                }
                _ => None,
            })
            .expect("session snapshot request");

        press(&mut state, &commands, KeyCode::Right);
        press(&mut state, &commands, KeyCode::Char('s'));
        assert_eq!(
            state.usage_panel_section(),
            Some(crate::state::UsageSection::Models)
        );
        assert_eq!(state.usage_panel_scope(), Some(UsagePanelScope::AllTime));
        let toggled = drain_usage_commands(&mut received);
        assert_eq!(toggled.len(), 1, "{toggled:?}");
        let all_request = match &toggled[0] {
            TuiCommand::UsageSnapshot {
                panel_generation: generation,
                request_generation,
                scope,
            } => {
                assert_eq!(*generation, panel_generation);
                assert!(*request_generation > session_request);
                assert_eq!(*scope, UsageScope::AllTime);
                *request_generation
            }
            other => panic!("unexpected command {other:?}"),
        };

        press(&mut state, &commands, KeyCode::Char('s'));
        assert_eq!(state.usage_panel_scope(), Some(UsagePanelScope::Session));
        let back = drain_usage_commands(&mut received);
        assert_eq!(back.len(), 1, "{back:?}");
        match &back[0] {
            TuiCommand::UsageSnapshot {
                panel_generation: generation,
                request_generation,
                scope,
            } => {
                assert_eq!(*generation, panel_generation);
                assert!(*request_generation > all_request);
                assert_eq!(
                    *scope,
                    UsageScope::Session {
                        session_id: "session-1".to_owned()
                    }
                );
            }
            other => panic!("unexpected command {other:?}"),
        }

        press(&mut state, &commands, KeyCode::Esc);
        assert!(!state.usage_panel_open());
        assert_eq!(state.input(), "half typed draft");
        assert!(state.busy, "closing the panel cancelled the running turn");
        assert_eq!(state.transcript.entries, entries);
        assert_eq!(*state.active_usage(), usage);
        let closed = drain_usage_commands(&mut received);
        assert_eq!(
            closed,
            vec![TuiCommand::UsageLimitsClosed { panel_generation }]
        );
    }

    #[test]
    fn usage_tabs_navigate_and_scroll() {
        use crate::state::UsageSection;
        use dx_core::metrics::{ContextEstimate, Coverage, Performance, Trends, UsageSnapshotV1};

        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.open_usage_panel(&commands);
        let opened = drain_usage_commands(&mut received);
        let (panel_generation, request_generation, scope) = opened
            .iter()
            .find_map(|command| match command {
                TuiCommand::UsageSnapshot {
                    panel_generation,
                    request_generation,
                    scope,
                } => Some((*panel_generation, *request_generation, scope.clone())),
                _ => None,
            })
            .expect("snapshot request");
        let snapshot = UsageSnapshotV1 {
            schema_version: 1,
            scope: scope.clone(),
            coverage: Coverage {
                generated_at: 1_797_206_400,
                sessions: 1,
                complete: true,
                ..Coverage::default()
            },
            totals: Default::default(),
            by_model: (0..40)
                .map(|i| dx_core::metrics::ModelBreakdown {
                    route: None,
                    model: format!("old-{i}"),
                    totals: Default::default(),
                })
                .collect(),
            by_agent: Vec::new(),
            by_role: Default::default(),
            by_purpose: Vec::new(),
            tools: Vec::new(),
            performance: Performance::default(),
            context_estimates: ContextEstimate::default(),
            trends: Trends::default(),
        };
        state.apply_event(UiControl::UsageSnapshot {
            panel_generation,
            request_generation,
            scope: scope.clone(),
            result: Ok(Box::new(snapshot.clone())),
        });

        for (key, section) in [
            (KeyCode::Left, UsageSection::History),
            (KeyCode::Tab, UsageSection::Overview),
            (KeyCode::Right, UsageSection::Models),
            (KeyCode::BackTab, UsageSection::Overview),
            (KeyCode::Right, UsageSection::Models),
        ] {
            press(&mut state, &commands, key);
            assert_eq!(state.usage_panel_section(), Some(section));
        }
        draw_screen(&mut state, 36, 22);
        for key in [KeyCode::Down, KeyCode::PageDown, KeyCode::End] {
            press(&mut state, &commands, key);
        }
        let end = draw_screen(&mut state, 36, 22);
        assert!(
            end.contains("Models") && end.contains("old-39") && state.usage_panel_scroll() > 0,
            "{end}"
        );
        press(&mut state, &commands, KeyCode::Right);
        assert_eq!(state.usage_panel_scroll(), 0);
        press(&mut state, &commands, KeyCode::Left);
        press(&mut state, &commands, KeyCode::Char('s'));
        let TuiCommand::UsageSnapshot {
            scope: new_scope,
            request_generation: new_generation,
            ..
        } = received.try_recv().unwrap()
        else {
            panic!()
        };
        let mut current = snapshot.clone();
        current.scope = new_scope.clone();
        current.by_model.truncate(1);
        current.by_model[0].model = "current-model".into();
        for (scope, request_generation, data) in [
            (new_scope, new_generation, current),
            (scope, request_generation, snapshot),
        ] {
            state.apply_event(UiControl::UsageSnapshot {
                panel_generation,
                request_generation,
                scope,
                result: Ok(Box::new(data)),
            });
        }
        let screen = draw_screen(&mut state, 80, 30);
        assert!(
            screen.contains("current-model") && !screen.contains("old-0"),
            "{screen}"
        );
        for _ in 0..2 {
            press(&mut state, &commands, KeyCode::Left);
        }
        for (key, range) in [
            (']', "Dec 14"),
            ('[', "Dec 7"),
            ('[', "Nov 30"),
            (']', "Dec 7"),
            ('t', "Dec 14"),
        ] {
            press(&mut state, &commands, KeyCode::Char(key));
            let screen = draw_screen(&mut state, 100, 40);
            assert!(screen.contains(range), "{screen}");
        }
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn double_escape_opens_rewind_on_the_newest_prompt() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        seed_prompts(&mut state, &["first", "second"]);

        press(&mut state, &commands, KeyCode::Esc);

        assert!(!state.rewind_active(), "one escape opened rewind");
        assert!(state.rewind.esc_armed);

        press(&mut state, &commands, KeyCode::Esc);

        assert!(state.rewind_active());
        assert_eq!(state.rewind.selected, 1);
        assert_eq!(state.rewind_highlight(), Some(2));
        assert_eq!(state.status, "rewind to message 2/2");
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn double_escape_without_prompts_reports_nothing_to_rewind() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        state
            .transcript
            .entries
            .push(Entry::Assistant("answer".to_owned()));

        double_escape(&mut state, &commands);

        assert!(!state.rewind_active());
        assert!(!state.rewind.esc_armed);
        assert_eq!(state.status, "nothing to rewind");
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn another_key_breaks_the_escape_arm() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();
        seed_prompts(&mut state, &["first", "second"]);

        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.rewind.esc_armed);

        press(&mut state, &commands, KeyCode::Char('x'));

        assert_eq!(state.input(), "x");
        assert!(!state.rewind.esc_armed, "a typed key kept the arm");

        press(&mut state, &commands, KeyCode::Esc);

        assert_eq!(state.input(), "", "the escape did not clear the draft");
        assert!(!state.rewind_active());
        assert!(!state.rewind.esc_armed, "clearing the draft armed rewind");

        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.rewind.esc_armed);

        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.rewind_active());
    }

    #[test]
    fn escape_consumed_by_draft_member_or_selection_never_arms() {
        let mut draft = state();
        let (commands, _received) = crate::bridge::command_channel();
        seed_prompts(&mut draft, &["first"]);
        draft.set_input("half".to_owned());
        press(&mut draft, &commands, KeyCode::Esc);
        assert_eq!(draft.input(), "");
        assert!(!draft.rewind_active());
        assert!(!draft.rewind.esc_armed);

        let mut member = state();
        seed_prompts(&mut member, &["first"]);
        open_member(&mut member);
        press(&mut member, &commands, KeyCode::Esc);
        assert!(member.member.is_none(), "the member stayed open");
        assert!(!member.rewind_active());
        assert!(!member.rewind.esc_armed);

        let mut selected = state();
        seed_prompts(&mut selected, &["first"]);
        selected.transcript.selection = Some(Selection {
            anchor: Point::new(0, 0),
            focus: Point::new(0, 2),
            dragging: false,
            click_ms: 0,
            clicks: 1,
        });
        press(&mut selected, &commands, KeyCode::Esc);
        assert!(selected.transcript.selection.is_none());
        assert!(!selected.rewind_active());
        assert!(!selected.rewind.esc_armed);
    }

    #[test]
    fn escape_consumed_by_busy_turn_or_side_answer_never_arms() {
        let mut busy = state();
        let (commands, mut received) = crate::bridge::command_channel();
        seed_prompts(&mut busy, &["first"]);
        busy.busy = true;

        press(&mut busy, &commands, KeyCode::Esc);

        assert!(matches!(received.try_recv(), Ok(TuiCommand::Cancel)));
        assert_eq!(busy.status, "cancelling…");
        assert!(!busy.rewind_active());
        assert!(!busy.rewind.esc_armed);

        let mut btw = state();
        seed_prompts(&mut btw, &["first"]);
        let id = btw.open_btw("why?");

        press(&mut btw, &commands, KeyCode::Esc);

        assert!(btw.btw.panel.is_none());
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::BtwCancel(cancelled)) if cancelled == id
        ));
        assert!(!btw.rewind_active());
        assert!(!btw.rewind.esc_armed);
    }

    #[test]
    fn escape_consumed_by_completion_palette_or_drawer_never_arms() {
        let mut completion = state();
        let (commands, _received) = crate::bridge::command_channel();
        seed_prompts(&mut completion, &["first"]);
        type_text(&mut completion, &commands, "/re");
        assert!(completion.completion_visible());

        press(&mut completion, &commands, KeyCode::Esc);

        assert!(!completion.completion_visible());
        assert_eq!(completion.input(), "/re");
        assert!(!completion.rewind_active());
        assert!(!completion.rewind.esc_armed);

        let mut palette = state();
        seed_prompts(&mut palette, &["first"]);
        palette.help = true;

        press(&mut palette, &commands, KeyCode::Esc);

        assert!(!palette.help);
        assert!(!palette.rewind_active());
        assert!(!palette.rewind.esc_armed);

        let mut drawer = state();
        seed_prompts(&mut drawer, &["first"]);
        crate::board::open_board(&mut drawer);
        assert!(drawer.board.shown());

        press(&mut drawer, &commands, KeyCode::Esc);

        assert!(!drawer.board.open);
        assert!(!drawer.rewind_active());
        assert!(!drawer.rewind.esc_armed);
    }

    #[test]
    fn rewind_walks_older_and_newer_prompts_and_ignores_modifier_chords() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        seed_prompts(&mut state, &["first", "second", "third"]);

        double_escape(&mut state, &commands);
        assert_eq!(state.rewind.selected, 2);

        press(&mut state, &commands, KeyCode::Up);
        assert_eq!(state.rewind.selected, 1);

        press(&mut state, &commands, KeyCode::Char('k'));
        assert_eq!(state.rewind.selected, 0);

        press(&mut state, &commands, KeyCode::Char('k'));
        assert_eq!(state.rewind.selected, 0, "older clamped");

        press(&mut state, &commands, KeyCode::Down);
        assert_eq!(state.rewind.selected, 1);

        press(&mut state, &commands, KeyCode::Char('j'));
        assert_eq!(state.rewind.selected, 2);

        press(&mut state, &commands, KeyCode::Char('j'));
        assert_eq!(state.rewind.selected, 2, "newer clamped");

        for (code, modifiers) in [
            (KeyCode::Up, KeyModifiers::CONTROL),
            (KeyCode::Up, KeyModifiers::ALT),
            (KeyCode::Char('k'), KeyModifiers::CONTROL),
            (KeyCode::Char('k'), KeyModifiers::ALT),
        ] {
            press_with(&mut state, &commands, code, modifiers);
            assert_eq!(state.rewind.selected, 2, "{code:?} {modifiers:?}");
        }

        press(&mut state, &commands, KeyCode::Up);
        assert_eq!(state.rewind.selected, 1);

        for (code, modifiers) in [
            (KeyCode::Down, KeyModifiers::CONTROL),
            (KeyCode::Down, KeyModifiers::ALT),
            (KeyCode::Char('j'), KeyModifiers::CONTROL),
            (KeyCode::Char('j'), KeyModifiers::ALT),
        ] {
            press_with(&mut state, &commands, code, modifiers);
            assert_eq!(state.rewind.selected, 1, "{code:?} {modifiers:?}");
        }

        assert!(state.rewind_active());
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn rewind_enter_sends_the_selected_ordinal_and_exits() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        seed_prompts(&mut state, &["first", "second", "third"]);

        double_escape(&mut state, &commands);
        press(&mut state, &commands, KeyCode::Up);
        press(&mut state, &commands, KeyCode::Enter);

        assert_eq!(
            received.try_recv().unwrap(),
            TuiCommand::Rewind { user_index: 1 }
        );
        assert!(received.try_recv().is_err());
        assert!(!state.rewind_active());
        assert!(!state.rewind.esc_armed);
        assert_eq!(state.status, "rewinding…");
    }

    #[test]
    fn rewind_escape_cancels_and_disarms() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        seed_prompts(&mut state, &["first", "second"]);

        double_escape(&mut state, &commands);
        assert!(state.rewind_active());

        press(&mut state, &commands, KeyCode::Esc);

        assert!(!state.rewind_active());
        assert!(!state.rewind.esc_armed);
        assert_eq!(state.status, "rewind cancelled");
        assert!(received.try_recv().is_err());

        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.rewind.esc_armed);
        assert!(!state.rewind_active());
    }

    #[test]
    fn rewind_ctrl_c_quits_when_idle_and_cancels_a_running_turn() {
        let mut idle = state();
        let (commands, mut received) = crate::bridge::command_channel();
        seed_prompts(&mut idle, &["first", "second"]);
        double_escape(&mut idle, &commands);

        press_with(
            &mut idle,
            &commands,
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        );

        assert!(!idle.rewind_active());
        assert!(idle.should_quit);
        assert!(received.try_recv().is_err());

        let mut busy = state();
        seed_prompts(&mut busy, &["first", "second"]);
        double_escape(&mut busy, &commands);
        busy.busy = true;

        press_with(
            &mut busy,
            &commands,
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        );

        assert!(!busy.rewind_active());
        assert!(!busy.should_quit);
        assert_eq!(busy.status, "cancelling…");
        assert!(matches!(received.try_recv(), Ok(TuiCommand::CancelAll)));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn rewind_ignores_other_keys() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        seed_prompts(&mut state, &["first", "second"]);
        double_escape(&mut state, &commands);

        for code in [
            KeyCode::Char('x'),
            KeyCode::Tab,
            KeyCode::Backspace,
            KeyCode::PageUp,
            KeyCode::Char('?'),
        ] {
            press(&mut state, &commands, code);
            assert!(state.rewind_active(), "{code:?} closed rewind");
            assert_eq!(state.rewind.selected, 1, "{code:?} moved the selection");
        }

        assert_eq!(state.input(), "");
        assert_eq!(state.status, "rewind to message 2/2");
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn question_and_plan_overlays_take_precedence_over_rewind_keys() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        seed_prompts(&mut state, &["first", "second"]);
        double_escape(&mut state, &commands);
        assert_eq!(state.rewind.selected, 1);

        state.overlays.question = Some(QuestionProgress::begin(question_request()));

        press(&mut state, &commands, KeyCode::Down);

        assert_eq!(state.rewind.selected, 1, "the question lost Down");
        assert_eq!(
            state.overlays.question.as_ref().unwrap().highlight,
            1,
            "the question did not move"
        );

        press(&mut state, &commands, KeyCode::Esc);

        assert!(state.overlays.question.is_none());
        assert_eq!(state.status, "question cancelled");
        assert!(
            state.rewind_active(),
            "cancelling the question closed rewind"
        );
        assert!(received.try_recv().is_err());

        state.overlays.plan_choice = Some(PlanChoice {
            plan: "ship it".to_owned(),
            highlight: 0,
        });

        press(&mut state, &commands, KeyCode::Down);

        assert_eq!(state.rewind.selected, 1);
        assert_eq!(state.overlays.plan_choice.as_ref().unwrap().highlight, 1);

        press(&mut state, &commands, KeyCode::Esc);

        assert!(state.overlays.plan_choice.is_none());
        assert_eq!(state.status, "staying in plan mode");
        assert!(state.rewind_active());

        press(&mut state, &commands, KeyCode::Up);
        assert_eq!(state.rewind.selected, 0);
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn opening_a_member_keeps_rewind_selection_intact() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        seed_prompts(&mut state, &["first", "second"]);
        double_escape(&mut state, &commands);

        open_member(&mut state);
        assert!(state.member.is_some());
        assert!(state.rewind_active());

        press(&mut state, &commands, KeyCode::Up);
        assert_eq!(state.rewind.selected, 0);

        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(
            received.try_recv().unwrap(),
            TuiCommand::Rewind { user_index: 0 }
        );
        assert!(!state.rewind_active());
    }
}
