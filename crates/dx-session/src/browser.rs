//! System browser launching for sign-in links.

fn browser_command(
    program: &str,
    url: &str,
    inherited: impl IntoIterator<Item = std::ffi::OsString>,
) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    command
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    for variable in dx_core::CREDENTIAL_VARIABLES {
        command.env_remove(variable);
    }
    for name in inherited {
        if name.to_str().is_some_and(dx_core::is_credential_variable) {
            command.env_remove(name);
        }
    }
    command
}

pub async fn open_browser(url: &str) -> std::io::Result<()> {
    let mut command = browser_command("xdg-open", url, std::env::vars_os().map(|(name, _)| name));
    let mut child = command.spawn()?;
    match tokio::time::timeout(std::time::Duration::from_secs(1), child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(result) => result.and(Err(std::io::Error::other("browser helper failed"))),
        Err(_) => {
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
            Ok(())
        }
    }
}

/// Opens a trusted sign-in link, with an injectable implementation for tests.
#[async_trait::async_trait]
pub trait BrowserOpener: Send + Sync {
    async fn open(&self, url: &str) -> std::io::Result<()>;
}

/// Opens sign-in links through the system browser helper.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemBrowser;

#[async_trait::async_trait]
impl BrowserOpener for SystemBrowser {
    async fn open(&self, url: &str) -> std::io::Result<()> {
        open_browser(url).await
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn browser_command_removes_inherited_synthetic_credentials() {
        let command = super::browser_command(
            "xdg-open",
            "https://example.invalid/login",
            [
                std::ffi::OsString::from("DX_CHATGPT_SAMPLE_TOKEN"),
                std::ffi::OsString::from("DX_CHATGPT_SAMPLE_KEY"),
                std::ffi::OsString::from("PATH"),
            ],
        );
        let removed = command
            .as_std()
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(name, _)| name.to_string_lossy().into_owned())
            .collect::<Vec<_>>();

        assert!(removed.iter().any(|name| name == "DX_CHATGPT_SAMPLE_TOKEN"));
        assert!(removed.iter().any(|name| name == "OPENROUTER_API_KEY"));
        assert!(!removed.iter().any(|name| name == "DX_CHATGPT_SAMPLE_KEY"));
        assert!(!removed.iter().any(|name| name == "PATH"));
    }
}
