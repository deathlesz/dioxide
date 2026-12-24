//! Gateway URL parsing and the route paths a LiteLLM root names.
//!
//! dx accepts a gateway as an absolute `http(s)` URL with an optional path
//! prefix, or as `host:port` shorthand. Both normalize to one root without a
//! trailing slash: whitespace and trailing slashes are trimmed, and one
//! trailing `/v1` is stripped so the canonical base is `<root>/v1` however the
//! user spelled it. Every route below is built from that root, so the chat
//! path and the administrative paths can never drift apart.

use std::fmt;

use url::Url;

/// Why a LiteLLM URL was rejected.
///
/// Messages are user-facing and never echo the rejected input: a typed URL may
/// carry a credential in its userinfo or query string, and diagnostics must not
/// repeat it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UrlError {
    #[error(
        "invalid LiteLLM URL: enter a gateway URL such as `http://localhost:4000/v1` or \
         `host:port`"
    )]
    Empty,

    #[error("invalid LiteLLM URL: a gateway URL cannot contain whitespace")]
    Whitespace,

    #[error(
        "invalid LiteLLM URL: expected an absolute http(s) URL with an optional path prefix, \
         or `host:port` shorthand such as `localhost:4000`"
    )]
    Malformed,

    #[error("invalid LiteLLM URL: only http:// and https:// gateways are supported")]
    UnsupportedScheme,

    #[error("invalid LiteLLM URL: query strings are not supported; enter the gateway URL only")]
    Query,

    #[error("invalid LiteLLM URL: fragments are not supported; enter the gateway URL only")]
    Fragment,

    #[error(
        "invalid LiteLLM URL: credentials in the URL are not supported; enter the gateway URL \
         only and provide the API key separately"
    )]
    UserInfo,
}

/// A normalized LiteLLM gateway root.
///
/// The root carries no trailing slash. [`LiteLlmUrl::canonical`] is the
/// `<root>/v1` base every OpenAI-compatible chat request uses, while
/// [`LiteLlmUrl::model_group_info`] and [`LiteLlmUrl::key_info`] sit directly
/// on the root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiteLlmUrl {
    root: String,
}

impl LiteLlmUrl {
    /// Parse and normalize a gateway URL.
    pub fn parse(value: &str) -> Result<Self, UrlError> {
        let trimmed = value.trim();

        if trimmed.is_empty() {
            return Err(UrlError::Empty);
        }

        if trimmed.chars().any(char::is_whitespace) {
            return Err(UrlError::Whitespace);
        }

        let url = parse_url(trimmed)?;

        if !matches!(url.scheme(), "http" | "https") {
            return Err(UrlError::UnsupportedScheme);
        }

        if url.query().is_some() {
            return Err(UrlError::Query);
        }

        if url.fragment().is_some() {
            return Err(UrlError::Fragment);
        }

        if !url.username().is_empty() || url.password().is_some() {
            return Err(UrlError::UserInfo);
        }

        if url.host_str().is_none_or(|host| host.trim().is_empty()) {
            return Err(UrlError::Malformed);
        }

        let mut path = url.path().trim_end_matches('/').to_owned();

        if let Some(stripped) = path.strip_suffix("/v1") {
            path = stripped.trim_end_matches('/').to_owned();
        }

        let root = format!("{}{}", url.origin().ascii_serialization(), path);

        Ok(Self { root })
    }

    /// The gateway root without a trailing slash.
    pub fn root(&self) -> &str {
        &self.root
    }

    /// The canonical OpenAI-compatible base, `<root>/v1`.
    pub fn canonical(&self) -> String {
        format!("{}/v1", self.root)
    }

    /// The chat-completions endpoint, `<root>/v1/chat/completions`.
    pub fn chat_completions(&self) -> String {
        format!("{}/v1/chat/completions", self.root)
    }

    /// The OpenAI model-list fallback, `<root>/v1/models`.
    pub fn models(&self) -> String {
        format!("{}/v1/models", self.root)
    }

    /// The LiteLLM model-group catalogue, `<root>/model_group/info`.
    pub fn model_group_info(&self) -> String {
        format!("{}/model_group/info", self.root)
    }

    /// The LiteLLM key budget read, `<root>/key/info`.
    pub fn key_info(&self) -> String {
        format!("{}/key/info", self.root)
    }
}

impl fmt::Display for LiteLlmUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

fn parse_url(value: &str) -> Result<Url, UrlError> {
    let head = value
        .chars()
        .take(8)
        .collect::<String>()
        .to_ascii_lowercase();

    if head.starts_with("http://") || head.starts_with("https://") {
        let rest = value
            .split_once("://")
            .map(|(_, rest)| rest)
            .unwrap_or_default();

        // A leading slash after the scheme means `http:///host`, which the URL
        // parser would otherwise normalize into a host named by the next
        // segment.
        if rest.starts_with('/') {
            return Err(UrlError::Malformed);
        }

        return Url::parse(value).map_err(|_| UrlError::Malformed);
    }

    if let Some((scheme, _)) = value.split_once("://") {
        return if scheme.is_empty() {
            Err(UrlError::Malformed)
        } else {
            Err(UrlError::UnsupportedScheme)
        };
    }

    // `http:` or `https:` without `//` is a malformed absolute URL, not a
    // `host:port` shorthand.
    if head.starts_with("http:") || head.starts_with("https:") {
        return Err(UrlError::Malformed);
    }

    if !has_explicit_port(value) {
        return Err(UrlError::Malformed);
    }

    Url::parse(&format!("http://{value}")).map_err(|_| UrlError::Malformed)
}

/// Whether a shorthand input names an explicit numeric port.
fn has_explicit_port(value: &str) -> bool {
    let authority = value.split(['/', '?', '#']).next().unwrap_or(value);
    let port = if let Some(rest) = authority.strip_prefix('[') {
        rest.split_once(']')
            .and_then(|(_, tail)| tail.strip_prefix(':'))
    } else {
        authority.rsplit_once(':').map(|(_, port)| port)
    };

    port.is_some_and(|port| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
}

#[cfg(test)]
mod tests {
    use super::{LiteLlmUrl, UrlError};

    #[test]
    fn accepted_forms_normalize_to_one_root() {
        let cases = [
            ("http://localhost:4000/v1", "http://localhost:4000"),
            ("http://localhost:4000", "http://localhost:4000"),
            ("http://localhost:4000/", "http://localhost:4000"),
            ("http://localhost:4000/v1/", "http://localhost:4000"),
            ("  http://localhost:4000/v1  ", "http://localhost:4000"),
            ("localhost:4000", "http://localhost:4000"),
            ("localhost:4000/", "http://localhost:4000"),
            ("localhost:4000/v1", "http://localhost:4000"),
            ("localhost:4000/proxy/v1", "http://localhost:4000/proxy"),
            ("127.0.0.1:4000", "http://127.0.0.1:4000"),
            ("example.com:4000", "http://example.com:4000"),
            ("https://gateway.example.com", "https://gateway.example.com"),
            (
                "https://gateway.example.com/proxy",
                "https://gateway.example.com/proxy",
            ),
            (
                "https://gateway.example.com/proxy/",
                "https://gateway.example.com/proxy",
            ),
            (
                "https://gateway.example.com/proxy/v1",
                "https://gateway.example.com/proxy",
            ),
            (
                "https://gateway.example.com:8443/proxy/v1/",
                "https://gateway.example.com:8443/proxy",
            ),
            ("http://[::1]:4000/v1", "http://[::1]:4000"),
            ("HTTP://LocalHost:4000/v1", "http://localhost:4000"),
            ("http://localhost:4000//v1//", "http://localhost:4000"),
        ];

        for (input, root) in cases {
            let parsed = LiteLlmUrl::parse(input).expect(input);

            assert_eq!(parsed.root(), root, "{input}");
            assert_eq!(parsed.canonical(), format!("{root}/v1"), "{input}");
        }
    }

    #[test]
    fn only_one_trailing_v1_is_stripped() {
        let parsed = LiteLlmUrl::parse("http://localhost:4000/v1/v1").expect("url");

        assert_eq!(parsed.root(), "http://localhost:4000/v1");
        assert_eq!(parsed.canonical(), "http://localhost:4000/v1/v1");
    }

    #[test]
    fn a_non_v1_path_suffix_stays_a_gateway_prefix() {
        let parsed = LiteLlmUrl::parse("http://localhost:4000/v2").expect("url");

        assert_eq!(parsed.root(), "http://localhost:4000/v2");
        assert_eq!(parsed.canonical(), "http://localhost:4000/v2/v1");
    }

    #[test]
    fn routes_are_built_from_the_root() {
        let local = LiteLlmUrl::parse("http://localhost:4000/v1").expect("url");

        assert_eq!(
            local.chat_completions(),
            "http://localhost:4000/v1/chat/completions"
        );
        assert_eq!(local.models(), "http://localhost:4000/v1/models");
        assert_eq!(
            local.model_group_info(),
            "http://localhost:4000/model_group/info"
        );
        assert_eq!(local.key_info(), "http://localhost:4000/key/info");
        assert_eq!(local.to_string(), "http://localhost:4000/v1");

        let prefixed = LiteLlmUrl::parse("https://gateway.example.com/proxy/v1").expect("url");

        assert_eq!(prefixed.root(), "https://gateway.example.com/proxy");
        assert_eq!(prefixed.canonical(), "https://gateway.example.com/proxy/v1");
        assert_eq!(
            prefixed.chat_completions(),
            "https://gateway.example.com/proxy/v1/chat/completions"
        );
        assert_eq!(
            prefixed.model_group_info(),
            "https://gateway.example.com/proxy/model_group/info"
        );
        assert_eq!(
            prefixed.key_info(),
            "https://gateway.example.com/proxy/key/info"
        );
    }

    #[test]
    fn rejected_forms_name_the_problem_without_echoing_the_input() {
        let cases = [
            ("", UrlError::Empty),
            ("   ", UrlError::Empty),
            ("\t\n", UrlError::Empty),
            ("http://localhost:4000/v1?key=sk-secret", UrlError::Query),
            ("http://localhost:4000?x=1", UrlError::Query),
            ("localhost:4000?key=sk-secret", UrlError::Query),
            ("http://localhost:4000/v1#fragment", UrlError::Fragment),
            ("localhost:4000/v1#x", UrlError::Fragment),
            ("http://user:sk-secret@localhost:4000", UrlError::UserInfo),
            ("http://user@localhost:4000", UrlError::UserInfo),
            ("http://:sk-secret@localhost:4000", UrlError::UserInfo),
            ("user:sk-secret@localhost:4000", UrlError::UserInfo),
            ("ftp://gateway.example.com", UrlError::UnsupportedScheme),
            ("ws://localhost:4000", UrlError::UnsupportedScheme),
            ("file:///etc/passwd", UrlError::UnsupportedScheme),
            ("ftp://localhost:4000/v1", UrlError::UnsupportedScheme),
            ("http://", UrlError::Malformed),
            ("https://", UrlError::Malformed),
            ("http:///v1", UrlError::Malformed),
            ("://localhost:4000", UrlError::Malformed),
            ("localhost", UrlError::Malformed),
            ("example.com/v1", UrlError::Malformed),
            ("not-a-url", UrlError::Malformed),
            ("not a url", UrlError::Whitespace),
            ("http://exa mple.com:4000", UrlError::Whitespace),
            ("localhost:notaport", UrlError::Malformed),
            ("localhost:99999", UrlError::Malformed),
            ("http:localhost:4000", UrlError::Malformed),
            ("http://[::1", UrlError::Malformed),
            ("mailto:someone@example.com", UrlError::Malformed),
        ];

        for (input, expected) in cases {
            let error = LiteLlmUrl::parse(input).expect_err(input);

            assert_eq!(error, expected, "{input}");
            assert!(
                error.to_string().contains("LiteLLM URL"),
                "the message names the setting: {error}"
            );
            assert!(
                !error.to_string().contains("sk-secret"),
                "the message must not echo the input: {error}"
            );
            assert!(
                !error.to_string().contains(input) || input.is_empty() || input == "localhost",
                "the message must not echo the input: {error}"
            );
        }
    }
}
