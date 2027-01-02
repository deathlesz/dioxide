//! Composer and global key handling: the bindings that are not owned by a modal
//! surface, plus what `Enter` does with the composer's contents.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::bridge::TuiCommand;
use crate::question::PendingQuestion;
use crate::state::AppState;
use dx_session::runtime::SkillDelivery;

use super::modals::{
    handle_login_key, handle_palette_key, handle_picker_key, handle_plan_choice_key,
    handle_reasoning_picker_key, handle_session_picker_key, open_palette,
};
use super::onboarding::handle_onboarding_key;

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

    // A key pressed between a mouse down and release means that press is no
    // longer a plain transcript click.
    state.active_transcript_mut().cancel_row_press();

    // Any handled key that is not the second consecutive idle `Esc` breaks the
    // arm, so the flag is consumed here and only the `Esc` branch below can
    // raise it again. A key a modal or popup takes never reaches that branch,
    // which is what keeps them out of rewind mode.
    let esc_armed = if state.rewind_active() {
        false
    } else {
        std::mem::take(&mut state.rewind.esc_armed)
    };

    if state.help && (state.overlays.question.is_some() || state.overlays.plan_choice.is_some()) {
        state.invalidate_palette();
    }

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
        if key.code == KeyCode::F(2) {
            return;
        }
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

    if let Some(step) = state.onboarding.as_ref().map(|onboarding| onboarding.step) {
        handle_onboarding_key(state, key, commands, step);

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

    // Focus mode owns F2, Up/Down and Enter once overlays and the completion
    // popup have had their turn, and before history recall or editor motion.
    // F2 toggles focus: entering picks the bottommost visible group (or its
    // containing ancestor), pressing it again exits and restores follow mode.
    if !state.completion_visible() && state.btw.panel.is_none() && !control && !alt {
        if key.code == KeyCode::F(2) {
            if state.active_transcript().focus.is_some() {
                state.active_transcript_mut().exit_focus();
                state.set_status("focus exited".to_owned());
            } else if let Some(target) = state.active_transcript().default_focus.clone()
                && state.active_transcript_mut().enter_focus(target)
            {
                state.set_status("focus".to_owned());
            }

            return;
        }
        if state.active_transcript().focus.is_some() {
            match key.code {
                KeyCode::Up => {
                    state.active_transcript_mut().move_focus(false);

                    return;
                }
                KeyCode::Down => {
                    state.active_transcript_mut().move_focus(true);

                    return;
                }
                KeyCode::Enter => {
                    if let Some(focus) = state.active_transcript().focus.clone() {
                        if let Some(action) = state.active_transcript().visible_focus_action(&focus)
                        {
                            state.activate_row(action, commands);
                        } else {
                            state.active_transcript_mut().exit_focus();
                            state.set_status("focus exited".to_owned());
                        }
                    }

                    return;
                }
                _ => {}
            }
        }
    }

    // ↑/↓ recall prompts on a one-line composer. An active recall keeps
    // cycling even once a restored multi-line prompt made the composer
    // multi-line, because otherwise one press would end the walk.
    if matches!(key.code, KeyCode::Up | KeyCode::Down)
        && (state.history.index.is_some() || !state.input().contains('\n'))
        && !state.completion_visible()
    {
        if key.code == KeyCode::Up
            && state.history_needs_load()
            && commands.send(TuiCommand::LoadHistory).is_ok()
        {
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

    // Recall, completion and multiline editing take precedence over the drawer.
    if key.code == KeyCode::Down
        && !state.input().contains('\n')
        && !state.completion_visible()
        && let Some(view) = state.down_view()
    {
        state.open_drawer(view, commands);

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

                // Slash rows fall through to the Enter path below, which
                // resolves the highlighted completion once and activates it.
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
            if state.busy_indicator() || state.member_compacting() {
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
            if state.input().trim().starts_with('/') {
                submit_slash_command_with_delivery(state, commands, SkillDelivery::FollowUp);
            } else {
                deliver_composer(state, commands, ComposerIntent::Queue);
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
                state.refuse(message);
            } else {
                let _ = commands.send(TuiCommand::SetMode(next));
                state.set_status(format!("{} mode requested", next.label()));
            }
        }
        KeyCode::Char('?') if !control && !alt => {
            if state.input_editor().is_empty() {
                open_palette(state, commands);
            } else {
                apply_edit(state, commands, crate::edit::Edit::Insert('?'));
            }
        }
        KeyCode::Esc => {
            if state.active_transcript().selection.is_some() {
                state.active_transcript_mut().selection = None;
                state.set_status("selection cleared".to_owned());
            } else if state.active_transcript().focus.is_some() {
                state.active_transcript_mut().exit_focus();
                state.set_status("focus exited".to_owned());
            } else if state.member_compacting() && state.input().is_empty() {
                let agent = state.member.as_ref().map(|member| member.agent.clone());
                if let Some(agent) = agent {
                    let _ = commands.send(TuiCommand::CancelMemberCompaction { agent });
                    state.set_status("cancelling…".to_owned());
                }
            } else if state.member.is_some() && state.input().is_empty() {
                state.back(commands);
            } else if state.busy_indicator() {
                // Esc interrupts the coordinator's own turn only: the members
                // keep working, and Ctrl-C is how they are stopped with it.
                let _ = commands.send(TuiCommand::Cancel);
                state.set_status("cancelling…".to_owned());
            } else if !state.input_editor().is_empty() {
                if let Some(removed) = state.abandon_prefill() {
                    for id in removed {
                        let _ = commands.send(TuiCommand::RemoveAttachment { id });
                    }
                } else {
                    clear_draft(state, commands);
                }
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

        if state.busy_indicator() {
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
                state.clear_notice();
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
                    state.refuse(message);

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

                state.discard_prefill();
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
    state.refuse(message.clone());
    state
        .active_transcript_mut()
        .entries
        .push(crate::state::Entry::Info(message));
    state.active_transcript_mut().jump_to_latest();
}

/// Remove the draft and tell the driver to forget exactly the images it held.
fn clear_draft(state: &mut AppState, commands: &crate::bridge::TuiCommandSender) {
    state.discard_prefill();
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
        submit_slash_command(state, commands);

        return;
    }

    deliver_composer(state, commands, ComposerIntent::Submit);
}

/// Resolve and activate a slash command from the composer, preserving the draft
/// and its attachments when the buffer cannot form a valid invocation.
fn submit_slash_command(state: &mut AppState, commands: &crate::bridge::TuiCommandSender) {
    submit_slash_command_with_delivery(state, commands, SkillDelivery::Enter);
}

fn submit_slash_command_with_delivery(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    delivery: SkillDelivery,
) {
    let input = state.input();
    let text = input.trim().to_owned();
    let (command_name, _) = crate::commands::split_slash_input(&text);
    let is_skill_command = command_name == "/skill" || command_name.starts_with("/skill:");
    let selected = state.selected_completion();
    // Keep the raw buffer so `/model ` and `/resume ` retain the trailing
    // whitespace that says the selected argument is intentional.
    let decision = crate::commands::resolve_command(state, &input, selected.as_ref());
    let deferred_skill = is_skill_command && !state.skills_loaded();

    if is_skill_command {
        let target = state.skill_target();
        let validate = !matches!(target, crate::state::SkillTarget::Root)
            || matches!(decision, crate::commands::CommandDecision::Run(_));
        if validate
            && let Err(message) = super::commands::validate_skill_target(state, delivery, None)
        {
            state.refuse(message);

            return;
        }
    }

    let cleared_draft =
        if matches!(decision, crate::commands::CommandDecision::Run(_)) && !deferred_skill {
            // Keep pending images in the draft and clear only the typed command
            // text; `/attach` can then accumulate images and `/model` can switch
            // to a vision route. A skill command waiting for its catalog keeps the
            // original draft until the deferred activation is validated.
            let draft = state.input_editor().clone();
            state.set_input(String::new());
            state.clear_notice();
            Some(draft)
        } else {
            None
        };

    super::commands::activate_command_with_delivery(state, commands, decision, delivery);

    // A command that passed resolution can still be refused locally (an empty
    // catalog, an active swarm, ...). Give the user their draft back so it can
    // be corrected instead of quietly discarding what they typed.
    if let Some(draft) = cleared_draft
        && state.refusal_notice.is_some()
    {
        state.restore_skill_draft(draft);
    }
}

#[cfg(test)]
mod tests {
    use dx_core::event::{
        AgentEvent, EventIdentity, HistoryEntry, HistoryIdentity, HistoryRole, OccurrenceId,
        SkillInvocation, SnapshotBoundary,
    };
    use dx_core::policy::Mode;
    use dx_core::subagent::ChildStatus;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tokio::sync::mpsc;

    use dx_session::runtime::requests::MemberHistoryContext;

    use super::handle_key;
    use crate::board::Pane;
    use crate::bridge::{AgentView, TuiCommand, UiControl, UiEvent};
    use crate::question::QuestionProgress;
    use crate::run::commands::run_command;
    use crate::run::test_support::{
        draw, live_swarm, load_sessions, load_skills, press, press_with, question_request, row,
        session, skill, state, type_text,
    };
    use crate::state::{
        AppState, CardPlacement, Entry, PlanChoice, Point, PreviewKind, PreviewNestedCall, RowKey,
        Selection, ToolPreview, ViewKey,
    };

    #[test]
    fn full_ingress_keeps_prompt_and_skill_drafts_without_awaiting() {
        for draft in ["send this", "/skill:review check this"] {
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

    /// Whether a route refusal reached the visible notice row.
    fn refusal_is_visible(state: &AppState) -> bool {
        state
            .refusal_notice
            .as_deref()
            .is_some_and(|notice| notice.contains("normal coordinator prompt"))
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
        assert!(state.status.contains("/swarm finish"), "{}", state.status);
        assert!(!state.status.contains("audit"), "{}", state.status);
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
    fn history_load_retries_after_a_refused_request_and_a_failed_read() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        while commands.send(TuiCommand::ListSessions).is_ok() {}
        press(&mut state, &commands, KeyCode::Up);

        assert!(
            state.history_needs_load(),
            "a refused history request must stay retryable"
        );
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ListSessions)));

        press(&mut state, &commands, KeyCode::Up);
        assert!(!state.history_needs_load());
        let mut load_requests = 0;
        while let Ok(command) = received.try_recv() {
            if command == TuiCommand::LoadHistory {
                load_requests += 1;
            }
        }
        assert_eq!(load_requests, 1);

        state.apply_history(crate::bridge::HistorySnapshot {
            loaded: false,
            prompts: Vec::new(),
        });
        assert!(
            state.history_needs_load(),
            "a failed read must release the pending request"
        );
        press(&mut state, &commands, KeyCode::Up);
        assert_eq!(received.try_recv(), Ok(TuiCommand::LoadHistory));
        assert!(!state.history_needs_load());

        state.apply_history(crate::bridge::HistorySnapshot {
            loaded: true,
            prompts: Vec::new(),
        });
        assert!(!state.history_needs_load());
        press(&mut state, &commands, KeyCode::Up);
        assert!(received.try_recv().is_err());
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
            context_limit: None,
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
            context_limit: None,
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
    fn drawer_tabs_drop_confirmation_when_processes_disappear() {
        use crate::state::DownView::*;
        let mut state = state();
        let (commands, _) = crate::bridge::command_channel();
        swarm(&mut state, dx_core::swarm::SwarmPhase::Live);
        state.select_drawer(Processes, &commands);
        state.activity.confirm = Some("gone".into());
        state.reconcile_drawer(&commands);
        assert_eq!(state.drawer_view(), Some(Board));
        press(&mut state, &commands, KeyCode::Right);
        assert_eq!(state.drawer_view(), Some(Agents));
        state.swarm = None;
        state.reconcile_drawer(&commands);
        assert_eq!(state.drawer_view(), None);
    }

    #[test]
    fn drawer_tabs_remember_selection_without_stealing_focus() {
        use crate::state::DownView::*;
        let mut state = state();
        let (commands, _) = crate::bridge::command_channel();
        sleeping_agent(&mut state);
        press(&mut state, &commands, KeyCode::Down);
        swarm(&mut state, dx_core::swarm::SwarmPhase::Finished);
        state.reconcile_drawer(&commands);
        assert_eq!(state.drawer_view(), Some(Agents));
        assert_eq!(state.drawer_tabs(), [Board, Agents]);
        press(&mut state, &commands, KeyCode::Left);
        assert_eq!(state.drawer_view(), Some(Board));
        press(&mut state, &commands, KeyCode::BackTab);
        press(&mut state, &commands, KeyCode::Esc);
        press(&mut state, &commands, KeyCode::Down);
        assert_eq!(state.drawer_view(), Some(Agents));
        press(&mut state, &commands, KeyCode::Esc);
        run_command(&mut state, &commands, "/tasks");
        assert_eq!(state.drawer_tabs(), [Board, Agents, Tasks]);
        press(&mut state, &commands, KeyCode::Tab);
        assert_eq!(state.drawer_view(), Some(Board));
        press(&mut state, &commands, KeyCode::Esc);
        assert_eq!(state.drawer_tabs(), [Board, Agents]);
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
                Drawer::Board,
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
        for label in ["Login", "LiteLLM", "OpenRouter", "OpenCode Go", "ChatGPT"] {
            assert!(all.contains(label), "{all}");
        }
        for removed in [
            "Sign in",
            "API key",
            "sign-in",
            "endpoint + API key",
            "subscription",
        ] {
            assert!(!all.contains(removed), "{removed} in {all}");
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
    fn drawer_routes_select_the_requested_tab() {
        let mut state = state();
        let (commands, _) = crate::bridge::command_channel();
        state.processes.views.push(crate::bridge::ProcessView {
            session_generation: 0,
            name: None,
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
        assert_eq!(drawer(&state), Drawer::Activity);
        assert!(!draw_screen(&mut state, 48, 14).contains("No subagents"));
        press(&mut state, &commands, KeyCode::Esc);
        sleeping_agent(&mut state);
        swarm(&mut state, dx_core::swarm::SwarmPhase::Live);
        for (command, shown, hidden) in [
            ("/agents", "worker", "watch"),
            ("/process", "watch", "worker"),
        ] {
            run_command(&mut state, &commands, command);
            let screen = draw_screen(&mut state, 80, 24);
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
        assert!(
            !state.status.contains("audit"),
            "the lock leaked the generated swarm name: {}",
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
    fn enter_rejects_invalid_commands_without_consuming_the_draft() {
        let cases = [
            ("/model a b", "usage: /model"),
            ("/resume id extra", "usage: /resume"),
            ("/reasoning high extra", "usage: /reasoning"),
            ("/process list", "usage: /process"),
            ("/plan foo", "usage: /plan"),
            ("/coding alias policy", "usage: /code"),
            ("/skill review", "unknown command /skill"),
            ("/skill:review value", "usage: /skill:review"),
            ("/skill:missing", "usage: /skill:<name>"),
            ("/sessions", "unknown command /sessions"),
        ];

        for (typed, expected) in cases {
            let mut state = state();
            let (commands, mut received) = crate::bridge::command_channel();

            load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
            type_text(&mut state, &commands, typed);
            press(&mut state, &commands, KeyCode::Enter);

            assert!(received.try_recv().is_err(), "{typed}: a command was sent");
            assert_eq!(state.input(), typed, "{typed}: draft lost");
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
    fn local_refusals_render_in_the_notice_row() {
        let notice = |state: &mut AppState, expected: &str, label: &str| {
            let screen = draw_screen(state, 100, 30);

            assert!(
                screen.contains(expected),
                "{label}: refusal missing from screen:\n{screen}"
            );
        };

        // Multi-select Done with nothing checked explains why it did not submit.
        let mut state = fresh_state();
        let (commands, _received) = crate::bridge::command_channel();
        let mut progress = QuestionProgress::begin(dx_core::question::QuestionRequest {
            questions: vec![dx_core::question::Question {
                header: "Scope".to_owned(),
                question: "Which files?".to_owned(),
                options: vec![
                    dx_core::question::QuestionOption {
                        label: "a.rs".to_owned(),
                        description: "first".to_owned(),
                        preview: None,
                    },
                    dx_core::question::QuestionOption {
                        label: "b.rs".to_owned(),
                        description: "second".to_owned(),
                        preview: None,
                    },
                ],
                multi_select: true,
            }],
        });
        progress.highlight = 3;
        state.overlays.question = Some(progress);
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.status, "choose at least one option");
        notice(
            &mut state,
            "choose at least one option",
            "question multi-select",
        );

        // Review cannot submit while a question is unanswered.
        let mut state = fresh_state();
        let (commands, _received) = crate::bridge::command_channel();
        let mut progress = QuestionProgress::begin(dx_core::question::QuestionRequest {
            questions: vec![dx_core::question::Question {
                header: "Scope".to_owned(),
                question: "Which file?".to_owned(),
                options: vec![dx_core::question::QuestionOption {
                    label: "a.rs".to_owned(),
                    description: "first".to_owned(),
                    preview: None,
                }],
                multi_select: false,
            }],
        });
        progress.index = progress.request.questions.len();
        state.overlays.question = Some(progress);
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.status, "answer every question first");
        notice(&mut state, "answer every question first", "question review");

        // A stale member target refuses the skill locally and keeps the draft.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.agents.views = vec![roster_agent("a", "alpha", ChildStatus::Sleeping)];
        load_skills(&mut state, vec![skill("review", "root review", None)]);
        state.show_member("a", &commands);
        while received.try_recv().is_ok() {}
        load_skills_for_target(
            &mut state,
            Some("a"),
            2,
            vec![skill("review", "A review", None)],
        );
        state.agents.views[0].status = ChildStatus::Removed;
        type_text(&mut state, &commands, "/skill:review");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(sent(&mut received).is_empty());
        assert_eq!(state.input(), "/skill:review");
        notice(
            &mut state,
            "cannot invoke skill: @alpha is no longer available; nothing was sent",
            "stale skill target",
        );

        // A member follow-up skill is refused with its reason visible.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.agents.views = vec![roster_agent("a", "alpha", ChildStatus::Sleeping)];
        state.show_member("a", &commands);
        while received.try_recv().is_ok() {}
        load_skills_for_target(
            &mut state,
            Some("a"),
            2,
            vec![crate::run::test_support::value_skill(
                "review", "A review", None,
            )],
        );
        type_text(&mut state, &commands, "/skill:review src");
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        );
        assert!(sent(&mut received).is_empty());
        assert_eq!(state.input(), "/skill:review src");
        notice(
            &mut state,
            "follow-up queue is not supported for @alpha",
            "member skill follow-up",
        );

        // Empty catalog /model refuses and restores the command for correction.
        let mut state = fresh_state();
        let (commands, _received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/model");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/model");
        assert_eq!(state.status, "no discovered models; use /model <id>");
        notice(
            &mut state,
            "no discovered models; use /model <id>",
            "empty model catalog",
        );

        // Swarm start while active, budget without a swarm, a budget below the
        // spend, and finish without a swarm all show their explanation and
        // restore the typed draft.
        let mut state = fresh_state();
        let (commands, _received) = crate::bridge::command_channel();
        live_swarm(&mut state);
        type_text(&mut state, &commands, "/swarm start audit the parser");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/swarm start audit the parser");
        notice(
            &mut state,
            "a swarm is active; finish it with /swarm finish first",
            "swarm start while active",
        );

        let mut state = fresh_state();
        let (commands, _received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/swarm budget 5");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/swarm budget 5");
        notice(&mut state, "no active swarm to budget", "budget no swarm");

        let mut state = fresh_state();
        let (commands, _received) = crate::bridge::command_channel();
        live_swarm(&mut state);
        state.apply_event(AgentEvent::SwarmBudget {
            name: "audit".to_owned(),
            budget_usd: "5".to_owned(),
            spent_usd: "3".to_owned(),
            exhausted: false,
        });
        type_text(&mut state, &commands, "/swarm budget 2");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/swarm budget 2");
        notice(
            &mut state,
            "the swarm already spent $3.00; the budget cannot go below that",
            "budget below spend",
        );

        let mut state = fresh_state();
        let (commands, _received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/swarm finish");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/swarm finish");
        notice(&mut state, "no active swarm to finish", "finish no swarm");

        // A rejected member turn admission is shown in the member view.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.set_input("hello");
        press(&mut state, &commands, KeyCode::Enter);
        let admission = match sent(&mut received).as_slice() {
            [
                TuiCommand::Submit {
                    admission: Some(admission),
                    ..
                },
            ] => *admission,
            other => panic!("no admission in {other:?}"),
        };
        open_member(&mut state);
        state.apply_event(UiControl::TurnRejected {
            admission,
            epoch: state.session_epoch(),
            agent: None,
            message: "member cannot take this turn".to_owned(),
        });
        assert!(state.status.contains("turn refused"));
        notice(
            &mut state,
            "turn refused: member cannot take this turn",
            "member turn refused",
        );

        // A rejected member skill admission restores its draft and explains it.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.agents.views = vec![roster_agent("a", "alpha", ChildStatus::Sleeping)];
        state.show_member("a", &commands);
        while received.try_recv().is_ok() {}
        load_skills_for_target(
            &mut state,
            Some("a"),
            2,
            vec![skill("review", "A review", None)],
        );
        type_text(&mut state, &commands, "/skill:review");
        press(&mut state, &commands, KeyCode::Enter);
        let admission = match sent(&mut received).as_slice() {
            [
                TuiCommand::ActivateSkill {
                    admission: Some(admission),
                    ..
                },
            ] => *admission,
            other => panic!("no skill admission in {other:?}"),
        };
        state.apply_event(UiControl::TurnRejected {
            admission,
            epoch: 1,
            agent: Some("a".to_owned()),
            message: "target was removed".to_owned(),
        });
        assert_eq!(state.input(), "/skill:review");
        notice(
            &mut state,
            "skill not loaded: target was removed",
            "member skill refused",
        );

        // Bridge queue refusal shares the same visible notice row.
        let mut state = fresh_state();
        state.refuse("input queue full; command refused");
        notice(
            &mut state,
            "input queue full; command refused",
            "input queue full",
        );
    }

    #[test]
    fn enter_on_an_empty_command_argument_uses_the_bare_action() {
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

        assert_eq!(skill_state.status, "loading skill review…");
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::ActivateSkill { invocation, .. })
                if invocation == dx_core::event::SkillInvocation::new("review", None)
        ));
        assert!(skill_state.busy);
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
            skill: None,
            skill_truncated: false,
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
        type_text(&mut state, &commands, "/skill:rev");

        assert!(state.completion_visible());

        press(&mut state, &commands, KeyCode::Tab);

        assert_eq!(state.input(), "/skill:review");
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
    fn process_command_offers_no_slash_arguments() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        type_text(&mut state, &commands, "/process ");

        assert!(state.completions.items.is_empty());
        assert!(!state.completion_visible());
    }

    #[test]
    fn rejected_commands_preserve_editor_state() {
        let rejected = [
            ("/bogus", "unknown command /bogus"),
            ("/sessions", "unknown command /sessions"),
            ("/process list", "usage: /process"),
            ("/process view process-1", "usage: /process"),
            ("/process stop process-1", "usage: /process"),
            ("/plan extra", "usage: /plan"),
            ("/model a b", "usage: /model [route:model-id]"),
            ("/resume id extra", "usage: /resume [session-id]"),
            ("/reasoning high extra", "usage: /reasoning [level]"),
            ("/reasoning loud", "invalid reasoning level"),
            ("/login nope", "usage: /login"),
            ("/login opencode go", "usage: /login"),
            ("/logout nope", "usage: /logout"),
            ("/help extra", "usage: /help"),
            ("/usage extra", "usage: /usage"),
            ("/swarm budget", "usage: /swarm budget <usd>"),
            ("/swarm start", "usage: /swarm"),
            ("/swarm board now", "usage: /swarm"),
            ("/swarm budget free", "not a dollar amount"),
            ("/skill review", "unknown command /skill"),
            ("/skill:missing", "unknown skill missing"),
            ("/skill:review value", "takes no value"),
        ];

        for key in [KeyCode::Enter, KeyCode::Char('q')] {
            let control = key == KeyCode::Char('q');

            for (typed, expected) in rejected {
                let mut state = state();
                load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
                state.record_prompt("earlier prompt");
                state
                    .transcript
                    .entries
                    .push(Entry::Assistant("transcript".to_owned()));
                state.transcript.selection = Some(Selection {
                    anchor: Point { line: 0, column: 0 },
                    focus: Point { line: 0, column: 2 },
                    dragging: false,
                    click_ms: 0,
                    clicks: 0,
                });
                state.apply_event(UiControl::AttachmentAdded {
                    path: "/state/one.png".to_owned(),
                    media_type: "image/png".to_owned(),
                    width: 1,
                    height: 1,
                    bytes: 3,
                });
                state.set_input(typed);
                state.refresh_completions();
                let cursor = state.input_editor().len().saturating_sub(1);
                state.input.set_cursor(cursor);

                let (commands, mut received) = crate::bridge::command_channel();
                let before_input = state.input();
                let before_cursor = state.input_editor().cursor();
                let before_attachments = state.input_editor().attachment_ids();
                let before_history = state.history.live.clone();
                let before_entries = state.transcript.entries.clone();
                let before_selection = state.transcript.selection;
                let before_queue = state.queue.items.clone();
                let before_steering = state.pending_steering().to_vec();

                if control {
                    press_with(
                        &mut state,
                        &commands,
                        KeyCode::Char('q'),
                        KeyModifiers::CONTROL,
                    );
                } else {
                    press(&mut state, &commands, KeyCode::Enter);
                }

                let label = format!("{key:?} {typed}");

                assert!(
                    received.try_recv().is_err(),
                    "{label}: an outgoing event was sent"
                );
                assert_eq!(state.input(), before_input, "{label}: text changed");
                assert_eq!(
                    state.input_editor().cursor(),
                    before_cursor,
                    "{label}: cursor changed"
                );
                assert_eq!(
                    state.input_editor().attachment_ids(),
                    before_attachments,
                    "{label}: images changed"
                );
                assert!(!state.input_editor().attachments().is_empty(), "{label}");
                assert_eq!(
                    state.history.live, before_history,
                    "{label}: history changed"
                );
                assert_eq!(
                    state.transcript.entries, before_entries,
                    "{label}: transcript changed"
                );
                assert_eq!(
                    state.transcript.selection, before_selection,
                    "{label}: selection changed"
                );
                assert_eq!(state.queue.items, before_queue, "{label}: queue changed");
                assert_eq!(
                    state.pending_steering(),
                    before_steering,
                    "{label}: steering changed"
                );
                assert!(!state.busy, "{label}: a turn started");
                assert!(!state.activity.open, "{label}: a drawer opened");
                assert!(
                    state.status.contains(expected),
                    "{label}: hint {:?} does not contain {expected:?}",
                    state.status
                );
            }
        }

        // Missing required arguments prefill their canonical prefix and explain
        // what was omitted, without consuming images or sending anything.
        for (typed, prefix, hint) in [
            ("/btw", "/btw ", "usage: /btw <question>"),
            ("/attach", "/attach ", "usage: /attach <path>"),
            ("/logout", "/logout ", "usage: /logout <provider>"),
        ] {
            let mut state = state();
            state.apply_event(UiControl::AttachmentAdded {
                path: "/state/one.png".to_owned(),
                media_type: "image/png".to_owned(),
                width: 1,
                height: 1,
                bytes: 3,
            });
            let (commands, mut received) = crate::bridge::command_channel();

            state.set_input(typed);
            state.refresh_completions();
            press(&mut state, &commands, KeyCode::Enter);

            assert_eq!(state.input(), prefix, "{typed}");
            assert_eq!(state.input_editor().attachments().len(), 1, "{typed}");
            assert!(state.status.starts_with(hint), "{typed}: {}", state.status);
            assert!(received.try_recv().is_err(), "{typed}: sent a command");
        }

        // `/swarm` is a board when active, a task prefix otherwise; budget
        // needs an amount and travels to the driver once valid.
        let mut inactive = state();
        let (commands, mut received) = crate::bridge::command_channel();
        inactive.set_input("/swarm");
        inactive.refresh_completions();
        press(&mut inactive, &commands, KeyCode::Enter);
        assert_eq!(inactive.input(), "/swarm ");
        assert!(inactive.status.starts_with("usage: /swarm"));
        assert!(!inactive.board.open);
        assert!(received.try_recv().is_err());

        let mut active = state();
        live_swarm(&mut active);
        let (commands, mut received) = crate::bridge::command_channel();
        active.set_input("/swarm");
        active.refresh_completions();
        press(&mut active, &commands, KeyCode::Enter);
        assert!(active.board.open);
        assert_eq!(active.input(), "");
        assert!(received.try_recv().is_err());

        let mut budget = state();
        live_swarm(&mut budget);
        let (commands, mut received) = crate::bridge::command_channel();
        budget.set_input("/swarm budget 7");
        budget.refresh_completions();
        press(&mut budget, &commands, KeyCode::Enter);
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Swarm(crate::bridge::SwarmCommand::Budget { usd })) if usd == "7"
        ));
        assert_eq!(budget.input(), "");

        let mut missing_budget = state();
        let (commands, mut received) = crate::bridge::command_channel();
        missing_budget.set_input("/swarm budget");
        missing_budget.refresh_completions();
        press(&mut missing_budget, &commands, KeyCode::Enter);
        assert_eq!(missing_budget.input(), "/swarm budget");
        assert!(missing_budget.status.contains("usage: /swarm budget <usd>"));
        assert!(received.try_recv().is_err());

        // `/process` still opens the drawer; `/process list` is rejected before
        // it can issue a request.
        let mut process = state();
        let (commands, mut received) = crate::bridge::command_channel();
        process.set_input("/process");
        process.refresh_completions();
        press(&mut process, &commands, KeyCode::Enter);
        assert!(process.activity.open);
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ProcessList)));
        assert_eq!(process.input(), "");

        let mut process_list = state();
        let (commands, mut received) = crate::bridge::command_channel();
        process_list.set_input("/process list");
        process_list.refresh_completions();
        press(&mut process_list, &commands, KeyCode::Enter);
        assert!(!process_list.activity.open);
        assert!(received.try_recv().is_err());

        // `/resume` still refreshes discovery and opens its picker after
        // `/sessions` was removed.
        let mut resume = state();
        load_sessions(
            &mut resume,
            vec![session("session-alpha", "fix the picker", 30)],
        );
        let (commands, mut received) = crate::bridge::command_channel();
        resume.set_input("/resume");
        resume.refresh_completions();
        press(&mut resume, &commands, KeyCode::Enter);
        assert_eq!(resume.sessions.picker, Some(0));
        assert_eq!(resume.status, "resume session");
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ListSessions)));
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
                context_limit: None,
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
        assert!(!screen.contains("→ @worker"), "{screen}");
        let destination = screen
            .lines()
            .find(|row| row.contains("@worker"))
            .unwrap_or_else(|| panic!("no visible recipient: {screen}"));
        let destination_at = destination.find("@worker").expect("the recipient");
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

        assert!(report.contains("swarm · live"), "{report}");
        assert!(!report.contains("audit"), "{report}");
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
        assert!(!state.status.contains("audit"), "{}", state.status);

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
            state.status.contains("already spent $3.00"),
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
        assert!(state.status.contains("finishing swarm"), "{}", state.status);
        assert!(!state.status.contains("audit"), "{}", state.status);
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
        // confirms the journaled message.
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
            skill: None,
            skill_truncated: false,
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
                .refusal_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("still settling")),
            "the deferred-submit refusal was not recorded"
        );
        let screen = draw_screen(&mut state, 100, 30);
        assert!(
            screen.contains("still settling"),
            "the deferred-submit refusal was not rendered:\n{screen}"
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
    fn escape_and_ctrl_c_interrupt_the_compacting_loader() {
        let mut escape = state();
        let (commands, mut received) = crate::bridge::command_channel();
        escape.apply_event(dx_core::event::AgentEvent::CompactionStarted {
            estimated_tokens: 50_000,
            context_limit: 128_000,
        });

        press(&mut escape, &commands, KeyCode::Esc);

        assert!(matches!(received.try_recv(), Ok(TuiCommand::Cancel)));
        assert_eq!(escape.status, "cancelling…");

        let mut ctrl_c = state();
        let (commands, mut received) = crate::bridge::command_channel();
        ctrl_c.apply_event(dx_core::event::AgentEvent::CompactionStarted {
            estimated_tokens: 50_000,
            context_limit: 128_000,
        });

        press_with(
            &mut ctrl_c,
            &commands,
            KeyCode::Char('c'),
            KeyModifiers::CONTROL,
        );

        assert!(matches!(received.try_recv(), Ok(TuiCommand::CancelAll)));
        assert!(!ctrl_c.should_quit);
        assert_eq!(ctrl_c.status, "cancelling…");
    }

    #[test]
    fn escape_and_ctrl_c_interrupt_a_member_compaction_loader() {
        for ctrl_c in [false, true] {
            let mut state = state();
            let (commands, mut received) = crate::bridge::command_channel();
            open_member(&mut state);
            let agent = state.member.as_ref().expect("member view").agent.clone();
            state.member.as_mut().expect("member view").compacting =
                Some(std::time::Instant::now());
            let mut layout = crate::ui::TranscriptLayout::default();
            let footer = focus_fixture_draw(&mut state, &mut layout, 70, 24);
            assert!(footer.contains("esc cancel"), "{footer}");

            if ctrl_c {
                press_with(
                    &mut state,
                    &commands,
                    KeyCode::Char('c'),
                    KeyModifiers::CONTROL,
                );
                assert!(matches!(received.try_recv(), Ok(TuiCommand::CancelAll)));
            } else {
                press(&mut state, &commands, KeyCode::Esc);
                assert!(matches!(
                    received.try_recv(),
                    Ok(TuiCommand::CancelMemberCompaction { agent: target }) if target == agent
                ));
                assert!(state.member.is_some(), "Esc closed the member");
            }
            assert!(!state.should_quit);
            assert_eq!(state.status, "cancelling…");
        }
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

    #[test]
    fn surface_keys_stay_with_their_surfaces() {
        use crate::state::{UsagePanelScope, UsageSection};

        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.set_input("draft");
        state.open_usage_panel(&commands);
        while received.try_recv().is_ok() {}

        press(&mut state, &commands, KeyCode::Right);
        assert_eq!(state.usage_panel_section(), Some(UsageSection::Models));
        press(&mut state, &commands, KeyCode::Char('s'));
        assert_eq!(state.usage_panel_scope(), Some(UsagePanelScope::AllTime));
        press(&mut state, &commands, KeyCode::Esc);
        assert!(!state.usage_panel_open());
        assert_eq!(state.input(), "draft");
        while received.try_recv().is_ok() {}

        state.overlays.question = Some(QuestionProgress::begin(question_request()));
        press(&mut state, &commands, KeyCode::Down);
        assert_eq!(state.overlays.question.as_ref().unwrap().highlight, 1);
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.overlays.question.is_none());
        assert!(received.try_recv().is_err());

        state.overlays.plan_choice = Some(PlanChoice {
            plan: "ship it".to_owned(),
            highlight: 0,
        });
        press(&mut state, &commands, KeyCode::Down);
        assert_eq!(state.overlays.plan_choice.as_ref().unwrap().highlight, 1);
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.overlays.plan_choice.is_none());
        assert!(received.try_recv().is_err());

        state.processes.views = vec![crate::bridge::ProcessView {
            session_generation: 0,
            name: None,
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
        }];
        run_command(&mut state, &commands, "/process");
        while received.try_recv().is_ok() {}
        press(&mut state, &commands, KeyCode::Char('s'));
        assert_eq!(state.activity.confirm.as_deref(), Some("process-1"));
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(
            received.try_recv(),
            Ok(TuiCommand::ProcessStop("process-1".to_owned()))
        );
    }

    fn sent(received: &mut mpsc::Receiver<TuiCommand>) -> Vec<TuiCommand> {
        std::iter::from_fn(|| received.try_recv().ok()).collect()
    }

    fn fresh_state() -> AppState {
        state()
    }

    #[test]
    fn trailing_space_command_suggestions_activate_the_highlighted_row() {
        for (label, down, expected) in [
            ("model default", false, "vendor/alpha"),
            ("model selected", true, "vendor/beta"),
        ] {
            let mut state = fresh_state();
            state.catalog.models = vec![row("vendor/alpha"), row("vendor/beta")];
            let (commands, mut received) = crate::bridge::command_channel();
            type_text(&mut state, &commands, "/model ");
            if down {
                press(&mut state, &commands, KeyCode::Down);
            }
            assert_eq!(
                state
                    .selected_completion()
                    .map(|completion| completion.completed_input()),
                Some(format!("/model {expected}")),
                "{label}: wrong suggestion highlighted"
            );
            press(&mut state, &commands, KeyCode::Enter);
            assert_eq!(state.input(), "", "{label}: draft not consumed");
            assert_eq!(
                state.catalog.picker, None,
                "{label}: opened the picker instead of applying the row"
            );
            let messages = sent(&mut received);
            assert!(
                matches!(
                    messages.as_slice(),
                    [TuiCommand::SelectModel(model)] if model.id == expected
                ),
                "{label}: {messages:?}"
            );
        }

        for (label, down, expected) in [
            ("resume default", false, "session-alpha"),
            ("resume selected", true, "session-beta"),
        ] {
            let mut state = fresh_state();
            load_sessions(
                &mut state,
                vec![
                    session("session-alpha", "Alpha task", 20),
                    session("session-beta", "Beta task", 10),
                ],
            );
            let (commands, mut received) = crate::bridge::command_channel();
            type_text(&mut state, &commands, "/resume ");
            if down {
                press(&mut state, &commands, KeyCode::Down);
            }
            press(&mut state, &commands, KeyCode::Enter);
            assert_eq!(state.input(), "", "{label}: draft not consumed");
            assert_eq!(
                state.sessions.picker, None,
                "{label}: opened the picker instead of resuming the row"
            );
            let messages = sent(&mut received);
            assert!(
                matches!(
                    messages.as_slice(),
                    [TuiCommand::ResumeSession(id)] if id == expected
                ),
                "{label}: {messages:?}"
            );
        }
    }

    #[test]
    fn partial_enter_completes_selected_suggestion_once() {
        // Default first suggestion: /mo activates /model on Enter.
        let mut state = fresh_state();
        state.catalog.models = vec![row("vendor/model")];
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/mo");
        assert!(state.completion_visible());
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.catalog.picker, Some(0));
        assert_eq!(state.input(), "");
        assert!(received.try_recv().is_err());
        assert!(!state.busy);

        // Moving selection respects the highlighted row.
        let mut state = fresh_state();
        load_sessions(
            &mut state,
            vec![session("session-alpha", "fix the picker", 10)],
        );
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/r");
        press(&mut state, &commands, KeyCode::Down);
        assert_eq!(
            state.selected_completion().map(|row| row.label()),
            Some("/resume".to_owned())
        );
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.sessions.picker, Some(0));
        assert_eq!(sent(&mut received), vec![TuiCommand::ListSessions]);

        // A selected structured argument completes and runs in one step.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/login ch");
        assert_eq!(
            state.selected_completion().map(|row| row.completed_input()),
            Some("/login chatgpt".to_owned())
        );
        press(&mut state, &commands, KeyCode::Enter);
        let modal = state.login.modal.as_ref().expect("login modal");
        assert!(modal.api_key_provider.is_none());
        let generation = modal.attempt_generation;
        assert!(generation > 0);
        assert_eq!(
            sent(&mut received),
            vec![TuiCommand::ChatGptLogin { generation }]
        );
        assert_eq!(state.input(), "");

        // Explicit selection of a prefilled command is preserved.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/lo");
        press(&mut state, &commands, KeyCode::Down);
        assert_eq!(
            state.selected_completion().map(|row| row.label()),
            Some("/logout".to_owned())
        );
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/logout ");
        assert_eq!(state.input_editor().cursor(), state.input_editor().len());
        assert!(state.login.picker.is_none() && state.login.modal.is_none());
        assert!(sent(&mut received).is_empty());

        // Exact valid commands still win over a matching prefix suggestion.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/plan");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "");
        assert_eq!(sent(&mut received), vec![TuiCommand::SetMode(Mode::Plan)]);

        // Tab completes a partial command without running it.
        let mut state = fresh_state();
        state.catalog.models = vec![row("vendor/model")];
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/mo");
        press(&mut state, &commands, KeyCode::Tab);
        assert_eq!(state.input(), "/model ");
        assert_eq!(state.input_editor().cursor(), state.input_editor().len());
        assert!(state.catalog.picker.is_none());
        assert!(sent(&mut received).is_empty());

        // Dismissing hides the selection; Enter must not dispatch it later.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/mo");
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.selected_completion().is_none());
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/mo");
        assert!(
            state.status.contains("unknown command /mo"),
            "{}",
            state.status
        );
        assert!(state.catalog.picker.is_none());
        assert!(sent(&mut received).is_empty());

        // Optional-argument commands run their pickers immediately.
        enum PickerCase {
            Model,
            Reasoning,
            Resume,
            Login,
        }
        for (typed, expected) in [
            ("/model", PickerCase::Model),
            ("/reasoning", PickerCase::Reasoning),
            ("/resume", PickerCase::Resume),
            ("/login", PickerCase::Login),
        ] {
            let mut state = fresh_state();
            state.catalog.models = vec![row("vendor/model")];
            load_sessions(
                &mut state,
                vec![session("session-alpha", "fix the picker", 10)],
            );
            let (commands, mut received) = crate::bridge::command_channel();
            type_text(&mut state, &commands, typed);
            press(&mut state, &commands, KeyCode::Enter);
            assert_eq!(state.input(), "", "{typed}");
            assert!(!state.busy, "{typed}");
            match expected {
                PickerCase::Model => {
                    assert_eq!(state.catalog.picker, Some(0), "{typed}");
                    assert!(sent(&mut received).is_empty(), "{typed}");
                }
                PickerCase::Reasoning => {
                    assert!(state.reasoning.picker.is_some(), "{typed}");
                    assert!(sent(&mut received).is_empty(), "{typed}");
                }
                PickerCase::Resume => {
                    assert_eq!(state.sessions.picker, Some(0), "{typed}");
                    assert_eq!(sent(&mut received), vec![TuiCommand::ListSessions]);
                }
                PickerCase::Login => {
                    assert!(state.login.picker.is_some(), "{typed}");
                    assert!(sent(&mut received).is_empty(), "{typed}");
                }
            }
        }

        // An explicit selection survives a refreshed list by identity, not index.
        let mut state = fresh_state();
        let (commands, _received) = crate::bridge::command_channel();
        load_sessions(
            &mut state,
            vec![session("alpha", "A", 10), session("beta", "B", 20)],
        );
        state.set_input("/resume ".to_owned());
        state.refresh_completions();
        press(&mut state, &commands, KeyCode::Down);
        assert_eq!(
            state.selected_completion().map(|row| row.label()),
            Some("A".to_owned())
        );
        load_sessions(
            &mut state,
            vec![session("alpha", "A", 30), session("beta", "B", 20)],
        );
        state.refresh_completions();
        assert_eq!(
            state.selected_completion().map(|row| row.label()),
            Some("A".to_owned())
        );
        load_sessions(&mut state, vec![session("beta", "B", 20)]);
        state.refresh_completions();
        assert_eq!(
            state.selected_completion().map(|row| row.label()),
            Some("B".to_owned())
        );

        // Free-form tasks, questions and paths are never replaced by suggestions.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/btw is the sandbox still on?");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "");
        let messages = sent(&mut received);
        assert!(
            matches!(messages.as_slice(), [TuiCommand::Btw { question, .. }] if question == "is the sandbox still on?"),
            "{messages:?}"
        );

        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/attach path with spaces.png");
        press(&mut state, &commands, KeyCode::Enter);
        let messages = sent(&mut received);
        assert!(
            matches!(messages.as_slice(), [TuiCommand::Attach { path: Some(path), .. }] if path == "path with spaces.png"),
            "{messages:?}"
        );

        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/swarm st");
        assert_eq!(
            state.selected_completion().map(|row| row.label()),
            Some("/swarm start".to_owned())
        );
        press(&mut state, &commands, KeyCode::Enter);
        let messages = sent(&mut received);
        assert!(
            matches!(messages.as_slice(), [TuiCommand::Swarm(crate::bridge::SwarmCommand::Start { task, .. })] if task == "st"),
            "{messages:?}"
        );

        let mut state = fresh_state();
        load_skills(
            &mut state,
            vec![crate::run::test_support::value_skill(
                "review",
                "Review a change.",
                None,
            )],
        );
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/skill:review why it works");
        press(&mut state, &commands, KeyCode::Enter);
        let messages = sent(&mut received);
        assert!(
            matches!(messages.as_slice(), [TuiCommand::ActivateSkill { invocation, .. }] if invocation == &dx_core::event::SkillInvocation::new("review", Some("why it works".into()))),
            "{messages:?}"
        );

        // Mentions still complete on the first Enter and submit on the next.
        let mut state = fresh_state();
        state.discovery.files = vec!["src/main.rs".to_owned()];
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "see @src/ma");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "see @src/main.rs");
        assert!(state.transcript.entries.is_empty());
        assert!(sent(&mut received).is_empty());
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "");
        assert!(
            matches!(sent(&mut received).as_slice(), [TuiCommand::Submit { prompt, .. }] if prompt == "see @src/main.rs")
        );
    }

    #[test]
    fn prefill_recovery_for_abandoned_commands() {
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.set_input("original draft\nsecond line".to_owned());
        state.apply_event(UiControl::AttachmentAdded {
            path: "/state/one.png".to_owned(),
            media_type: "image/png".to_owned(),
            width: 1,
            height: 1,
            bytes: 3,
        });
        state.input.set_cursor(4);
        let attachments = state.input_editor().attachment_ids();
        let cursor = state.input_editor().cursor();
        run_command(&mut state, &commands, "/help");
        assert!(state.help);
        assert_eq!(state.input(), "original draft\nsecond line");
        type_text(&mut state, &commands, "attach");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(!state.help);
        assert_eq!(state.input(), "/attach ");
        press(&mut state, &commands, KeyCode::Esc);
        assert_eq!(state.input(), "original draft\nsecond line");
        assert_eq!(state.input_editor().cursor(), cursor);
        assert_eq!(state.input_editor().attachment_ids(), attachments);
        assert!(sent(&mut received).is_empty());

        // A prefilled command still receives multiword text and gives the draft back.
        let mut state = fresh_state();
        state.set_input("keep this draft".to_owned());
        let (commands, mut received) = crate::bridge::command_channel();
        run_command(&mut state, &commands, "/help");
        type_text(&mut state, &commands, "btw");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/btw ");
        type_text(&mut state, &commands, "is the sandbox still on?");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "keep this draft");
        let messages = sent(&mut received);
        assert!(
            matches!(messages.as_slice(), [TuiCommand::Btw { question, .. }] if question == "is the sandbox still on?"),
            "{messages:?}"
        );

        // A displaced draft never lands in sign-in credential fields.
        let mut state = fresh_state();
        state.set_input("secret draft".to_owned());
        let (commands, _received) = crate::bridge::command_channel();
        run_command(&mut state, &commands, "/help");
        type_text(&mut state, &commands, "attach");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/attach ");
        run_command(&mut state, &commands, "/login litellm");
        let modal = state.login.modal.as_ref().expect("credential form");
        assert!(modal.litellm_url_input.is_empty());
        assert!(modal.buffer.expose().is_empty());
        assert_eq!(state.input(), "secret draft");
        assert!(!format!("{:?}", state.login.modal).contains("secret draft"));
    }

    #[test]
    fn session_switch_drops_displaced_prefill_draft() {
        let mut state = fresh_state();
        let (commands, _received) = crate::bridge::command_channel();
        state.set_input("old session draft".to_owned());
        state.apply_event(UiControl::AttachmentAdded {
            path: "/state/one.png".to_owned(),
            media_type: "image/png".to_owned(),
            width: 1,
            height: 1,
            bytes: 3,
        });
        run_command(&mut state, &commands, "/help");
        type_text(&mut state, &commands, "attach");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/attach ");

        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });
        press(&mut state, &commands, KeyCode::Esc);

        assert_eq!(state.input(), "");
        assert!(state.input_editor().attachments().is_empty());
        assert_eq!(state.header.session_id, "session-2");
    }
    fn roster_agent(id: &str, name: &str, status: ChildStatus) -> AgentView {
        AgentView {
            id: id.to_owned(),
            name: Some(name.to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status,
            elapsed_ms: 1_000,
            steps: 1,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        }
    }

    fn assistant_entry(text: &str, ordinal: u64) -> HistoryEntry {
        HistoryEntry {
            compaction: None,
            nested_audit: Vec::new(),
            role: HistoryRole::Assistant,
            text: text.to_owned(),
            images: Vec::new(),
            tool: None,
            arguments: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
            identity: HistoryIdentity {
                occurrence: OccurrenceId::new(1, HistoryRole::Assistant, ordinal),
                call: None,
            },
            facts: None,
            skill: None,
        }
    }

    fn user_entry(text: &str, ordinal: u64) -> HistoryEntry {
        HistoryEntry {
            compaction: None,
            nested_audit: Vec::new(),
            role: HistoryRole::User,
            text: text.to_owned(),
            images: Vec::new(),
            tool: None,
            arguments: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
            identity: HistoryIdentity {
                occurrence: OccurrenceId::new(1, HistoryRole::User, ordinal),
                call: None,
            },
            facts: None,
            skill: None,
        }
    }

    fn load_member_history(state: &mut AppState, agent: &str, entries: Vec<HistoryEntry>) {
        let member = state.member.as_ref().expect("a member view");
        let epoch = state.session_epoch();
        let open_generation = member.open_generation;
        let context = MemberHistoryContext {
            epoch,
            open_generation,
            boundary: SnapshotBoundary::from_entries(entries.len() as u64, &entries),
            root_reason: None,
        };
        let session_id = state.header.session_id.clone();

        state.apply_event(UiControl::MemberHistory {
            agent: agent.to_owned(),
            session_id,
            entries,
            usage: Vec::new(),
            context,
        });
    }

    fn draw_with_layout(
        state: &mut AppState,
        layout: &mut crate::ui::TranscriptLayout,
        width: u16,
        height: u16,
    ) -> Vec<String> {
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");

        terminal
            .draw(|frame| crate::ui::render(frame, state, layout))
            .expect("draw succeeds");

        let buffer = terminal.backend().buffer();

        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
                    .collect::<String>()
            })
            .collect()
    }

    fn top_transcript_line(state: &AppState, screen: &[String]) -> String {
        let area = state.active_transcript().area;

        screen
            .get(area.y as usize)
            .map(|line| line.trim().trim_start_matches('▌').trim_start().to_owned())
            .unwrap_or_default()
    }

    fn scroll_transcript_to_key(
        state: &mut AppState,
        layout: &mut crate::ui::TranscriptLayout,
        key: &RowKey,
        offset: usize,
        width: u16,
        height: u16,
    ) {
        let _ = draw_with_layout(state, layout, width, height);
        let line = {
            let member = state.member.as_ref().expect("a member view");
            member
                .layout
                .line_of_row_anchor(key, offset)
                .expect("the target row is laid out")
        };
        let total = state
            .member
            .as_ref()
            .expect("a member view")
            .layout
            .total_lines();
        let viewport = state.active_transcript().height;
        let max_scroll = total.saturating_sub(viewport);
        let scroll = total
            .saturating_sub(line.saturating_add(viewport))
            .min(max_scroll);
        state.active_transcript_mut().scroll = scroll;
        state.active_transcript_mut().detached_at_tail = false;
    }

    #[test]
    fn view_return_path_restores_draft_and_location() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.agents.views = vec![
            roster_agent("a", "alpha", ChildStatus::Working),
            roster_agent("b", "beta", ChildStatus::Working),
        ];
        for index in 0..24 {
            state.push_info(format!("root entry {index:02}"));
        }

        // Root scrolled up, then A scrolled up, then B following its tail.
        let mut root_layout = crate::ui::TranscriptLayout::default();
        let _ = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        press(&mut state, &commands, KeyCode::PageUp);
        let _ = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        let root_frame = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        let root_top = top_transcript_line(&state, &root_frame);
        assert!(state.transcript.scroll > 0, "root was not scrolled up");

        state.show_member("a", &commands);
        let _ = received.try_recv();
        load_member_history(
            &mut state,
            "a",
            (0..24)
                .map(|index| assistant_entry(&format!("A entry {index:02}"), index + 1))
                .collect(),
        );
        let _ = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        let a_key = RowKey::Message(OccurrenceId::new(1, HistoryRole::Assistant, 12));
        scroll_transcript_to_key(&mut state, &mut root_layout, &a_key, 0, 70, 14);
        let a_frame = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        let a_top = top_transcript_line(&state, &a_frame);
        assert!(a_top.contains("A entry 11"), "unexpected A top: {a_top:?}");
        state.active_transcript_mut().expanded = true;
        state
            .active_transcript_mut()
            .open_rows
            .insert(a_key.clone());
        state.active_transcript_mut().focus = Some(a_key.clone());

        state.show_member("b", &commands);
        let _ = received.try_recv();
        load_member_history(
            &mut state,
            "b",
            (0..6)
                .map(|index| assistant_entry(&format!("B entry {index}"), index + 1))
                .collect(),
        );
        let _ = draw_with_layout(&mut state, &mut root_layout, 70, 14);

        // Deep stack: B -> A -> root; A's location/expansion/focus and root's
        // location are restored, without re-pushing destinations.
        let mut back_destinations: Vec<String> = Vec::new();
        let destination = |state: &AppState| {
            state
                .member
                .as_ref()
                .map(|member| member.agent.clone())
                .unwrap_or_else(|| "root".to_owned())
        };
        press(&mut state, &commands, KeyCode::Esc);
        back_destinations.push(destination(&state));
        assert!(
            matches!(received.try_recv(), Ok(TuiCommand::OpenMember { view, .. }) if view.agent.as_deref() == Some("a")),
            "back to A did not request A's history"
        );
        assert_eq!(
            state.member.as_ref().map(|member| member.agent.as_str()),
            Some("a")
        );
        load_member_history(
            &mut state,
            "a",
            (0..24)
                .map(|index| assistant_entry(&format!("A entry {index:02}"), index + 1))
                .collect(),
        );
        let restored = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        assert_eq!(
            top_transcript_line(&state, &restored),
            a_top,
            "A returned to a different logical row"
        );
        let member = state.member.as_ref().expect("A view");
        assert!(member.transcript.expanded, "A's expand-all was lost");
        assert!(
            member.transcript.open_rows.contains(&a_key),
            "A's row expansion was lost"
        );
        assert_eq!(member.transcript.focus.as_ref(), Some(&a_key));

        // Restored focus owns the first Esc, then the next one pops to root.
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.active_transcript().focus.is_none());
        assert_eq!(destination(&state), "a");
        press(&mut state, &commands, KeyCode::Esc);
        back_destinations.push(destination(&state));
        assert_eq!(back_destinations, ["a", "root"]);
        let root_restored = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        assert_eq!(
            top_transcript_line(&state, &root_restored),
            root_top,
            "root location was not restored after the stack"
        );

        // A self-link or stale open never changes destination, stack or memory.
        let stack_before = state.previous_views.len();
        state.show_member("b", &commands);
        let _ = received.try_recv();
        let generation = state.member.as_ref().expect("B view").open_generation;
        let stack_on_b = state.previous_views.len();
        state.show_member("b", &commands);
        state.open_member(&state.agents.views[1].clone());
        assert_eq!(
            state.member.as_ref().expect("B view").open_generation,
            generation,
            "a self-link reopened the same view"
        );
        assert_eq!(state.previous_views.len(), stack_on_b);
        assert!(received.try_recv().is_err(), "a self-link sent a request");
        assert!(state.previous_views.len() > stack_before);
        state.show_member("missing", &commands);
        assert_eq!(
            state.member.as_ref().map(|member| member.agent.as_str()),
            Some("b")
        );
        assert!(received.try_recv().is_err());

        // Remove A while on B: Esc skips the removed agent and prunes memory.
        state.open_member(&state.agents.views[0].clone());
        state.open_member(&state.agents.views[1].clone());
        state.apply_event(AgentEvent::MemberRemoved {
            agent: "a".to_owned(),
        });
        assert!(
            state
                .view_memory
                .keys()
                .all(|key| key.agent.as_deref() != Some("a")),
            "removed A kept view memory"
        );
        assert!(
            state
                .previous_views
                .iter()
                .all(|key| key.agent.as_deref() != Some("a")),
            "removed A stayed on the back stack"
        );
        press(&mut state, &commands, KeyCode::Esc);
        assert!(
            state.member.is_none(),
            "Esc landed on removed A instead of skipping to root"
        );
        state.show_member("a", &commands);
        assert!(state.member.is_none(), "a removed member was reopened");
        assert!(received.try_recv().is_err(), "a stale open sent a request");
        assert!(state.status.contains("removed"), "{}", state.status);

        // Modal/drawer, selection, focus and draft each consume Esc before the
        // view stack pops.
        state.agents.views[0].status = ChildStatus::Working;
        state.open_member(&state.agents.views[0].clone());
        load_member_history(&mut state, "a", vec![assistant_entry("A entry", 1)]);
        state.help = true;
        press(&mut state, &commands, KeyCode::Esc);
        assert!(!state.help, "palette kept the Esc");
        assert!(state.member.is_some(), "palette dismissal popped the view");
        state.active_transcript_mut().selection = Some(Selection {
            anchor: Point::new(0, 0),
            focus: Point::new(0, 2),
            dragging: false,
            click_ms: 0,
            clicks: 1,
        });
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.active_transcript().selection.is_none());
        assert!(state.member.is_some(), "selection clear popped the view");
        state.active_transcript_mut().focus = Some(RowKey::Local(0));
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.active_transcript().focus.is_none());
        assert!(state.member.is_some(), "focus exit popped the view");
        state.set_input("member draft".to_owned());
        press(&mut state, &commands, KeyCode::Esc);
        assert_eq!(state.input(), "");
        assert!(state.member.is_some(), "draft clear popped the view");
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.member.is_none(), "empty Esc did not pop to root");

        // Root draft stays intact when navigation returns without a draft-clearing Esc.
        state.set_input("root draft".to_owned());
        state.open_member(&state.agents.views[0].clone());
        state.open_member(&state.agents.views[1].clone());
        state.back(&commands);
        state.back(&commands);
        assert!(state.member.is_none());
        assert_eq!(state.input(), "root draft", "root draft was lost");

        // Session switch drops every stale view memory and stack entry.
        state.open_member(&state.agents.views[0].clone());
        state.open_member(&state.agents.views[1].clone());
        assert!(!state.view_memory.is_empty());
        assert!(!state.previous_views.is_empty());
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });
        assert!(state.member.is_none());
        assert!(state.view_memory.is_empty(), "stale view memory survived");
        assert!(state.previous_views.is_empty(), "stale view stack survived");

        // Per-view state is bounded.
        let mut many = crate::run::test_support::state();
        many.agents.views = (0..80)
            .map(|index| {
                roster_agent(
                    &format!("m{index}"),
                    &format!("m{index}"),
                    ChildStatus::Working,
                )
            })
            .collect();
        for index in 0..many.agents.views.len() {
            let view = many.agents.views[index].clone();
            many.open_member(&view);
        }
        assert!(
            many.view_memory.len() <= crate::state::MAX_VIEW_MEMORY,
            "view memory grew past its cap: {}",
            many.view_memory.len()
        );
        assert!(
            many.previous_views.len() <= crate::state::MAX_VIEW_STACK,
            "view stack grew past its cap: {}",
            many.previous_views.len()
        );
        assert!(
            many.view_memory
                .keys()
                .any(|key| key.agent.as_deref() == Some("m78")),
            "the most recently left view was pruned"
        );
        assert!(
            many.previous_views
                .first()
                .is_some_and(|key| key.agent.is_none()),
            "the root destination fell off the stack"
        );
    }

    #[test]
    fn view_scroll_restore_per_view() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();
        state.agents.views = vec![
            roster_agent("a", "alpha", ChildStatus::Working),
            roster_agent("b", "beta", ChildStatus::Working),
        ];
        for index in 0..24 {
            state.push_info(format!("root entry {index:02}"));
        }

        let mut root_layout = crate::ui::TranscriptLayout::default();
        let _ = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        press(&mut state, &commands, KeyCode::PageUp);
        let _ = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        let root_screen = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        let root_top = top_transcript_line(&state, &root_screen);

        // A has a multi-line block so the anchor offset is inside a row.
        state.show_member("a", &commands);
        let mut a_entries: Vec<HistoryEntry> = (0..8)
            .map(|index| assistant_entry(&format!("A entry {index}"), index + 1))
            .collect();
        let block: String = (0..12)
            .map(|line| format!("A block line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        a_entries.push(user_entry(&block, 20));
        for index in 0..8 {
            a_entries.push(assistant_entry(&format!("A tail {index}"), 30 + index));
        }
        load_member_history(&mut state, "a", a_entries.clone());
        let _ = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        let a_block_key = RowKey::Message(OccurrenceId::new(1, HistoryRole::User, 20));
        // The user block has one padded row above its text.
        scroll_transcript_to_key(&mut state, &mut root_layout, &a_block_key, 6, 70, 14);
        let a_screen = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        let a_top = top_transcript_line(&state, &a_screen);
        assert!(
            a_top.contains("A block line 5"),
            "A did not anchor inside its row: {a_top:?}"
        );
        let a_scroll = state.active_transcript().scroll;

        // Background root output never moves A; a following B tracks newest.
        let root_len = state.transcript.entries.len();
        state.push_info("root background line");
        assert_eq!(state.transcript.entries.len(), root_len + 1);
        let after_background = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        assert_eq!(
            top_transcript_line(&state, &after_background),
            a_top,
            "background root output moved A"
        );
        assert_eq!(state.active_transcript().scroll, a_scroll);

        state.show_member("b", &commands);
        load_member_history(
            &mut state,
            "b",
            (0..10)
                .map(|index| assistant_entry(&format!("B entry {index}"), index + 1))
                .collect(),
        );
        let _ = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        assert_eq!(
            state.active_transcript().scroll,
            0,
            "B did not follow its tail"
        );
        let b_screen = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        assert!(
            b_screen.join("\n").contains("B entry 9"),
            "B's tail was not visible"
        );

        // Append output to B and resize while B follows the tail.
        let epoch = state.session_epoch();
        let b_view = ViewKey::member(epoch, "b");
        state.apply_event(UiEvent::Scoped {
            view: b_view,
            identity: Some(EventIdentity {
                occurrence: Some(OccurrenceId::new(1, HistoryRole::Assistant, 11)),
                byte_span: None,
                call: None,
            }),
            event: AgentEvent::AgentEvent {
                agent: "b".to_owned(),
                event: Box::new(AgentEvent::TextCompleted {
                    text: "B appended".to_owned(),
                }),
            },
        });
        let _ = draw_with_layout(&mut state, &mut root_layout, 70, 14);
        let resized_b = draw_with_layout(&mut state, &mut root_layout, 42, 9);
        assert_eq!(state.active_transcript().scroll, 0);
        assert!(
            resized_b.join("\n").contains("B appended"),
            "resized B left its tail: {}",
            resized_b.join("\n")
        );

        // A's history gained output while away; returning restores the same
        // logical row/offset, not the stale line number or the new tail.
        press(&mut state, &commands, KeyCode::Esc);
        assert_eq!(
            state.member.as_ref().map(|member| member.agent.as_str()),
            Some("a")
        );
        // Rendering before A's history arrives must not consume the restore.
        let _ = draw_with_layout(&mut state, &mut root_layout, 42, 9);
        assert!(state.member.as_ref().expect("A view").loading);
        let mut updated_a = a_entries;
        updated_a.push(assistant_entry("A appended while away", 40));
        load_member_history(&mut state, "a", updated_a);
        let resized_a = draw_with_layout(&mut state, &mut root_layout, 42, 9);
        let restored_a = top_transcript_line(&state, &resized_a);
        assert!(
            restored_a.contains("A block line 5"),
            "A moved after background output and resize: {restored_a:?}\n{}",
            resized_a.join("\n")
        );
        assert!(state.active_transcript().scroll > 0);
        assert!(
            !resized_a.join("\n").contains("A appended while away"),
            "A jumped to its tail"
        );

        // Root restores its own stationary row despite background root lines.
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.member.is_none());
        let resized_root = draw_with_layout(&mut state, &mut root_layout, 42, 9);
        assert_eq!(
            top_transcript_line(&state, &resized_root),
            root_top,
            "root lost its reading position: {}",
            resized_root.join("\n")
        );
        assert!(
            state.transcript.entries.iter().any(|entry| {
                matches!(entry, Entry::Info(text) if text.contains("root background"))
            }),
            "background root line was not appended"
        );

        // B's saved memory follows the tail again when reopened.
        state.show_member("b", &commands);
        load_member_history(
            &mut state,
            "b",
            (0..10)
                .map(|index| assistant_entry(&format!("B entry {index}"), index + 1))
                .collect::<Vec<_>>()
                .into_iter()
                .chain([assistant_entry("B appended", 11)])
                .collect(),
        );
        let reopened_b = draw_with_layout(&mut state, &mut root_layout, 42, 9);
        assert_eq!(state.active_transcript().scroll, 0);
        assert!(
            reopened_b.join("\n").contains("B appended"),
            "reopened B did not follow its tail: {}",
            reopened_b.join("\n")
        );
    }
    fn send_member(state: &mut AppState, agent: &str, identity: EventIdentity, event: AgentEvent) {
        let epoch = state.session_epoch();
        state.apply_event(UiEvent::Scoped {
            view: ViewKey::member(epoch, agent),
            identity: Some(identity),
            event: AgentEvent::AgentEvent {
                agent: agent.to_owned(),
                event: Box::new(event),
            },
        });
    }

    #[test]
    fn view_switch_keeps_pending_fragments_for_return() {
        let mut state = state();
        let a = roster_agent("a", "alpha", ChildStatus::Working);
        let b = roster_agent("b", "beta", ChildStatus::Working);
        state.agents.views = vec![a.clone(), b.clone()];
        state.open_member(&a);

        send_member(
            &mut state,
            "a",
            EventIdentity {
                occurrence: Some(OccurrenceId::new(1, HistoryRole::Reasoning, 1)),
                byte_span: Some((0, 9)),
                call: None,
            },
            AgentEvent::ReasoningDelta {
                text: "A thought".to_owned(),
            },
        );
        send_member(
            &mut state,
            "a",
            EventIdentity {
                occurrence: Some(OccurrenceId::new(1, HistoryRole::Assistant, 1)),
                byte_span: Some((0, 10)),
                call: None,
            },
            AgentEvent::TextDelta {
                text: "A live text".to_owned(),
            },
        );

        // Opening B while A's history is still pending must cache A's fragments.
        state.open_member(&b);
        state.open_member(&a);
        load_member_history(&mut state, "a", Vec::new());
        let member = state.member.as_ref().expect("returned A view");
        assert!(
            member
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Reasoning { text, .. } if text == "A thought")),
            "pending reasoning was dropped on the switch: {:?}",
            member.transcript.entries
        );
        assert_eq!(
            member.streams.text, "A live text",
            "pending assistant fragment was dropped on the switch"
        );
    }

    #[test]
    fn same_id_resume_advances_epoch_and_clears_view_state() {
        let mut state = state();
        let a = roster_agent("a", "alpha", ChildStatus::Working);
        state.agents.views = vec![a.clone()];
        let (commands, _received) = crate::bridge::command_channel();

        // The first same-id announcement adopts the initial driver epoch.
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });
        let epoch = state.session_epoch();
        assert_eq!(epoch, 1);

        state.open_member(&a);
        state.remember_current_view();
        state.previous_views.push(ViewKey::root(epoch));
        state.transcript.open_rows.insert(RowKey::Local(0));
        state.transcript.focus = Some(RowKey::Local(0));

        // A same-id resume advances the runtime epoch.
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });
        assert_eq!(state.session_epoch(), epoch + 1);
        assert!(state.member.is_none(), "stale member view survived resume");
        assert!(state.view_memory.is_empty(), "stale view memory survived");
        assert!(state.previous_views.is_empty(), "stale stack survived");
        assert!(state.transcript.open_rows.is_empty());
        assert!(state.transcript.focus.is_none());

        // Scoped events for the new epoch are accepted; old-epoch ones are not.
        state.apply_event(UiEvent::Scoped {
            view: ViewKey::root(state.session_epoch()),
            identity: Some(EventIdentity {
                occurrence: Some(OccurrenceId::new(1, HistoryRole::Assistant, 1)),
                byte_span: None,
                call: None,
            }),
            event: AgentEvent::TextCompleted {
                text: "after resume".to_owned(),
            },
        });
        assert!(
            state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Assistant(text) if text == "after resume")),
            "the resumed epoch's scoped event was rejected"
        );
        state.apply_event(UiEvent::Scoped {
            view: ViewKey::root(epoch),
            identity: Some(EventIdentity {
                occurrence: Some(OccurrenceId::new(1, HistoryRole::Assistant, 2)),
                byte_span: None,
                call: None,
            }),
            event: AgentEvent::TextCompleted {
                text: "old epoch".to_owned(),
            },
        });
        assert!(
            state
                .transcript
                .entries
                .iter()
                .all(|entry| !matches!(entry, Entry::Assistant(text) if text == "old epoch")),
            "an old epoch event landed after the resume"
        );

        let _ = commands;
    }

    #[test]
    fn history_user_images_have_distinct_row_keys() {
        let mut state = state();
        let image = dx_core::content::ImageInput::new(
            "image/png",
            std::path::PathBuf::from("/state/images/one.png"),
            640,
            480,
            1536,
        );
        let entry = HistoryEntry {
            compaction: None,
            nested_audit: Vec::new(),
            role: HistoryRole::User,
            text: "look at this".to_owned(),
            images: vec![image],
            tool: None,
            arguments: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
            facts: None,
            identity: HistoryIdentity {
                occurrence: OccurrenceId::new(1, HistoryRole::User, 1),
                call: None,
            },
            skill: None,
        };
        state.apply_event(UiControl::HistoryRestored {
            entries: vec![entry],
        });
        assert_eq!(state.transcript.entries.len(), 2);
        let keys = state.transcript.row_keys.clone();
        assert_eq!(keys.len(), 2);
        assert_ne!(
            keys[0], keys[1],
            "user text and its image block shared one row key"
        );

        let mut layout = crate::ui::TranscriptLayout::default();
        layout.sync_root(&mut state, 70);
        let text_line = layout.line_of_row_anchor(&keys[0], 0);
        let image_line = layout.line_of_row_anchor(&keys[1], 0);
        assert!(text_line.is_some(), "user text row does not resolve");
        assert!(image_line.is_some(), "image row does not resolve");
        assert_ne!(
            text_line, image_line,
            "user text and image row keys collapsed to one line"
        );
    }

    #[test]
    fn restore_clamped_to_scroll_zero_stays_detached() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();
        let a = roster_agent("a", "alpha", ChildStatus::Working);
        let b = roster_agent("b", "beta", ChildStatus::Working);
        state.agents.views = vec![a.clone(), b.clone()];

        state.show_member("a", &commands);
        let entries: Vec<HistoryEntry> = (0..8)
            .map(|index| assistant_entry(&format!("A line {index}"), index + 1))
            .collect();
        load_member_history(&mut state, "a", entries.clone());
        let mut root_layout = crate::ui::TranscriptLayout::default();
        let anchor_key = RowKey::Message(OccurrenceId::new(1, HistoryRole::Assistant, 5));
        scroll_transcript_to_key(&mut state, &mut root_layout, &anchor_key, 0, 70, 12);
        let _ = draw_with_layout(&mut state, &mut root_layout, 70, 12);
        assert!(
            state.active_transcript().scroll > 0,
            "A was not scrolled up"
        );

        // Return to A at a viewport tall enough to clamp the saved anchor to 0.
        state.show_member("b", &commands);
        state.show_member("a", &commands);
        load_member_history(&mut state, "a", entries.clone());
        let tall = draw_with_layout(&mut state, &mut root_layout, 70, 40);
        assert_eq!(state.active_transcript().scroll, 0);
        assert!(
            state.active_transcript().detached_at_tail,
            "clamped restore lost detached_at_tail"
        );
        assert!(tall.iter().any(|line| line.contains("A line 0")));

        // Growth after the tall restore must keep the saved anchor, not follow.
        for index in 0..30 {
            state
                .member
                .as_mut()
                .expect("A view")
                .transcript
                .push_row(Entry::Assistant(format!("growth {index}")), None);
        }
        let grown = draw_with_layout(&mut state, &mut root_layout, 70, 40);
        let top = top_transcript_line(&state, &grown);
        assert!(
            top.contains("A line 4"),
            "clamped restore followed the tail after growth: top={top:?}\n{}",
            grown.join("\n")
        );
        assert!(state.active_transcript().scroll > 0);
        assert!(state.active_transcript().detached());
    }

    #[test]
    fn removed_snapshots_and_views_are_rejected() {
        let mut stale_state = state();
        let a = roster_agent("a", "alpha", ChildStatus::Working);
        let b = roster_agent("b", "beta", ChildStatus::Working);
        stale_state.agents.views = vec![a.clone(), b.clone()];
        stale_state.apply_event(AgentEvent::MemberRemoved {
            agent: "a".to_owned(),
        });

        stale_state.open_member(&a);
        assert!(
            stale_state.member.is_none(),
            "a stale snapshot reopened a removed member"
        );
        assert!(
            stale_state.status.contains("removed"),
            "{}",
            stale_state.status
        );
        stale_state.open_member(&roster_agent("ghost", "ghost", ChildStatus::Removed));
        assert!(stale_state.member.is_none(), "a removed ghost opened");

        let mut state = state();
        let a = roster_agent("a", "alpha", ChildStatus::Working);
        let b = roster_agent("b", "beta", ChildStatus::Working);
        state.agents.views = vec![a.clone(), b.clone()];
        state.open_member(&a);
        state.apply_event(AgentEvent::MemberRemoved {
            agent: "a".to_owned(),
        });
        state.open_member(&b);
        assert!(
            state
                .previous_views
                .iter()
                .all(|key| key.agent.as_deref() != Some("a")),
            "the removed current member was pushed as a back destination"
        );
        let (commands, _received) = crate::bridge::command_channel();
        state.back(&commands);
        assert!(
            state.member.is_none(),
            "back landed on the removed current member"
        );
    }
    #[test]
    fn same_id_resume_discards_stale_member_caches() {
        let mut state = state();
        let a = roster_agent("a", "alpha", ChildStatus::Working);
        let b = roster_agent("b", "beta", ChildStatus::Working);
        state.agents.views = vec![a.clone(), b.clone()];

        // First announcement adopts the initial epoch; the resume below is the
        // epoch advance this test covers.
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });
        state.transcript.expanded = true;
        state.open_member(&a);
        send_member(
            &mut state,
            "a",
            EventIdentity {
                occurrence: Some(OccurrenceId::new(1, HistoryRole::Reasoning, 1)),
                byte_span: Some((0, 9)),
                call: None,
            },
            AgentEvent::ReasoningDelta {
                text: "stale thought".to_owned(),
            },
        );
        send_member(
            &mut state,
            "a",
            EventIdentity {
                occurrence: Some(OccurrenceId::new(1, HistoryRole::Assistant, 1)),
                byte_span: Some((0, 8)),
                call: None,
            },
            AgentEvent::TextDelta {
                text: "stale text".to_owned(),
            },
        );
        state.apply_event(AgentEvent::MemberFailure {
            agent: "a".to_owned(),
            turn: 1,
            message: "stale member failure".to_owned(),
            position: 0,
            launch: false,
        });
        // Fragments cached while another member's view was closed.
        send_member(
            &mut state,
            "b",
            EventIdentity {
                occurrence: Some(OccurrenceId::new(1, HistoryRole::Assistant, 1)),
                byte_span: Some((0, 7)),
                call: None,
            },
            AgentEvent::TextDelta {
                text: "old b text".to_owned(),
            },
        );

        let epoch = state.session_epoch();
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });

        assert_eq!(state.session_epoch(), epoch + 1);
        assert!(state.member.is_none(), "stale member view survived resume");
        assert!(state.agents.live_reasoning.is_empty());
        assert!(state.agents.live_text.is_empty());
        assert!(state.agents.live_order.is_empty());
        assert!(state.agents.failures.is_empty());
        assert!(state.agents.reported_failures.is_empty());
        assert!(
            !state.transcript.expanded,
            "root expand-all survived resume"
        );
        assert!(state.view_memory.is_empty());
        assert!(state.previous_views.is_empty());

        // Reopening the same agent ids must not resurrect stale fragments or
        // the cached failure from the previous epoch.
        state.open_member(&a);
        load_member_history(&mut state, "a", Vec::new());
        let member = state.member.as_ref().expect("fresh A view");
        assert!(
            member.transcript.entries.is_empty(),
            "stale A rows were seeded: {:?}",
            member.transcript.entries
        );
        assert!(member.streams.text.is_empty());
        assert!(member.streams.reasoning.is_empty());

        state.open_member(&b);
        load_member_history(&mut state, "b", Vec::new());
        let member = state.member.as_ref().expect("fresh B view");
        assert!(
            member.transcript.entries.is_empty(),
            "stale B rows were seeded: {:?}",
            member.transcript.entries
        );
        assert!(member.streams.text.is_empty());
    }

    #[test]
    fn down_key_priority_matches_visible_destinations() {
        // Suggestions own Down while they are visible.
        let mut suggested = state();
        let (commands, _received) = crate::bridge::command_channel();
        sleeping_agent(&mut suggested);
        type_text(&mut suggested, &commands, "/");
        assert!(suggested.completion_visible());
        let before = suggested.completions.selected;
        press(&mut suggested, &commands, KeyCode::Down);
        assert_ne!(suggested.completions.selected, before);
        assert_eq!(drawer(&suggested), Drawer::None);

        // An active history recall owns Down and returns to the saved draft.
        let mut recalled = state();
        let (commands, _received) = crate::bridge::command_channel();
        sleeping_agent(&mut recalled);
        recalled.record_prompt("earlier prompt");
        press(&mut recalled, &commands, KeyCode::Up);
        assert_eq!(recalled.input(), "earlier prompt");
        assert!(recalled.history.index.is_some());
        press(&mut recalled, &commands, KeyCode::Down);
        assert_eq!(recalled.input(), "");
        assert!(recalled.history.index.is_none());
        assert_eq!(drawer(&recalled), Drawer::None);

        // Modals own Down before navigation.
        let mut modal = state();
        let (commands, _received) = crate::bridge::command_channel();
        sleeping_agent(&mut modal);
        modal.overlays.question = Some(QuestionProgress::begin(question_request()));
        press(&mut modal, &commands, KeyCode::Down);
        assert_eq!(modal.overlays.question.as_ref().unwrap().highlight, 1);
        assert_eq!(drawer(&modal), Drawer::None);

        // A multi-line draft keeps Down for the editor.
        let mut multiline = state();
        let (commands, _received) = crate::bridge::command_channel();
        sleeping_agent(&mut multiline);
        multiline.input.set_text("first\nsecond");
        multiline.input.set_cursor(0);
        press(&mut multiline, &commands, KeyCode::Down);
        assert_eq!(drawer(&multiline), Drawer::None);

        // With no higher priority owner, Down opens the agent picker, or the
        // board while a swarm is active.
        let mut navigation = state();
        let (commands, _received) = crate::bridge::command_channel();
        sleeping_agent(&mut navigation);
        press(&mut navigation, &commands, KeyCode::Down);
        assert_eq!(drawer(&navigation), Drawer::Activity);
        let mut board = state();
        let (commands, _received) = crate::bridge::command_channel();
        sleeping_agent(&mut board);
        live_swarm(&mut board);
        press(&mut board, &commands, KeyCode::Down);
        assert_eq!(drawer(&board), Drawer::Board);

        // Processes alone are not a Down destination, and a member view without
        // a roster entry has no picker to open either.
        let mut process_only = state();
        let (commands, _received) = crate::bridge::command_channel();
        process_only
            .processes
            .views
            .push(crate::bridge::ProcessView {
                session_generation: 0,
                name: None,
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
        assert_eq!(
            process_only.down_view(),
            Some(crate::state::DownView::Processes)
        );
        press(&mut process_only, &commands, KeyCode::Down);
        assert_eq!(drawer(&process_only), Drawer::Activity);

        let mut member_only = state();
        let (commands, _received) = crate::bridge::command_channel();
        let agent = AgentView {
            id: "a1".to_owned(),
            name: Some("solo".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status: ChildStatus::Sleeping,
            elapsed_ms: 0,
            steps: 0,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        };
        member_only.open_member(&agent);
        assert!(member_only.member.is_some());
        assert!(member_only.down_view().is_none());
        press(&mut member_only, &commands, KeyCode::Down);
        assert_eq!(drawer(&member_only), Drawer::None);
    }

    fn focus_fixture_tool(call_id: &str, name: &str, title: &str, content: &str) -> Entry {
        focus_fixture_tool_preview(call_id, name, title, content, ToolPreview::default())
    }

    fn focus_fixture_tool_preview(
        call_id: &str,
        name: &str,
        title: &str,
        content: &str,
        preview: ToolPreview,
    ) -> Entry {
        Entry::Tool {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            status: "ok".to_owned(),
            content: content.to_owned(),
            truncated: false,
            title: title.to_owned(),
            preview,
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts: None,
        }
    }

    fn focus_fixture_set(state: &mut AppState, entries: Vec<Entry>) {
        state.transcript.entries = entries;
        state.transcript.row_keys = (0..state.transcript.entries.len())
            .map(|index| RowKey::Local(index as u64))
            .collect();
    }

    fn focus_fixture_set_keyed(state: &mut AppState, entries: Vec<Entry>, keys: Vec<RowKey>) {
        assert_eq!(entries.len(), keys.len());
        state.transcript.entries = entries;
        state.transcript.row_keys = keys;
    }

    fn focus_fixture_draw(
        state: &mut AppState,
        layout: &mut crate::ui::TranscriptLayout,
        width: u16,
        height: u16,
    ) -> String {
        draw_with_layout(state, layout, width, height).join("\n")
    }

    #[test]
    fn focus_keys_navigate_toggle_and_exit_cleanly() {
        let mut state = crate::run::test_support::state();
        let (commands, _received) = crate::bridge::command_channel();
        let mut layout = crate::ui::TranscriptLayout::default();

        focus_fixture_set(
            &mut state,
            vec![
                focus_fixture_tool("c1", "bash", "cargo check", "one"),
                Entry::Assistant("gap one".to_owned()),
                focus_fixture_tool("c2", "bash", "cargo fmt", "two"),
                Entry::Assistant("gap two".to_owned()),
                focus_fixture_tool("c3", "read_file", "src/a.rs", "three"),
            ],
        );
        state.set_input("keep draft".to_owned());
        let before = focus_fixture_draw(&mut state, &mut layout, 70, 24);
        assert!(!before.contains("↑↓ move"), "{before}");

        // F2 focuses the bottommost visible group without touching the draft.
        press(&mut state, &commands, KeyCode::F(2));
        assert_eq!(state.active_transcript().focus, Some(RowKey::Local(4)));
        assert_eq!(state.input(), "keep draft");
        let active = focus_fixture_draw(&mut state, &mut layout, 70, 24);
        assert!(
            active.contains("↑↓ move · enter toggle · esc back"),
            "focus hint missing while active: {active}"
        );

        // Up/Down traverse ordered visible actions and clamp at the ends.
        press(&mut state, &commands, KeyCode::Up);
        assert_eq!(state.active_transcript().focus, Some(RowKey::Local(2)));
        press(&mut state, &commands, KeyCode::Up);
        assert_eq!(state.active_transcript().focus, Some(RowKey::Local(0)));
        press(&mut state, &commands, KeyCode::Up);
        assert_eq!(state.active_transcript().focus, Some(RowKey::Local(0)));
        press(&mut state, &commands, KeyCode::Down);
        assert_eq!(state.active_transcript().focus, Some(RowKey::Local(2)));
        press(&mut state, &commands, KeyCode::Down);
        assert_eq!(state.active_transcript().focus, Some(RowKey::Local(4)));
        press(&mut state, &commands, KeyCode::Down);
        assert_eq!(state.active_transcript().focus, Some(RowKey::Local(4)));
        assert_eq!(state.input(), "keep draft");

        // Enter toggles the same row action as a click.
        press(&mut state, &commands, KeyCode::Enter);
        assert!(state.transcript.open_rows.contains(&RowKey::Local(4)));
        let opened = focus_fixture_draw(&mut state, &mut layout, 70, 24);
        assert!(opened.contains("three"), "{opened}");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(!state.transcript.open_rows.contains(&RowKey::Local(4)));

        // A second F2 exits focus too and restores the follow mode captured on
        // entry; Esc returns the untouched draft and restores follow.
        press(&mut state, &commands, KeyCode::F(2));
        assert!(state.active_transcript().focus.is_none());
        let _ = focus_fixture_draw(&mut state, &mut layout, 70, 24);
        press(&mut state, &commands, KeyCode::F(2));
        assert!(state.active_transcript().focus.is_some());
        state.transcript.scroll = 2;
        state.transcript.detached_at_tail = false;
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.active_transcript().focus.is_none());
        assert_eq!(state.input(), "keep draft");
        assert_eq!(state.transcript.scroll, 0);
        assert!(!state.transcript.detached());
        let exited = focus_fixture_draw(&mut state, &mut layout, 70, 24);
        assert!(!exited.contains("↑↓ move"), "{exited}");

        // Restoring a detached reading position on focus exit keeps follow off.
        let _ = focus_fixture_draw(&mut state, &mut layout, 70, 24);
        state.transcript.scroll = 2;
        state.transcript.detached_at_tail = false;
        press(&mut state, &commands, KeyCode::F(2));
        assert!(state.active_transcript().focus.is_some());
        state.transcript.scroll = 0;
        state.transcript.detached_at_tail = false;
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.active_transcript().focus.is_none());
        assert_eq!(state.transcript.scroll, 2);
        assert!(!state.transcript.detached_at_tail);

        // History recall works normally outside focus.
        state.transcript.scroll = 0;
        state.set_input(String::new());
        state.record_prompt("earlier prompt");
        state.record_prompt("last prompt");
        press(&mut state, &commands, KeyCode::Up);
        assert_eq!(state.input(), "last prompt");

        // An empty view is a no-op for F2.
        let mut empty = crate::run::test_support::state();
        let (empty_commands, _empty_received) = crate::bridge::command_channel();
        let mut empty_layout = crate::ui::TranscriptLayout::default();
        empty.set_input("empty draft".to_owned());
        let _ = focus_fixture_draw(&mut empty, &mut empty_layout, 60, 18);
        press(&mut empty, &empty_commands, KeyCode::F(2));
        assert!(empty.active_transcript().focus.is_none());
        assert_eq!(empty.input(), "empty draft");

        // Folded parent: a focused child folds into the visible group ancestor,
        // and the target refreshes when a focused row disappears.
        let mut folded = crate::run::test_support::state();
        let (folded_commands, _folded_received) = crate::bridge::command_channel();
        let mut folded_layout = crate::ui::TranscriptLayout::default();
        focus_fixture_set(
            &mut folded,
            vec![
                focus_fixture_tool("c1", "bash", "cargo check", "one"),
                focus_fixture_tool("c2", "read_file", "src/a.rs", "two"),
            ],
        );
        let _ = focus_fixture_draw(&mut folded, &mut folded_layout, 60, 20);
        press(&mut folded, &folded_commands, KeyCode::F(2));
        let group_key = folded
            .active_transcript()
            .focus
            .clone()
            .expect("focus enters on the group summary");
        assert!(matches!(group_key, RowKey::Group(_)), "{group_key:?}");
        press(&mut folded, &folded_commands, KeyCode::Enter);
        assert!(folded.transcript.open_rows.contains(&group_key));
        let _ = focus_fixture_draw(&mut folded, &mut folded_layout, 60, 20);
        press(&mut folded, &folded_commands, KeyCode::Down);
        assert_eq!(folded.active_transcript().focus, Some(RowKey::Local(0)));
        press(&mut folded, &folded_commands, KeyCode::Down);
        assert_eq!(folded.active_transcript().focus, Some(RowKey::Local(1)));
        folded.toggle_row(group_key.clone());
        let _ = focus_fixture_draw(&mut folded, &mut folded_layout, 60, 20);
        assert_eq!(
            folded.active_transcript().focus,
            Some(group_key),
            "a folded child focus did not move to the visible group ancestor"
        );

        // Disappearing target: focus moves to a remaining visible action, and
        // exits when no action remains.
        let mut gone = crate::run::test_support::state();
        let (gone_commands, _gone_received) = crate::bridge::command_channel();
        let mut gone_layout = crate::ui::TranscriptLayout::default();
        focus_fixture_set(
            &mut gone,
            vec![
                focus_fixture_tool("c1", "bash", "cargo check", "one"),
                Entry::Assistant("gap".to_owned()),
                focus_fixture_tool("c2", "bash", "cargo fmt", "two"),
            ],
        );
        let _ = focus_fixture_draw(&mut gone, &mut gone_layout, 60, 20);
        press(&mut gone, &gone_commands, KeyCode::F(2));
        assert_eq!(gone.active_transcript().focus, Some(RowKey::Local(2)));
        focus_fixture_set(
            &mut gone,
            vec![
                focus_fixture_tool("c1", "bash", "cargo check", "one"),
                Entry::Assistant("gap".to_owned()),
            ],
        );
        let _ = focus_fixture_draw(&mut gone, &mut gone_layout, 60, 20);
        assert_eq!(gone.active_transcript().focus, Some(RowKey::Local(0)));
        focus_fixture_set_keyed(
            &mut gone,
            vec![Entry::Assistant("only text".to_owned())],
            vec![RowKey::Local(99)],
        );
        let _ = focus_fixture_draw(&mut gone, &mut gone_layout, 60, 20);
        assert!(gone.active_transcript().focus.is_none());

        // Completion popups and overlays take priority over F2/focus keys.
        let mut popup = crate::run::test_support::state();
        let (popup_commands, _popup_received) = crate::bridge::command_channel();
        let mut popup_layout = crate::ui::TranscriptLayout::default();
        focus_fixture_set(
            &mut popup,
            vec![
                focus_fixture_tool("c1", "bash", "cargo check", "one"),
                Entry::Assistant("gap".to_owned()),
            ],
        );
        let _ = focus_fixture_draw(&mut popup, &mut popup_layout, 60, 20);
        popup.help = true;
        press(&mut popup, &popup_commands, KeyCode::F(2));
        assert!(popup.active_transcript().focus.is_none());
        assert!(popup.help);
        popup.help = false;

        popup.overlays.question = Some(QuestionProgress::begin(question_request()));
        press(&mut popup, &popup_commands, KeyCode::F(2));
        assert!(popup.active_transcript().focus.is_none());
        popup.overlays.question = None;

        popup.login.modal = Some(crate::state::LoginModal::default());
        press(&mut popup, &popup_commands, KeyCode::F(2));
        assert!(popup.active_transcript().focus.is_none());
        popup.login.modal = None;

        popup.overlays.plan_choice = Some(PlanChoice {
            plan: "ship it".to_owned(),
            highlight: 0,
        });
        press(&mut popup, &popup_commands, KeyCode::F(2));
        assert!(popup.active_transcript().focus.is_none());
        assert!(popup.overlays.plan_choice.is_none());

        popup.set_input("/mo".to_owned());
        popup.refresh_completions();
        assert!(popup.completion_visible(), "slash completion did not open");
        press(&mut popup, &popup_commands, KeyCode::F(2));
        assert!(
            popup.active_transcript().focus.is_none(),
            "F2 entered focus while completion popup was open"
        );
        popup.set_input(String::new());
        popup.refresh_completions();
        let _ = focus_fixture_draw(&mut popup, &mut popup_layout, 60, 20);
        press(&mut popup, &popup_commands, KeyCode::F(2));
        assert!(popup.active_transcript().focus.is_some());
        let focused = popup.active_transcript().focus.clone();
        popup.set_input("/mo".to_owned());
        popup.refresh_completions();
        assert!(popup.completion_visible());
        press(&mut popup, &popup_commands, KeyCode::Down);
        assert_eq!(popup.active_transcript().focus, focused);
        press(&mut popup, &popup_commands, KeyCode::Esc);
        assert!(!popup.completion_visible());
        assert_eq!(popup.active_transcript().focus, focused);
        press(&mut popup, &popup_commands, KeyCode::Esc);
        assert!(popup.active_transcript().focus.is_none());

        // Clipped/visible-action traversal only walks targets on screen.
        let mut clipped = crate::run::test_support::state();
        let (clipped_commands, _clipped_received) = crate::bridge::command_channel();
        let mut clipped_layout = crate::ui::TranscriptLayout::default();
        let mut clipped_entries = Vec::new();
        for index in 0..8 {
            clipped_entries.push(focus_fixture_tool(
                &format!("c{index}"),
                "bash",
                &format!("command {index}"),
                "body",
            ));
            clipped_entries.push(Entry::Assistant(format!("gap {index}")));
        }
        focus_fixture_set(&mut clipped, clipped_entries);
        let _ = focus_fixture_draw(&mut clipped, &mut clipped_layout, 50, 17);
        let targets = clipped.active_transcript().focus_targets();
        assert!(
            (2..8).contains(&targets.len()),
            "the clipped viewport published {} actions: {targets:?}",
            targets.len()
        );
        press(&mut clipped, &clipped_commands, KeyCode::F(2));
        assert_eq!(clipped.active_transcript().focus, targets.last().cloned());
        let before = clipped.active_transcript().focus.clone();
        press(&mut clipped, &clipped_commands, KeyCode::Up);
        assert_ne!(clipped.active_transcript().focus, before);
        assert!(
            targets.contains(clipped.active_transcript().focus.as_ref().unwrap()),
            "focus left the visible action targets"
        );
        assert!(
            clipped
                .active_transcript()
                .focus
                .as_ref()
                .is_none_or(|focus| targets.contains(focus)),
            "focus moved to a clipped-off action"
        );

        // F2 while viewing the body of an open call focuses that call and
        // scrolls its header back on screen.
        let mut body_state = crate::run::test_support::state();
        let (body_commands, _body_received) = crate::bridge::command_channel();
        let mut body_layout = crate::ui::TranscriptLayout::default();
        let body = (0..40)
            .map(|index| format!("body line {index:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        focus_fixture_set(
            &mut body_state,
            vec![
                focus_fixture_tool("big", "bash", "cargo check", &body),
                Entry::Assistant("tail".to_owned()),
            ],
        );
        body_state.toggle_row(RowKey::Local(0));
        let _ = focus_fixture_draw(&mut body_state, &mut body_layout, 50, 16);
        body_state.transcript.scroll = body_state.transcript.max_scroll.saturating_sub(10);
        body_state.transcript.detached_at_tail = false;
        let scrolled = focus_fixture_draw(&mut body_state, &mut body_layout, 50, 16);
        assert!(scrolled.contains("body line"), "{scrolled}");
        assert!(
            !body_state
                .active_transcript()
                .hits
                .iter()
                .any(|hit| hit.row == RowKey::Local(0)),
            "the header was still visible in the body-only viewport"
        );
        press(&mut body_state, &body_commands, KeyCode::F(2));
        assert_eq!(body_state.active_transcript().focus, Some(RowKey::Local(0)));
        let revealed = focus_fixture_draw(&mut body_state, &mut body_layout, 50, 16);
        assert!(
            body_state
                .active_transcript()
                .hits
                .iter()
                .any(|hit| hit.row == RowKey::Local(0)),
            "focus did not reveal the call header: {revealed}"
        );
        // If the focused row is scrolled off screen by another surface, the
        // next frame brings it back on screen.
        body_state.transcript.scroll = body_state.transcript.max_scroll.saturating_sub(10);
        body_state.transcript.detached_at_tail = false;
        let _ = focus_fixture_draw(&mut body_state, &mut body_layout, 50, 16);
        assert!(
            body_state
                .active_transcript()
                .hits
                .iter()
                .any(|hit| hit.row == RowKey::Local(0)),
            "focus was not kept on screen"
        );

        // Member footer chrome returns after focus exits.
        let mut member_state = crate::run::test_support::state();
        let (member_commands, _member_received) = crate::bridge::command_channel();
        let mut member_layout = crate::ui::TranscriptLayout::default();
        let agent = AgentView {
            id: "a1".to_owned(),
            name: Some("solo".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status: ChildStatus::Sleeping,
            elapsed_ms: 0,
            steps: 0,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        };
        member_state.agents.views = vec![agent.clone()];
        member_state.open_member(&agent);
        let member = member_state.member.as_mut().expect("member view");
        member.transcript.entries = vec![focus_fixture_tool("c1", "bash", "cargo check", "one")];
        member.transcript.row_keys = vec![RowKey::Local(0)];
        member_state.set_input("member draft".to_owned());
        let member_before = focus_fixture_draw(&mut member_state, &mut member_layout, 70, 24);
        assert!(member_before.contains("esc back"), "{member_before}");
        press(&mut member_state, &member_commands, KeyCode::F(2));
        assert_eq!(
            member_state.active_transcript().focus,
            Some(RowKey::Local(0))
        );
        let member_focus = focus_fixture_draw(&mut member_state, &mut member_layout, 70, 24);
        assert!(
            member_focus.contains("↑↓ move · enter toggle · esc back"),
            "{member_focus}"
        );
        press(&mut member_state, &member_commands, KeyCode::Esc);
        assert!(member_state.active_transcript().focus.is_none());
        assert!(
            member_state.member.is_some(),
            "focus exit popped the member"
        );
        assert_eq!(member_state.input(), "member draft");
        let member_after = focus_fixture_draw(&mut member_state, &mut member_layout, 70, 24);
        assert!(
            member_after.contains("esc back") && !member_after.contains("↑↓ move"),
            "{member_after}"
        );
    }

    #[test]
    fn expand_all_override_restores_individual_open_rows() {
        let mut state = crate::run::test_support::state();
        let (commands, mut received) = crate::bridge::command_channel();
        let mut layout = crate::ui::TranscriptLayout::default();
        state.reasoning.show_reasoning = false;

        let script_preview = ToolPreview {
            kind: PreviewKind::Code,
            language: Some("javascript".to_owned()),
            source: Some("let sourceVisible = 1;".to_owned()),
            nested: vec![PreviewNestedCall {
                id: "n1".to_owned(),
                tool: "read_file".to_owned(),
                arguments: Some(r#"{"path":"audit.txt"}"#.to_owned()),
                status: Some("ok".to_owned()),
                content: "nested output".to_owned(),
                truncated: false,
                progress: String::new(),
            }],
            text: String::new(),
        };

        let initial_keys = vec![
            RowKey::Local(0),
            RowKey::Local(1),
            RowKey::Local(2),
            RowKey::Local(3),
            RowKey::Skill(dx_core::event::OccurrenceId::new(
                0,
                dx_core::event::HistoryRole::Skill,
                1,
            )),
            RowKey::Local(5),
        ];
        focus_fixture_set_keyed(
            &mut state,
            vec![
                focus_fixture_tool("c1", "bash", "cargo check", "alpha output"),
                Entry::Assistant("gap".to_owned()),
                Entry::Reasoning {
                    text: "secret thought".to_owned(),
                    duration: None,
                },
                focus_fixture_tool_preview(
                    "c2",
                    dx_core::codemode::NAME,
                    "script",
                    "script result",
                    script_preview.clone(),
                ),
                Entry::Skill {
                    invocation: dx_core::event::SkillInvocation::new("review", None),
                    content: "skill body visible".to_owned(),
                    truncated: false,
                },
                Entry::Assistant("gap two".to_owned()),
            ],
            initial_keys.clone(),
        );

        // Individually open one child before the overlay.
        state.toggle_row(RowKey::Local(0));
        let individually_open_rows = state.transcript.open_rows.clone();
        assert_eq!(
            individually_open_rows,
            [RowKey::Local(0)].into_iter().collect()
        );
        let before = focus_fixture_draw(&mut state, &mut layout, 80, 30);
        assert!(before.contains("alpha output"), "{before}");
        assert!(!before.contains("sourceVisible"), "{before}");
        assert!(!before.contains("skill body visible"), "{before}");
        assert!(!before.contains("secret thought"), "{before}");

        // Ctrl+O overlays all tool rows in this view without erasing flags.
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        );
        assert!(state.transcript.expanded);
        assert_eq!(state.transcript.open_rows, individually_open_rows);
        let overlaid = focus_fixture_draw(&mut state, &mut layout, 80, 30);
        assert!(overlaid.contains("alpha output"), "{overlaid}");
        assert!(overlaid.contains("sourceVisible"), "{overlaid}");
        assert!(overlaid.contains("nested output"), "{overlaid}");
        assert!(overlaid.contains("skill body visible"), "{overlaid}");
        assert!(
            !overlaid.contains("secret thought"),
            "Ctrl+O expanded hidden reasoning: {overlaid}"
        );
        assert!(!state.reasoning.show_reasoning);

        // Newly arriving rows inherit the overlay, while their individual flags
        // stay closed.
        let entries = vec![
            focus_fixture_tool("c1", "bash", "cargo check", "alpha output"),
            Entry::Assistant("gap".to_owned()),
            Entry::Reasoning {
                text: "secret thought".to_owned(),
                duration: None,
            },
            focus_fixture_tool_preview(
                "c2",
                dx_core::codemode::NAME,
                "script",
                "script result",
                script_preview.clone(),
            ),
            Entry::Skill {
                invocation: dx_core::event::SkillInvocation::new("review", None),
                content: "skill body visible".to_owned(),
                truncated: false,
            },
            Entry::Assistant("gap two".to_owned()),
            Entry::Assistant("gap three".to_owned()),
            focus_fixture_tool("c3", "bash", "cargo fmt", "fmt output"),
            focus_fixture_tool("c4", "read_file", "src/b.rs", "read output"),
        ];
        let mut keys = initial_keys;
        keys.extend([RowKey::Local(6), RowKey::Local(7), RowKey::Local(8)]);
        focus_fixture_set_keyed(&mut state, entries, keys);
        assert_eq!(state.transcript.open_rows, individually_open_rows);
        let appended = focus_fixture_draw(&mut state, &mut layout, 80, 34);
        assert!(appended.contains("fmt output"), "{appended}");
        assert!(appended.contains("read output"), "{appended}");
        assert_eq!(state.transcript.open_rows, individually_open_rows);

        // A member transcript has its own overlay; switching agents away and
        // back restores its individual choices, and Ctrl+O clears only the
        // active view's overlay.
        let agent_a = AgentView {
            id: "a".to_owned(),
            name: Some("alpha".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status: ChildStatus::Working,
            elapsed_ms: 0,
            steps: 0,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        };
        let agent_b = AgentView {
            id: "b".to_owned(),
            name: Some("beta".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status: ChildStatus::Working,
            elapsed_ms: 0,
            steps: 0,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        };
        state.agents.views = vec![agent_a.clone(), agent_b.clone()];
        state.show_member("a", &commands);
        let _ = received.try_recv();
        {
            let member = state.member.as_mut().expect("member A");
            member.transcript.entries = vec![
                focus_fixture_tool("a1", "bash", "cargo run", "a output"),
                Entry::Assistant("a gap".to_owned()),
            ];
            member.transcript.row_keys = vec![RowKey::Local(0), RowKey::Local(1)];
        }
        state.toggle_row(RowKey::Local(0));
        let member_individual = state.active_transcript().open_rows.clone();
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        );
        assert!(state.member.as_ref().unwrap().transcript.expanded);
        assert!(
            state.transcript.expanded,
            "an active member Ctrl+O changed the root overlay"
        );
        let member_overlaid = focus_fixture_draw(&mut state, &mut layout, 80, 28);
        assert!(member_overlaid.contains("a output"), "{member_overlaid}");

        state.show_member("b", &commands);
        let _ = received.try_recv();
        {
            let member = state.member.as_mut().expect("member B");
            member.transcript.entries =
                vec![focus_fixture_tool("b1", "bash", "cargo test", "b output")];
            member.transcript.row_keys = vec![RowKey::Local(0)];
        }
        let _ = focus_fixture_draw(&mut state, &mut layout, 80, 28);
        state.show_member("a", &commands);
        let _ = received.try_recv();
        {
            let member = state.member.as_mut().expect("member A returned");
            member.transcript.entries = vec![
                focus_fixture_tool("a1", "bash", "cargo run", "a output"),
                Entry::Assistant("a gap".to_owned()),
            ];
            member.transcript.row_keys = vec![RowKey::Local(0), RowKey::Local(1)];
        }
        let returned = focus_fixture_draw(&mut state, &mut layout, 80, 28);
        assert!(returned.contains("a output"), "{returned}");
        let member = state.member.as_ref().expect("member A returned");
        assert!(
            member.transcript.expanded,
            "member overlay was not restored"
        );
        assert_eq!(member.transcript.open_rows, member_individual);
        assert!(
            state.transcript.expanded,
            "root overlay changed while in member"
        );

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        );
        let member_cleared = focus_fixture_draw(&mut state, &mut layout, 80, 28);
        assert!(member_cleared.contains("a output"), "{member_cleared}");
        assert!(!state.member.as_ref().unwrap().transcript.expanded);
        assert_eq!(
            state.member.as_ref().unwrap().transcript.open_rows,
            member_individual
        );
        assert!(state.transcript.expanded);

        // Return to root: its overlay survived the agent switch. Login owns
        // Ctrl+O while its form is open; another Ctrl+O clears only the root
        // overlay and restores the saved individual choices.
        state.navigate_root();
        assert!(state.member.is_none());
        assert!(state.transcript.expanded);
        assert_eq!(state.transcript.open_rows, individually_open_rows);

        state.login.modal = Some(crate::state::LoginModal {
            authorization_url: Some(dx_core::Secret::new("https://auth.example/x")),
            attempt_generation: 42,
            ..Default::default()
        });
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        );
        assert!(
            state
                .login
                .modal
                .as_ref()
                .is_some_and(|modal| modal.browser_requested)
        );
        let opened = state.take_login_browser_request();
        assert!(
            matches!(opened, Some((42, ref url)) if url.expose() == "https://auth.example/x"),
            "login Ctrl+O did not request the authorization URL"
        );
        assert!(
            state.transcript.expanded,
            "login Ctrl+O leaked into the transcript overlay"
        );
        state.login.modal = None;

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        );
        assert!(!state.transcript.expanded);
        let restored_open_rows = state.transcript.open_rows.clone();
        assert_eq!(
            restored_open_rows, individually_open_rows,
            "clearing the overlay changed the saved individual choices"
        );
        let restored = focus_fixture_draw(&mut state, &mut layout, 80, 34);
        assert!(restored.contains("alpha output"), "{restored}");
        for hidden in [
            "fmt output",
            "read output",
            "sourceVisible",
            "nested output",
            "skill body visible",
            "secret thought",
        ] {
            assert!(
                !restored.contains(hidden),
                "{hidden} remained after restoring individual choices: {restored}"
            );
        }
        assert!(!state.reasoning.show_reasoning);
        assert!(
            state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Tool { call_id, .. } if call_id == "c4")),
            "appended group rows disappeared with the overlay"
        );
    }

    fn focus_fixture_tool_history_entry(call_id: &str) -> HistoryEntry {
        HistoryEntry {
            compaction: None,
            nested_audit: Vec::new(),
            role: HistoryRole::Tool,
            text: "checks passed".to_owned(),
            images: Vec::new(),
            tool: Some("bash".to_owned()),
            arguments: Some(serde_json::json!({"command": "cargo check"})),
            status: Some(dx_core::tool::ToolStatus::Ok),
            truncated: false,
            call_id: Some(call_id.to_owned()),
            running: false,
            delivery_id: None,
            facts: None,
            identity: HistoryIdentity::default(),
            skill: None,
        }
    }

    #[test]
    fn focus_survives_member_loading() {
        let mut state = crate::run::test_support::state();
        let (commands, mut received) = crate::bridge::command_channel();
        let mut layout = crate::ui::TranscriptLayout::default();
        state.agents.views = vec![
            roster_agent("a", "alpha", ChildStatus::Working),
            roster_agent("b", "beta", ChildStatus::Working),
        ];

        state.show_member("a", &commands);
        let _ = received.try_recv();
        {
            let member = state.member.as_mut().expect("member A");
            member.loading = false;
            member.transcript.entries = vec![focus_fixture_tool(
                "t1",
                "bash",
                "cargo check",
                "alpha output",
            )];
            member.transcript.row_keys = vec![RowKey::CallId("t1".to_owned())];
        }
        let _ = focus_fixture_draw(&mut state, &mut layout, 70, 24);
        press(&mut state, &commands, KeyCode::F(2));
        let focused = RowKey::CallId("t1".to_owned());
        assert_eq!(state.active_transcript().focus, Some(focused.clone()));
        assert!(state.active_transcript().focus_restore.is_some());

        // Leaving and coming back restores the saved focus before the async
        // history snapshot arrives.
        state.show_member("b", &commands);
        let _ = received.try_recv();
        let _ = focus_fixture_draw(&mut state, &mut layout, 70, 24);
        state.back(&commands);
        let _ = received.try_recv();
        {
            let member = state.member.as_ref().expect("member A loading");
            assert_eq!(member.agent, "a");
            assert!(member.loading, "the member history should still be loading");
            assert_eq!(member.transcript.focus, Some(focused.clone()));
        }
        let loading = focus_fixture_draw(&mut state, &mut layout, 70, 24);
        assert!(loading.contains("Loading history"), "{loading}");
        {
            let member = state.member.as_ref().expect("member A loading frame");
            assert_eq!(
                member.transcript.focus,
                Some(focused.clone()),
                "the empty loading frame dropped saved focus"
            );
            assert!(
                member.transcript.focus_restore.is_some(),
                "the empty loading frame dropped saved follow state"
            );
        }

        // Once history arrives with the matching stable row key, focus stays
        // on it and the row is visible.
        load_member_history(
            &mut state,
            "a",
            vec![focus_fixture_tool_history_entry("t1")],
        );
        let member = state.member.as_ref().expect("member A history");
        assert!(!member.loading);
        assert!(member.transcript.row_keys.contains(&focused));
        let arrived = focus_fixture_draw(&mut state, &mut layout, 70, 24);
        let member = state.member.as_ref().expect("member A history frame");
        assert_eq!(
            member.transcript.focus,
            Some(focused.clone()),
            "loaded history lost the restored focus"
        );
        assert!(
            member.transcript.hits.iter().any(|hit| hit.row == focused),
            "the restored focused row was not visible: {arrived}"
        );
    }

    #[test]
    fn focus_scrolls_overlay_rows_into_view() {
        let mut state = crate::run::test_support::state();
        let mut layout = crate::ui::TranscriptLayout::default();
        let nested_content = (0..40)
            .map(|index| format!("nested line {index:02}"))
            .collect::<Vec<_>>()
            .join("\n");
        let preview = ToolPreview {
            kind: PreviewKind::Code,
            language: Some("javascript".to_owned()),
            source: Some("const sourceVisible = 1;".to_owned()),
            nested: vec![PreviewNestedCall {
                id: "n1".to_owned(),
                tool: "read_file".to_owned(),
                arguments: Some(r#"{"path":"audit.txt"}"#.to_owned()),
                status: Some("ok".to_owned()),
                content: nested_content,
                truncated: false,
                progress: String::new(),
            }],
            text: String::new(),
        };
        let mut spawn = focus_fixture_tool(
            "spawn",
            "spawn_agents",
            "spawn",
            "a1 started: role worker, isolation shared, model m",
        );
        if let Entry::Tool { facts, .. } = &mut spawn {
            *facts = Some(dx_core::tool::ToolDisplayFacts {
                agents: Some(1),
                agent_names: vec!["worker".to_owned()].into_boxed_slice(),
                ..dx_core::tool::ToolDisplayFacts::default()
            });
        }
        focus_fixture_set_keyed(
            &mut state,
            vec![
                spawn,
                focus_fixture_tool_preview(
                    "c2",
                    dx_core::codemode::NAME,
                    "script",
                    "done",
                    preview,
                ),
            ],
            vec![RowKey::Local(0), RowKey::Local(1)],
        );
        state.transcript.expanded = true;
        let _ = focus_fixture_draw(&mut state, &mut layout, 80, 20);
        state.transcript.scroll = state.transcript.max_scroll;
        state.transcript.detached_at_tail = false;
        let top = focus_fixture_draw(&mut state, &mut layout, 80, 20);
        let source_key = RowKey::Source(Box::new(RowKey::Local(1)));
        let nested_key = RowKey::Nested(Box::new(RowKey::Local(1)), "n1".to_owned());
        let agent_key = RowKey::Agent("worker".to_owned());
        for key in [&source_key, &nested_key, &agent_key] {
            assert!(
                state.transcript.hits.iter().any(|hit| &hit.row == key),
                "missing overlay row {key:?} in top viewport: {top}"
            );
        }

        // With grouping disabled by Ctrl+O, each focused child row is found
        // and scrolled back instead of being replaced by a fallback target.
        for key in [source_key, nested_key, agent_key] {
            state.transcript.focus = Some(key.clone());
            state.transcript.focus_line = None;
            state.transcript.scroll = 0;
            state.transcript.detached_at_tail = false;
            let screen = focus_fixture_draw(&mut state, &mut layout, 80, 20);
            assert_eq!(
                state.transcript.focus,
                Some(key.clone()),
                "focus moved off overlay row {key:?}"
            );
            assert!(
                state.transcript.hits.iter().any(|hit| hit.row == key),
                "focused overlay row {key:?} was not scrolled back on screen: {screen}"
            );
        }
    }

    #[test]
    fn skill_palette_and_suggestions_use_installed_names() {
        let mut state = fresh_state();
        let (commands, _received) = crate::bridge::command_channel();
        load_skills(
            &mut state,
            vec![
                skill("review", "Review a change.", None),
                crate::run::test_support::value_skill("explain", "Explain a file.", None),
                skill("release", "Prepare a release.", None),
            ],
        );
        let palette: Vec<_> = crate::commands::palette_rows(&state, "skill")
            .iter()
            .map(crate::commands::PaletteRow::name)
            .collect();
        assert_eq!(
            palette,
            vec!["/skill:review", "/skill:explain", "/skill:release"]
        );
        assert!(palette.iter().all(|name| name != "/skill"));
        let review: Vec<_> = crate::commands::palette_rows(&state, "review")
            .iter()
            .map(crate::commands::PaletteRow::name)
            .collect();
        assert_eq!(review, vec!["/skill:review"]);

        press(&mut state, &commands, KeyCode::Char('?'));
        type_text(&mut state, &commands, "skill");
        let screen = draw_screen(&mut state, 100, 30);
        for name in ["/skill:review", "/skill:explain", "/skill:release"] {
            assert!(screen.contains(name), "palette missing {name}: {screen}");
        }
        press(&mut state, &commands, KeyCode::Esc);

        // `/skill` and `/skill:` invoke the first visible suggestion on Enter.
        for typed in ["/skill", "/skill:"] {
            let mut state = fresh_state();
            let (commands, mut received) = crate::bridge::command_channel();
            load_skills(
                &mut state,
                vec![
                    skill("review", "Review a change.", None),
                    skill("release", "Prepare a release.", None),
                    crate::run::test_support::value_skill("explain", "Explain a file.", None),
                ],
            );
            type_text(&mut state, &commands, typed);
            assert_eq!(
                state.selected_completion().map(|row| row.label()),
                Some("/skill:review".to_owned()),
                "{typed}"
            );
            press(&mut state, &commands, KeyCode::Enter);
            let messages = sent(&mut received);
            assert!(
                matches!(
                    messages.as_slice(),
                    [TuiCommand::ActivateSkill { invocation, .. }]
                        if invocation == &SkillInvocation::new("review", None)
                ),
                "{typed}: {messages:?}"
            );
            assert_eq!(state.input(), "", "{typed}");
            assert!(state.busy, "{typed}");
        }

        // Without a match the prefixes are blocked without consuming the draft.
        for typed in ["/skill", "/skill:"] {
            let mut state = fresh_state();
            let (commands, mut received) = crate::bridge::command_channel();
            load_skills(&mut state, Vec::new());
            type_text(&mut state, &commands, typed);
            press(&mut state, &commands, KeyCode::Enter);
            assert_eq!(state.input(), typed);
            assert!(!state.busy);
            assert!(
                state.status.contains("usage: /skill:<name>"),
                "{}",
                state.status
            );
            assert!(sent(&mut received).is_empty());
        }

        // The old spaced form is rejected.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
        type_text(&mut state, &commands, "/skill review");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/skill review");
        assert!(
            state.status.contains("unknown command /skill"),
            "{}",
            state.status
        );
        assert!(!state.busy);
        assert!(sent(&mut received).is_empty());

        // A value is accepted only for a skill that declares $ARGUMENTS.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        load_skills(
            &mut state,
            vec![
                skill("review", "Review a change.", None),
                crate::run::test_support::value_skill("explain", "Explain a file.", None),
            ],
        );
        type_text(&mut state, &commands, "/skill:explain why it works");
        press(&mut state, &commands, KeyCode::Enter);
        let messages = sent(&mut received);
        assert!(
            matches!(
                messages.as_slice(),
                [TuiCommand::ActivateSkill { invocation, .. }]
                    if invocation
                        == &SkillInvocation::new("explain", Some("why it works".to_owned()))
            ),
            "{messages:?}"
        );

        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
        type_text(&mut state, &commands, "/skill:review value");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/skill:review value");
        assert!(
            state.status.starts_with("usage: /skill:review"),
            "{}",
            state.status
        );
        assert!(state.status.contains("takes no value"), "{}", state.status);
        assert!(!state.busy);
        assert!(sent(&mut received).is_empty());

        // A stale catalog refresh cannot change the chosen skill.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        load_skills(
            &mut state,
            vec![
                skill("review", "Review a change.", None),
                skill("release", "Prepare a release.", None),
            ],
        );
        type_text(&mut state, &commands, "/skill:r");
        assert_eq!(
            state.selected_completion().map(|row| row.label()),
            Some("/skill:release".to_owned())
        );
        press(&mut state, &commands, KeyCode::Down);
        assert_eq!(
            state.selected_completion().map(|row| row.label()),
            Some("/skill:review".to_owned())
        );
        state.apply_skills(crate::bridge::SkillsSnapshot {
            loaded: true,
            epoch: 1,
            target: None,
            generation: 0,
            skills: vec![skill("release", "Changed order.", None)],
        });
        assert_eq!(
            state.selected_completion().map(|row| row.label()),
            Some("/skill:review".to_owned()),
            "stale generation replaced the selection"
        );
        press(&mut state, &commands, KeyCode::Enter);
        let messages = sent(&mut received);
        assert!(
            matches!(
                messages.as_slice(),
                [TuiCommand::ActivateSkill { invocation, .. }]
                    if invocation == &SkillInvocation::new("review", None)
            ),
            "{messages:?}"
        );

        // A newer catalog may reorder the list while preserving the chosen
        // skill by identity; removing it blocks instead of selecting another.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        load_skills(
            &mut state,
            vec![
                skill("review", "Review a change.", None),
                skill("release", "Prepare a release.", None),
            ],
        );
        type_text(&mut state, &commands, "/skill:");
        assert_eq!(
            state.selected_completion().map(|row| row.label()),
            Some("/skill:review".to_owned())
        );
        state.apply_skills(crate::bridge::SkillsSnapshot {
            loaded: true,
            epoch: 1,
            target: None,
            generation: 2,
            skills: vec![
                skill("alpha", "First.", None),
                skill("release", "Prepare a release.", None),
                skill("review", "Review a change.", None),
            ],
        });
        assert_eq!(
            state.selected_completion().map(|row| row.label()),
            Some("/skill:review".to_owned()),
            "catalog reorder changed the chosen skill"
        );
        state.apply_skills(crate::bridge::SkillsSnapshot {
            loaded: true,
            epoch: 1,
            target: None,
            generation: 3,
            skills: vec![
                skill("alpha", "First.", None),
                skill("release", "Prepare a release.", None),
            ],
        });
        assert!(state.selected_completion().is_none());
        type_text(&mut state, &commands, "");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/skill:");
        assert!(!state.busy);
        assert!(sent(&mut received).is_empty(), "removed skill ran another");

        // An unchanged snapshot does not rescan completions, and later
        // catalog refreshes keep the removed choice unselected instead of
        // falling back to the first remaining skill.
        let scans = state.completion_scans();
        state.apply_skills(crate::bridge::SkillsSnapshot {
            loaded: true,
            epoch: state.session_epoch(),
            target: None,
            generation: 3,
            skills: vec![
                skill("alpha", "First.", None),
                skill("release", "Prepare a release.", None),
            ],
        });
        assert_eq!(
            state.completion_scans(),
            scans,
            "unchanged catalog refreshed"
        );
        state.apply_skills(crate::bridge::SkillsSnapshot {
            loaded: true,
            epoch: state.session_epoch(),
            target: None,
            generation: 4,
            skills: vec![
                skill("alpha", "First.", None),
                skill("gamma", "Third.", None),
                skill("release", "Prepare a release.", None),
            ],
        });
        assert!(
            state.selected_completion().is_none(),
            "a later catalog refresh reselected another skill"
        );
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/skill:");
        assert!(!state.busy);
        assert!(sent(&mut received).is_empty());
    }

    #[test]
    fn deferred_skill_replay_resolves_once_catalog_arrives() {
        // A partial name resolves to the first visible suggestion once the
        // target catalog arrives, and the original draft waits until then.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/skill:rev");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/skill:rev");
        assert!(state.discovery.skill_command_pending.is_some());
        assert!(sent(&mut received).is_empty());

        super::super::commands::apply_skill_snapshot(
            &mut state,
            &commands,
            crate::bridge::SkillsSnapshot {
                loaded: true,
                epoch: 1,
                target: None,
                generation: 1,
                skills: vec![
                    skill("review", "Review a change.", None),
                    skill("release", "Prepare a release.", None),
                ],
            },
        );
        let messages = sent(&mut received);
        assert!(
            matches!(
                messages.as_slice(),
                [TuiCommand::ActivateSkill { invocation, delivery, .. }]
                    if invocation == &SkillInvocation::new("review", None)
                        && *delivery == dx_session::runtime::SkillDelivery::Enter
            ),
            "{messages:?}"
        );
        assert_eq!(state.input(), "");
        assert!(state.discovery.skill_command_pending.is_none());

        // A typed value survives the deferred partial-name resolution.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/skill:rev why it works");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/skill:rev why it works");
        super::super::commands::apply_skill_snapshot(
            &mut state,
            &commands,
            crate::bridge::SkillsSnapshot {
                loaded: true,
                epoch: 1,
                target: None,
                generation: 1,
                skills: vec![crate::run::test_support::value_skill(
                    "review",
                    "Review a change.",
                    None,
                )],
            },
        );
        let messages = sent(&mut received);
        assert!(
            matches!(
                messages.as_slice(),
                [TuiCommand::ActivateSkill { invocation, .. }]
                    if invocation
                        == &SkillInvocation::new(
                            "review",
                            Some("why it works".to_owned())
                        )
            ),
            "{messages:?}"
        );
        assert_eq!(state.input(), "");

        // An unknown name or illegal value restores the saved draft with a
        // local usage hint and sends nothing.
        for (typed, expected_hint) in [
            ("/skill:missing", "unknown skill missing"),
            ("/skill:review value", "takes no value"),
        ] {
            let mut state = fresh_state();
            let (commands, mut received) = crate::bridge::command_channel();
            type_text(&mut state, &commands, typed);
            press(&mut state, &commands, KeyCode::Enter);
            assert_eq!(state.input(), typed);
            assert!(state.discovery.skill_command_pending.is_some());
            super::super::commands::apply_skill_snapshot(
                &mut state,
                &commands,
                crate::bridge::SkillsSnapshot {
                    loaded: true,
                    epoch: 1,
                    target: None,
                    generation: 1,
                    skills: vec![skill("review", "Review a change.", None)],
                },
            );
            assert!(sent(&mut received).is_empty(), "{typed}");
            assert_eq!(state.input(), typed, "{typed}");
            assert!(
                state.status.contains(expected_hint),
                "{typed}: {}",
                state.status
            );
            assert!(state.discovery.skill_command_pending.is_none());
            assert!(!state.busy);
        }

        // A session switch drops a deferred command so it cannot activate in
        // the new session when that catalog arrives.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/skill:rev");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(state.discovery.skill_command_pending.is_some());
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });
        assert_eq!(state.session_epoch(), 2);
        assert!(state.discovery.skill_command_pending.is_none());
        super::super::commands::apply_skill_snapshot(
            &mut state,
            &commands,
            crate::bridge::SkillsSnapshot {
                loaded: true,
                epoch: 2,
                target: None,
                generation: 1,
                skills: vec![skill("review", "Review a change.", None)],
            },
        );
        assert!(sent(&mut received).is_empty());
    }

    #[test]
    fn deferred_skill_target_removed_restores_draft_with_member_name() {
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.agents.views = vec![roster_agent("a", "alpha", ChildStatus::Sleeping)];
        state.show_member("a", &commands);
        let _ = received.try_recv();
        type_text(&mut state, &commands, "/skill:review");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(sent(&mut received).is_empty());
        assert!(state.discovery.skill_command_pending.is_some());
        state.agents.views[0].status = ChildStatus::Removed;
        super::super::commands::apply_skill_snapshot(
            &mut state,
            &commands,
            crate::bridge::SkillsSnapshot {
                loaded: true,
                epoch: 1,
                target: Some("a".to_owned()),
                generation: 1,
                skills: vec![skill("review", "A review", None)],
            },
        );
        assert!(sent(&mut received).is_empty());
        assert_eq!(state.input(), "/skill:review");
        assert_eq!(
            state.status,
            "cannot invoke skill: @alpha is no longer available; nothing was sent"
        );
        assert_eq!(state.refusal_notice.as_deref(), Some(state.status.as_str()));
        assert!(state.discovery.skill_command_pending.is_none());
    }

    #[test]
    fn deferred_skill_replay_preserves_cursor_only_edits() {
        // Cursor motion while waiting for the catalog neither leaves an
        // accepted command in the composer nor duplicates a rejected draft.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/skill:rev");
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(state.input(), "/skill:rev");
        assert!(state.discovery.skill_command_pending.is_some());
        press(&mut state, &commands, KeyCode::Left);
        assert_eq!(state.input(), "/skill:rev");
        super::super::commands::apply_skill_snapshot(
            &mut state,
            &commands,
            crate::bridge::SkillsSnapshot {
                loaded: true,
                epoch: 1,
                target: None,
                generation: 1,
                skills: vec![skill("review", "Review a change.", None)],
            },
        );
        let messages = sent(&mut received);
        assert!(
            matches!(
                messages.as_slice(),
                [TuiCommand::ActivateSkill { invocation, .. }]
                    if invocation == &SkillInvocation::new("review", None)
            ),
            "{messages:?}"
        );
        assert_eq!(
            state.input(),
            "",
            "accepted deferred command stayed in the composer"
        );
        assert!(state.discovery.skill_command_pending.is_none());

        // A rejected replay keeps the moved-cursor draft exactly once.
        for (typed, expected_hint) in [
            ("/skill:missing", "unknown skill missing"),
            ("/skill:review value", "takes no value"),
        ] {
            let mut state = fresh_state();
            let (commands, mut received) = crate::bridge::command_channel();
            type_text(&mut state, &commands, typed);
            press(&mut state, &commands, KeyCode::Enter);
            press(&mut state, &commands, KeyCode::Left);
            assert_eq!(state.input(), typed);
            super::super::commands::apply_skill_snapshot(
                &mut state,
                &commands,
                crate::bridge::SkillsSnapshot {
                    loaded: true,
                    epoch: 1,
                    target: None,
                    generation: 1,
                    skills: vec![skill("review", "Review a change.", None)],
                },
            );
            assert!(sent(&mut received).is_empty(), "{typed}");
            assert_eq!(
                state.input(),
                typed,
                "{typed}: cursor-only edit duplicated the draft"
            );
            assert!(
                state.status.contains(expected_hint),
                "{typed}: {}",
                state.status
            );
            assert!(state.discovery.skill_command_pending.is_none());
            assert!(!state.busy);
        }
    }

    #[test]
    fn tui_skill_without_model_refuses_locally() {
        for typed in ["/skill:review", "/skill:rev"] {
            let mut state = fresh_state();
            state.header.model.clear();
            if typed == "/skill:review" {
                load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
            }
            let (commands, mut received) = crate::bridge::command_channel();
            type_text(&mut state, &commands, typed);
            press(&mut state, &commands, KeyCode::Enter);
            assert!(sent(&mut received).is_empty(), "{typed}");
            assert_eq!(state.input(), typed, "{typed}");
            assert!(!state.busy, "{typed}");
            assert!(
                state.status.contains("no model selected"),
                "{typed}: {}",
                state.status
            );
            assert!(state.discovery.skill_command_pending.is_none(), "{typed}");
        }

        // Palette activation takes the same local refusal and closes without
        // dispatching.
        let mut state = fresh_state();
        state.header.model.clear();
        load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
        let (commands, mut received) = crate::bridge::command_channel();
        press(&mut state, &commands, KeyCode::Char('?'));
        type_text(&mut state, &commands, "review");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(!state.help);
        assert!(sent(&mut received).is_empty());
        assert!(!state.busy);
        assert!(
            state.status.contains("no model selected"),
            "{}",
            state.status
        );
    }

    #[test]
    fn tui_idle_skill_expands_invocation_not_reasoning() {
        // Without a value: one activation command, one compact user row and
        // expandable instructions, with no duplicate user or tool entry.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        load_skills(
            &mut state,
            vec![crate::run::test_support::value_skill(
                "review",
                "Review a change.",
                None,
            )],
        );
        type_text(&mut state, &commands, "/skill:review");
        press(&mut state, &commands, KeyCode::Enter);
        let messages = sent(&mut received);
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            matches!(
                &messages[0],
                TuiCommand::ActivateSkill { invocation, .. }
                    if invocation == &SkillInvocation::new("review", None)
            ),
            "{messages:?}"
        );
        assert!(state.busy);

        let occurrence = OccurrenceId::new(0, HistoryRole::Skill, 1);
        state.apply_event(UiControl::SkillLoaded {
            invocation: SkillInvocation::new("review", None),
            occurrence,
            content: "Review the change carefully.".to_owned(),
            truncated: false,
        });
        state.reasoning.show_reasoning = false;
        state.transcript.push_row(
            Entry::Reasoning {
                text: "secret thought".to_owned(),
                duration: None,
            },
            None,
        );

        let delivered_labels: Vec<_> = state
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Skill { invocation, .. } => Some(invocation.label()),
                _ => None,
            })
            .collect();
        assert_eq!(delivered_labels, ["/skill:review"]);
        assert!(
            !state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::User(..) | Entry::Tool { .. }))
        );
        assert_eq!(state.transcript.row_keys[0], RowKey::Skill(occurrence));

        let collapsed = draw_screen(&mut state, 80, 24);
        assert!(collapsed.contains("/skill:review"), "{collapsed}");
        assert!(
            !collapsed.contains("Review the change carefully."),
            "{collapsed}"
        );
        assert!(!collapsed.contains("secret thought"), "{collapsed}");

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        );
        let overlaid = draw_screen(&mut state, 80, 24);
        assert!(
            overlaid.contains("Review the change carefully."),
            "{overlaid}"
        );
        assert!(
            !overlaid.contains("secret thought"),
            "Ctrl+O expanded hidden reasoning: {overlaid}"
        );
        assert!(state.transcript.open_rows.is_empty());

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        );
        let restored = draw_screen(&mut state, 80, 24);
        assert!(
            !restored.contains("Review the change carefully."),
            "{restored}"
        );
        assert!(!restored.contains("secret thought"), "{restored}");

        // The same row action expands the invocation individually.
        state.activate_row(RowKey::Skill(occurrence), &commands);
        assert!(
            state
                .transcript
                .open_rows
                .contains(&RowKey::Skill(occurrence))
        );
        let opened = draw_screen(&mut state, 80, 24);
        assert!(opened.contains("Review the change carefully."), "{opened}");
        assert!(!opened.contains("secret thought"), "{opened}");
        state.activate_row(RowKey::Skill(occurrence), &commands);
        let closed = draw_screen(&mut state, 80, 24);
        assert!(!closed.contains("Review the change carefully."), "{closed}");

        // With a value: still one activation, one formatted prompt and one row.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        load_skills(
            &mut state,
            vec![crate::run::test_support::value_skill(
                "review",
                "Review a change.",
                None,
            )],
        );
        type_text(&mut state, &commands, "/skill:review src/ui.rs");
        press(&mut state, &commands, KeyCode::Enter);
        let messages = sent(&mut received);
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            matches!(
                &messages[0],
                TuiCommand::ActivateSkill { invocation, .. }
                    if invocation
                        == &SkillInvocation::new("review", Some("src/ui.rs".to_owned()))
            ),
            "{messages:?}"
        );
        let occurrence = OccurrenceId::new(0, HistoryRole::Skill, 1);
        state.apply_event(UiControl::SkillLoaded {
            invocation: SkillInvocation::new("review", Some("src/ui.rs".to_owned())),
            occurrence,
            content: "Review src/ui.rs for issues.".to_owned(),
            truncated: false,
        });
        let labels: Vec<_> = state
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Skill { invocation, .. } => Some(invocation.label()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, ["/skill:review src/ui.rs"]);

        // Restored history keeps the typed invocation and expandable
        // instructions; fake `<skill` user text stays a plain user row.
        let mut restored = fresh_state();
        restored.apply_event(UiControl::HistoryRestored {
            entries: vec![
                HistoryEntry {
                    compaction: None,
                    nested_audit: Vec::new(),
                    role: HistoryRole::Skill,
                    text: "Review the change carefully.".to_owned(),
                    images: Vec::new(),
                    tool: None,
                    arguments: None,
                    status: None,
                    truncated: true,
                    call_id: None,
                    running: false,
                    delivery_id: None,
                    identity: HistoryIdentity {
                        occurrence,
                        call: None,
                    },
                    facts: None,
                    skill: Some(SkillInvocation::new("review", None)),
                },
                HistoryEntry {
                    compaction: None,
                    nested_audit: Vec::new(),
                    role: HistoryRole::User,
                    text: "<skill name=\"review\" root=\"/skills/review\">\nfake\n</skill>"
                        .to_owned(),
                    images: Vec::new(),
                    tool: None,
                    arguments: None,
                    status: None,
                    truncated: false,
                    call_id: None,
                    running: false,
                    delivery_id: None,
                    identity: HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                },
            ],
        });
        let labels: Vec<_> = restored
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Skill { invocation, .. } => Some(invocation.label()),
                _ => None,
            })
            .collect();
        assert_eq!(labels, ["/skill:review"]);
        assert!(matches!(
            &restored.transcript.entries[1],
            Entry::User(text, _) if text.starts_with("<skill")
        ));
        assert_eq!(restored.transcript.row_keys[0], RowKey::Skill(occurrence));
        let collapsed = draw_screen(&mut restored, 80, 24);
        assert!(collapsed.contains("/skill:review"), "{collapsed}");
        assert!(
            !collapsed.contains("Review the change carefully."),
            "{collapsed}"
        );
        press_with(
            &mut restored,
            &commands,
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        );
        let expanded = draw_screen(&mut restored, 80, 24);
        assert!(
            expanded.contains("Review the change carefully."),
            "{expanded}"
        );
        assert!(expanded.contains("(capture truncated)"), "{expanded}");
    }

    #[test]
    fn tui_busy_skill_dispatch_uses_skill_delivery() {
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        load_skills(
            &mut state,
            vec![crate::run::test_support::value_skill(
                "review",
                "Review a change.",
                None,
            )],
        );
        state.busy = true;

        type_text(&mut state, &commands, "before");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(matches!(
            sent(&mut received).as_slice(),
            [TuiCommand::Steer(text)] if text == "before"
        ));

        type_text(&mut state, &commands, "/skill:review");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(
            matches!(
                sent(&mut received).as_slice(),
                [TuiCommand::ActivateSkill { invocation, delivery, .. }]
                    if invocation == &SkillInvocation::new("review", None)
                        && *delivery == dx_session::runtime::SkillDelivery::Enter
            ),
            "busy Enter without a value must activate with Enter delivery"
        );

        type_text(&mut state, &commands, "/skill:review src");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(
            matches!(
                sent(&mut received).as_slice(),
                [TuiCommand::ActivateSkill { invocation, delivery, .. }]
                    if invocation
                        == &SkillInvocation::new("review", Some("src".to_owned()))
                        && *delivery == dx_session::runtime::SkillDelivery::Enter
            ),
            "busy Enter with a value must activate with Enter delivery"
        );

        type_text(&mut state, &commands, "after");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(matches!(
            sent(&mut received).as_slice(),
            [TuiCommand::Steer(text)] if text == "after"
        ));

        let steer_labels: Vec<_> = state.pending_steering().to_vec();
        assert_eq!(
            steer_labels,
            ["before", "/skill:review", "/skill:review src", "after"]
        );

        // Delivery publishes one ordered row per input and removes the pending
        // steering entry without duplicating a skill line.
        let view = state.view_key();
        let events = [
            ("before", None, None),
            (
                "<skill name=\"review\">\nReview for issues.\n</skill>",
                Some(SkillInvocation::new("review", None)),
                Some(OccurrenceId::new(1, HistoryRole::Skill, 1)),
            ),
            (
                "<skill name=\"review\">\nReview src for issues.\n</skill>",
                Some(SkillInvocation::new("review", Some("src".to_owned()))),
                Some(OccurrenceId::new(1, HistoryRole::Skill, 2)),
            ),
            ("after", None, None),
        ];
        for (text, skill, occurrence) in events {
            state.apply_event(UiEvent::Scoped {
                view: view.clone(),
                identity: occurrence.map(|occurrence| EventIdentity {
                    occurrence: Some(occurrence),
                    ..Default::default()
                }),
                event: AgentEvent::UserMessage {
                    text: text.to_owned(),
                    source: dx_core::event::UserMessageSource::Steered,
                    images: Vec::new(),
                    delivery_id: None,
                    skill,
                    skill_truncated: false,
                },
            });
        }
        assert!(state.pending_steering().is_empty());
        let delivered: Vec<_> = state
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Skill { invocation, .. } => Some(invocation.label()),
                Entry::User(text, _) => Some(text.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            delivered,
            ["before", "/skill:review", "/skill:review src", "after"]
        );
        assert_eq!(
            state
                .transcript
                .row_keys
                .iter()
                .filter(|key| matches!(key, RowKey::Skill(_)))
                .count(),
            2
        );

        // Idle Enter runs the ordinary idle skill path without pending steering.
        let mut idle = fresh_state();
        let (idle_commands, mut idle_received) = crate::bridge::command_channel();
        load_skills(
            &mut idle,
            vec![crate::run::test_support::value_skill(
                "review",
                "Review a change.",
                None,
            )],
        );
        type_text(&mut idle, &idle_commands, "/skill:review");
        press(&mut idle, &idle_commands, KeyCode::Enter);
        assert!(matches!(
            sent(&mut idle_received).as_slice(),
            [TuiCommand::ActivateSkill { invocation, delivery, .. }]
                if invocation == &SkillInvocation::new("review", None)
                    && *delivery == dx_session::runtime::SkillDelivery::Enter
        ));
        assert!(idle.busy);
        assert!(idle.pending_steering().is_empty());

        // A rejected busy admission keeps the running busy state and restores
        // the compact invocation draft.
        let mut rejected = fresh_state();
        let (reject_commands, mut reject_received) = crate::bridge::command_channel();
        load_skills(
            &mut rejected,
            vec![crate::run::test_support::value_skill(
                "review",
                "Review a change.",
                None,
            )],
        );
        rejected.busy = true;
        type_text(&mut rejected, &reject_commands, "/skill:review");
        press(&mut rejected, &reject_commands, KeyCode::Enter);
        let Some(admission) =
            sent(&mut reject_received)
                .into_iter()
                .find_map(|command| match command {
                    TuiCommand::ActivateSkill { admission, .. } => admission,
                    _ => None,
                })
        else {
            panic!("busy skill activation was not sent");
        };
        assert_eq!(rejected.pending_steering(), ["/skill:review"]);
        rejected.apply_event(UiControl::TurnRejected {
            admission,
            epoch: 1,
            agent: None,
            message: "skill could not be prepared".to_owned(),
        });
        assert_eq!(rejected.input(), "/skill:review");
        assert!(rejected.pending_steering().is_empty());
        assert!(rejected.busy, "a rejected steer cleared the running turn");
        assert!(!rejected.transcript.entries.iter().any(|entry| entry
            == &Entry::Info("finish the current turn before loading a skill".to_owned())));
    }

    #[test]
    fn tui_queued_skill_preserves_invocation() {
        // Ctrl+Q sends FollowUp rather than a raw prompt; rejection restores the
        // compact invocation to the draft.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        load_skills(
            &mut state,
            vec![crate::run::test_support::value_skill(
                "review",
                "Review a change.",
                None,
            )],
        );
        type_text(&mut state, &commands, "/skill:review src");
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        );
        let messages = sent(&mut received);
        let admission = match messages.as_slice() {
            [
                TuiCommand::ActivateSkill {
                    admission: Some(admission),
                    invocation,
                    delivery,
                    ..
                },
            ] if invocation == &SkillInvocation::new("review", Some("src".to_owned()))
                && *delivery == dx_session::runtime::SkillDelivery::FollowUp =>
            {
                *admission
            }
            other => panic!("Ctrl+Q did not queue the skill: {other:?}"),
        };
        assert_eq!(state.input(), "");
        assert!(!state.busy);
        assert!(state.queue.items.is_empty());

        state.apply_event(UiControl::TurnRejected {
            admission,
            epoch: 1,
            agent: None,
            message: "skill could not be prepared".to_owned(),
        });
        assert_eq!(state.input(), "/skill:review src");
        assert!(state.queue.items.is_empty());
        assert!(state.pending_steering().is_empty());

        // Accepted queue: pending UI and pause expose the compact invocation.
        let mut queued = fresh_state();
        let (queue_commands, mut queue_received) = crate::bridge::command_channel();
        load_skills(
            &mut queued,
            vec![crate::run::test_support::value_skill(
                "review",
                "Review a change.",
                None,
            )],
        );
        type_text(&mut queued, &queue_commands, "/skill:review src");
        press_with(
            &mut queued,
            &queue_commands,
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        );
        assert!(matches!(
            sent(&mut queue_received).as_slice(),
            [TuiCommand::ActivateSkill { delivery, .. }]
                if *delivery == dx_session::runtime::SkillDelivery::FollowUp
        ));
        queued.apply_event(UiControl::QueueUpdated {
            items: vec!["/skill:review src".to_owned()],
            paused: false,
        });
        assert_eq!(queued.queue.items, ["/skill:review src"]);
        let screen = draw_screen(&mut queued, 120, 30);
        assert!(screen.contains("Follow-up: /skill:review src"), "{screen}");

        queued.apply_event(UiControl::QueueUpdated {
            items: vec!["/skill:review src".to_owned()],
            paused: true,
        });
        let paused = draw_screen(&mut queued, 120, 30);
        assert!(paused.contains("held"), "{paused}");
        assert!(paused.contains("Follow-up: /skill:review src"), "{paused}");

        // Dequeue restores the invocation label to the composer, not the
        // prepared prompt, and sends no raw `/skill:` command.
        queued.apply_event(UiControl::QueueUpdated {
            items: Vec::new(),
            paused: false,
        });
        queued.apply_event(UiControl::PendingInputRetracted {
            steering: Vec::new(),
            follow_ups: vec!["/skill:review src".to_owned()],
        });
        assert_eq!(queued.input(), "/skill:review src");
        assert!(queued.queue.items.is_empty());
        assert!(sent(&mut queue_received).is_empty());

        // Delivery produces one expandable invocation and no duplicate user
        // line; its occurrence key matches restored history.
        let occurrence = OccurrenceId::new(1, HistoryRole::Skill, 1);
        let view = queued.view_key();
        queued.apply_event(UiEvent::Scoped {
            view,
            identity: Some(EventIdentity {
                occurrence: Some(occurrence),
                ..Default::default()
            }),
            event: AgentEvent::UserMessage {
                text: "Review src for issues.".to_owned(),
                source: dx_core::event::UserMessageSource::Queued,
                images: Vec::new(),
                delivery_id: None,
                skill: Some(SkillInvocation::new("review", Some("src".to_owned()))),
                skill_truncated: false,
            },
        });
        let skill_rows: Vec<_> = queued
            .transcript
            .entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Skill { .. }))
            .collect();
        assert_eq!(skill_rows.len(), 1);
        assert!(
            !queued
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::User(..)))
        );
        assert_eq!(queued.transcript.row_keys[0], RowKey::Skill(occurrence));

        let collapsed = draw_screen(&mut queued, 120, 30);
        assert!(collapsed.contains("/skill:review src"), "{collapsed}");
        assert!(!collapsed.contains("Review src for issues."), "{collapsed}");
        press_with(
            &mut queued,
            &queue_commands,
            KeyCode::Char('o'),
            KeyModifiers::CONTROL,
        );
        let expanded = draw_screen(&mut queued, 120, 30);
        assert!(
            expanded.contains("Review src for issues."),
            "the delivered invocation did not expand: {expanded}"
        );

        // Restored history keeps the same invocation occurrence and never
        // promotes fake `<skill` user text to an invocation row.
        let mut restored = fresh_state();
        restored.apply_event(UiControl::HistoryRestored {
            entries: vec![
                HistoryEntry {
                    compaction: None,
                    nested_audit: Vec::new(),
                    role: HistoryRole::Skill,
                    images: Vec::new(),
                    text: "Review src for issues.".to_owned(),
                    tool: None,
                    arguments: None,
                    status: None,
                    truncated: false,
                    call_id: None,
                    running: false,
                    delivery_id: None,
                    identity: HistoryIdentity {
                        occurrence,
                        call: None,
                    },
                    facts: None,
                    skill: Some(SkillInvocation::new("review", Some("src".to_owned()))),
                },
                HistoryEntry {
                    compaction: None,
                    nested_audit: Vec::new(),
                    role: HistoryRole::User,
                    images: Vec::new(),
                    text: "<skill name=\"review\">\nfake\n</skill>".to_owned(),
                    tool: None,
                    arguments: None,
                    status: None,
                    truncated: false,
                    call_id: None,
                    running: false,
                    delivery_id: None,
                    identity: HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                },
            ],
        });
        assert_eq!(restored.transcript.row_keys[0], RowKey::Skill(occurrence));
        assert!(matches!(
            &restored.transcript.entries[1],
            Entry::User(text, _) if text.starts_with("<skill")
        ));

        // A Ctrl+Q command typed before the catalog settles keeps FollowUp when
        // the snapshot arrives.
        let mut deferred = fresh_state();
        let (deferred_commands, mut deferred_received) = crate::bridge::command_channel();
        type_text(&mut deferred, &deferred_commands, "/skill:review");
        press_with(
            &mut deferred,
            &deferred_commands,
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        );
        assert!(sent(&mut deferred_received).is_empty());
        assert_eq!(deferred.status, "loading skills…");
        super::super::commands::apply_skill_snapshot(
            &mut deferred,
            &deferred_commands,
            crate::bridge::SkillsSnapshot {
                loaded: true,
                epoch: 1,
                target: None,
                generation: 1,
                skills: vec![crate::run::test_support::value_skill(
                    "review",
                    "Review a change.",
                    None,
                )],
            },
        );
        assert!(matches!(
            sent(&mut deferred_received).as_slice(),
            [TuiCommand::ActivateSkill { invocation, delivery, .. }]
                if invocation == &SkillInvocation::new("review", None)
                    && *delivery == dx_session::runtime::SkillDelivery::FollowUp
        ));
    }

    fn load_skills_for_target(
        state: &mut AppState,
        target: Option<&str>,
        generation: u64,
        skills: Vec<crate::bridge::SkillView>,
    ) {
        state.apply_skills(crate::bridge::SkillsSnapshot {
            loaded: true,
            epoch: state.session_epoch(),
            target: target.map(str::to_owned),
            generation,
            skills,
        });
    }

    #[test]
    fn tui_skill_target_follows_selected_member() {
        // Root and member catalogs differ; selecting review in A and switching
        // to B before the reply keeps the activation bound to A.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.agents.views = vec![
            roster_agent("a", "alpha", ChildStatus::Sleeping),
            roster_agent("b", "beta", ChildStatus::Sleeping),
        ];
        load_skills(&mut state, vec![skill("review", "root review", None)]);
        state.show_member("a", &commands);
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::OpenMember { view, .. }) if view.agent.as_deref() == Some("a")
        ));
        load_skills_for_target(
            &mut state,
            Some("a"),
            2,
            vec![skill("review", "A review", None)],
        );
        assert_eq!(state.discovery.skill_target.as_deref(), Some("a"));
        assert_eq!(
            state
                .discovery
                .skills
                .first()
                .map(|skill| skill.description.as_str()),
            Some("A review")
        );

        type_text(&mut state, &commands, "/skill:rev");
        press(&mut state, &commands, KeyCode::Enter);
        let messages = sent(&mut received);
        let admission = match messages.as_slice() {
            [
                TuiCommand::ActivateSkill {
                    admission: Some(admission),
                    epoch,
                    agent,
                    invocation,
                    delivery,
                },
            ] if *epoch == 1
                && agent.as_deref() == Some("a")
                && invocation == &SkillInvocation::new("review", None)
                && *delivery == dx_session::runtime::SkillDelivery::Enter =>
            {
                *admission
            }
            other => panic!("member skill activation was not bound to A: {other:?}"),
        };
        assert_eq!(admission, 1);
        assert!(!state.busy, "a member skill must not start the root turn");
        assert!(state.pending_steering().is_empty());
        assert!(state.status.contains("@alpha"), "{}", state.status);

        state.show_member("b", &commands);
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::OpenMember { view, .. }) if view.agent.as_deref() == Some("b")
        ));
        load_skills_for_target(
            &mut state,
            Some("b"),
            3,
            vec![skill("review", "B review", None)],
        );
        assert_eq!(state.discovery.skill_target.as_deref(), Some("b"));
        assert_eq!(
            state
                .discovery
                .skills
                .first()
                .map(|skill| skill.description.as_str()),
            Some("B review")
        );
        assert!(
            sent(&mut received).is_empty(),
            "switching views rerouted the pending skill"
        );

        // A's live delivery lands only on A's scoped view, not B or root, and
        // clears A's optimistic pending admission.
        state.apply_event(UiEvent::Scoped {
            view: ViewKey::member(1, "a"),
            identity: Some(EventIdentity {
                occurrence: Some(OccurrenceId::new(0, HistoryRole::Skill, 1)),
                ..Default::default()
            }),
            event: AgentEvent::AgentEvent {
                agent: "a".to_owned(),
                event: Box::new(AgentEvent::UserMessage {
                    text: "Review A review carefully.".to_owned(),
                    source: dx_core::event::UserMessageSource::Steered,
                    images: Vec::new(),
                    delivery_id: None,
                    skill: Some(SkillInvocation::new("review", None)),
                    skill_truncated: false,
                }),
            },
        });
        assert!(
            state.transcript.entries.is_empty(),
            "root received A's skill"
        );
        assert!(
            state
                .member
                .as_ref()
                .expect("B view")
                .transcript
                .entries
                .iter()
                .all(|entry| !matches!(entry, Entry::Skill { .. })),
            "B received A's skill"
        );
        assert_eq!(
            state.pending_skill_count(),
            0,
            "A's pending skill survived its delivery"
        );

        // A busy member uses the live steering label; an idle member loads.
        let mut busy = fresh_state();
        let (busy_commands, mut busy_received) = crate::bridge::command_channel();
        busy.agents.views = vec![roster_agent("a", "alpha", ChildStatus::Working)];
        busy.show_member("a", &busy_commands);
        let _ = busy_received.try_recv();
        load_skills_for_target(
            &mut busy,
            Some("a"),
            2,
            vec![crate::run::test_support::value_skill(
                "review", "A review", None,
            )],
        );
        type_text(&mut busy, &busy_commands, "/skill:review src");
        press(&mut busy, &busy_commands, KeyCode::Enter);
        assert!(
            matches!(
                sent(&mut busy_received).as_slice(),
                [TuiCommand::ActivateSkill { epoch: 1, agent, invocation, delivery, .. }]
                    if agent.as_deref() == Some("a")
                        && invocation == &SkillInvocation::new("review", Some("src".to_owned()))
                        && *delivery == dx_session::runtime::SkillDelivery::Enter
            ),
            "busy member skill did not bind to A"
        );
        assert_eq!(busy.pending_steering(), ["/skill:review src"]);
        assert!(!busy.busy);

        // Palette skill activation while viewing a member targets that member.
        let mut palette = fresh_state();
        let (palette_commands, mut palette_received) = crate::bridge::command_channel();
        palette.agents.views = vec![roster_agent("a", "alpha", ChildStatus::Sleeping)];
        palette.show_member("a", &palette_commands);
        let _ = palette_received.try_recv();
        load_skills_for_target(
            &mut palette,
            Some("a"),
            2,
            vec![skill("review", "A review", None)],
        );
        press(&mut palette, &palette_commands, KeyCode::Char('?'));
        type_text(&mut palette, &palette_commands, "review");
        press(&mut palette, &palette_commands, KeyCode::Enter);
        assert!(
            matches!(
                sent(&mut palette_received).as_slice(),
                [TuiCommand::ActivateSkill { epoch: 1, agent, invocation, .. }]
                    if agent.as_deref() == Some("a")
                        && invocation == &SkillInvocation::new("review", None)
            ),
            "palette skill row did not target the viewed member"
        );

        // Unsupported Ctrl+Q preserves the draft and sends nothing.
        let mut queued = fresh_state();
        let (queue_commands, mut queue_received) = crate::bridge::command_channel();
        queued.agents.views = vec![roster_agent("a", "alpha", ChildStatus::Sleeping)];
        queued.show_member("a", &queue_commands);
        let _ = queue_received.try_recv();
        load_skills_for_target(
            &mut queued,
            Some("a"),
            2,
            vec![crate::run::test_support::value_skill(
                "review", "A review", None,
            )],
        );
        type_text(&mut queued, &queue_commands, "/skill:review src");
        press_with(
            &mut queued,
            &queue_commands,
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        );
        assert!(
            sent(&mut queue_received).is_empty(),
            "Ctrl+Q sent an unsupported member follow-up"
        );
        assert_eq!(queued.input(), "/skill:review src");
        assert!(queued.status.contains("follow-up queue is not supported"));
        assert!(!queued.busy);
        assert!(queued.queue.items.is_empty());

        // A removed target preserves the draft with a local refusal and never
        // falls back to the root catalog.
        let mut removed = fresh_state();
        let (removed_commands, mut removed_received) = crate::bridge::command_channel();
        removed.agents.views = vec![roster_agent("a", "alpha", ChildStatus::Sleeping)];
        load_skills(&mut removed, vec![skill("review", "root review", None)]);
        removed.show_member("a", &removed_commands);
        let _ = removed_received.try_recv();
        load_skills_for_target(
            &mut removed,
            Some("a"),
            2,
            vec![skill("review", "A review", None)],
        );
        removed.agents.views[0].status = ChildStatus::Removed;
        type_text(&mut removed, &removed_commands, "/skill:review");
        press(&mut removed, &removed_commands, KeyCode::Enter);
        assert!(sent(&mut removed_received).is_empty());
        assert_eq!(removed.input(), "/skill:review");
        assert!(removed.status.contains("@alpha"), "{}", removed.status);
        assert!(
            removed.status.contains("no longer available"),
            "{}",
            removed.status
        );

        // An unknown member skill is refused without trying the root catalog.
        let mut unknown = fresh_state();
        let (unknown_commands, mut unknown_received) = crate::bridge::command_channel();
        unknown.agents.views = vec![roster_agent("a", "alpha", ChildStatus::Sleeping)];
        load_skills(&mut unknown, vec![skill("review", "root review", None)]);
        unknown.show_member("a", &unknown_commands);
        let _ = unknown_received.try_recv();
        load_skills_for_target(&mut unknown, Some("a"), 2, Vec::new());
        type_text(&mut unknown, &unknown_commands, "/skill:review");
        press(&mut unknown, &unknown_commands, KeyCode::Enter);
        assert!(sent(&mut unknown_received).is_empty());
        assert_eq!(unknown.input(), "/skill:review");
        assert!(
            unknown.status.contains("unknown skill review"),
            "{}",
            unknown.status
        );

        // A rejected member activation restores its draft and local explanation
        // while viewing A, but never pastes A's draft into B after a view switch.
        for switch_before_rejection in [false, true] {
            let mut rejected = fresh_state();
            let (reject_commands, mut reject_received) = crate::bridge::command_channel();
            rejected.agents.views = vec![
                roster_agent("a", "alpha", ChildStatus::Sleeping),
                roster_agent("b", "beta", ChildStatus::Sleeping),
            ];
            rejected.show_member("a", &reject_commands);
            let _ = reject_received.try_recv();
            load_skills_for_target(
                &mut rejected,
                Some("a"),
                2,
                vec![skill("review", "A review", None)],
            );
            type_text(&mut rejected, &reject_commands, "/skill:review");
            press(&mut rejected, &reject_commands, KeyCode::Enter);
            let admission = match sent(&mut reject_received).as_slice() {
                [
                    TuiCommand::ActivateSkill {
                        admission: Some(admission),
                        ..
                    },
                ] => *admission,
                other => panic!("member skill activation not sent: {other:?}"),
            };
            if switch_before_rejection {
                rejected.show_member("b", &reject_commands);
                let _ = reject_received.try_recv();
            }
            rejected.apply_event(UiControl::TurnRejected {
                admission,
                epoch: 1,
                agent: Some("a".to_owned()),
                message: "target was removed".to_owned(),
            });
            assert_eq!(rejected.pending_skill_count(), 0);
            if switch_before_rejection {
                assert_eq!(
                    rejected.input(),
                    "",
                    "A's rejected draft was pasted into B's composer"
                );
            } else {
                assert_eq!(rejected.input(), "/skill:review");
                assert!(
                    rejected.status.contains("skill not loaded"),
                    "{}",
                    rejected.status
                );
                assert_eq!(rejected.view_key().agent.as_deref(), Some("a"));
            }
        }

        // A deferred member skill stays bound to A when the user switches to B
        // before A's catalog arrives; B's catalog is never used or replaced.
        let mut deferred = fresh_state();
        let (deferred_commands, mut deferred_received) = crate::bridge::command_channel();
        deferred.agents.views = vec![
            roster_agent("a", "alpha", ChildStatus::Sleeping),
            roster_agent("b", "beta", ChildStatus::Sleeping),
        ];
        deferred.show_member("a", &deferred_commands);
        let _ = deferred_received.try_recv();
        type_text(&mut deferred, &deferred_commands, "/skill:review");
        press(&mut deferred, &deferred_commands, KeyCode::Enter);
        assert!(sent(&mut deferred_received).is_empty());
        assert!(deferred.discovery.skill_command_pending.is_some());
        deferred.show_member("b", &deferred_commands);
        let _ = deferred_received.try_recv();
        load_skills_for_target(
            &mut deferred,
            Some("b"),
            2,
            vec![skill("other", "B other", None)],
        );
        assert!(
            sent(&mut deferred_received).is_empty(),
            "B's snapshot replayed A's deferred skill"
        );
        super::super::commands::apply_skill_snapshot(
            &mut deferred,
            &deferred_commands,
            crate::bridge::SkillsSnapshot {
                loaded: true,
                epoch: 1,
                target: Some("a".to_owned()),
                generation: 3,
                skills: vec![skill("review", "A review", None)],
            },
        );
        assert!(
            matches!(
                sent(&mut deferred_received).as_slice(),
                [TuiCommand::ActivateSkill { epoch: 1, agent, invocation, delivery, .. }]
                    if agent.as_deref() == Some("a")
                        && invocation == &SkillInvocation::new("review", None)
                        && *delivery == dx_session::runtime::SkillDelivery::Enter
            ),
            "deferred skill did not replay against A's catalog"
        );
        assert_eq!(deferred.discovery.skill_target.as_deref(), Some("b"));
        assert_eq!(
            deferred
                .discovery
                .skills
                .first()
                .map(|skill| skill.description.as_str()),
            Some("B other"),
            "A's snapshot replaced B's visible catalog"
        );
        assert_eq!(
            deferred.input(),
            "",
            "the validated deferred command stayed in the composer"
        );

        // A deferred member command rejected against its target catalog keeps
        // its original composer draft and sends nothing.
        let mut deferred_rejected = fresh_state();
        let (reject_deferred_commands, mut reject_deferred_received) =
            crate::bridge::command_channel();
        deferred_rejected.agents.views = vec![roster_agent("a", "alpha", ChildStatus::Sleeping)];
        deferred_rejected.show_member("a", &reject_deferred_commands);
        let _ = reject_deferred_received.try_recv();
        type_text(
            &mut deferred_rejected,
            &reject_deferred_commands,
            "/skill:missing",
        );
        press(
            &mut deferred_rejected,
            &reject_deferred_commands,
            KeyCode::Enter,
        );
        assert!(sent(&mut reject_deferred_received).is_empty());
        assert_eq!(deferred_rejected.input(), "/skill:missing");
        assert!(deferred_rejected.discovery.skill_command_pending.is_some());
        super::super::commands::apply_skill_snapshot(
            &mut deferred_rejected,
            &reject_deferred_commands,
            crate::bridge::SkillsSnapshot {
                loaded: true,
                epoch: 1,
                target: Some("a".to_owned()),
                generation: 2,
                skills: vec![skill("review", "A review", None)],
            },
        );
        assert!(sent(&mut reject_deferred_received).is_empty());
        assert_eq!(deferred_rejected.input(), "/skill:missing");
        assert!(
            deferred_rejected.status.contains("unknown skill missing"),
            "{}",
            deferred_rejected.status
        );
        assert!(deferred_rejected.discovery.skill_command_pending.is_none());

        // Resumed member history and the next live skill keep distinct
        // occurrences and rows instead of colliding on (0, Skill, 1).
        let mut resumed = fresh_state();
        let (resume_commands, mut resume_received) = crate::bridge::command_channel();
        resumed.agents.views = vec![roster_agent("a", "alpha", ChildStatus::Working)];
        resumed.show_member("a", &resume_commands);
        let _ = resume_received.try_recv();
        let old_occurrence = OccurrenceId::new(0, HistoryRole::Skill, 1);
        let new_occurrence = OccurrenceId::new(0, HistoryRole::Skill, 2);
        resumed.apply_event(UiControl::MemberHistory {
            session_id: "session-1".to_owned(),
            agent: "a".to_owned(),
            entries: vec![HistoryEntry {
                compaction: None,
                nested_audit: Vec::new(),
                role: HistoryRole::Skill,
                text: "Review OLD carefully.".to_owned(),
                images: Vec::new(),
                tool: None,
                arguments: None,
                status: None,
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
                facts: None,
                skill: Some(SkillInvocation::new("review", None)),
                identity: HistoryIdentity {
                    occurrence: old_occurrence,
                    call: None,
                },
            }],
            usage: Vec::new(),
            context: MemberHistoryContext::default(),
        });
        resumed.apply_event(UiEvent::Scoped {
            view: ViewKey::member(1, "a"),
            identity: Some(EventIdentity {
                occurrence: Some(new_occurrence),
                ..Default::default()
            }),
            event: AgentEvent::AgentEvent {
                agent: "a".to_owned(),
                event: Box::new(AgentEvent::UserMessage {
                    text: "Review NEW carefully.".to_owned(),
                    source: dx_core::event::UserMessageSource::Steered,
                    images: Vec::new(),
                    delivery_id: None,
                    skill: Some(SkillInvocation::new("review", None)),
                    skill_truncated: false,
                }),
            },
        });
        let resumed_skills: Vec<_> = resumed
            .member
            .as_ref()
            .expect("member view")
            .transcript
            .entries
            .iter()
            .filter_map(|entry| match entry {
                Entry::Skill { content, .. } => Some(content.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            resumed_skills,
            ["Review OLD carefully.", "Review NEW carefully."]
        );
        let keys = &resumed
            .member
            .as_ref()
            .expect("member view")
            .transcript
            .row_keys;
        assert!(keys.contains(&RowKey::Skill(old_occurrence)), "{keys:?}");
        assert!(keys.contains(&RowKey::Skill(new_occurrence)), "{keys:?}");

        // Session reset rejects a late rejection from the old epoch without
        // restoring its draft into the new session; new commands use epoch 2.
        let mut reset = fresh_state();
        let (reset_commands, mut reset_received) = crate::bridge::command_channel();
        reset.agents.views = vec![roster_agent("a", "alpha", ChildStatus::Sleeping)];
        reset.show_member("a", &reset_commands);
        let _ = reset_received.try_recv();
        load_skills_for_target(
            &mut reset,
            Some("a"),
            2,
            vec![skill("review", "A review", None)],
        );
        type_text(&mut reset, &reset_commands, "/skill:review");
        press(&mut reset, &reset_commands, KeyCode::Enter);
        let admission = match sent(&mut reset_received).as_slice() {
            [
                TuiCommand::ActivateSkill {
                    admission: Some(admission),
                    ..
                },
            ] => *admission,
            other => panic!("reset skill activation not sent: {other:?}"),
        };
        reset.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });
        assert_eq!(reset.session_epoch(), 2);
        assert!(reset.member.is_none());
        reset.apply_event(UiControl::TurnRejected {
            admission,
            epoch: 1,
            agent: Some("a".to_owned()),
            message: "target removed".to_owned(),
        });
        assert_eq!(
            reset.input(),
            "",
            "stale rejection polluted the new session"
        );
        reset.apply_skills(crate::bridge::SkillsSnapshot {
            loaded: true,
            epoch: 1,
            target: None,
            generation: 99,
            skills: vec![skill("stale", "Stale epoch catalog", None)],
        });
        assert!(
            reset.discovery.skills.is_empty(),
            "a stale-epoch skill snapshot was accepted: {:?}",
            reset.discovery.skills
        );
        assert!(!reset.skills_loaded());
        load_skills_for_target(
            &mut reset,
            None,
            3,
            vec![skill("review", "root review", None)],
        );
        type_text(&mut reset, &reset_commands, "/skill:review");
        press(&mut reset, &reset_commands, KeyCode::Enter);
        assert!(
            matches!(
                sent(&mut reset_received).as_slice(),
                [TuiCommand::ActivateSkill { epoch: 2, agent: None, invocation, delivery, .. }]
                    if invocation == &SkillInvocation::new("review", None)
                        && *delivery == dx_session::runtime::SkillDelivery::Enter
            ),
            "new session root skill did not use the new epoch"
        );
    }

    #[test]
    fn pending_skill_admissions_serialize_delivery() {
        // Two pending busy skill admissions get distinct IDs; rejecting the
        // second out of order restores only its own draft and steering entry.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        load_skills(
            &mut state,
            vec![
                skill("review", "Review a change.", None),
                skill("explain", "Explain a change.", None),
            ],
        );
        state.busy = true;
        type_text(&mut state, &commands, "/skill:review");
        press(&mut state, &commands, KeyCode::Enter);
        let first = match sent(&mut received).as_slice() {
            [
                TuiCommand::ActivateSkill {
                    admission: Some(admission),
                    ..
                },
            ] => *admission,
            other => panic!("first skill admission missing: {other:?}"),
        };
        type_text(&mut state, &commands, "/skill:explain");
        press(&mut state, &commands, KeyCode::Enter);
        let second = match sent(&mut received).as_slice() {
            [
                TuiCommand::ActivateSkill {
                    admission: Some(admission),
                    ..
                },
            ] => *admission,
            other => panic!("second skill admission missing: {other:?}"),
        };
        assert_ne!(first, second, "pending skill admissions reused an ID");
        assert_eq!(state.pending_skill_count(), 2);
        assert_eq!(
            state.pending_steering(),
            ["/skill:review", "/skill:explain"]
        );
        state.apply_event(UiControl::TurnRejected {
            admission: second,
            epoch: 1,
            agent: None,
            message: "second refused".to_owned(),
        });
        assert_eq!(state.input(), "/skill:explain");
        assert_eq!(state.pending_steering(), ["/skill:review"]);
        assert_eq!(state.pending_skill_count(), 1);
        state.apply_event(UiControl::TurnRejected {
            admission: first,
            epoch: 1,
            agent: None,
            message: "first refused".to_owned(),
        });
        assert!(state.input().contains("/skill:review"));
        assert!(state.input().contains("/skill:explain"));
        assert!(state.pending_steering().is_empty());
        assert_eq!(state.pending_skill_count(), 0);

        // A late rejection after TurnFinished still restores the busy draft.
        let mut late = fresh_state();
        let (late_commands, mut late_received) = crate::bridge::command_channel();
        load_skills(&mut late, vec![skill("review", "Review a change.", None)]);
        late.busy = true;
        type_text(&mut late, &late_commands, "/skill:review");
        press(&mut late, &late_commands, KeyCode::Enter);
        let admission = match sent(&mut late_received).as_slice() {
            [
                TuiCommand::ActivateSkill {
                    admission: Some(admission),
                    ..
                },
            ] => *admission,
            other => panic!("late skill admission missing: {other:?}"),
        };
        late.apply_event(AgentEvent::TurnFinished {
            turn: 1,
            reason: dx_core::TurnFinishReason::Stop,
        });
        assert_eq!(late.pending_skill_count(), 1);
        assert!(late.pending_steering().is_empty());
        late.apply_event(UiControl::TurnRejected {
            admission,
            epoch: 1,
            agent: None,
            message: "refused after finish".to_owned(),
        });
        assert_eq!(late.input(), "/skill:review");
        assert_eq!(late.pending_skill_count(), 0);
        assert!(!late.busy);

        // A demoted late steer accepted into the follow-up queue clears its
        // pending admission and cannot later restore a draft on stale reject.
        let mut demoted = fresh_state();
        let (demoted_commands, mut demoted_received) = crate::bridge::command_channel();
        load_skills(
            &mut demoted,
            vec![skill("review", "Review a change.", None)],
        );
        demoted.busy = true;
        type_text(&mut demoted, &demoted_commands, "/skill:review");
        press(&mut demoted, &demoted_commands, KeyCode::Enter);
        let admission = match sent(&mut demoted_received).as_slice() {
            [
                TuiCommand::ActivateSkill {
                    admission: Some(admission),
                    ..
                },
            ] => *admission,
            other => panic!("demoted skill admission missing: {other:?}"),
        };
        demoted.apply_event(AgentEvent::TurnFinished {
            turn: 1,
            reason: dx_core::TurnFinishReason::Stop,
        });
        assert_eq!(demoted.pending_skill_count(), 1);
        demoted.apply_event(UiControl::QueueUpdated {
            items: vec!["/skill:review".to_owned()],
            paused: false,
        });
        assert_eq!(demoted.pending_skill_count(), 0);
        demoted.apply_event(UiControl::TurnRejected {
            admission,
            epoch: 1,
            agent: None,
            message: "stale after queue acceptance".to_owned(),
        });
        assert_eq!(demoted.input(), "");

        // A queued skill whose label was already in the queue stays pending
        // until its own admission is acknowledged or rejected.
        let mut queued = fresh_state();
        let (queued_commands, mut queued_received) = crate::bridge::command_channel();
        load_skills(&mut queued, vec![skill("review", "Review a change.", None)]);
        type_text(&mut queued, &queued_commands, "/skill:review");
        press_with(
            &mut queued,
            &queued_commands,
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        );
        let _ = sent(&mut queued_received);
        queued.apply_event(UiControl::QueueUpdated {
            items: vec!["/skill:review".to_owned()],
            paused: false,
        });
        assert_eq!(queued.pending_skill_count(), 0);
        type_text(&mut queued, &queued_commands, "/skill:review");
        press_with(
            &mut queued,
            &queued_commands,
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        );
        let second = match sent(&mut queued_received).as_slice() {
            [
                TuiCommand::ActivateSkill {
                    admission: Some(admission),
                    ..
                },
            ] => *admission,
            other => panic!("duplicate queued skill admission missing: {other:?}"),
        };
        assert_eq!(queued.pending_skill_count(), 1);
        queued.apply_event(UiControl::QueueUpdated {
            items: vec!["/skill:review".to_owned()],
            paused: true,
        });
        assert_eq!(
            queued.pending_skill_count(),
            1,
            "paused queue update with the old label cleared the new admission"
        );
        queued.apply_event(UiControl::TurnRejected {
            admission: second,
            epoch: 1,
            agent: None,
            message: "duplicate refused".to_owned(),
        });
        assert_eq!(queued.input(), "/skill:review");
        assert_eq!(queued.pending_skill_count(), 0);
        assert_eq!(queued.queue.items, ["/skill:review"]);

        // Retraction clears both steering and follow-up pending admissions.
        let mut steering_late = fresh_state();
        let (steer_commands, mut steer_received) = crate::bridge::command_channel();
        load_skills(
            &mut steering_late,
            vec![skill("review", "Review a change.", None)],
        );
        steering_late.busy = true;
        type_text(&mut steering_late, &steer_commands, "/skill:review");
        press(&mut steering_late, &steer_commands, KeyCode::Enter);
        let admission = match sent(&mut steer_received).as_slice() {
            [
                TuiCommand::ActivateSkill {
                    admission: Some(admission),
                    ..
                },
            ] => *admission,
            other => panic!("retracted steering admission missing: {other:?}"),
        };
        steering_late.apply_event(UiControl::PendingInputRetracted {
            steering: vec!["/skill:review".to_owned()],
            follow_ups: Vec::new(),
        });
        assert_eq!(steering_late.input(), "/skill:review");
        assert_eq!(steering_late.pending_skill_count(), 0);
        steering_late.apply_event(UiControl::TurnRejected {
            admission,
            epoch: 1,
            agent: None,
            message: "stale after retraction".to_owned(),
        });
        assert_eq!(steering_late.input(), "/skill:review");

        let mut retracted = fresh_state();
        let (retract_commands, mut retract_received) = crate::bridge::command_channel();
        load_skills(
            &mut retracted,
            vec![skill("review", "Review a change.", None)],
        );
        type_text(&mut retracted, &retract_commands, "/skill:review");
        press_with(
            &mut retracted,
            &retract_commands,
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        );
        let admission = match sent(&mut retract_received).as_slice() {
            [
                TuiCommand::ActivateSkill {
                    admission: Some(admission),
                    ..
                },
            ] => *admission,
            other => panic!("retracted queued admission missing: {other:?}"),
        };
        retracted.apply_event(UiControl::PendingInputRetracted {
            steering: Vec::new(),
            follow_ups: vec!["/skill:review".to_owned()],
        });
        assert_eq!(retracted.input(), "/skill:review");
        assert_eq!(retracted.pending_skill_count(), 0);
        retracted.apply_event(UiControl::TurnRejected {
            admission,
            epoch: 1,
            agent: None,
            message: "stale queued retraction".to_owned(),
        });
        assert_eq!(retracted.input(), "/skill:review");
    }

    #[test]
    fn local_refusals_render_and_keep_refused_command_drafts() {
        // Tab, /plan and /code against a live swarm all show the mode lock and
        // leave the submitted command available to correct.
        for (label, command) in [
            ("Tab", None),
            ("/plan", Some("/plan")),
            ("/code", Some("/code")),
        ] {
            let mut state = fresh_state();
            let (commands, mut received) = crate::bridge::command_channel();
            live_swarm(&mut state);
            if let Some(command) = command {
                type_text(&mut state, &commands, command);
                press(&mut state, &commands, KeyCode::Enter);
                assert_eq!(state.input(), command, "{label}: draft was lost");
            } else {
                press(&mut state, &commands, KeyCode::Tab);
            }
            assert!(
                received.try_recv().is_err(),
                "{label}: a mode change was requested while locked"
            );
            assert!(
                state
                    .refusal_notice
                    .as_deref()
                    .is_some_and(|notice| notice.contains("mode is locked")),
                "{label}: {:?}",
                state.refusal_notice
            );
            let screen = draw_screen(&mut state, 100, 30);
            assert!(
                screen
                    .contains("mode is locked while swarm is active; finish it with /swarm finish"),
                "{label}:\n{screen}"
            );
        }

        // Choosing a plan hand-off action against a live swarm refuses visibly.
        for key in [KeyCode::Char('1'), KeyCode::Char('2'), KeyCode::Enter] {
            let mut state = fresh_state();
            let (commands, mut received) = crate::bridge::command_channel();
            live_swarm(&mut state);
            state.overlays.plan_choice = Some(PlanChoice {
                plan: "# Ship it".to_owned(),
                highlight: 0,
            });
            press(&mut state, &commands, key);
            assert!(received.try_recv().is_err(), "{key:?}: a command was sent");
            assert!(
                state
                    .refusal_notice
                    .as_deref()
                    .is_some_and(|notice| notice.contains("mode is locked")),
                "{key:?}: {:?}",
                state.refusal_notice
            );
            let screen = draw_screen(&mut state, 100, 30);
            assert!(
                screen
                    .contains("mode is locked while swarm is active; finish it with /swarm finish"),
                "{key:?}:\n{screen}"
            );
        }

        // A stale palette skill row and a missing palette selection refuse
        // through the notice row instead of silently closing.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        load_skills(
            &mut state,
            vec![crate::run::test_support::value_skill(
                "review",
                "Review a change.",
                None,
            )],
        );
        let row = crate::commands::palette_rows(&state, "review")
            .into_iter()
            .next()
            .expect("skill palette row")
            .id();
        state.apply_skills(crate::bridge::SkillsSnapshot {
            loaded: true,
            epoch: state.session_epoch(),
            target: None,
            generation: 2,
            skills: vec![skill("release", "Prepare a release.", None)],
        });
        crate::run::modals::activate_palette_row(&mut state, &commands, row);
        assert!(received.try_recv().is_err());
        assert!(
            state
                .refusal_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("skills changed")),
            "{:?}",
            state.refusal_notice
        );
        let screen = draw_screen(&mut state, 100, 30);
        assert!(
            screen.contains("skills changed; reopen the command list"),
            "{screen}"
        );

        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.help = true;
        state.palette_selection_missing = true;
        press(&mut state, &commands, KeyCode::Enter);
        assert!(received.try_recv().is_err());
        assert!(
            state
                .refusal_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("no longer available")),
            "{:?}",
            state.refusal_notice
        );
        let screen = draw_screen(&mut state, 100, 30);
        assert!(
            screen.contains("the selected command is no longer available"),
            "{screen}"
        );

        // An unsupported reasoning level refuses visibly and keeps the draft.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.reasoning.levels = vec![
            dx_core::provider::ReasoningEffort::Default,
            dx_core::provider::ReasoningEffort::Off,
        ];
        type_text(&mut state, &commands, "/reasoning high");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(received.try_recv().is_err());
        assert_eq!(state.input(), "/reasoning high");
        assert!(
            state
                .refusal_notice
                .as_deref()
                .is_some_and(|notice| notice.contains("does not offer `high`")),
            "{:?}",
            state.refusal_notice
        );
        let screen = draw_screen(&mut state, 100, 30);
        assert!(
            screen.contains("this model does not offer `high`"),
            "{screen}"
        );

        // Busy /swarm start shows the refusal and restores the typed task.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.busy = true;
        type_text(&mut state, &commands, "/swarm start audit the parser");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(received.try_recv().is_err());
        assert_eq!(state.input(), "/swarm start audit the parser");
        assert!(
            state.refusal_notice.as_deref().is_some_and(
                |notice| notice.contains("finish the current turn before starting a swarm")
            ),
            "{:?}",
            state.refusal_notice
        );
        let screen = draw_screen(&mut state, 100, 30);
        assert!(
            screen.contains("finish the current turn before starting a swarm"),
            "{screen}"
        );
    }

    #[test]
    fn accepted_commands_do_not_keep_the_previous_refusal_notice() {
        for next in ["/usage", "/help"] {
            let mut state = fresh_state();
            let (commands, _received) = crate::bridge::command_channel();
            type_text(&mut state, &commands, "/bogus");
            press(&mut state, &commands, KeyCode::Enter);
            assert!(state.status.contains("unknown command /bogus"));
            assert!(state.refusal_notice.is_some());

            state.set_input(next.to_owned());
            state.refresh_completions();
            press(&mut state, &commands, KeyCode::Enter);
            assert!(
                state.refusal_notice.is_none(),
                "{next}: stale refusal notice {:?}",
                state.refusal_notice
            );
            assert!(
                state.status.is_empty(),
                "{next}: stale status {:?}",
                state.status
            );
            let screen = draw_screen(&mut state, 100, 30);
            assert!(
                !screen.contains("unknown command /bogus"),
                "{next}: stale notice row:\n{screen}"
            );
        }
    }

    #[test]
    fn refused_command_with_a_pending_image_restores_the_exact_draft() {
        for (label, image_before_command) in [("image first", true), ("image last", false)] {
            let mut state = fresh_state();
            let (commands, mut received) = crate::bridge::command_channel();
            let attach = |state: &mut AppState| {
                state.apply_event(UiControl::AttachmentAdded {
                    path: "/state/one.png".to_owned(),
                    media_type: "image/png".to_owned(),
                    width: 1,
                    height: 1,
                    bytes: 3,
                });
            };
            let expected = if image_before_command {
                attach(&mut state);
                type_text(&mut state, &commands, "/swarm finish");
                "[image #1]/swarm finish"
            } else {
                state.set_input("/swarm finish".to_owned());
                state.refresh_completions();
                attach(&mut state);
                "/swarm finish[image #1]"
            };
            assert_eq!(state.input_editor().as_str(), expected, "{label}: setup");
            assert_eq!(state.input(), "/swarm finish", "{label}: typed text setup");

            press(&mut state, &commands, KeyCode::Enter);
            assert!(
                sent(&mut received).is_empty(),
                "{label}: refusal sent a command"
            );
            assert_eq!(
                state.input(),
                "/swarm finish",
                "{label}: typed command lost"
            );
            assert_eq!(
                state.input_editor().as_str(),
                expected,
                "{label}: original token order or text changed"
            );
            let attachments = state.input_editor().attachments();
            assert_eq!(attachments.len(), 1, "{label}: pending image duplicated");
            assert_eq!(
                attachments[0].id, "/state/one.png",
                "{label}: image identity changed"
            );
            assert_eq!(attachments[0].label, 1, "{label}: image renumbered");
            assert!(
                !state.input_editor().as_str().contains("[image #2]"),
                "{label}: duplicate token label: {}",
                state.input_editor().as_str()
            );
            assert!(
                state.input.take_removed_attachments().is_empty(),
                "{label}: restored image was recorded as removed"
            );
            press(&mut state, &commands, KeyCode::Left);
            assert!(
                sent(&mut received).is_empty(),
                "{label}: cursor edit emitted RemoveAttachment for the restored image"
            );
            press(&mut state, &commands, KeyCode::Char('x'));
            assert!(
                sent(&mut received).is_empty(),
                "{label}: typing emitted RemoveAttachment for the restored image"
            );
            assert_eq!(
                state.input_editor().attachments().len(),
                1,
                "{label}: restored image was deleted by the next edit"
            );
            let screen = draw_screen(&mut state, 100, 30);
            assert!(
                screen.contains("no active swarm to finish"),
                "{label}: refusal missing:\n{screen}"
            );
        }
    }

    #[test]
    fn accepted_queue_and_direct_surfaces_clear_previous_refusal_notice() {
        // A stale /bogus refusal does not survive an accepted Ctrl-Q queue.
        let mut state = fresh_state();
        let (commands, mut received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/bogus");
        press(&mut state, &commands, KeyCode::Enter);
        assert!(state.status.contains("unknown command /bogus"));
        assert!(state.refusal_notice.is_some());

        state.set_input("plain follow-up".to_owned());
        state.refresh_completions();
        press_with(
            &mut state,
            &commands,
            KeyCode::Char('q'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(
            sent(&mut received),
            vec![TuiCommand::Queue("plain follow-up".to_owned())]
        );
        assert!(
            state.refusal_notice.is_none(),
            "queued follow-up kept {:?}",
            state.refusal_notice
        );
        assert!(state.status.is_empty(), "stale status {:?}", state.status);
        let screen = draw_screen(&mut state, 100, 30);
        assert!(
            !screen.contains("unknown command /bogus"),
            "queued follow-up kept a stale notice:\n{screen}"
        );

        // Opening the palette directly after clearing a refused draft clears
        // both the old notice and status.
        let mut state = fresh_state();
        let (commands, _received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/bogus");
        press(&mut state, &commands, KeyCode::Enter);
        state.set_input(String::new());
        state.refresh_completions();
        press(&mut state, &commands, KeyCode::Char('?'));
        assert!(state.help, "palette did not open");
        assert!(state.refusal_notice.is_none());
        assert!(state.status.is_empty(), "stale status {:?}", state.status);
        let screen = draw_screen(&mut state, 100, 30);
        assert!(
            !screen.contains("unknown command /bogus"),
            "palette kept a stale notice:\n{screen}"
        );

        // The Down drawer entry point clears the same stale notice.
        let mut state = fresh_state();
        let (commands, _received) = crate::bridge::command_channel();
        type_text(&mut state, &commands, "/bogus");
        press(&mut state, &commands, KeyCode::Enter);
        sleeping_agent(&mut state);
        state.set_input(String::new());
        state.refresh_completions();
        press(&mut state, &commands, KeyCode::Down);
        assert!(state.activity.open, "Down did not open the drawer");
        assert!(state.refusal_notice.is_none());
        assert!(state.status.is_empty(), "stale status {:?}", state.status);
        let screen = draw_screen(&mut state, 100, 30);
        assert!(
            !screen.contains("unknown command /bogus"),
            "drawer kept a stale notice:\n{screen}"
        );
    }
}
