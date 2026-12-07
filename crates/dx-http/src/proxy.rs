//! Forward proxy selection, independent of client TLS and request policy.

use std::fmt;

use reqwest::{ClientBuilder, NoProxy, Proxy, Url};

/// A validated outbound HTTP proxy policy.
#[derive(Clone, Default)]
pub struct ProxyPolicy(Mode);

#[derive(Clone, Default)]
enum Mode {
    #[default]
    Env,
    Direct,
    Explicit(Box<Proxy>),
}

/// Invalid proxy configuration. The input may contain credentials, so it
/// must not appear in the error or its sources.
#[derive(Debug, thiserror::Error)]
#[error(
    "expected `env`, `direct`, or an HTTP(S) or SOCKS4/4a/5/5h proxy URL with a host, optional port, and no credentials, path, query, or fragment"
)]
pub struct ProxyConfigError;

impl fmt::Debug for ProxyPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ProxyPolicy")
            .field(&match self.0 {
                Mode::Env => "env",
                Mode::Direct => "direct",
                Mode::Explicit(_) => "explicit",
            })
            .finish()
    }
}

impl ProxyPolicy {
    pub fn parse(raw: &str) -> Result<Self, ProxyConfigError> {
        match raw {
            "env" => return Ok(Self::default()),
            "direct" => return Ok(Self::direct()),
            _ => {}
        }

        if raw.chars().any(|c| c.is_whitespace() || c.is_control())
            || raw.contains(['\\', '?', '#'])
        {
            return Err(ProxyConfigError);
        }

        let (scheme, address) = raw.split_once("://").ok_or(ProxyConfigError)?;
        if !matches!(
            scheme.to_ascii_lowercase().as_str(),
            "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
        ) {
            return Err(ProxyConfigError);
        }

        // Check before normalization: URL parsing can remove empty userinfo,
        // rewrite a missing authority, or collapse a nontrivial path to "/".
        let authority = address.strip_suffix('/').unwrap_or(address);
        if authority.is_empty() || authority.ends_with(':') || authority.contains(['@', '/']) {
            return Err(ProxyConfigError);
        }

        let mut url = Url::parse(raw).map_err(|_| ProxyConfigError)?;
        if !url.has_host() {
            return Err(ProxyConfigError);
        }

        // Validate the final URI, including the default port reqwest would
        // add for SOCKS. Its proxy matcher silently discards unparseable URIs,
        // which would let an explicit policy send a request directly.
        if url.scheme().starts_with("socks") && url.port().is_none() {
            url.set_port(Some(1080)).map_err(|_| ProxyConfigError)?;
        }
        url.as_str()
            .parse::<http::Uri>()
            .map_err(|_| ProxyConfigError)?;

        let proxy = Proxy::all(url).map_err(|_| ProxyConfigError)?;
        Ok(Self(Mode::Explicit(Box::new(proxy))))
    }

    pub fn direct() -> Self {
        Self(Mode::Direct)
    }

    pub fn apply(&self, builder: ClientBuilder) -> ClientBuilder {
        match &self.0 {
            Mode::Env => builder,
            Mode::Direct => builder.no_proxy(),
            Mode::Explicit(proxy) => builder.proxy((**proxy).clone().no_proxy(NoProxy::from_env())),
        }
    }
}
