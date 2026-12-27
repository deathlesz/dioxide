//! Guided first-run setup state.
//!
//! The provider step chooses how to sign in. Once credentials arrive, the model
//! step waits for discovery and then hands off to the ordinary model picker so
//! the chosen default is selected and remembered by the session runtime.

use dx_core::route;

use crate::bridge::AuthSnapshotExt;

use super::AppState;

/// The sign-in providers offered by guided setup, in display order.
pub const PROVIDERS: [(&str, &str, &str); 4] = [
    (
        route::CHATGPT,
        "ChatGPT",
        "Sign in with a ChatGPT subscription",
    ),
    (
        route::OPENROUTER,
        "OpenRouter",
        "Sign in with an OpenRouter API key",
    ),
    (
        route::OPENCODE_GO,
        "OpenCode Go",
        "Sign in with an OpenCode Go API key",
    ),
    (
        route::LITELLM,
        "LiteLLM",
        "Connect a LiteLLM gateway and API key",
    ),
];

/// The final row of the provider step.
pub const SKIP_LABEL: &str = "Skip for now";
pub const SKIP_DESCRIPTION: &str = "Continue without signing in; reopen with /onboarding";

/// Which page of the guided setup is showing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnboardingStep {
    /// Choose a provider to sign in to, or skip.
    Provider,
    /// Credentials arrived; wait for catalog discovery.
    Models,
    /// The ordinary model picker is selecting the default.
    ChoosingModel,
}

/// The guided setup flow while it is open.
#[derive(Debug, Clone)]
pub struct Onboarding {
    pub step: OnboardingStep,
    /// Highlighted row in the provider step.
    pub selected: usize,
}

impl Default for Onboarding {
    fn default() -> Self {
        Self {
            step: OnboardingStep::Provider,
            selected: 0,
        }
    }
}

impl Onboarding {
    /// Total provider-step rows, including the skip row.
    pub const ROWS: usize = PROVIDERS.len() + 1;

    /// The route selected in the provider step, or `None` for skip.
    pub fn selected_provider(&self) -> Option<&'static str> {
        PROVIDERS.get(self.selected).map(|(route, _, _)| *route)
    }

    pub fn move_selection(&mut self, down: bool) {
        self.selected = if down {
            (self.selected + 1).min(Self::ROWS - 1)
        } else {
            self.selected.saturating_sub(1)
        };
    }
}

impl AppState {
    /// Open guided setup at the provider step.
    pub fn begin_onboarding(&mut self) {
        self.dismiss_completions();
        self.close_picker();
        self.onboarding = Some(Onboarding::default());
        self.set_status("set up dx".to_owned());
    }

    /// Advance from provider sign-in to model discovery once credentials exist.
    pub fn onboarding_authenticated(&mut self) {
        let waiting_for_auth = self
            .onboarding
            .as_ref()
            .is_some_and(|onboarding| onboarding.step == OnboardingStep::Provider);

        if !waiting_for_auth || !self.login.auth.any_connected() {
            return;
        }

        if let Some(onboarding) = self.onboarding.as_mut() {
            onboarding.step = OnboardingStep::Models;
        }
        self.set_status("discovering models…".to_owned());
        self.sync_onboarding_models();
    }

    /// Keep the model step in line with catalog discovery.
    pub(crate) fn sync_onboarding_models(&mut self) {
        let Some(onboarding) = self.onboarding.as_ref() else {
            return;
        };

        match onboarding.step {
            OnboardingStep::Models if !self.catalog.pending && !self.catalog.models.is_empty() => {
                if let Some(onboarding) = self.onboarding.as_mut() {
                    onboarding.step = OnboardingStep::ChoosingModel;
                }
                self.catalog.filter.clear();
                self.catalog.picker = Some(0);
                self.set_status("choose a default model".to_owned());
            }
            OnboardingStep::ChoosingModel
                if !self.catalog.pending && self.catalog.models.is_empty() =>
            {
                if let Some(onboarding) = self.onboarding.as_mut() {
                    onboarding.step = OnboardingStep::Models;
                }
                self.close_picker();
                self.set_status("no models discovered; esc skip".to_owned());
            }
            _ => {}
        }
    }

    /// Close guided setup and release the model picker.
    pub(crate) fn close_onboarding(&mut self) {
        self.onboarding = None;
        self.close_picker();
    }
}
