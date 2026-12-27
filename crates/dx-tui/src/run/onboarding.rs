//! Keyboard handling for guided first-run setup.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use dx_session::onboarding::OnboardingStatus;

use crate::bridge::{TuiCommand, TuiCommandSender};
use crate::state::{AppState, LoginOrigin, OnboardingStep};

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
            let selected = state
                .onboarding
                .as_ref()
                .and_then(|onboarding| onboarding.selected_provider());

            match selected {
                Some(provider) => {
                    super::commands::launch_login(state, commands, provider, LoginOrigin::Direct)
                }
                None => skip_onboarding(state, commands),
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

            if commands.send(TuiCommand::SelectModel(model)).is_ok() {
                state.close_onboarding();
                let _ = commands.send(TuiCommand::RecordOnboarding {
                    status: OnboardingStatus::Completed,
                });
                state.set_status("default model selected".to_owned());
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
    state.set_status("onboarding skipped; run /onboarding to reopen".to_owned());
}

#[cfg(test)]
mod tests {
    use dx_core::route;
    use dx_session::onboarding::OnboardingStatus;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::handle_onboarding_key;
    use crate::bridge::{AuthKind, AuthSnapshot, CatalogSnapshot, ModelRow, TuiCommand};
    use crate::run::commands::run_command;
    use crate::run::test_support::{press, state, type_text};
    use crate::state::{
        ONBOARDING_PROVIDERS as PROVIDERS, ONBOARDING_SKIP_LABEL as SKIP_LABEL, Onboarding,
        OnboardingStep,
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

            match route_id {
                route::CHATGPT => {
                    let generation = match received.try_recv() {
                        Ok(TuiCommand::ChatGptLogin { generation }) => generation,
                        other => panic!("{label}: expected ChatGPT login, got {other:?}"),
                    };
                    let modal = state.login.modal.as_ref().expect("ChatGPT form");
                    assert_eq!(modal.attempt_generation, generation);
                    assert!(modal.api_key_provider.is_none());
                    state.complete_login();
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
                        Ok(TuiCommand::SaveApiKey { provider, key }) => {
                            assert_eq!(provider, route_id);
                            assert_eq!(key.expose(), "sk-test-secret");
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
                        Ok(TuiCommand::SaveLitellm { url, key }) => {
                            assert_eq!(url.as_deref(), Some("http://gateway.example:4000/v1"));
                            assert_eq!(key.expose(), "litellm-secret");
                        }
                        other => panic!("LiteLLM: expected SaveLitellm, got {other:?}"),
                    }
                }
                other => panic!("unexpected provider {other}"),
            }

            assert_eq!(
                state.onboarding.as_ref().map(|onboarding| onboarding.step),
                Some(OnboardingStep::Provider),
                "{label}: unchanged auth still advances onboarding"
            );
            state.set_auth(auth_for(route_id));
            state.onboarding_authenticated();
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
            assert!(state.onboarding.is_none(), "{label}: setup did not finish");
            match received.try_recv() {
                Ok(TuiCommand::SelectModel(model)) => {
                    assert_eq!(model.provider.as_deref(), Some(route_id));
                }
                other => panic!("{label}: expected SelectModel, got {other:?}"),
            }
            match received.try_recv() {
                Ok(TuiCommand::RecordOnboarding { status }) => {
                    assert_eq!(status, OnboardingStatus::Completed, "{label}");
                }
                other => panic!("{label}: expected completed onboarding, got {other:?}"),
            }
            assert_eq!(state.catalog.picker, None);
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
        failed.onboarding_authenticated();
        failed.apply_catalog(CatalogSnapshot::Failed {
            message: "offline".to_owned(),
        });
        assert_eq!(
            failed.onboarding.as_ref().map(|onboarding| onboarding.step),
            Some(OnboardingStep::Models)
        );
        let (commands, mut received) = crate::bridge::command_channel();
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
