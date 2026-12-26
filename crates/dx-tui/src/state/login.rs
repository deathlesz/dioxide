use crate::bridge::{AuthSnapshot, AuthSnapshotExt};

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

/// Private credential input for API-key or browser sign-in.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoginModal {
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
}

impl LoginModal {
    pub fn masked(&self) -> String {
        // An oversized paste must not fill the panel or hide its controls.
        "•".repeat(self.buffer.expose().len().min(24))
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
            (
                route::LITELLM,
                "LiteLLM · endpoint + API key",
                &["LiteLLM", route::LITELLM],
            ),
            (route::OPENROUTER, "OpenRouter · API key", &["OpenRouter"]),
            (
                route::OPENCODE_GO,
                "OpenCode Go · API key",
                &["OpenCode Go", route::OPENCODE_GO, "opencode", "opencode_go"],
            ),
            (route::CHATGPT, "ChatGPT · sign-in", &["ChatGPT"]),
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
    /// Where the active credential comes from; the login modal shows it.
    pub auth: AuthSnapshot,
    /// The `/login` modal, while it is open.
    pub modal: Option<LoginModal>,
    pub(crate) picker: Option<ProviderPicker>,
}

impl AppState {
    pub fn set_auth(&mut self, auth: AuthSnapshot) {
        self.login.auth = auth;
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
    use crate::bridge::{AuthKind, AuthSnapshot};

    use super::{LitellmLoginStage, ProviderPicker};

    #[test]
    fn the_provider_picker_lists_litellm_first() {
        let rows = ProviderPicker::default().rows();
        let ids: Vec<_> = rows.iter().map(|(id, _)| *id).collect();

        assert_eq!(ids, vec!["litellm", "openrouter", "opencode-go", "chatgpt"]);
        assert!(
            rows[0].1.contains("LiteLLM") && rows[0].1.contains("API key"),
            "{}",
            rows[0].1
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
    fn the_login_hint_reads_the_published_endpoint_not_local_env_or_files() {
        use crate::bridge::AuthSnapshotExt;

        let mut auth = AuthSnapshot {
            litellm: AuthKind::Stored,
            litellm_endpoint: Some("http://configured.example:4000/v1".to_owned()),
            litellm_saved_url: Some("http://saved.example:4000/v1".to_owned()),
            ..Default::default()
        };

        assert_eq!(
            auth.effective_litellm_endpoint(),
            "http://configured.example:4000/v1"
        );
        assert!(!auth.litellm_env_override());
        assert_eq!(
            auth.saved_litellm_url(),
            Some("http://saved.example:4000/v1")
        );

        // Before the first snapshot the built-in default stands in.
        auth.litellm_endpoint = None;
        assert_eq!(
            auth.effective_litellm_endpoint(),
            dx_litellm::DEFAULT_BASE_URL
        );

        // An env override is reported as such, whatever the saved URL is.
        auth.litellm_endpoint_from_env = true;
        assert!(auth.litellm_env_override());
    }
}
