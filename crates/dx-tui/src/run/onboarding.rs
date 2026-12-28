//! Keyboard handling for guided first-run setup.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use dx_session::onboarding::OnboardingStatus;

use crate::bridge::{TuiCommand, TuiCommandSender};
use crate::state::{AppState, LoginOrigin, OnboardingChoice, OnboardingStep};

use super::modals::{PickerInput, picker_input};

/// Apply one key while guided setup owns the keyboard.
pub(super) fn handle_onboarding_key(
    state: &mut AppState,
    key: KeyEvent,
    commands: &TuiCommandSender,
    step: OnboardingStep,
) {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);

    // Leave through the ordinary quit keys even with onboarding in front, so a
    // first run is never trapped in the guide.
    if control && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d')) {
        state.should_quit = true;

        return;
    }

    match step {
        OnboardingStep::Provider => handle_provider_key(state, key, commands),
        OnboardingStep::Models => handle_models_key(state, key, commands),
        OnboardingStep::ChoosingModel => handle_model_key(state, key, commands),
        OnboardingStep::SelectingModel => {}
    }
}

fn handle_provider_key(state: &mut AppState, key: KeyEvent, commands: &TuiCommandSender) {
    match key.code {
        KeyCode::Up => {
            if let Some(onboarding) = state.onboarding.as_mut() {
                onboarding.move_selection(false);
            }
        }
        KeyCode::Down => {
            if let Some(onboarding) = state.onboarding.as_mut() {
                onboarding.move_selection(true);
            }
        }
        KeyCode::Enter => {
            let choice = state
                .onboarding
                .as_ref()
                .map(|onboarding| onboarding.selected_choice());

            match choice {
                Some(OnboardingChoice::Continue) => state.onboarding_continue(),
                Some(OnboardingChoice::Provider(provider)) => {
                    super::commands::launch_login(state, commands, provider, LoginOrigin::Direct)
                }
                Some(OnboardingChoice::Skip) | None => skip_onboarding(state, commands),
            }
        }
        KeyCode::Esc => skip_onboarding(state, commands),
        _ => {}
    }
}

fn handle_models_key(state: &mut AppState, key: KeyEvent, commands: &TuiCommandSender) {
    let can_skip = !state.catalog.pending && state.catalog.models.is_empty();

    match key.code {
        KeyCode::Esc => skip_onboarding(state, commands),
        KeyCode::Char('r' | 'R') if can_skip => {
            let _ = commands.send(TuiCommand::RetryCatalog);
        }
        KeyCode::Enter if can_skip => skip_onboarding(state, commands),
        _ => {}
    }
}

fn handle_model_key(state: &mut AppState, key: KeyEvent, commands: &TuiCommandSender) {
    match picker_input(key, Some(&mut state.catalog.filter)) {
        PickerInput::Close => skip_onboarding(state, commands),
        PickerInput::Move(down) => {
            state.catalog.picker = Some(crate::state::picker_position(
                state.catalog.picker.unwrap_or_default(),
                state.picker_rows().len(),
                down,
            ));
        }
        PickerInput::Edited => state.catalog.picker = Some(0),
        PickerInput::Confirm => {
            let Some(model) = state.selected_model() else {
                return;
            };

            if commands
                .send(TuiCommand::FinishOnboardingModel(model))
                .is_ok()
            {
                if let Some(onboarding) = state.onboarding.as_mut() {
                    onboarding.step = OnboardingStep::SelectingModel;
                }
                state.close_picker();
                state.set_status("saving default model…".to_owned());
            }
        }
        PickerInput::Ignore => {}
    }
}

/// Dismiss guided setup for this installation and let the user reopen it later.
fn skip_onboarding(state: &mut AppState, commands: &TuiCommandSender) {
    state.close_onboarding();
    let _ = commands.send(TuiCommand::RecordOnboarding {
        status: OnboardingStatus::Skipped,
    });
    state.push_info("Onboarding skipped — /onboarding reopens.");
    state.set_status("onboarding skipped; run /onboarding to reopen".to_owned());
}

#[cfg(test)]
mod tests {
    use dx_core::route;
    use dx_session::onboarding::OnboardingStatus;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::handle_onboarding_key;
    use crate::bridge::{AuthKind, AuthSnapshot, CatalogSnapshot, ModelRow, TuiCommand, UiControl};
    use crate::run::commands::run_command;
    use crate::run::test_support::{press, state, type_text};
    use crate::state::{
        ONBOARDING_PROVIDERS as PROVIDERS, ONBOARDING_SKIP_LABEL as SKIP_LABEL, Onboarding,
        OnboardingChoice, OnboardingStep,
    };

    fn auth_for(provider: &str) -> AuthSnapshot {
        let mut auth = AuthSnapshot::default();
        match provider {
            route::CHATGPT => auth.chatgpt = AuthKind::Stored,
            route::OPENROUTER => auth.openrouter = AuthKind::Stored,
            route::OPENCODE_GO => auth.opencode_go = AuthKind::Stored,
            route::LITELLM => auth.litellm = AuthKind::Stored,
            other => panic!("unexpected provider {other}"),
        }
        auth
    }

    fn select_provider(
        state: &mut crate::state::AppState,
        commands: &crate::bridge::TuiCommandSender,
        route_id: &str,
    ) {
        state.begin_onboarding();
        let index = PROVIDERS
            .iter()
            .position(|(id, _, _)| *id == route_id)
            .expect("known provider");
        for _ in 0..index {
            press(state, commands, KeyCode::Down);
        }
        press(state, commands, KeyCode::Enter);
    }

    #[test]
    fn onboarding_provider_rows_cover_all_routes_and_skip() {
        let labels: Vec<_> = PROVIDERS.iter().map(|(_, label, _)| *label).collect();

        assert_eq!(
            labels,
            vec!["ChatGPT", "OpenRouter", "OpenCode Go", "LiteLLM"]
        );
        assert_eq!(SKIP_LABEL, "Skip for now");
        assert_eq!(Onboarding::ROWS, PROVIDERS.len() + 1);
        let mut onboarding = Onboarding::default();
        onboarding.move_selection(false);
        assert_eq!(onboarding.selected, 0);
        for _ in 0..10 {
            onboarding.move_selection(true);
        }
        assert_eq!(onboarding.selected, Onboarding::ROWS - 1);
        assert_eq!(onboarding.selected_provider(), None);
    }

    #[test]
    fn each_provider_choice_starts_its_sign_in_and_models_stay_until_discovered() {
        for (route_id, label, _) in PROVIDERS {
            let mut state = state();
            state.header.model.clear();
            let (commands, mut received) = crate::bridge::command_channel();

            select_provider(&mut state, &commands, route_id);
            assert!(
                state.onboarding.is_some(),
                "{label}: onboarding closed before sign-in finished"
            );

            let generation = match route_id {
                route::CHATGPT => {
                    let generation = match received.try_recv() {
                        Ok(TuiCommand::ChatGptLogin { generation }) => generation,
                        other => panic!("{label}: expected ChatGPT login, got {other:?}"),
                    };
                    let modal = state.login.modal.as_ref().expect("ChatGPT form");
                    assert_eq!(modal.attempt_generation, generation);
                    assert!(modal.api_key_provider.is_none());
                    generation
                }
                route::OPENROUTER | route::OPENCODE_GO => {
                    assert!(
                        received.try_recv().is_err(),
                        "{label}: sign-in started before the key was entered"
                    );
                    let modal = state.login.modal.as_ref().expect("API-key form");
                    assert_eq!(modal.api_key_provider, Some(route_id));
                    type_text(&mut state, &commands, "sk-test-secret");
                    assert!(
                        !format!("{:?}", state.login.modal).contains("sk-test-secret"),
                        "{label}: the draft key leaked in Debug"
                    );
                    press(&mut state, &commands, KeyCode::Enter);
                    match received.try_recv() {
                        Ok(TuiCommand::SaveApiKey {
                            provider,
                            key,
                            generation,
                        }) => {
                            assert_eq!(provider, route_id);
                            assert_eq!(key.expose(), "sk-test-secret");
                            generation
                        }
                        other => panic!("{label}: expected SaveApiKey, got {other:?}"),
                    }
                }
                route::LITELLM => {
                    assert!(
                        received.try_recv().is_err(),
                        "LiteLLM: sign-in started before URL/key entry"
                    );
                    assert_eq!(
                        state
                            .login
                            .modal
                            .as_ref()
                            .and_then(|modal| modal.litellm_stage),
                        Some(crate::state::LitellmLoginStage::Url)
                    );
                    type_text(&mut state, &commands, "gateway.example:4000");
                    press(&mut state, &commands, KeyCode::Enter);
                    assert_eq!(
                        state
                            .login
                            .modal
                            .as_ref()
                            .and_then(|modal| modal.litellm_stage),
                        Some(crate::state::LitellmLoginStage::Key)
                    );
                    type_text(&mut state, &commands, "litellm-secret");
                    press(&mut state, &commands, KeyCode::Enter);
                    match received.try_recv() {
                        Ok(TuiCommand::SaveLitellm {
                            url,
                            key,
                            generation,
                        }) => {
                            assert_eq!(url.as_deref(), Some("http://gateway.example:4000/v1"));
                            assert_eq!(key.expose(), "litellm-secret");
                            generation
                        }
                        other => panic!("LiteLLM: expected SaveLitellm, got {other:?}"),
                    }
                }
                other => panic!("unexpected provider {other}"),
            };

            assert_eq!(
                state.onboarding.as_ref().map(|onboarding| onboarding.step),
                Some(OnboardingStep::Provider),
                "{label}: unchanged auth still advances onboarding"
            );
            if route_id == route::CHATGPT {
                state.apply_chatgpt_login(crate::bridge::ChatGptLoginSnapshot {
                    attempt: crate::bridge::ChatGptLoginAttempt {
                        epoch: state.session_epoch(),
                        generation,
                    },
                    update: crate::bridge::ChatGptLoginUpdate::Result { saved: true },
                });
            } else {
                state.apply_event(UiControl::CredentialSaved { generation });
            }
            state.set_auth(auth_for(route_id));
            assert_eq!(
                state.onboarding.as_ref().map(|onboarding| onboarding.step),
                Some(OnboardingStep::Models),
                "{label}: credentials did not advance to model discovery"
            );

            state.apply_catalog(CatalogSnapshot::Pending);
            assert_eq!(
                state.onboarding.as_ref().map(|onboarding| onboarding.step),
                Some(OnboardingStep::Models),
                "{label}: pending discovery opened the picker"
            );

            state.apply_catalog(CatalogSnapshot::Loaded {
                models: vec![ModelRow {
                    id: "vendor/test-model".to_owned(),
                    name: Some("Test Model".to_owned()),
                    provider: Some(route_id.to_owned()),
                }],
            });
            assert_eq!(
                state.onboarding.as_ref().map(|onboarding| onboarding.step),
                Some(OnboardingStep::ChoosingModel),
                "{label}: discovered models did not open the picker"
            );
            assert_eq!(state.catalog.picker, Some(0));

            press(&mut state, &commands, KeyCode::Enter);
            match received.try_recv() {
                Ok(TuiCommand::FinishOnboardingModel(model)) => {
                    assert_eq!(model.provider.as_deref(), Some(route_id));
                }
                other => panic!("{label}: expected FinishOnboardingModel, got {other:?}"),
            }
            assert_eq!(
                state.onboarding.as_ref().map(|onboarding| onboarding.step),
                Some(OnboardingStep::SelectingModel),
                "{label}: setup closed before the runtime accepted the default"
            );
            assert_eq!(state.catalog.picker, None);
            state.apply_event(UiControl::OnboardingModelSelected {
                selected: true,
                message: None,
            });
            assert!(state.onboarding.is_none(), "{label}: setup did not finish");
            assert!(state.status.contains("default model selected"));
            assert!(
                state.transcript.entries.iter().any(|entry| matches!(
                    entry,
                    crate::state::Entry::Info(text)
                        if text == "Onboarding complete — default model selected."
                )),
                "{label}: onboarding close left no transcript message"
            );
            assert!(
                received.try_recv().is_err(),
                "{label}: completion was sent separately instead of after selection"
            );
        }
    }

    #[test]
    fn failed_default_selection_keeps_setup_open_and_uncompleted() {
        let mut state = state();
        state.header.model.clear();
        let (commands, mut received) = crate::bridge::command_channel();

        state.begin_onboarding();
        state.set_auth(auth_for(route::OPENROUTER));
        state.onboarding_continue();
        state.apply_catalog(CatalogSnapshot::Loaded {
            models: vec![ModelRow {
                id: "vendor/test-model".to_owned(),
                name: Some("Test Model".to_owned()),
                provider: Some(route::OPENROUTER.to_owned()),
            }],
        });
        assert_eq!(state.catalog.picker, Some(0));

        press(&mut state, &commands, KeyCode::Enter);
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::FinishOnboardingModel(_))
        ));
        assert_eq!(
            state.onboarding.as_ref().map(|onboarding| onboarding.step),
            Some(OnboardingStep::SelectingModel)
        );

        state.apply_event(UiControl::OnboardingModelSelected {
            selected: false,
            message: Some("cannot select model: invalid pin".to_owned()),
        });

        assert_eq!(
            state.onboarding.as_ref().map(|onboarding| onboarding.step),
            Some(OnboardingStep::ChoosingModel),
            "a failed selection closed setup"
        );
        assert_eq!(
            state.catalog.picker,
            Some(0),
            "the picker was not restored after a failed selection"
        );
        assert!(
            state.status.contains("could not select default model"),
            "{}",
            state.status
        );
        assert!(
            received.try_recv().is_err(),
            "a failed selection recorded onboarding completion"
        );

        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.onboarding.is_none());
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::RecordOnboarding {
                status: OnboardingStatus::Skipped
            })
        ));
    }

    #[test]
    fn authenticated_reopen_continues_to_discovery_and_keeps_provider_choices() {
        let mut state = state();
        state.header.model.clear();
        state.set_auth(auth_for(route::OPENROUTER));
        state.apply_catalog(CatalogSnapshot::Loaded {
            models: vec![ModelRow {
                id: "vendor/test-model".to_owned(),
                name: Some("Test Model".to_owned()),
                provider: Some(route::OPENROUTER.to_owned()),
            }],
        });
        let (commands, mut received) = crate::bridge::command_channel();

        run_command(&mut state, &commands, "/onboarding");
        let onboarding = state.onboarding.as_ref().expect("reopened onboarding");
        assert!(onboarding.offer_continue);
        assert_eq!(
            onboarding.visible_rows()[0].0,
            "Continue with current sign-in"
        );
        assert_eq!(onboarding.selected_choice(), OnboardingChoice::Continue);

        press(&mut state, &commands, KeyCode::Enter);
        assert_eq!(
            state.onboarding.as_ref().map(|onboarding| onboarding.step),
            Some(OnboardingStep::ChoosingModel),
            "authenticated continue did not reach model discovery"
        );
        assert_eq!(state.catalog.picker, Some(0));
        assert!(state.login.modal.is_none());
        assert!(
            received.try_recv().is_err(),
            "continuing with the saved account requested sign-in again"
        );

        let mut choice = crate::run::test_support::state();
        choice.set_auth(auth_for(route::OPENROUTER));
        let (commands, mut received) = crate::bridge::command_channel();
        run_command(&mut choice, &commands, "/onboarding");
        press(&mut choice, &commands, KeyCode::Down);
        press(&mut choice, &commands, KeyCode::Down);
        assert_eq!(
            choice.onboarding.as_ref().map(|o| o.selected_choice()),
            Some(OnboardingChoice::Provider(route::OPENROUTER))
        );
        press(&mut choice, &commands, KeyCode::Enter);
        assert_eq!(
            choice
                .login
                .modal
                .as_ref()
                .and_then(|modal| modal.api_key_provider),
            Some(route::OPENROUTER),
            "provider sign-in was no longer reachable after an authenticated reopen"
        );
        assert!(received.try_recv().is_err());

        type_text(&mut choice, &commands, "replacement");
        press(&mut choice, &commands, KeyCode::Enter);
        let TuiCommand::SaveApiKey { generation, .. } = received.try_recv().unwrap() else {
            panic!("expected replacement key save");
        };
        assert!(!choice.set_auth(auth_for(route::OPENROUTER)));
        choice.apply_event(UiControl::CredentialSaved {
            generation: generation + 1,
        });
        assert_eq!(
            choice.onboarding.as_ref().unwrap().step,
            OnboardingStep::Provider
        );
        choice.apply_event(UiControl::CredentialSaved { generation });
        assert_eq!(
            choice.onboarding.as_ref().unwrap().step,
            OnboardingStep::Models
        );
        assert!(choice.login.modal.is_none());
    }

    fn draw_screen(state: &mut crate::state::AppState, width: u16, height: u16) -> String {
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

    fn prose(text: &str) -> String {
        text.lines()
            .map(|line| line.trim().trim_start_matches('┃').trim())
            .collect::<Vec<_>>()
            .join(" ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn unchanged_auth_snapshot_does_not_advance_onboarding() {
        let mut state = state();
        state.set_auth(auth_for(route::OPENROUTER));
        state.begin_onboarding();
        assert_eq!(
            state.onboarding.as_ref().map(|onboarding| onboarding.step),
            Some(OnboardingStep::Provider)
        );
        assert!(
            state.onboarding.as_ref().is_some_and(|o| o.offer_continue),
            "an authenticated reopen should keep the provider step"
        );

        assert!(!state.set_auth(auth_for(route::OPENROUTER)));
        assert_eq!(
            state.onboarding.as_ref().map(|onboarding| onboarding.step),
            Some(OnboardingStep::Provider),
            "a republished auth snapshot closed the provider step"
        );

        let mut connected = auth_for(route::OPENROUTER);
        connected.chatgpt = crate::bridge::AuthKind::Stored;
        assert!(state.set_auth(connected));
        assert_eq!(
            state.onboarding.as_ref().map(|onboarding| onboarding.step),
            Some(OnboardingStep::Provider),
            "an unrelated credential advanced onboarding"
        );
    }

    #[test]
    fn onboarding_renders_compact_labels_and_hints_at_50x18_and_80x24() {
        for (width, height) in [(50, 18), (80, 24)] {
            let mut state = state();
            state.begin_onboarding();
            let (commands, _received) = crate::bridge::command_channel();
            let screen = draw_screen(&mut state, width, height);

            for needle in [
                "Set up dx",
                "ChatGPT",
                "OpenRouter",
                "OpenCode Go",
                "LiteLLM",
                "Skip for now",
                "Enter select",
                "Esc skip",
                "Reopen later: /onboarding",
            ] {
                assert!(
                    screen.contains(needle),
                    "{width}x{height} onboarding lost {needle}:\n{screen}"
                );
            }

            for _ in 0..PROVIDERS.len() {
                press(&mut state, &commands, KeyCode::Down);
            }
            let screen = draw_screen(&mut state, width, height);
            assert!(
                prose(&screen).contains("Continue without signing in; reopen with /onboarding"),
                "{width}x{height} skip description was clipped:\n{screen}"
            );

            press(&mut state, &commands, KeyCode::Esc);
            let screen = draw_screen(&mut state, width, height);
            assert!(
                prose(&screen).contains("Onboarding skipped — /onboarding reopens."),
                "{width}x{height} post-skip reopening hint was hidden:\n{screen}"
            );
        }
    }

    #[test]
    fn onboarding_renders_authenticated_continue_and_discovery_hints_at_both_sizes() {
        for (width, height) in [(50, 18), (80, 24)] {
            let mut state = state();
            state.set_auth(auth_for(route::OPENROUTER));
            state.begin_onboarding();
            let screen = draw_screen(&mut state, width, height);
            for needle in [
                "Continue with current sign-in",
                "ChatGPT",
                "OpenRouter",
                "OpenCode Go",
                "LiteLLM",
                "Skip for now",
                "Enter select",
                "Esc skip",
                "Reopen later: /onboarding",
            ] {
                assert!(
                    screen.contains(needle),
                    "{width}x{height} authenticated setup lost {needle}:\n{screen}"
                );
            }
            assert!(
                prose(&screen).contains("Use the saved account and discover models"),
                "{width}x{height} continue description was clipped:\n{screen}"
            );

            let mut failed = crate::run::test_support::state();
            failed.begin_onboarding();
            failed.set_auth(auth_for(route::OPENROUTER));
            failed.onboarding_continue();
            failed.apply_catalog(CatalogSnapshot::Failed {
                message: "provider offline while reading a long model catalog ".repeat(12),
            });
            let screen = draw_screen(&mut failed, width, height);
            let description = prose(&screen);
            assert!(
                description.contains("Model discovery failed"),
                "{width}x{height} discovery failure missing:\n{screen}"
            );
            assert!(
                description.contains("R retry · Enter or Esc skip"),
                "{width}x{height} discovery hint was clipped:\n{screen}"
            );
            assert!(
                description.contains('…'),
                "{width}x{height} long warning was not capped:\n{screen}"
            );
        }
    }

    #[test]
    fn skipping_records_skip_and_reopening_closes_other_pickers() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();

        state.begin_onboarding();
        assert_eq!(state.onboarding.as_ref().map(|o| o.selected), Some(0));
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.onboarding.is_none());
        assert_eq!(state.catalog.picker, None);
        match received.try_recv() {
            Ok(TuiCommand::RecordOnboarding { status }) => {
                assert_eq!(status, OnboardingStatus::Skipped);
            }
            other => panic!("expected skipped onboarding, got {other:?}"),
        }
        assert!(state.status.contains("/onboarding"), "{}", state.status);

        state.catalog.picker = Some(0);
        run_command(&mut state, &commands, "/onboarding");
        assert_eq!(
            state.onboarding.as_ref().map(|onboarding| onboarding.step),
            Some(OnboardingStep::Provider)
        );
        assert_eq!(state.catalog.picker, None);
    }

    #[test]
    fn selecting_the_skip_row_and_escaping_models_both_skip() {
        let mut skipped = state();
        let (commands, mut received) = crate::bridge::command_channel();
        skipped.begin_onboarding();
        for _ in 0..PROVIDERS.len() {
            press(&mut skipped, &commands, KeyCode::Down);
        }
        press(&mut skipped, &commands, KeyCode::Enter);
        assert!(skipped.onboarding.is_none());
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::RecordOnboarding {
                status: OnboardingStatus::Skipped
            })
        ));

        let mut failed = state();
        failed.begin_onboarding();
        failed.set_auth(auth_for(route::OPENROUTER));
        failed.onboarding_continue();
        failed.apply_catalog(CatalogSnapshot::Failed {
            message: "offline".to_owned(),
        });
        assert_eq!(
            failed.onboarding.as_ref().map(|onboarding| onboarding.step),
            Some(OnboardingStep::Models)
        );
        let (commands, mut received) = crate::bridge::command_channel();
        for attempt in 0..2 {
            handle_onboarding_key(
                &mut failed,
                KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
                &commands,
                OnboardingStep::Models,
            );
            if attempt == 0 {
                failed.apply_catalog(CatalogSnapshot::Pending);
            }
        }
        assert!(matches!(received.try_recv(), Ok(TuiCommand::RetryCatalog)));
        assert!(received.try_recv().is_err());
        handle_onboarding_key(
            &mut failed,
            KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE),
            &commands,
            OnboardingStep::Models,
        );
        assert!(failed.onboarding.is_none());
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::RecordOnboarding {
                status: OnboardingStatus::Skipped
            })
        ));
    }

    #[test]
    fn quitting_works_from_the_provider_step() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();
        state.begin_onboarding();
        handle_onboarding_key(
            &mut state,
            KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL),
            &commands,
            OnboardingStep::Provider,
        );
        assert!(state.should_quit);
    }
}
