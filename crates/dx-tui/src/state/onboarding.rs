//! Guided first-run setup state.
//!
//! The provider step chooses how to sign in, or continues with an existing
//! credential when the setup is reopened. Once credentials arrive, the model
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

/// The authenticated shortcut row offered when setup is reopened.
pub const CONTINUE_LABEL: &str = "Continue with current sign-in";
pub const CONTINUE_DESCRIPTION: &str = "Use the saved account and discover models";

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
    /// The selected default is being applied and recorded.
    SelectingModel,
}

/// What activating one provider-step row asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnboardingChoice {
    /// Continue to discovery with the already-signed-in account.
    Continue,
    /// Start sign-in for this provider.
    Provider(&'static str),
    /// Dismiss setup for now.
    Skip,
}

/// The guided setup flow while it is open.
#[derive(Debug, Clone)]
pub struct Onboarding {
    pub step: OnboardingStep,
    pub(super) login_generation: Option<u64>,
    /// Highlighted row in the provider step.
    pub selected: usize,
    /// Whether an existing credential enables the continue row.
    pub offer_continue: bool,
}

impl Default for Onboarding {
    fn default() -> Self {
        Self::new(false)
    }
}

impl Onboarding {
    /// Total provider-step rows without the authenticated continue row.
    pub const ROWS: usize = PROVIDERS.len() + 1;

    pub fn new(authenticated: bool) -> Self {
        Self {
            step: OnboardingStep::Provider,
            login_generation: None,
            selected: 0,
            offer_continue: authenticated,
        }
    }

    pub fn row_count(&self) -> usize {
        Self::ROWS + usize::from(self.offer_continue)
    }

    /// Rows shown in the provider step: label and short description.
    pub fn visible_rows(&self) -> Vec<(&'static str, &'static str)> {
        let mut rows = Vec::with_capacity(self.row_count());
        if self.offer_continue {
            rows.push((CONTINUE_LABEL, CONTINUE_DESCRIPTION));
        }
        rows.extend(
            PROVIDERS
                .iter()
                .map(|(_, label, description)| (*label, *description)),
        );
        rows.push((SKIP_LABEL, SKIP_DESCRIPTION));
        rows
    }

    /// The route selected in the provider step, or `None` for continue/skip.
    pub fn selected_provider(&self) -> Option<&'static str> {
        match self.selected_choice() {
            OnboardingChoice::Provider(route) => Some(route),
            OnboardingChoice::Continue | OnboardingChoice::Skip => None,
        }
    }

    pub fn selected_choice(&self) -> OnboardingChoice {
        if self.offer_continue {
            match self.selected {
                0 => OnboardingChoice::Continue,
                index if index <= PROVIDERS.len() => {
                    OnboardingChoice::Provider(PROVIDERS[index - 1].0)
                }
                _ => OnboardingChoice::Skip,
            }
        } else {
            PROVIDERS
                .get(self.selected)
                .map_or(OnboardingChoice::Skip, |(route, _, _)| {
                    OnboardingChoice::Provider(route)
                })
        }
    }

    pub fn move_selection(&mut self, down: bool) {
        self.selected = if down {
            (self.selected + 1).min(self.row_count() - 1)
        } else {
            self.selected.saturating_sub(1)
        };
    }
}

impl AppState {
    /// Open guided setup at the provider step.
    ///
    /// An authenticated reopen keeps the provider choices available and adds a
    /// continue row, so discovering models never forces signing in again.
    pub fn begin_onboarding(&mut self) {
        let authenticated = self.login.auth.any_connected();
        self.dismiss_completions();
        self.close_picker();
        self.onboarding = Some(Onboarding::new(authenticated));
        self.set_status("set up dx".to_owned());
    }

    /// The save can precede its auth watch update, or leave it unchanged.
    pub(crate) fn onboarding_authenticated(&mut self, generation: u64) {
        if self.onboarding.as_ref().is_some_and(|setup| {
            setup.step == OnboardingStep::Provider && setup.login_generation == Some(generation)
        }) {
            self.enter_onboarding_models();
        }
    }

    /// Continue from an authenticated reopen directly to model discovery.
    pub fn onboarding_continue(&mut self) {
        let waiting_for_choice = self
            .onboarding
            .as_ref()
            .is_some_and(|onboarding| onboarding.step == OnboardingStep::Provider);

        if !waiting_for_choice || !self.login.auth.any_connected() {
            return;
        }

        self.enter_onboarding_models();
    }

    fn enter_onboarding_models(&mut self) {
        if let Some(onboarding) = self.onboarding.as_mut() {
            onboarding.step = OnboardingStep::Models;
        }
        self.set_status("discovering models…".to_owned());
        self.sync_onboarding_models();
    }

    /// Apply the outcome of selecting the onboarding default model.
    ///
    /// A failed selection keeps setup open with the picker restored so it is
    /// never recorded as completed without a selected default.
    pub(crate) fn apply_onboarding_model_result(
        &mut self,
        selected: bool,
        message: Option<String>,
    ) {
        let selecting = self
            .onboarding
            .as_ref()
            .is_some_and(|onboarding| onboarding.step == OnboardingStep::SelectingModel);

        if !selecting {
            return;
        }

        if selected {
            self.close_onboarding();
            self.push_info("Onboarding complete — default model selected.");
            if let Some(message) = message {
                self.refuse(format!(
                    "default model selected, but onboarding state was not saved: {message}"
                ));
            } else {
                self.set_status("default model selected".to_owned());
            }
        } else {
            if let Some(onboarding) = self.onboarding.as_mut() {
                onboarding.step = OnboardingStep::ChoosingModel;
            }
            self.catalog.picker = Some(0);
            let message = message.unwrap_or_else(|| "the model could not be selected".to_owned());
            self.refuse(format!("could not select default model: {message}"));
        }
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
