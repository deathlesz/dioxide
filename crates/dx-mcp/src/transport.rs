//! Transport construction: a sandboxed or direct child for stdio, and a
//! Streamable HTTP worker for a remote server.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use dx_core::sandbox::{Sandbox, SandboxedCommand};
use dx_core::tool::ToolContext;
use dx_http::ProxyPolicy;
use dx_http::client::tls_client_builder;
use http::{HeaderName, HeaderValue};
use rmcp::model::{ClientConfig, ProtocolVersion};
use rmcp::service::{ClientInitializeError, RunningService};
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::async_rw::AsyncRwTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use rmcp::{ClientLifecycleMode, ClientServiceExt, RoleClient};
use tokio::process::{Child, Command};

use crate::config::{Env, ServerConfig, Transport};

/// A client session that speaks MCP to one server.
pub type Client = RunningService<RoleClient, ClientConfig>;

/// How a session is established: probe for stateless discovery, then fall back.
///
/// `Auto` sends `server/discover` first and, when the peer answers with a
/// JSON-RPC error that is not a modern-era rejection, retries with the legacy
/// `initialize` handshake on the same connection. The preferred version is the
/// only one that defines discovery; the legacy fallback is pinned to the newest
/// version that still defines `initialize`, because a `2026-07-28` peer has no
/// handshake to fall back to.
fn lifecycle() -> ClientLifecycleMode {
    ClientLifecycleMode::Auto {
        preferred_versions: vec![ProtocolVersion::V_2026_07_28],
        legacy_version: Some(ProtocolVersion::V_2025_11_25),
    }
}

/// How a stdio server is started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnMode {
    /// Run the configured command directly, with the filtered environment.
    Direct,
    /// Run it inside the planning sandbox.
    Sandboxed,
}

/// Start one server and complete the MCP handshake. Store its child in the
/// caller's slot before initializing, so cancellation can kill and reap it.
pub(crate) async fn connect(
    config: &ServerConfig,
    mode: SpawnMode,
    ctx: &ToolContext,
    env: &dyn Env,
    proxy: &ProxyPolicy,
    child: &mut Option<Child>,
) -> Result<Client, String> {
    let (command, cwd) = match &config.transport {
        Transport::Stdio { command, cwd } => (command, cwd),
        Transport::Http { url, .. } => return connect_http(config, url, env, proxy).await,
    };
    let program = command
        .first()
        .ok_or_else(|| format!("server `{}` has an empty command", config.name))?;
    let args = &command[1..];

    let child = child.insert(match mode {
        SpawnMode::Direct => spawn_direct(config, program, args, cwd, env)?,
        SpawnMode::Sandboxed => spawn_sandboxed(config, program, args, cwd, ctx, env).await?,
    });

    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| format!("server `{}` has no stdin", config.name))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| format!("server `{}` has no stdout", config.name))?;
    if let Some(mut stderr) = child.stderr.take() {
        tokio::spawn(async move {
            let _ = tokio::io::copy(&mut stderr, &mut tokio::io::sink()).await;
        });
    }
    let transport = AsyncRwTransport::<RoleClient, _, _>::new_client(stdout, stdin);

    ClientConfig::default()
        .serve_with_lifecycle(transport, lifecycle())
        .await
        .map_err(|error| describe_initialize_error(config, error))
}

fn spawn_direct(
    config: &ServerConfig,
    program: &str,
    args: &[String],
    cwd: &Path,
    env: &dyn Env,
) -> Result<Child, String> {
    let values = config
        .stdio_env(env)
        .map_err(|error| error.for_server(&config.name).to_string())?;
    let mut command = Command::new(program);

    command
        .args(args)
        .current_dir(cwd)
        .env_clear()
        .envs(values.iter())
        // A server that outlives its transport would leak a process.
        .kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());

    #[cfg(unix)]
    command.process_group(0);

    command.spawn().map_err(|error| {
        format!(
            "server `{}` could not start `{program}`: {error}",
            config.name
        )
    })
}

async fn spawn_sandboxed(
    config: &ServerConfig,
    program: &str,
    args: &[String],
    cwd: &Path,
    ctx: &ToolContext,
    env: &dyn Env,
) -> Result<Child, String> {
    let sandbox = ctx.sandbox.as_ref().ok_or_else(|| {
        format!(
            "server `{}` is not started in plan mode because the planning sandbox is unavailable; \
             refusing to run a planning server on the host",
            config.name
        )
    })?;

    // D07: a credential known to dx is withheld from a local planning
    // server, even when the server's own configuration lists it. Plan mode runs
    // on behalf of a reader.
    let credentials = config.credential_variables();
    let values = ["PATH", "HOME", "TMPDIR"]
        .into_iter()
        .filter(|name| {
            !dx_core::is_credential_variable(name)
                && !credentials.contains(name)
                && !ctx.deny_env.iter().any(|denied| denied == name)
        })
        .filter_map(|name| env.get(name).map(|value| (name.to_owned(), value)))
        .collect();

    let command = SandboxedCommand {
        program: resolve_program(program),
        args: args.to_vec(),
        cwd: cwd.to_path_buf(),
        env: values,
        read_only_paths: mounts(ctx),
    };

    let started = sandbox
        .spawn(command)
        .await
        .map_err(|error| describe_sandbox_error(config, sandbox.as_ref(), &error))?;

    Ok(started.child)
}

/// Resolve the program the way the plan-mode shell does, so a sandboxed server
/// finds `npx` on `PATH` instead of failing on a bare name.
fn resolve_program(program: &str) -> String {
    let path = Path::new(program);

    if path.is_absolute() || program.contains('/') {
        return program.to_owned();
    }

    let Some(dirs) = std::env::var_os("PATH") else {
        return program.to_owned();
    };

    for directory in std::env::split_paths(&dirs) {
        let candidate = directory.join(program);

        if candidate.is_file() {
            return candidate.display().to_string();
        }
    }

    program.to_owned()
}

/// Read-scope roots for the sandbox, resolved and de-duplicated.
fn mounts(ctx: &ToolContext) -> Vec<PathBuf> {
    let mut roots = vec![ctx.project_root.clone()];

    if let Some(scope) = &ctx.read_scope {
        roots.extend(scope.roots().iter().cloned());
    }

    let mut unique: Vec<PathBuf> = Vec::new();

    for root in roots {
        if let Ok(canonical) = std::fs::canonicalize(&root)
            && !unique.contains(&canonical)
        {
            unique.push(canonical);
        }
    }

    unique
}

fn describe_sandbox_error(
    config: &ServerConfig,
    sandbox: &dyn Sandbox,
    error: &dx_core::sandbox::SandboxError,
) -> String {
    format!(
        "server `{}` could not start in the {} planning sandbox ({error}); plan-mode servers run \
         without network access and without writable paths, so a package-manager launcher such as \
         `npx` usually fails here. Configure this server with `url` instead to reach it remotely, \
         or use it in coding mode.",
        config.name,
        sandbox.name()
    )
}

async fn connect_http(
    config: &ServerConfig,
    url: &str,
    env: &dyn Env,
    proxy: &ProxyPolicy,
) -> Result<Client, String> {
    let Transport::Http {
        bearer_token_env,
        headers,
        ..
    } = &config.transport
    else {
        unreachable!("HTTP transport requires an HTTP configuration");
    };
    let credentialed = bearer_token_env.is_some() || !headers.is_empty();
    let endpoint = validate_endpoint(&config.name, url, credentialed)?;
    let direct = credentialed && endpoint.scheme() == "http";
    let url = endpoint.as_str();
    let (token, header_values) = config
        .http_credentials(env)
        .map_err(|error| error.for_server(&config.name).to_string())?;
    let mut custom_headers = HashMap::new();

    for (name, value) in header_values {
        let header = HeaderName::from_bytes(name.as_bytes()).map_err(|error| {
            format!(
                "server `{}` has an invalid header name `{name}`: {error}",
                config.name
            )
        })?;
        let value = HeaderValue::from_str(&value).map_err(|_| {
            format!(
                "server `{}` has a header value for `{name}` that is not a valid HTTP header \
                 value; check the variable it comes from",
                config.name
            )
        })?;

        custom_headers.insert(header, value);
    }

    // A configured token becomes `Authorization: Bearer …`; an absent one must
    // not send an empty bearer header, so the two shapes are built separately.
    let transport_config = match token {
        Some(token) => StreamableHttpClientTransportConfig::with_uri(url)
            .auth_header(token)
            .custom_headers(custom_headers),
        None => StreamableHttpClientTransportConfig::with_uri(url).custom_headers(custom_headers),
    };
    // rmcp's `from_config` builds a reqwest client that loads the *system* CA
    // store and `expect`s on failure, which panics in a minimal container or a
    // Nix build sandbox with no `/etc/ssl/certs`. Building the client here with
    // the bundled Mozilla roots makes a remote server behave the same way
    // everywhere, which is how the provider client already works.
    let http = tls_client(credentialed, direct, proxy).map_err(|error| {
        format!(
            "server `{}` could not create an HTTP client: {error}",
            config.name
        )
    })?;
    let transport = StreamableHttpClientTransport::with_client(http, transport_config);

    ClientConfig::default()
        .serve_with_lifecycle(transport, lifecycle())
        .await
        .map_err(|error| describe_initialize_error(config, error))
}

fn validate_endpoint(server: &str, url: &str, credentialed: bool) -> Result<reqwest::Url, String> {
    let invalid = || format!("server `{server}` requires a valid HTTP(S) URL with a host");
    let (_, rest) = url.split_once("://").ok_or_else(invalid)?;
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.contains('\\') {
        return Err(invalid());
    }
    let parsed = reqwest::Url::parse(url).map_err(|_| invalid())?;
    if !matches!(parsed.scheme(), "http" | "https") || !parsed.has_host() {
        return Err(invalid());
    }
    // `Url` can normalize an empty userinfo away, so also check the authority.
    if authority.contains('@') || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(format!(
            "server `{server}` URL must not contain userinfo; configure credential environment variables instead"
        ));
    }
    if credentialed && parsed.scheme() == "http" && !literal_loopback(authority) {
        return Err(format!(
            "server `{server}` requires HTTPS when credentials are configured (except for a literal loopback IP)"
        ));
    }

    Ok(parsed)
}

fn literal_loopback(authority: &str) -> bool {
    // Check the spelling before URL normalization: neither DNS names nor
    // alternate numeric forms normalized by the URL parser grant an exception.
    if let Some((host, _)) = authority
        .strip_prefix('[')
        .and_then(|rest| rest.split_once(']'))
    {
        host.parse::<std::net::Ipv6Addr>()
            .is_ok_and(|ip| ip.is_loopback())
    } else {
        authority
            .split(':')
            .next()
            .unwrap_or_default()
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback())
    }
}

/// A reqwest client with deterministic TLS trust.
///
/// The bundled Mozilla root set is used instead of the host certificate store,
/// so a remote MCP server works the same in a development shell, a Nix build
/// sandbox, and a minimal container.
fn tls_client(
    credentialed: bool,
    direct: bool,
    proxy: &ProxyPolicy,
) -> Result<reqwest::Client, reqwest::Error> {
    let mut builder = tls_client_builder();
    if credentialed {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }

    // The validated literal-loopback exception keeps plaintext credentials off
    // all proxies, even when the user explicitly selected one.
    let builder = if direct {
        builder.no_proxy()
    } else {
        proxy.apply(builder)
    };
    builder.build()
}

/// Turn an initialization failure into an actionable message.
fn describe_initialize_error(config: &ServerConfig, error: ClientInitializeError) -> String {
    let transport = match &config.transport {
        Transport::Stdio { .. } => "stdio",
        Transport::Http { .. } => "streamable HTTP",
    };
    let detail = match &error {
        ClientInitializeError::TransportError { error, .. } => error.to_string(),
        // The variant's own message names neither cause, and the interesting
        // one is almost always the failed `initialize` after a legacy probe.
        ClientInitializeError::LegacyFallbackFailed { discover, fallback } => format!(
            "server/discover failed ({discover}) and the legacy initialize fallback failed \
             ({fallback})"
        ),
        other => other.to_string(),
    };

    if looks_like_oauth(&detail) {
        return format!(
            "server `{}` requires interactive OAuth, which dx does not implement; configure a \
             static token with `bearer_token_env` instead ({})",
            config.name,
            bounded_detail(&detail)
        );
    }

    format!(
        "server `{}` failed to initialize over {transport}: {}",
        config.name,
        bounded_detail(&detail)
    )
}

/// Longest server-provided initialization detail kept in an error message.
const DETAIL_LIMIT: usize = 1_500;

/// Bound an untrusted server detail on a character boundary.
fn bounded_detail(text: &str) -> String {
    if text.len() <= DETAIL_LIMIT {
        return text.to_owned();
    }

    let mut end = DETAIL_LIMIT;

    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }

    format!("{}…", &text[..end])
}

/// Whether a failure is the server demanding an interactive OAuth flow.
fn looks_like_oauth(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();

    lower.contains("authrequired")
        || lower.contains("www-authenticate")
        || lower.contains("insufficient_scope")
        || lower.contains("unauthorized")
        || lower.contains("401")
}

#[cfg(test)]
mod tests {
    use super::{DETAIL_LIMIT, bounded_detail, looks_like_oauth, validate_endpoint};

    #[test]
    fn credentialed_https_and_literal_loopback_endpoints_are_accepted() {
        for url in [
            "https://example.test/mcp",
            "http://127.0.0.2:3000/mcp",
            "http://[::1]:3000/mcp",
        ] {
            assert_eq!(
                validate_endpoint("remote", url, true).unwrap().as_str(),
                url
            );
        }
        assert!(validate_endpoint("remote", "http://example.test/mcp", false).is_ok());
    }

    #[test]
    fn oversized_server_details_are_bounded_on_a_character_boundary() {
        let huge = format!("é{}", "x".repeat(4_000));
        let bounded = bounded_detail(&huge);

        assert!(bounded.len() <= DETAIL_LIMIT + '…'.len_utf8());
        assert!(bounded.ends_with('…'));
        assert!(bounded.starts_with('é'));
        assert_eq!(bounded_detail("short"), "short");
    }

    #[test]
    fn oauth_style_failures_are_recognized() {
        for detail in [
            "AuthRequired(AuthRequiredError { www_authenticate_header: \"Bearer\" })",
            "HTTP 401: Unauthorized",
            "insufficient_scope",
        ] {
            assert!(looks_like_oauth(detail), "{detail}");
        }

        for detail in [
            "connection refused",
            "Transport closed",
            "JSON-RPC error: bad",
        ] {
            assert!(!looks_like_oauth(detail), "{detail}");
        }
    }
}
