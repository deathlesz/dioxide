//! Environment filtering for shell commands.
//!
//! Known dx and MCP credentials are withheld from ordinary shell commands. This
//! reduces accidental leaks; it is **not** a security boundary for unsandboxed
//! coding commands, and other inherited values may still contain secrets.

use std::ffi::{OsStr, OsString};

use tokio::process::Command;

/// Credential variables that are always withheld, whatever the configuration says.
pub const ALWAYS_DENIED: &[&str] = dx_core::CREDENTIAL_VARIABLES;

/// Deny list for one run.
#[derive(Debug, Clone, Default)]
pub struct EnvFilter {
    denied: Vec<OsString>,
}

impl EnvFilter {
    pub fn new(extra: &[String]) -> Self {
        let mut denied = ALWAYS_DENIED.iter().map(OsString::from).collect::<Vec<_>>();

        for name in extra {
            let name = name.trim();

            if name.is_empty() {
                continue;
            }

            let name = OsString::from(name);

            if !denied.contains(&name) {
                denied.push(name);
            }
        }

        Self { denied }
    }

    pub fn denies(&self, name: &OsStr) -> bool {
        self.denied.iter().any(|denied| denied == name)
            || name.to_str().is_some_and(dx_core::is_credential_variable)
    }

    pub fn denied_names(&self) -> Vec<String> {
        self.denied_names_from(std::env::vars_os())
    }

    fn denied_names_from(
        &self,
        ambient: impl Iterator<Item = (OsString, OsString)>,
    ) -> Vec<String> {
        let mut names = self
            .denied
            .iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        for (name, _) in ambient {
            if let Some(name) = name.to_str()
                && dx_core::is_credential_variable(name)
                && !names.iter().any(|denied| denied == name)
            {
                names.push(name.to_owned());
            }
        }

        names
    }

    /// Environment entries the child is allowed to inherit.
    pub fn environment(&self) -> Vec<(OsString, OsString)> {
        self.environment_from(std::env::vars_os())
    }

    fn environment_from(
        &self,
        ambient: impl Iterator<Item = (OsString, OsString)>,
    ) -> Vec<(OsString, OsString)> {
        ambient.filter(|(name, _)| !self.denies(name)).collect()
    }

    /// Apply the filter to an existing command.
    pub fn apply(&self, command: &mut Command) {
        command.env_clear();
        command.envs(self.environment());
    }
}

#[cfg(test)]
mod tests {
    use super::EnvFilter;

    #[test]
    fn always_denies_provider_credentials() {
        let filter = EnvFilter::new(&[]);

        assert!(filter.denies(std::ffi::OsStr::new("OPENROUTER_API_KEY")));
        assert!(filter.denies(std::ffi::OsStr::new("OPENCODE_GO_API_KEY")));
        assert!(filter.denies(std::ffi::OsStr::new("DX_CHATGPT_SAMPLE_TOKEN")));
        assert!(filter.denies(std::ffi::OsStr::new("DX_CHATGPT_ACCOUNT_ID")));
        assert!(!filter.denies(std::ffi::OsStr::new("PATH")));
    }

    #[test]
    fn env_filter_isolates_synthetic_namespace_credentials() {
        let filter = EnvFilter::new(&["GITHUB_TOKEN".to_owned()]);
        let ambient = [
            (
                std::ffi::OsString::from("DX_CHATGPT_SAMPLE_TOKEN"),
                std::ffi::OsString::from("synthetic-secret"),
            ),
            (
                std::ffi::OsString::from("DX_CHATGPT_SAMPLE_KEY"),
                std::ffi::OsString::from("not-protected"),
            ),
            (
                std::ffi::OsString::from("OPENAI_API_KEY"),
                std::ffi::OsString::from("openai-secret"),
            ),
            (
                std::ffi::OsString::from("GITHUB_TOKEN"),
                std::ffi::OsString::from("github-secret"),
            ),
            (
                std::ffi::OsString::from("PATH"),
                std::ffi::OsString::from("/usr/bin"),
            ),
        ];
        let names = filter
            .environment_from(ambient.iter().cloned())
            .into_iter()
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert_eq!(names, ["DX_CHATGPT_SAMPLE_KEY", "PATH"]);

        let denied = filter.denied_names_from(ambient.into_iter());

        assert!(denied.iter().any(|name| name == "DX_CHATGPT_SAMPLE_TOKEN"));
        assert!(denied.iter().any(|name| name == "OPENAI_API_KEY"));
        assert!(denied.iter().any(|name| name == "GITHUB_TOKEN"));
        assert_eq!(
            denied.iter().filter(|name| *name == "GITHUB_TOKEN").count(),
            1,
            "ambient names do not duplicate configured denials: {denied:?}"
        );
        assert!(!denied.iter().any(|name| name == "DX_CHATGPT_SAMPLE_KEY"));
        assert!(!denied.iter().any(|name| name == "PATH"));
    }

    #[test]
    fn accepts_configured_names_without_duplicates() {
        let filter = EnvFilter::new(&[
            "GITHUB_TOKEN".to_owned(),
            " GITHUB_TOKEN ".to_owned(),
            "OPENROUTER_API_KEY".to_owned(),
            String::new(),
        ]);

        assert_eq!(
            filter.denied_names_from(std::iter::empty()),
            vec![
                "OPENROUTER_API_KEY".to_owned(),
                "OPENCODE_GO_API_KEY".to_owned(),
                "LITELLM_API_KEY".to_owned(),
                "OPENAI_API_KEY".to_owned(),
                "DX_CHATGPT_ACCOUNT_ID".to_owned(),
                "DX_TELEGRAM_BOT_TOKEN".to_owned(),
                "GITHUB_TOKEN".to_owned()
            ]
        );
    }

    #[test]
    fn filters_inherited_environment() {
        let filter = EnvFilter::new(&[]);
        let inherited = filter.environment();
        let names = inherited
            .iter()
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert!(!names.iter().any(|name| name == "OPENROUTER_API_KEY"));
        assert!(!names.iter().any(|name| name == "OPENCODE_GO_API_KEY"));
    }
}
