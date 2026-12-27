use std::fmt;

use crate::bridge::{
    AuthSnapshot, AuthSnapshotExt, ChatGptLoginAttempt, ChatGptLoginSnapshot, ChatGptLoginUpdate,
};

use super::AppState;

/// The LiteLLM sign-in step: first the gateway URL, then the masked API key.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LitellmLoginStage {
    /// Asking for the gateway URL; a blank answer keeps the current URL.
    #[default]
    Url,
    /// Asking for the masked API key.
    Key,
}

/// How the active sign-in form was opened.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum LoginOrigin {
    /// `/login <provider>` opened the form directly.
    #[default]
    Direct,
    /// The provider picker opened the form; Esc returns to that list.
    Picker,
}

/// Private credential input for API-key or browser sign-in.
#[derive(Clone, PartialEq, Eq)]
pub struct LoginModal {
    pub origin: LoginOrigin,
    /// Monotonic identity of a ChatGPT attempt; `0` for synchronous forms.
    pub attempt_generation: u64,
    pub buffer: dx_core::Secret,
    pub authorization_url: Option<dx_core::Secret>,
    pub api_key_provider: Option<&'static str>,
    /// The LiteLLM prompt step; `Some` only for a LiteLLM sign-in.
    pub litellm_stage: Option<LitellmLoginStage>,
    /// The URL typed at the LiteLLM URL prompt, visible while editing.
    pub litellm_url_input: String,
    /// The normalized gateway URL accepted at the URL prompt, if one was typed.
    pub litellm_url: Option<String>,
    /// Why the typed gateway URL was rejected; shown in the prompt.
    pub litellm_error: Option<String>,
    /// First wrapped authorization URL row shown in the ChatGPT form.
    pub url_scroll: usize,
    /// Whether Ctrl+O asked the interface to open the current link.
    pub browser_requested: bool,
}

impl Default for LoginModal {
    fn default() -> Self {
        Self {
            origin: LoginOrigin::Direct,
            attempt_generation: 0,
            buffer: dx_core::Secret::default(),
            authorization_url: None,
            api_key_provider: None,
            litellm_stage: None,
            litellm_url_input: String::new(),
            litellm_url: None,
            litellm_error: None,
            url_scroll: 0,
            browser_requested: false,
        }
    }
}

impl fmt::Debug for LoginModal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never print a sign-in URL, callback, gateway or key, even when a
        // caller formats the whole struct for a log or a panic message.
        f.debug_struct("LoginModal")
            .field("origin", &self.origin)
            .field("attempt_generation", &self.attempt_generation)
            .field("buffer", &self.buffer)
            .field(
                "authorization_url",
                &self.authorization_url.as_ref().map(|_| "***"),
            )
            .field("api_key_provider", &self.api_key_provider)
            .field("litellm_stage", &self.litellm_stage)
            .field(
                "litellm_url_input",
                &(!self.litellm_url_input.is_empty()).then_some("***"),
            )
            .field("litellm_url", &self.litellm_url.as_ref().map(|_| "***"))
            .field("litellm_error", &self.litellm_error.as_ref().map(|_| "***"))
            .field("url_scroll", &self.url_scroll)
            .field("browser_requested", &self.browser_requested)
            .finish()
    }
}

impl LoginModal {
    pub fn masked(&self) -> String {
        // An oversized paste must not fill the panel or hide its controls.
        "•".repeat(self.buffer.expose().len().min(24))
    }

    /// Drop every secret or typed credential value still held for this form.
    pub fn discard_secrets(&mut self) {
        self.buffer = dx_core::Secret::default();
        self.authorization_url = None;
        self.litellm_url_input.clear();
        self.litellm_url = None;
        self.litellm_error = None;
        self.url_scroll = 0;
        self.browser_requested = false;
    }
}

#[derive(Debug, Default, Clone)]
pub(crate) struct ProviderPicker {
    pub search: crate::edit::Editor,
    pub selected: usize,
}

impl ProviderPicker {
    pub fn rows(&self) -> Vec<(&'static str, &'static str)> {
        use dx_core::route;
        const PROVIDERS: [(&str, &str, &[&str]); 4] = [
            (route::LITELLM, "LiteLLM", &["LiteLLM", route::LITELLM]),
            (route::OPENROUTER, "OpenRouter", &["OpenRouter"]),
            (
                route::OPENCODE_GO,
                "OpenCode Go",
                &["OpenCode Go", route::OPENCODE_GO, "opencode", "opencode_go"],
            ),
            (route::CHATGPT, "ChatGPT", &["ChatGPT"]),
        ];
        super::overlays::ranked_indices(
            self.search.as_str(),
            &PROVIDERS.map(|(_, _, fields)| fields),
        )
        .into_iter()
        .map(|i| (PROVIDERS[i].0, PROVIDERS[i].1))
        .collect()
    }
}

/// The active credential and the `/login` modal while it is open.
#[derive(Debug, Default, Clone)]
pub struct Login {
    /// The active credential snapshot, used to point an unconfigured session
    /// at `/login`.
    pub auth: AuthSnapshot,
    /// The `/login` modal, while it is open.
    pub modal: Option<LoginModal>,
    pub(crate) picker: Option<ProviderPicker>,
    /// Selection and filter of the picker that opened the active form.
    saved_picker: Option<ProviderPicker>,
    next_attempt_generation: u64,
    auto_opened: Option<ChatGptLoginAttempt>,
}

/// What applying one tagged login publication changed.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoginApply {
    pub changed: bool,
    /// The first ready URL of the current attempt, for the adapter to open.
    pub open_browser: Option<dx_core::Secret>,
}

impl AppState {
    pub fn set_auth(&mut self, auth: AuthSnapshot) -> bool {
        let changed = self.login.auth != auth;
        self.login.auth = auth;

        changed
    }

    /// Apply a runtime auth publication and advance onboarding only when the
    /// credential snapshot actually changed.
    ///
    /// Catalog settlement republishes the same snapshot; treating that as new
    /// credentials would advance a reopened onboarding over the provider step
    /// without the user choosing anything.
    pub fn apply_auth_snapshot(&mut self, auth: AuthSnapshot) -> bool {
        let changed = self.set_auth(auth);

        if changed {
            self.onboarding_authenticated();
        }

        changed
    }

    /// Open the provider picker, as bare `/login` does.
    pub fn open_login_picker(&mut self) {
        self.login.picker = Some(ProviderPicker::default());
    }

    /// Open a provider form from either `/login <provider>` or the picker.
    ///
    /// Returns the ChatGPT attempt generation to send to the runtime, when one
    /// was assigned. Picker selection and filter are kept separately from the
    /// form and never include credential bytes.
    pub fn begin_login(&mut self, provider: &'static str, origin: LoginOrigin) -> Option<u64> {
        let saved = match origin {
            LoginOrigin::Picker => self.login.picker.take(),
            LoginOrigin::Direct => {
                self.login.picker = None;
                None
            }
        };
        self.login.saved_picker = saved;
        self.login.auto_opened = None;
        let mut modal = LoginModal {
            origin,
            ..Default::default()
        };
        let generation = if provider == dx_core::route::CHATGPT {
            self.login.next_attempt_generation =
                self.login.next_attempt_generation.wrapping_add(1).max(1);
            modal.attempt_generation = self.login.next_attempt_generation;
            Some(modal.attempt_generation)
        } else {
            None
        };
        if provider == dx_core::route::LITELLM {
            modal.api_key_provider = Some(provider);
            modal.litellm_stage = Some(LitellmLoginStage::Url);
        } else {
            modal.api_key_provider = (provider != dx_core::route::CHATGPT).then_some(provider);
        }
        self.login.modal = Some(modal);

        generation
    }

    /// Cancel the open form: discard secrets, restore its origin, and return
    /// the ChatGPT attempt generation to cancel at the runtime.
    pub fn cancel_login(&mut self) -> Option<u64> {
        let mut modal = self.login.modal.take()?;
        let generation = (modal.api_key_provider.is_none()
            && modal.litellm_stage.is_none()
            && modal.attempt_generation != 0)
            .then_some(modal.attempt_generation);
        modal.discard_secrets();
        match modal.origin {
            LoginOrigin::Picker => {
                if let Some(picker) = self.login.saved_picker.take() {
                    self.login.picker = Some(picker);
                }
            }
            LoginOrigin::Direct => self.login.saved_picker = None,
        }
        self.login.auto_opened = None;

        generation
    }

    /// Close a form because it submitted or completed, without restoring a
    /// picker and while wiping every secret it still held.
    pub fn complete_login(&mut self) {
        if let Some(mut modal) = self.login.modal.take() {
            modal.discard_secrets();
        }
        self.login.saved_picker = None;
        self.login.auto_opened = None;
    }

    /// Take a validated API-key submission without closing the form.
    pub fn take_api_key_login(&mut self) -> Option<(&'static str, dx_core::Secret)> {
        let modal = self.login.modal.as_ref()?;
        if modal.litellm_stage.is_some() || modal.api_key_provider.is_none() {
            return None;
        }
        if modal.buffer.expose().trim().is_empty() {
            return None;
        }
        let provider = modal.api_key_provider?;
        let modal = self.login.modal.as_mut()?;
        let key = std::mem::take(&mut modal.buffer);

        Some((provider, key))
    }

    /// Take a validated LiteLLM key submission without closing the form.
    pub fn take_litellm_login(&mut self) -> Option<(Option<String>, dx_core::Secret)> {
        let modal = self.login.modal.as_ref()?;
        if modal.litellm_stage != Some(LitellmLoginStage::Key) {
            return None;
        }
        if modal.buffer.expose().trim().is_empty() {
            return None;
        }
        let modal = self.login.modal.as_mut()?;
        let key = std::mem::take(&mut modal.buffer);
        let url = modal.litellm_url.clone();

        Some((url, key))
    }

    /// Take a ChatGPT callback submission without closing the waiting form.
    pub fn take_chatgpt_paste(&mut self) -> Option<(u64, dx_core::Secret)> {
        let modal = self.login.modal.as_mut()?;
        if modal.api_key_provider.is_some()
            || modal.litellm_stage.is_some()
            || modal.attempt_generation == 0
            || modal.authorization_url.is_none()
            || modal.buffer.expose().is_empty()
        {
            return None;
        }
        let key = std::mem::take(&mut modal.buffer);

        Some((modal.attempt_generation, key))
    }

    /// Take an explicit Ctrl+O request for the current attempt's link.
    pub fn take_login_browser_request(&mut self) -> Option<(u64, dx_core::Secret)> {
        let modal = self.login.modal.as_mut()?;
        if !std::mem::take(&mut modal.browser_requested) {
            return None;
        }
        if modal.api_key_provider.is_some() || modal.litellm_stage.is_some() {
            return None;
        }
        let url = modal.authorization_url.clone()?;

        Some((modal.attempt_generation, url))
    }

    /// Apply one tagged runtime publication to the open ChatGPT form.
    ///
    /// A publication for another session or a stale attempt never touches the
    /// current form. The first ready URL of the current attempt is returned
    /// once for the adapter to auto-open, never from draw code.
    pub fn apply_chatgpt_login(&mut self, snapshot: ChatGptLoginSnapshot) -> LoginApply {
        let matches = snapshot.attempt.epoch == self.session_epoch
            && self.login.modal.as_ref().is_some_and(|modal| {
                modal.api_key_provider.is_none()
                    && modal.litellm_stage.is_none()
                    && modal.attempt_generation == snapshot.attempt.generation
            });
        if !matches {
            return LoginApply::default();
        }

        match snapshot.update {
            ChatGptLoginUpdate::Started => LoginApply::default(),
            ChatGptLoginUpdate::Link(url) => {
                let first = self.login.auto_opened != Some(snapshot.attempt);
                if first {
                    self.login.auto_opened = Some(snapshot.attempt);
                }
                let changed = self.login.modal.as_ref().is_some_and(|modal| {
                    modal
                        .authorization_url
                        .as_ref()
                        .map(dx_core::Secret::expose)
                        != Some(url.expose())
                });
                if let Some(modal) = self.login.modal.as_mut() {
                    modal.authorization_url = Some(url.clone());
                }
                LoginApply {
                    changed: changed || first,
                    open_browser: first.then_some(url),
                }
            }
            ChatGptLoginUpdate::Cancelled => {
                let _ = self.cancel_login();

                LoginApply {
                    changed: true,
                    open_browser: None,
                }
            }
            ChatGptLoginUpdate::Result => {
                self.complete_login();

                LoginApply {
                    changed: true,
                    open_browser: None,
                }
            }
        }
    }

    /// Session change drops local sign-in state; the next attempt gets a new
    /// generation so no old publication can match it.
    pub(crate) fn reset_login_session(&mut self) {
        if let Some(mut modal) = self.login.modal.take() {
            modal.discard_secrets();
        }
        self.login.picker = None;
        self.login.saved_picker = None;
        self.login.auto_opened = None;
    }

    /// The refusal shown when an action needs a selected model first.
    ///
    /// Without any connected provider it also points at `/login`, since no
    /// `/model` choice could work until a credential exists.
    pub fn no_model_message(&self) -> &'static str {
        if self.login.auth.any_connected() {
            "no model selected — use /model or /model <id>"
        } else {
            "no model selected — use /login to connect a provider, then /model or /model <id>"
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::bridge::AuthSnapshot;

    use super::{LitellmLoginStage, ProviderPicker};

    #[test]
    fn the_provider_picker_lists_litellm_first() {
        let rows = ProviderPicker::default().rows();
        let ids: Vec<_> = rows.iter().map(|(id, _)| *id).collect();
        let labels: Vec<_> = rows.iter().map(|(_, label)| *label).collect();

        assert_eq!(ids, vec!["litellm", "openrouter", "opencode-go", "chatgpt"]);
        assert_eq!(
            labels,
            vec!["LiteLLM", "OpenRouter", "OpenCode Go", "ChatGPT"]
        );
    }

    #[test]
    fn the_picker_filter_finds_litellm() {
        let mut picker = ProviderPicker::default();
        picker.search.set_text("lit");

        let rows = picker.rows();

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "litellm");
        assert_eq!(LitellmLoginStage::default(), LitellmLoginStage::Url);
    }

    #[test]
    fn auth_snapshot_reports_the_effective_litellm_endpoint() {
        use crate::bridge::AuthSnapshotExt;

        let mut auth = AuthSnapshot {
            litellm_endpoint: Some("http://configured.example:4000/v1".to_owned()),
            ..Default::default()
        };

        assert_eq!(
            auth.effective_litellm_endpoint(),
            "http://configured.example:4000/v1"
        );

        // Before the first snapshot the built-in default stands in.
        auth.litellm_endpoint = None;
        assert_eq!(
            auth.effective_litellm_endpoint(),
            dx_litellm::DEFAULT_BASE_URL
        );
    }

    #[test]
    fn stale_session_epoch_rejects_old_login_snapshots() {
        use crate::bridge::{
            ChatGptLoginAttempt, ChatGptLoginSnapshot, ChatGptLoginUpdate, UiControl,
        };
        use crate::state::{AppState, Header, LoginOrigin};

        let mut state = AppState::new(Header {
            model: "openrouter/test".to_owned(),
            mode: dx_core::policy::Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: std::path::PathBuf::from("/work/project"),
            launch_dir: std::path::PathBuf::from("/work/project"),
            version: "0.1.0".to_owned(),
            branch: None,
        });
        let first_generation = state
            .begin_login(dx_core::route::CHATGPT, LoginOrigin::Direct)
            .expect("chatgpt attempt");
        let accepted = state.apply_chatgpt_login(ChatGptLoginSnapshot {
            attempt: ChatGptLoginAttempt {
                epoch: 1,
                generation: first_generation,
            },
            update: ChatGptLoginUpdate::Link(dx_core::Secret::new(
                "https://auth.example/old-session",
            )),
        });
        assert!(accepted.changed);
        assert!(accepted.open_browser.is_some());

        // A switched session advances the runtime epoch and drops the old form.
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });
        assert!(state.login.modal.is_none());
        let second_generation = state
            .begin_login(dx_core::route::CHATGPT, LoginOrigin::Direct)
            .expect("chatgpt attempt");

        // A publication for the old session is rejected even with the current
        // generation, and the old generation is rejected under the new epoch.
        for (epoch, generation) in [(1, second_generation), (2, first_generation)] {
            let rejected = state.apply_chatgpt_login(ChatGptLoginSnapshot {
                attempt: ChatGptLoginAttempt { epoch, generation },
                update: ChatGptLoginUpdate::Link(dx_core::Secret::new(
                    "https://auth.example/stale",
                )),
            });
            assert!(!rejected.changed);
            assert!(rejected.open_browser.is_none());
            assert!(
                state
                    .login
                    .modal
                    .as_ref()
                    .is_some_and(|modal| modal.authorization_url.is_none())
            );
        }

        let current = state.apply_chatgpt_login(ChatGptLoginSnapshot {
            attempt: ChatGptLoginAttempt {
                epoch: 2,
                generation: second_generation,
            },
            update: ChatGptLoginUpdate::Link(dx_core::Secret::new("https://auth.example/current")),
        });
        assert!(current.changed);
        assert!(current.open_browser.is_some());
    }
}
