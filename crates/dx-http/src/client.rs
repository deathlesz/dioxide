//! HTTP clients, their per-route policy, and capped response bodies.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use dx_core::error::ProviderError;
use dx_core::provider::ProviderEvent;
use futures_core::Stream;

use crate::ProxyPolicy;

/// How one route's client treats redirects and an implicit resend.
///
/// The routes differ on purpose, so each adapter names its own policy instead of
/// inheriting whatever the HTTP stack defaults to underneath it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClientPolicy {
    /// Follow a same-origin 3xx response. A route whose credential is scoped
    /// to one origin turns this off, because following any redirect re-sends
    /// the request — body included — to a host the caller never chose; a
    /// proxied route may follow a redirect only while it keeps the original
    /// scheme, host, and port, so a cross-origin target is reported instead.
    pub follow_redirects: bool,

    /// Let the HTTP stack resend a request on its own. Only a request the stack
    /// knows is safe to repeat is repeated; a rejected response is reported to
    /// the caller, and an automatically retried generation request is never
    /// assumed.
    pub implicit_retries: bool,
}

impl ClientPolicy {
    /// A credential scoped to one origin: no redirects, no implicit resend.
    ///
    /// The ChatGPT subscription route holds a token that is only valid for
    /// its own host. It uses this policy, so a request reaches the
    /// origin the adapter names or fails.
    pub const FIXED_ORIGIN: Self = Self {
        follow_redirects: false,
        implicit_retries: false,
    };

    /// A routing endpoint that fronts many upstreams.
    ///
    /// OpenRouter and OpenCode Go answer for upstreams behind their own front
    /// door, which may redirect a chat request within its own origin, so these
    /// routes follow same-origin redirects (up to ten hops, where a 307 or 308
    /// re-sends the POST body) and a protocol NACK the stack knows is safe to
    /// repeat. A redirect to another scheme, host, or port is returned instead
    /// of replaying the request there.
    pub const PROXIED: Self = Self {
        follow_redirects: true,
        implicit_retries: true,
    };
}

/// Follow redirects only while they stay on the request's original origin.
///
/// A 307 or 308 replays the complete POST body, including private prompts and
/// attachments, so a redirect to another scheme, host, or port must surface as
/// the 3xx response rather than send it there. Chains stay bounded by
/// reqwest's default ten-hop limit.
fn same_origin_redirects() -> reqwest::redirect::Policy {
    reqwest::redirect::Policy::custom(|attempt| {
        let Some(initial) = attempt.previous().first() else {
            return attempt.stop();
        };
        let next = attempt.url();
        let same_origin = next.scheme() == initial.scheme()
            && next.host_str() == initial.host_str()
            && next.port_or_known_default() == initial.port_or_known_default();

        if same_origin {
            reqwest::redirect::Policy::default().redirect(attempt)
        } else {
            attempt.stop()
        }
    })
}

/// Build the HTTP client for one route.
///
/// The Mozilla root set ships with the binary, so a missing or unusual host
/// certificate store (a Nix build sandbox, a slim container) cannot break the
/// client at startup. Redirects and implicit retries follow `policy`, and the
/// unset half of that policy is the HTTP stack's default.
pub fn build_client(policy: ClientPolicy) -> Result<reqwest::Client, ProviderError> {
    build_client_with_proxy(policy, &ProxyPolicy::default())
}

/// Build a route's HTTP client with an explicit forward proxy policy.
pub fn build_client_with_proxy(
    policy: ClientPolicy,
    proxy: &ProxyPolicy,
) -> Result<reqwest::Client, ProviderError> {
    let mut builder = proxy.apply(tls_client_builder());

    if !policy.follow_redirects {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    } else {
        builder = builder.redirect(same_origin_redirects());
    }

    if !policy.implicit_retries {
        builder = builder.retry(reqwest::retry::never());
    }

    builder
        .build()
        .map_err(|error| ProviderError::Transport(error.to_string()))
}

/// How long establishing a connection may take when a caller has no tighter
/// deadline of its own.
///
/// A remote endpoint that accepts no connection would otherwise hold a request
/// or MCP startup open indefinitely on a network that silently drops packets.
pub const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// How long one response read may stall before the HTTP stack gives up.
///
/// This is a per-read timeout, not a total request deadline: a streaming model
/// response may keep arriving for much longer as long as bytes keep arriving.
pub const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Start an HTTP client builder with dx's bundled Mozilla trust roots.
pub fn tls_client_builder() -> reqwest::ClientBuilder {
    let mut roots = rustls::RootCertStore::empty();

    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());

    let tls = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("the bundled TLS provider supports the default protocol versions")
    .with_root_certificates(roots)
    .with_no_client_auth();

    reqwest::Client::builder()
        .use_preconfigured_tls(tls)
        .connect_timeout(CONNECT_TIMEOUT)
        .read_timeout(READ_TIMEOUT)
}

/// Receiver half of a streamed completion tied to its HTTP pump.
///
/// Dropping the stream aborts the pump. Aborting is not a graceful close, but it
/// drops the in-flight request and socket, so an abandoned connection cannot
/// keep running or be mistaken for a completed response.
pub struct HttpStream {
    receiver: tokio::sync::mpsc::Receiver<Result<ProviderEvent, ProviderError>>,
    task: tokio::task::JoinHandle<()>,
}

impl HttpStream {
    /// Wrap the halves a provider's pump produces.
    pub fn new(
        receiver: tokio::sync::mpsc::Receiver<Result<ProviderEvent, ProviderError>>,
        task: tokio::task::JoinHandle<()>,
    ) -> Self {
        Self { receiver, task }
    }
}

impl Stream for HttpStream {
    type Item = Result<ProviderEvent, ProviderError>;

    fn poll_next(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().receiver.poll_recv(context)
    }
}

impl Drop for HttpStream {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Read a successful response body through a hard byte cap.
///
/// A declared `Content-Length` over the limit is refused before reading; a
/// chunked body is stopped as soon as the running total crosses it.
pub async fn read_capped_body(
    response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, ProviderError> {
    use futures_util::StreamExt;

    if let Some(length) = response.content_length()
        && length > limit as u64
    {
        return Err(too_large(limit));
    }

    let mut stream = response.bytes_stream();
    let mut body = Vec::new();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(transport_error)?;

        if body.len().saturating_add(chunk.len()) > limit {
            return Err(too_large(limit));
        }

        body.extend_from_slice(&chunk);
    }

    Ok(body)
}

fn too_large(limit: usize) -> ProviderError {
    ProviderError::MalformedStream(format!(
        "the provider response is larger than the {limit}-byte limit"
    ))
}

/// Map a transport failure onto the provider error a route reports.
pub fn transport_error(error: reqwest::Error) -> ProviderError {
    if error.is_timeout() {
        return ProviderError::Transport("the provider request timed out".to_owned());
    }

    ProviderError::Transport(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::{ClientPolicy, build_client};
    use crate::test_support::{FakeServer, Reply};

    fn redirect(status: u16) -> Reply {
        Reply::status(status, "").with_header("Location", "/moved")
    }

    /// A policy is only worth naming if the client it builds behaves as stated.
    #[tokio::test]
    async fn a_client_policy_decides_whether_a_redirect_is_followed() {
        let cases = [
            (
                ClientPolicy::FIXED_ORIGIN,
                307,
                307,
                1,
                "a fixed origin reports the redirect instead of repeating the body",
            ),
            (
                ClientPolicy::FIXED_ORIGIN,
                302,
                302,
                1,
                "a fixed origin reports a temporary redirect too",
            ),
            (
                ClientPolicy::PROXIED,
                307,
                200,
                2,
                "a proxied route follows a 307 to the host it routed to",
            ),
        ];

        for (policy, first, expected, requests, label) in cases {
            let server = FakeServer::start(vec![redirect(first), Reply::json("moved")]).await;
            let http = build_client(policy).expect("client");
            let response = http
                .post(format!("{}/chat", server.base_url()))
                .body("{}")
                .send()
                .await
                .expect("response");

            assert_eq!(response.status().as_u16(), expected, "{label}");
            assert_eq!(server.requests().len(), requests, "{label}");
        }
    }

    #[tokio::test]
    async fn proxied_redirects_never_replay_a_post_to_another_origin() {
        let other = FakeServer::start(vec![Reply::json("unexpected")]).await;
        let http = build_client(ClientPolicy::PROXIED).expect("client");
        for status in [307, 308] {
            let server = FakeServer::start(vec![
                Reply::status(status, "").with_header("Location", &other.base_url()),
            ])
            .await;
            let response = http
                .post(server.base_url())
                .body("private prompt")
                .send()
                .await
                .expect("response");
            assert!(other.requests().is_empty());
            assert_eq!(response.status().as_u16(), status);
        }
    }
}
