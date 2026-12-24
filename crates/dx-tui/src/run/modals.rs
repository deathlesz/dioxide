//! Key handling for the modal surfaces the composer can put in front of the
//! user: the command palette, the sign-in modals, the plan hand-off panel, and
//! the pickers.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use dx_core::provider::ReasoningEffort;

use crate::bridge::TuiCommand;
use crate::state::AppState;

use super::commands::run_command;

enum PickerInput {
    Close,
    Confirm,
    Move(bool),
    Edited,
    Ignore,
}

fn picker_input(key: KeyEvent, search: Option<&mut crate::edit::Editor>) -> PickerInput {
    match key.code {
        KeyCode::Esc => PickerInput::Close,
        KeyCode::Enter => PickerInput::Confirm,
        KeyCode::Up | KeyCode::Down => PickerInput::Move(key.code == KeyCode::Down),
        _ => {
            if let Some(search) = search
                && let Some(edit) = crate::edit::binding(&key)
                && edit != crate::edit::Edit::Newline
                && search.apply(edit)
            {
                PickerInput::Edited
            } else {
                PickerInput::Ignore
            }
        }
    }
}

pub(super) fn open_palette(state: &mut AppState) {
    state.help = true;
    state.palette_filter.clear();
    state.palette_index = 0;
}

pub(super) fn handle_palette_key(
    state: &mut AppState,
    key: KeyEvent,
    commands: &crate::bridge::TuiCommandSender,
) {
    match picker_input(key, Some(&mut state.palette_filter)) {
        PickerInput::Close => {
            state.help = false;
            state.palette_filter.clear();
        }
        PickerInput::Move(down) => {
            state.palette_index = crate::state::picker_position(
                state.palette_index,
                crate::commands::palette_rows(state.palette_filter.as_str()).count(),
                down,
            )
        }
        PickerInput::Confirm => {
            let Some(spec) = crate::commands::palette_rows(state.palette_filter.as_str())
                .nth(state.palette_index)
            else {
                return;
            };
            state.help = false;
            state.palette_filter.clear();
            if spec.requires_prefix() {
                state.set_input(format!("{} ", spec.name));
            } else {
                run_command(state, commands, spec.name);
            }
        }
        PickerInput::Edited => state.palette_index = 0,
        PickerInput::Ignore => {}
    }
}

pub(super) fn handle_provider_key(
    state: &mut AppState,
    key: KeyEvent,
    commands: &crate::bridge::TuiCommandSender,
) {
    let Some(picker) = state.login.picker.as_mut() else {
        return;
    };
    match picker_input(key, Some(&mut picker.search)) {
        PickerInput::Close => state.login.picker = None,
        PickerInput::Move(down) => {
            picker.selected =
                crate::state::picker_position(picker.selected, picker.rows().len(), down)
        }
        PickerInput::Edited => picker.selected = 0,
        PickerInput::Confirm => {
            let Some(&(provider, _)) = picker.rows().get(picker.selected) else {
                return;
            };
            state.login.picker = None;
            super::commands::log_in(state, commands, provider);
        }
        PickerInput::Ignore => {}
    }
}

pub(super) fn handle_login_key(
    state: &mut AppState,
    key: KeyEvent,
    commands: &crate::bridge::TuiCommandSender,
) {
    let Some(modal) = state.login.modal.as_mut() else {
        return;
    };
    if let Some(stage) = modal.litellm_stage {
        handle_litellm_login_key(state, key, commands, stage);

        return;
    }
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Esc if modal.api_key_provider.is_some() => state.login.modal = None,
        KeyCode::Enter
            if modal.api_key_provider.is_some() && !modal.buffer.expose().trim().is_empty() =>
        {
            if let Some(provider) = modal.api_key_provider {
                let key = std::mem::take(&mut modal.buffer);
                let _ = commands.send(TuiCommand::SaveApiKey { provider, key });
                state.login.modal = None;
            }
        }
        KeyCode::Esc => {
            let _ = commands.send(TuiCommand::ChatGptCancel);
        }
        KeyCode::Char('o') if control && modal.authorization_url.is_some() => {
            let _ = commands.send(TuiCommand::ChatGptOpenBrowser);
        }
        KeyCode::Enter
            if !modal.buffer.expose().is_empty() && modal.authorization_url.is_some() =>
        {
            let _ = commands.send(TuiCommand::ChatGptPaste(std::mem::take(&mut modal.buffer)));
        }
        KeyCode::Backspace => modal.buffer.pop(),
        KeyCode::Char(ch)
            if !control
                && !key.modifiers.contains(KeyModifiers::ALT)
                && modal.buffer.expose().len() + ch.len_utf8() <= 8192 =>
        {
            modal.buffer.push_str(ch.encode_utf8(&mut [0; 4]));
        }
        _ => {}
    }
}

/// Handle one key in the two-step LiteLLM sign-in: gateway URL, then masked key.
///
/// The URL prompt accepts a blank line, which keeps the current effective URL
/// and saves nothing new, or a typed URL, which must parse and is saved in
/// canonical `<root>/v1` form. A rejected URL keeps the prompt open with the
/// error shown. The key prompt is the ordinary masked credential entry and
/// submits both together.
fn handle_litellm_login_key(
    state: &mut AppState,
    key: KeyEvent,
    commands: &crate::bridge::TuiCommandSender,
    stage: crate::state::LitellmLoginStage,
) {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    match stage {
        crate::state::LitellmLoginStage::Url => {
            let Some(modal) = state.login.modal.as_mut() else {
                return;
            };
            match key.code {
                KeyCode::Esc => state.login.modal = None,
                KeyCode::Enter => {
                    let typed = modal.litellm_url_input.trim().to_owned();
                    let url = if typed.is_empty() {
                        None
                    } else {
                        match dx_litellm::url::LiteLlmUrl::parse(&typed) {
                            Ok(parsed) => Some(parsed.canonical()),
                            Err(error) => {
                                modal.litellm_error = Some(error.to_string());

                                return;
                            }
                        }
                    };
                    modal.litellm_url = url;
                    modal.litellm_error = None;
                    modal.litellm_stage = Some(crate::state::LitellmLoginStage::Key);
                }
                KeyCode::Backspace => {
                    modal.litellm_url_input.pop();
                    modal.litellm_error = None;
                }
                KeyCode::Char(ch)
                    if !control
                        && !key.modifiers.contains(KeyModifiers::ALT)
                        && modal.litellm_url_input.len() + ch.len_utf8() <= 2048 =>
                {
                    modal.litellm_url_input.push(ch);
                    modal.litellm_error = None;
                }
                _ => {}
            }
        }
        crate::state::LitellmLoginStage::Key => {
            let Some(modal) = state.login.modal.as_mut() else {
                return;
            };
            match key.code {
                KeyCode::Esc => state.login.modal = None,
                KeyCode::Enter if !modal.buffer.expose().trim().is_empty() => {
                    let key = std::mem::take(&mut modal.buffer);
                    let url = modal.litellm_url.clone();
                    let _ = commands.send(TuiCommand::SaveLitellm { url, key });
                    state.login.modal = None;
                }
                KeyCode::Backspace => {
                    modal.buffer.pop();
                    modal.litellm_error = None;
                }
                KeyCode::Char(ch)
                    if !control
                        && !key.modifiers.contains(KeyModifiers::ALT)
                        && modal.buffer.expose().len() + ch.len_utf8() <= 8192 =>
                {
                    modal.buffer.push_str(ch.encode_utf8(&mut [0; 4]));
                    modal.litellm_error = None;
                }
                _ => {}
            }
        }
    }
}

/// Handle one key while the plan hand-off panel is up.
///
/// Returns whether the panel used the key. Anything else dismisses the panel and
/// keeps its ordinary meaning.
pub(super) fn handle_plan_choice_key(
    state: &mut AppState,
    key: KeyEvent,
    commands: &crate::bridge::TuiCommandSender,
) -> bool {
    match key.code {
        KeyCode::Up => {
            state.move_plan_choice(false);

            true
        }
        KeyCode::Down => {
            state.move_plan_choice(true);

            true
        }
        KeyCode::Enter => {
            // Read the action without consuming the choice: `apply_plan_action`
            // needs the plan text to seed the next session.
            let action = state
                .overlays
                .plan_choice
                .as_ref()
                .map(crate::state::PlanChoice::action);

            if let Some(action) = action {
                apply_plan_action(state, commands, action);
            }

            true
        }
        KeyCode::Char('1') => {
            apply_plan_action(state, commands, crate::state::PlanAction::ImplementHere);

            true
        }
        KeyCode::Char('2') => {
            apply_plan_action(
                state,
                commands,
                crate::state::PlanAction::ImplementInNewSession,
            );

            true
        }
        KeyCode::Char('3') | KeyCode::Esc => {
            state.dismiss_plan_choice();
            state.set_status("staying in plan mode".to_owned());

            true
        }
        _ => false,
    }
}

fn apply_plan_action(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    action: crate::state::PlanAction,
) {
    let plan = state
        .overlays
        .plan_choice
        .as_ref()
        .map(|choice| choice.plan.clone())
        .unwrap_or_default();

    state.dismiss_plan_choice();

    // A plan hand-off changes the mode, and a live swarm locks it. Sending
    // `SetMode` would be refused and the follow-up submit would start a plan
    // turn that cannot implement anything; a new session would silently
    // abandon the members. Refuse both with the lock message instead.
    if let Some(message) = state.swarm_mode_lock() {
        state.set_status(message);
        return;
    }

    match action {
        crate::state::PlanAction::ImplementHere => {
            let _ = commands.send(TuiCommand::SetMode(dx_core::policy::Mode::Coding));
            let _ = commands.send(TuiCommand::Submit {
                admission: None,
                prompt: "Implement the plan you presented.".to_owned(),
                attachments: Vec::new(),
            });
            state.set_status("implementing the plan…".to_owned());
        }
        crate::state::PlanAction::ImplementInNewSession => {
            let _ = commands.send(TuiCommand::NewSession {
                mode: Some(dx_core::policy::Mode::Coding),
                seed: Some(format!("Approved plan:\n\n{plan}\n\nImplement it now.")),
            });
            state.set_status("starting a new session…".to_owned());
        }
        crate::state::PlanAction::Stay => {
            state.set_status("staying in plan mode".to_owned());
        }
    }
}

pub(super) fn handle_picker_key(
    state: &mut AppState,
    key: KeyEvent,
    commands: &crate::bridge::TuiCommandSender,
) {
    match picker_input(key, Some(&mut state.catalog.filter)) {
        PickerInput::Close => {
            state.close_picker();
            state.set_status("model picker closed".to_owned());
        }
        PickerInput::Move(down) => {
            state.catalog.picker = Some(crate::state::picker_position(
                state.catalog.picker.unwrap_or_default(),
                state.picker_rows().len(),
                down,
            ))
        }
        PickerInput::Confirm => {
            if let Some(model) = state.selected_model() {
                let _ = commands.send(TuiCommand::SelectModel(model));
                state.close_picker();
                state.set_status("model change queued for the next turn boundary".to_owned());
            }
        }
        PickerInput::Edited => state.catalog.picker = Some(0),
        PickerInput::Ignore => {}
    }
}

pub(super) fn handle_session_picker_key(
    state: &mut AppState,
    key: KeyEvent,
    commands: &crate::bridge::TuiCommandSender,
) {
    match picker_input(key, Some(&mut state.sessions.filter)) {
        PickerInput::Close => {
            state.close_session_picker();
            state.set_status("session picker closed".to_owned());
        }
        PickerInput::Move(down) => {
            state.sessions.picker = Some(crate::state::picker_position(
                state.sessions.picker.unwrap_or_default(),
                state.session_picker_rows().len(),
                down,
            ))
        }
        PickerInput::Confirm => {
            let Some(session) = state.selected_session() else {
                return;
            };

            let _ = commands.send(TuiCommand::ResumeSession(session.id));
            state.close_session_picker();
            state.set_status("switching session…".to_owned());
        }
        PickerInput::Edited => state.sessions.picker = Some(0),
        PickerInput::Ignore => {}
    }
}

pub(super) fn handle_reasoning_picker_key(
    state: &mut AppState,
    selected: usize,
    key: KeyEvent,
    commands: &crate::bridge::TuiCommandSender,
) {
    match picker_input(key, Some(&mut state.reasoning.filter)) {
        PickerInput::Close => {
            state.reasoning.picker = None;
            state.reasoning.filter.clear();
            state.set_status("reasoning picker closed".to_owned());
        }
        PickerInput::Move(down) => state.move_reasoning_picker(down),
        PickerInput::Confirm => {
            let Some(effort) = state.reasoning_at(selected) else {
                return;
            };

            state.reasoning.picker = None;
            state.reasoning.filter.clear();
            set_reasoning_effort(state, commands, effort);
        }
        PickerInput::Edited => {
            state.reasoning.picker = Some(if state.reasoning.filter.as_str().is_empty() {
                state.reasoning_index()
            } else {
                0
            })
        }
        PickerInput::Ignore => {}
    }
}

pub(super) fn set_reasoning_effort(
    state: &mut AppState,
    commands: &crate::bridge::TuiCommandSender,
    effort: ReasoningEffort,
) {
    if !state.reasoning_options().contains(&effort) {
        state.set_status(format!(
            "this model does not offer `{}`; choose one of {}",
            effort.label(),
            state
                .reasoning_options()
                .iter()
                .map(|level| level.label())
                .collect::<Vec<_>>()
                .join(", ")
        ));

        return;
    }

    let _ = commands.send(TuiCommand::SetReasoningEffort(effort));
    state.reasoning.effort = effort;
    state.set_status(format!("reasoning effort: {}", effort.label()));
}

#[cfg(test)]
mod tests {
    use dx_core::event::ProcessState;
    use dx_core::policy::Mode;
    use dx_core::provider::ReasoningEffort;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use tokio::sync::oneshot;

    use crate::bridge::{AuthSnapshotExt, TuiCommand};
    use crate::question::{PendingQuestion, QuestionProgress};
    use crate::run::commands::run_command;
    use crate::run::keys::handle_key;
    use crate::run::test_support::{
        key, live_swarm, load_sessions, press, press_with, question_request, row, session, state,
        type_text,
    };

    #[test]
    fn the_plan_hand_off_starts_a_seeded_new_session() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        let mut question = None;

        state.header.mode = Mode::Plan;
        state.overlays.plan_choice = Some(crate::state::PlanChoice {
            plan: "# Ship it".to_owned(),
            highlight: 0,
        });

        handle_key(
            &mut state,
            key(KeyCode::Char('2')),
            &commands,
            &mut question,
        );

        match received.try_recv() {
            Ok(TuiCommand::NewSession {
                mode: Some(Mode::Coding),
                seed: Some(seed),
            }) => {
                assert!(seed.contains("# Ship it"), "{seed}");
                assert!(seed.contains("Implement it now."), "{seed}");
            }
            other => panic!("unexpected command: {other:?}"),
        }

        assert!(state.overlays.plan_choice.is_none());

        // Enter on the same highlighted row takes the same path.
        state.overlays.plan_choice = Some(crate::state::PlanChoice {
            plan: "# Ship it".to_owned(),
            highlight: 1,
        });

        handle_key(&mut state, key(KeyCode::Enter), &commands, &mut question);

        match received.try_recv() {
            Ok(TuiCommand::NewSession {
                mode: Some(Mode::Coding),
                seed: Some(seed),
            }) => {
                assert!(seed.contains("# Ship it"), "{seed}");
                assert!(seed.contains("Implement it now."), "{seed}");
            }
            other => panic!("unexpected command: {other:?}"),
        }

        assert!(state.overlays.plan_choice.is_none());
    }

    #[test]
    fn implementing_here_or_escape_decides_the_plan() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        let mut question = None;

        state.overlays.plan_choice = Some(crate::state::PlanChoice {
            plan: "# Ship it".to_owned(),
            highlight: 0,
        });

        handle_key(
            &mut state,
            key(KeyCode::Char('1')),
            &commands,
            &mut question,
        );

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SetMode(Mode::Coding))
        ));
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::Submit { prompt, attachments, .. }) if prompt == "Implement the plan you presented." && attachments.is_empty()
        ));

        state.overlays.plan_choice = Some(crate::state::PlanChoice {
            plan: "# Ship it".to_owned(),
            highlight: 0,
        });
        handle_key(&mut state, key(KeyCode::Esc), &commands, &mut question);

        assert!(state.overlays.plan_choice.is_none());
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn a_plan_hand_off_is_refused_while_a_swarm_is_active() {
        for (choice, label) in [
            (KeyCode::Char('1'), "implement here"),
            (KeyCode::Char('2'), "implement in a new session"),
        ] {
            let mut state = state();
            let (commands, mut received) = crate::bridge::command_channel();
            let mut question = None;

            live_swarm(&mut state);
            state.overlays.plan_choice = Some(crate::state::PlanChoice {
                plan: "# Ship it".to_owned(),
                highlight: 0,
            });

            handle_key(&mut state, key(choice), &commands, &mut question);

            assert!(
                state.overlays.plan_choice.is_none(),
                "{label}: the choice stayed open"
            );
            assert!(
                received.try_recv().is_err(),
                "{label}: a command was sent while the mode was locked"
            );
            assert!(
                state.status.contains("mode is locked"),
                "{label}: {}",
                state.status
            );
            assert!(
                state.status.contains("/swarm finish"),
                "{label}: {}",
                state.status
            );
        }
    }

    #[test]
    fn a_question_can_move_back_to_a_previous_question() {
        let request = dx_core::question::QuestionRequest {
            questions: vec![
                dx_core::question::Question {
                    header: "Scope".to_owned(),
                    question: "How wide?".to_owned(),
                    options: vec![dx_core::question::QuestionOption {
                        label: "Narrow".to_owned(),
                        description: String::new(),
                        preview: None,
                    }],
                    multi_select: false,
                },
                dx_core::question::Question {
                    header: "Tests".to_owned(),
                    question: "Which suite?".to_owned(),
                    options: vec![dx_core::question::QuestionOption {
                        label: "Fast".to_owned(),
                        description: String::new(),
                        preview: None,
                    }],
                    multi_select: false,
                },
            ],
        };
        let (sender, _receiver) = oneshot::channel();
        let mut pending = Some(PendingQuestion {
            request: request.clone(),
            respond: sender,
        });
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        state.overlays.question = Some(QuestionProgress::begin(request));

        handle_key(&mut state, key(KeyCode::Char('1')), &commands, &mut pending);
        assert_eq!(state.overlays.question.as_ref().expect("question").index, 1);

        handle_key(&mut state, key(KeyCode::Left), &commands, &mut pending);
        assert_eq!(state.overlays.question.as_ref().expect("question").index, 0);
    }

    #[tokio::test]
    async fn question_option_keys_and_custom_text_choose_an_answer() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();
        let request = question_request();
        let (respond, answer) = oneshot::channel();
        let mut pending = Some(PendingQuestion {
            request: request.clone(),
            respond,
        });

        state.overlays.question = Some(QuestionProgress::begin(request));

        handle_key(&mut state, key(KeyCode::Down), &commands, &mut pending);

        assert_eq!(
            state
                .overlays
                .question
                .as_ref()
                .expect("question")
                .highlight,
            1
        );

        handle_key(&mut state, key(KeyCode::Enter), &commands, &mut pending);

        let answers = answer.await.expect("answer");
        assert_eq!(answers[0].selected, vec![1]);
        assert_eq!(answers[0].text(&question_request().questions[0]), "b.rs");
        assert!(pending.is_none());

        let (commands, _received) = crate::bridge::command_channel();
        let request = question_request();
        let (respond, answer) = oneshot::channel();
        let mut pending = Some(PendingQuestion {
            request: request.clone(),
            respond,
        });

        state.overlays.question = Some(QuestionProgress::begin(request));

        handle_key(&mut state, key(KeyCode::Char('2')), &commands, &mut pending);

        let answers = answer.await.expect("answer");
        let question = question_request();
        assert_eq!(answers[0].selected, vec![1]);
        assert_eq!(answers[0].text(&question.questions[0]), "b.rs");
        assert!(pending.is_none());

        let (commands, _received) = crate::bridge::command_channel();
        let request = question_request();
        let (respond, answer) = oneshot::channel();
        let mut pending = Some(PendingQuestion {
            request: request.clone(),
            respond,
        });

        state.overlays.question = Some(QuestionProgress::begin(request));

        handle_key(&mut state, key(KeyCode::Char('t')), &commands, &mut pending);

        for character in "something else".chars() {
            handle_key(
                &mut state,
                key(KeyCode::Char(character)),
                &commands,
                &mut pending,
            );
        }

        handle_key(
            &mut state,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            &commands,
            &mut pending,
        );
        handle_key(&mut state, key(KeyCode::Char('!')), &commands, &mut pending);
        handle_key(&mut state, key(KeyCode::Enter), &commands, &mut pending);

        let answers = answer.await.expect("answer");
        let question = question_request();
        assert!(answers[0].selected.is_empty());
        assert_eq!(answers[0].custom.as_deref(), Some("something else\n!"));
        assert_eq!(answers[0].text(&question.questions[0]), "something else\n!");
        assert!(answers[0].is_custom());
    }

    #[test]
    fn dismissing_a_question_restores_the_palette_and_the_original_caret() {
        let mut state = state();
        let (commands, mut sent) = crate::bridge::command_channel();
        state.set_input("original draft\nsecond line");
        state.input.set_cursor(4);
        run_command(&mut state, &commands, "/help");
        press(&mut state, &commands, KeyCode::Char('m'));
        state.overlays.question = Some(QuestionProgress::begin(question_request()));

        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.overlays.question.is_none());
        assert!(state.help);
        assert_eq!(state.palette_filter.as_str(), "m");
        press(&mut state, &commands, KeyCode::Esc);
        assert!(!state.help);
        assert_eq!(state.input(), "original draft\nsecond line");
        assert_eq!(state.input_editor().cursor(), 4);
        assert!(sent.try_recv().is_err());
    }

    #[test]
    fn drawer_process_actions() {
        use crate::bridge::{ProcessDetail, ProcessReply, ProcessView};

        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.apply_event(crate::bridge::UiControl::SessionChanged {
            session_id: "replacement".to_owned(),
        });
        state.processes.views = ["process-1", "process-2"]
            .into_iter()
            .map(|id| ProcessView {
                session_generation: 0,
                id: id.to_owned(),
                command: "test".to_owned(),
                state: ProcessState::Running,
                exit_code: None,
                signal: None,
                elapsed_ms: 300,
                total_bytes: 0,
                truncated: false,
                output_incomplete: false,
                cleanup_error: None,
            })
            .collect();
        run_command(&mut state, &commands, "/process");
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ProcessList)));
        press(&mut state, &commands, KeyCode::Down);
        state.processes.views.reverse();
        press(&mut state, &commands, KeyCode::Enter);
        let Ok(TuiCommand::InspectProcess { request, id }) = received.try_recv() else {
            panic!("expected a detail request")
        };
        let reply = ProcessReply::Detail(ProcessDetail {
            request,
            id: id.clone(),
            text: "process output".to_owned(),
        });
        state.apply_process_reply(crate::bridge::Versioned::new(0, reply.clone()));
        assert!(state.activity.output.is_none());
        assert_eq!(id, "process-2");
        state.activity.accept(ProcessReply::Detail(ProcessDetail {
            request,
            id: "process-1".to_owned(),
            text: "wrong".to_owned(),
        }));
        assert!(state.activity.output.is_none());
        state.apply_process_reply(crate::bridge::Versioned::new(1, reply));
        assert_eq!(state.activity.output.as_deref(), Some("process output"));
        press(&mut state, &commands, KeyCode::Esc);
        state.activity.accept(ProcessReply::Detail(ProcessDetail {
            request,
            id: id.clone(),
            text: "late".to_owned(),
        }));
        assert!(state.activity.output.is_none());

        press(&mut state, &commands, KeyCode::Char('s'));
        press(&mut state, &commands, KeyCode::Esc);
        assert!(received.try_recv().is_err());
        press(&mut state, &commands, KeyCode::Char('s'));
        state.processes.views.remove(0);
        press(&mut state, &commands, KeyCode::Enter);
        assert!(received.try_recv().is_err());
        press(&mut state, &commands, KeyCode::Char('s'));
        press(&mut state, &commands, KeyCode::Enter);
        assert!(
            matches!(received.try_recv(), Ok(TuiCommand::ProcessStop(stopped)) if stopped == "process-1")
        );
        press(&mut state, &commands, KeyCode::Char('s'));
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn drawer_routes_preserve_draft() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.set_input("keep this draft");
        run_command(&mut state, &commands, "/process");
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ProcessList)));
        press(&mut state, &commands, KeyCode::Esc);
        assert_eq!(state.input(), "keep this draft");
    }

    #[test]
    fn palette_search_runs_a_local_action_without_replacing_the_draft() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.set_input("keep this draft");
        run_command(&mut state, &commands, "/help");
        for ch in "sidebar".chars() {
            press(&mut state, &commands, KeyCode::Char(ch));
        }
        press(&mut state, &commands, KeyCode::Enter);
        assert!(!state.sidebar_visible);
        assert!(!state.help);
        assert_eq!(state.input(), "keep this draft");
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn login_picker_isolates_search_and_only_starts_on_confirmation() {
        for (query, provider) in [
            ("lit", Some("litellm")),
            ("ocg", Some("opencode-go")),
            ("opencode_go", Some("opencode-go")),
            ("or", Some("openrouter")),
            ("chat", None),
        ] {
            let mut state = state();
            let (commands, mut received) = crate::bridge::command_channel();
            state.set_input("draft");
            run_command(&mut state, &commands, "/login");
            for ch in query.chars() {
                press(&mut state, &commands, KeyCode::Char(ch));
            }
            assert!(received.try_recv().is_err() && state.login.modal.is_none());
            press(&mut state, &commands, KeyCode::Enter);
            let modal = state.login.modal.as_ref().expect("confirmed provider");
            assert_eq!(modal.api_key_provider, provider);
            assert!(modal.buffer.expose().is_empty());
            if provider == Some("litellm") {
                assert_eq!(
                    modal.litellm_stage,
                    Some(crate::state::LitellmLoginStage::Url)
                );
                assert_eq!(
                    state.login.auth.effective_litellm_endpoint(),
                    dx_litellm::DEFAULT_BASE_URL
                );
            } else {
                assert_eq!(modal.litellm_stage, None);
            }
            if provider.is_none() {
                assert!(matches!(received.try_recv(), Ok(TuiCommand::ChatGptLogin)));
            }
            assert!(received.try_recv().is_err());
            assert_eq!(state.input(), "draft");
        }
    }

    #[test]
    fn login_picker_empty_clear_cancel_and_busy() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        run_command(&mut state, &commands, "/login");
        for key in [KeyCode::Char('z'), KeyCode::Char('z'), KeyCode::Enter] {
            press(&mut state, &commands, key);
        }
        assert!(state.login.modal.is_none());
        for key in [KeyCode::Backspace, KeyCode::Backspace, KeyCode::Enter] {
            press(&mut state, &commands, key);
        }
        let modal = state.login.modal.take().unwrap();
        assert_eq!(modal.api_key_provider, Some("litellm"));
        assert_eq!(
            modal.litellm_stage,
            Some(crate::state::LitellmLoginStage::Url)
        );
        run_command(&mut state, &commands, "/login");
        press(&mut state, &commands, KeyCode::Char('z'));
        press(&mut state, &commands, KeyCode::Esc);
        run_command(&mut state, &commands, "/login");
        press(&mut state, &commands, KeyCode::Down);
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(
            state.login.modal.take().unwrap().api_key_provider,
            Some("openrouter")
        );
        run_command(&mut state, &commands, "/login");
        press(&mut state, &commands, KeyCode::Down);
        press(&mut state, &commands, KeyCode::Down);
        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(
            state.login.modal.take().unwrap().api_key_provider,
            Some("opencode-go")
        );
        state.busy = true;
        run_command(&mut state, &commands, "/login");
        run_command(&mut state, &commands, "/login chatgpt");
        assert!(state.login.modal.is_none() && received.try_recv().is_err());
        assert!(state.input().is_empty());
    }

    #[test]
    fn litellm_login_prompts_url_then_masked_key_and_saves_both() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        let secret = "sk-litellm-not-for-logs";

        run_command(&mut state, &commands, "/login litellm");
        let modal = state.login.modal.as_ref().expect("the URL prompt opened");
        assert_eq!(
            modal.litellm_stage,
            Some(crate::state::LitellmLoginStage::Url)
        );
        assert_eq!(modal.api_key_provider, Some("litellm"));
        assert!(received.try_recv().is_err());

        // A typed URL is validated and normalized when Enter advances to the key.
        for ch in "  gateway.example:4000/proxy/  ".chars() {
            press(&mut state, &commands, KeyCode::Char(ch));
        }
        press(&mut state, &commands, KeyCode::Enter);
        let modal = state.login.modal.as_ref().expect("the key prompt opened");
        assert_eq!(
            modal.litellm_stage,
            Some(crate::state::LitellmLoginStage::Key)
        );
        assert_eq!(
            modal.litellm_url.as_deref(),
            Some("http://gateway.example:4000/proxy/v1")
        );
        assert!(received.try_recv().is_err());

        for ch in secret.chars() {
            press(&mut state, &commands, KeyCode::Char(ch));
        }
        assert!(!format!("{:?}", state.login.modal).contains(secret));
        assert!(state.input().is_empty());
        press(&mut state, &commands, KeyCode::Enter);
        let command = received.try_recv().unwrap();
        assert!(!format!("{command:?}").contains(secret));
        assert!(matches!(
            command,
            TuiCommand::SaveLitellm { url: Some(url), key }
                if url == "http://gateway.example:4000/proxy/v1" && key.expose() == secret
        ));
        assert!(state.login.modal.is_none());
        assert!(state.input().is_empty());
    }

    #[test]
    fn litellm_login_blank_url_keeps_current_and_rejected_url_stays_on_prompt() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/login litellm");
        // A rejected URL keeps the prompt open with the error and sends nothing.
        for ch in "ftp://bad".chars() {
            press(&mut state, &commands, KeyCode::Char(ch));
        }
        press(&mut state, &commands, KeyCode::Enter);
        let modal = state
            .login
            .modal
            .as_ref()
            .expect("the URL prompt stayed open");
        assert_eq!(
            modal.litellm_stage,
            Some(crate::state::LitellmLoginStage::Url)
        );
        assert!(modal.litellm_error.is_some());
        assert!(received.try_recv().is_err());

        // Typing clears the error; a blank URL keeps the current URL, saving None.
        for _ in 0.."ftp://bad".len() {
            press(&mut state, &commands, KeyCode::Backspace);
        }
        assert!(state.login.modal.as_ref().unwrap().litellm_error.is_none());
        press(&mut state, &commands, KeyCode::Enter);
        let modal = state.login.modal.as_ref().expect("the key prompt opened");
        assert_eq!(
            modal.litellm_stage,
            Some(crate::state::LitellmLoginStage::Key)
        );
        assert_eq!(modal.litellm_url, None);
        for ch in "sk-key".chars() {
            press(&mut state, &commands, KeyCode::Char(ch));
        }
        press(&mut state, &commands, KeyCode::Enter);
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SaveLitellm { url: None, key }) if key.expose() == "sk-key"
        ));

        // Esc cancels from either step without saving.
        for stage in [
            crate::state::LitellmLoginStage::Url,
            crate::state::LitellmLoginStage::Key,
        ] {
            run_command(&mut state, &commands, "/login litellm");
            state.login.modal.as_mut().unwrap().litellm_stage = Some(stage);
            press(&mut state, &commands, KeyCode::Esc);
            assert!(state.login.modal.is_none(), "{stage:?}");
            assert!(received.try_recv().is_err(), "{stage:?}");
        }
    }

    #[test]
    fn litellm_login_empty_key_does_not_submit() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/login litellm");
        press(&mut state, &commands, KeyCode::Enter);
        press(&mut state, &commands, KeyCode::Enter);
        assert!(state.login.modal.is_some());
        assert!(received.try_recv().is_err());
    }

    #[test]
    fn api_key_login_keeps_credentials_out_of_the_composer_and_debug_output() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        let secret = "test-key-not-for-logs";

        for provider in ["openrouter", "opencode-go"] {
            run_command(&mut state, &commands, &format!("/login {provider}"));
            assert!(state.login.modal.is_some());
            assert!(received.try_recv().is_err());
            for ch in secret.chars() {
                press(&mut state, &commands, KeyCode::Char(ch));
            }
            assert!(!format!("{:?}", state.login.modal).contains(secret));
            assert!(state.input().is_empty());
            press(&mut state, &commands, KeyCode::Enter);
            let command = received.try_recv().unwrap();
            assert!(!format!("{command:?}").contains(secret));
            assert!(
                matches!(command, TuiCommand::SaveApiKey { provider: route, key }
            if route == provider && key.expose() == secret)
            );
            assert!(state.login.modal.is_none());
        }
    }

    #[test]
    fn chatgpt_login_keeps_the_callback_out_of_the_composer() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        run_command(&mut state, &commands, "/login openai");
        assert!(state.login.modal.is_none());
        assert!(received.try_recv().is_err());

        run_command(&mut state, &commands, "/login chatgpt");
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ChatGptLogin)));
        state.login.modal.as_mut().unwrap().authorization_url =
            Some(dx_core::Secret::new("authorization-link"));
        let callback = "http://127.0.0.1:1455/auth/callback?code=not-for-logs";
        for ch in callback.chars() {
            press(&mut state, &commands, KeyCode::Char(ch));
        }
        assert!(!format!("{:?}", state.login.modal).contains(callback));
        assert!(state.input().is_empty());
        press(&mut state, &commands, KeyCode::Enter);
        let command = received.try_recv().unwrap();
        assert!(!format!("{command:?}").contains(callback));
        assert!(matches!(command, TuiCommand::ChatGptPaste(value) if value.expose() == callback));
        press(&mut state, &commands, KeyCode::Esc);
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ChatGptCancel)));
    }

    #[test]
    fn bare_resume_opens_the_picker_and_enter_resumes_the_highlighted_session() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        load_sessions(
            &mut state,
            vec![
                session("session-new", "fix the picker", 30),
                session("session-old", "write the docs", 10),
            ],
        );
        type_text(&mut state, &commands, "/resume");
        press(&mut state, &commands, KeyCode::Enter);

        assert_eq!(state.sessions.picker, Some(0));
        assert_eq!(state.status, "resume session");
        assert!(matches!(received.try_recv(), Ok(TuiCommand::ListSessions)));
        assert!(
            received.try_recv().is_err(),
            "a bare /resume must not resume the first row"
        );

        state.session_picker_push_char('o');
        state.session_picker_push_char('l');
        state.session_picker_push_char('d');

        press(&mut state, &commands, KeyCode::Enter);

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::ResumeSession(id)) if id == "session-old"
        ));
        assert!(state.sessions.picker.is_none());
        assert_eq!(state.status, "switching session…");
    }

    #[test]
    fn session_picker_typing_and_navigation_stay_inside_the_filtered_rows() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        load_sessions(
            &mut state,
            vec![
                session("session-alpha", "fix the picker", 30),
                session("session-beta", "write the docs", 10),
                session("session-1", "current session", 50),
            ],
        );
        state.open_session_picker();

        assert_eq!(
            state.session_picker_rows().len(),
            2,
            "current session hidden"
        );

        press(&mut state, &commands, KeyCode::Up);
        assert_eq!(state.sessions.picker, Some(0));

        press(&mut state, &commands, KeyCode::Down);
        press(&mut state, &commands, KeyCode::Down);
        press(&mut state, &commands, KeyCode::Down);
        assert_eq!(state.sessions.picker, Some(1));

        // A title fragment narrows the list to one row and the selection back
        // to the top.
        type_text(&mut state, &commands, "doc");

        let rows = state.session_picker_rows();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, "session-beta");
        assert_eq!(state.session_picker_filter(), "doc");
        assert_eq!(state.sessions.picker, Some(0));
    }

    #[test]
    fn esc_closes_the_session_picker_and_tab_completes_a_resume_argument() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.open_session_picker();
        press(&mut state, &commands, KeyCode::Esc);

        assert!(state.sessions.picker.is_none());
        assert_eq!(state.status, "session picker closed");
        assert!(received.try_recv().is_err());

        load_sessions(
            &mut state,
            vec![session("session-alpha", "fix the picker", 30)],
        );
        type_text(&mut state, &commands, "/resume alp");

        assert!(state.completion_visible());

        press(&mut state, &commands, KeyCode::Tab);

        assert_eq!(state.input(), "/resume session-alpha");
    }

    #[test]
    fn typing_narrows_the_model_picker_and_enter_applies_the_highlighted_model() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.catalog.models = vec![row("vendor/large"), row("vendor/small"), row("other/model")];
        run_command(&mut state, &commands, "/model");
        assert_eq!(state.catalog.picker, Some(0));

        type_text(&mut state, &commands, "lrg");

        assert_eq!(state.picker_rows(), vec![0]);

        press(&mut state, &commands, KeyCode::Enter);

        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SelectModel(model)) if model.id == "vendor/large"
        ));
        assert!(state.catalog.picker.is_none());
        assert_eq!(state.picker_filter(), "");

        // Navigation never leaves the filtered rows.
        state.catalog.models = vec![
            row("vendor/large"),
            row("vendor/large-mini"),
            row("vendor/small"),
        ];
        run_command(&mut state, &commands, "/model");
        type_text(&mut state, &commands, "large");

        assert_eq!(state.picker_rows(), vec![0, 1]);

        press(&mut state, &commands, KeyCode::Down);
        press(&mut state, &commands, KeyCode::Down);
        press(&mut state, &commands, KeyCode::Down);

        assert_eq!(state.catalog.picker, Some(1));
    }

    #[test]
    fn esc_closes_the_model_picker_and_a_catalog_update_keeps_the_highlight() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        state.catalog.models = vec![row("vendor/large")];
        run_command(&mut state, &commands, "/model");
        type_text(&mut state, &commands, "lar");

        assert_eq!(state.picker_filter(), "lar");

        press(&mut state, &commands, KeyCode::Esc);

        assert!(state.catalog.picker.is_none());
        assert_eq!(state.picker_filter(), "");
        assert_eq!(state.status, "model picker closed");

        // A refreshed catalog keeps the selected row when its filter matches.
        state.catalog.models = vec![row("vendor/large"), row("vendor/small")];
        run_command(&mut state, &commands, "/model");
        type_text(&mut state, &commands, "small");
        assert_eq!(
            state.selected_model().map(|model| model.id),
            Some("vendor/small".to_owned())
        );

        state.apply_catalog(crate::bridge::CatalogSnapshot::Loaded {
            models: vec![row("vendor/small"), row("vendor/large"), row("vendor/tiny")],
        });

        assert_eq!(state.picker_filter(), "small");
        assert_eq!(
            state.selected_model().map(|model| model.id),
            Some("vendor/small".to_owned())
        );
    }

    #[test]
    fn picker_reasoning_search() {
        use ReasoningEffort::{High, Low, Medium};
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.reasoning.levels = vec![Medium, High];
        state.reasoning.effort = Medium;
        run_command(&mut state, &commands, "/reasoning");
        for ch in "hg".chars() {
            press(&mut state, &commands, KeyCode::Char(ch));
        }
        press(&mut state, &commands, KeyCode::Enter);
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::SetReasoningEffort(ReasoningEffort::High))
        ));
        run_command(&mut state, &commands, "/reasoning");
        for ch in "hg".chars() {
            press(&mut state, &commands, KeyCode::Char(ch));
        }
        state.apply_reasoning(crate::bridge::Versioned::new(
            0,
            crate::bridge::ReasoningSnapshot::Loaded {
                levels: vec![Low, Medium],
            },
        ));
        press(&mut state, &commands, KeyCode::Enter);
        assert!(received.try_recv().is_err());
        press(&mut state, &commands, KeyCode::Esc);
        run_command(&mut state, &commands, "/reasoning");
        for key in [KeyCode::Char('z'), KeyCode::Char('z'), KeyCode::Enter] {
            press(&mut state, &commands, key);
        }
        assert!(received.try_recv().is_err());
        for key in [KeyCode::Backspace, KeyCode::Backspace, KeyCode::Enter] {
            press(&mut state, &commands, key);
        }
        assert!(
            matches!(received.try_recv(),Ok(TuiCommand::SetReasoningEffort(e)) if e==state.reasoning.effort)
        );
    }

    #[test]
    fn show_reasoning_and_the_shortcuts_open_the_picker() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/show-reasoning");

        assert!(state.reasoning.show_reasoning);
        assert_eq!(state.status, "reasoning shown");

        state.reasoning.effort = ReasoningEffort::Medium;
        run_command(&mut state, &commands, "/reasoning");

        assert!(state.reasoning.picker.is_some());
        assert_eq!(
            state.reasoning.picker,
            Some(state.reasoning_index()),
            "the current effort is highlighted"
        );
        assert!(
            state.reasoning.show_reasoning,
            "/reasoning no longer toggles display"
        );

        state.close_picker();
        state.reasoning.picker = None;
        state.set_input("hello world");
        state.input.set_cursor(0);

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('a'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(state.input_editor().cursor(), 0);

        press_with(
            &mut state,
            &commands,
            KeyCode::Char('e'),
            KeyModifiers::CONTROL,
        );
        assert_eq!(state.input_editor().cursor(), 11, "ctrl-e ends the line");
        assert_eq!(state.reasoning.picker, None);

        press_with(&mut state, &commands, KeyCode::Char('e'), KeyModifiers::ALT);

        assert_eq!(state.reasoning.picker, Some(state.reasoning_index()));
    }

    #[test]
    fn levels_that_land_under_an_open_picker_keep_the_highlighted_level() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        press_with(&mut state, &commands, KeyCode::Char('e'), KeyModifiers::ALT);
        press(&mut state, &commands, KeyCode::Down);

        let highlighted = state
            .reasoning
            .picker
            .and_then(|index| state.reasoning_at(index))
            .expect("a highlighted level");

        assert_ne!(highlighted, state.reasoning.effort, "Down moved the cursor");

        // The model's own list arrives before Enter, with the highlighted
        // level at a different index.
        let levels = crate::bridge::ReasoningSnapshot::Loaded {
            levels: vec![
                ReasoningEffort::Default,
                ReasoningEffort::Low,
                ReasoningEffort::High,
                highlighted,
            ],
        };

        state.apply_reasoning(crate::bridge::Versioned::new(0, levels));
        press(&mut state, &commands, KeyCode::Enter);

        let mut applied = None;

        while let Ok(command) = received.try_recv() {
            if let TuiCommand::SetReasoningEffort(effort) = command {
                applied = Some(effort);
            }
        }

        assert_eq!(applied, Some(highlighted));
    }

    #[test]
    fn a_model_switch_clamps_an_effort_it_no_longer_offers() {
        let mut state = state();

        state.reasoning.effort = ReasoningEffort::Max;

        let levels = crate::bridge::ReasoningSnapshot::Loaded {
            levels: vec![
                ReasoningEffort::Default,
                ReasoningEffort::Off,
                ReasoningEffort::Low,
                ReasoningEffort::High,
            ],
        };

        state.apply_reasoning(crate::bridge::Versioned::new(0, levels));
        assert_eq!(state.reasoning.effort, ReasoningEffort::High);
        assert_eq!(state.reasoning_options(), &state.reasoning.levels);
    }
}
