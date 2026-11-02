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

/// The active credential and the `/login` modal while it is open.
#[derive(Debug, Default, Clone)]
pub struct Login {
    /// Where the active credential comes from; the login modal shows it.
    pub auth: AuthSnapshot,
    /// The `/login` modal, while it is open.
    pub modal: Option<LoginModal>,
}

impl AppState {
    pub fn set_auth(&mut self, auth: AuthSnapshot) {
        self.login.auth = auth;
    }
}
