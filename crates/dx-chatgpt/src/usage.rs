//! Read-only Codex subscription meters. Never forward a Responses API token here.
use dx_core::{ProviderError, Secret};
use dx_http::client::{read_capped_body, transport_error};
use dx_openai::error::status_error;
use serde::Deserialize;

use crate::{ChatGptClient, response::malformed};

#[derive(Debug)]
pub struct UsageWindow {
    pub name: &'static str,
    pub percent_used: u8,
    pub reset_at: Option<u64>,
    pub limited: bool,
}

#[derive(Deserialize)]
struct Usage {
    rate_limit: Limits,
}

#[derive(Deserialize)]
struct Limits {
    primary_window: Option<Window>,
    secondary_window: Option<Window>,
    limit_reached: Option<bool>,
    allowed: Option<bool>,
}

#[derive(Deserialize)]
struct Window {
    used_percent: u8,
    limit_window_seconds: u64,
    reset_at: Option<u64>,
}

fn parse(body: &[u8]) -> Result<Vec<UsageWindow>, ProviderError> {
    let invalid = || malformed("invalid ChatGPT usage limits");
    let usage: Usage = serde_json::from_slice(body).map_err(|_| invalid())?;
    let limits = usage.rate_limit;
    let mut windows = Vec::new();
    for window in [limits.primary_window, limits.secondary_window]
        .into_iter()
        .flatten()
    {
        let name = match window.limit_window_seconds {
            18_000 => "rolling",
            604_800 => "weekly",
            2_592_000 => "monthly",
            _ => continue,
        };
        if window.used_percent > 100 {
            return Err(invalid());
        }
        windows.push(UsageWindow {
            name,
            percent_used: window.used_percent,
            reset_at: window.reset_at,
            limited: window.used_percent == 100,
        });
    }
    if windows.is_empty() {
        return Err(invalid());
    }
    // When the server only reports an account-wide denial, don't guess which
    // window was exhausted based on the rounded percentages.
    if (limits.limit_reached == Some(true) || limits.allowed == Some(false))
        && !windows.iter().any(|w| w.limited)
    {
        for window in &mut windows {
            window.limited = true;
        }
    }
    Ok(windows)
}

impl ChatGptClient {
    /// `token` must be authorized for the ChatGPT backend, not api.openai.com.
    pub async fn subscription_limits(
        &self,
        token: &Secret,
        account: Option<&str>,
    ) -> Result<Vec<UsageWindow>, ProviderError> {
        self.read_limits("https://chatgpt.com", token, account)
            .await
    }

    pub(super) async fn read_limits(
        &self,
        origin: &str,
        token: &Secret,
        account: Option<&str>,
    ) -> Result<Vec<UsageWindow>, ProviderError> {
        let mut request = self
            .http
            .get(format!("{origin}/backend-api/wham/usage"))
            .bearer_auth(token.expose());
        if let Some(account) = account {
            request = request.header("ChatGPT-Account-Id", account);
        }
        let response = request.send().await.map_err(transport_error)?;
        if !response.status().is_success() {
            let retry = response
                .headers()
                .get("retry-after")
                .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
                .map(|s| s.saturating_mul(1000));
            return Err(status_error(
                response.status().as_u16(),
                "ChatGPT usage request failed".into(),
                retry,
            ));
        }
        parse(&read_capped_body(response, 256 * 1024).await?)
    }
}
