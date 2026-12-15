use crate::bridge::AuthSnapshot;

use super::AppState;

/// Private credential input for API-key or browser sign-in.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct LoginModal {
    pub buffer: dx_core::Secret,
    pub authorization_url: Option<dx_core::Secret>,
    pub api_key_provider: Option<&'static str>,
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
        const PROVIDERS: [(&str, &str, &[&str]); 3] = [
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
}
