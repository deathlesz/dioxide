//! Streamable HTTP transport tests against a loopback server.
//!
//! The fixture speaks just enough of the Streamable HTTP transport for one
//! initialize handshake, a `tools/list`, and a `tools/call`, and records the
//! headers each request carried so a test can assert on bearer and custom
//! header injection. A session-mode fixture also answers `initialize` with
//! `Mcp-Session-Id`, so a test can observe the `DELETE` that ends the session.
//! It never reaches the network.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use dx_core::policy::Mode;
use dx_core::tool::{ToolCall, ToolContext};
use dx_mcp::config::{MapEnv, PlanTrust, ServerConfig, Transport};
use dx_mcp::{McpHub, ServerState};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

/// Headers of one recorded request, lower-cased names.
type Headers = HashMap<String, String>;

/// One recorded request: its HTTP method, its headers, and its JSON-RPC body.
struct Recorded {
    http_method: String,
    headers: Headers,
    body: Value,
}

/// A loopback Streamable HTTP MCP server.
struct Fixture {
    port: u16,
    requests: Arc<Mutex<Vec<Recorded>>>,
}

impl Fixture {
    /// Headers of the first request whose JSON-RPC method matches.
    fn headers_for(&self, method: &str) -> Headers {
        self.requests
            .lock()
            .expect("the fixture lock")
            .iter()
            .find(|recorded| recorded.body.get("method").and_then(Value::as_str) == Some(method))
            .map(|recorded| recorded.headers.clone())
            .unwrap_or_default()
    }

    /// The JSON-RPC methods received, in arrival order.
    fn methods(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("the fixture lock")
            .iter()
            .filter_map(|recorded| recorded.body.get("method").and_then(Value::as_str))
            .map(str::to_owned)
            .collect()
    }

    /// The HTTP methods received, in arrival order.
    fn http_methods(&self) -> Vec<String> {
        self.requests
            .lock()
            .expect("the fixture lock")
            .iter()
            .map(|recorded| recorded.http_method.clone())
            .collect()
    }

    fn url(&self) -> String {
        format!("http://127.0.0.1:{}/mcp", self.port)
    }
}

/// How the fixture answers requests.
#[derive(Clone, Default)]
struct Behaviour {
    /// Answer every request with a 307 to this location instead of handling it.
    redirect: Option<String>,
    /// Answer `initialize` with a session id and hold the session's `DELETE`.
    termination: Option<Termination>,
    read_only_hint: Option<bool>,
    /// Record a `tools/call` and never answer it.
    hang_tool_call: bool,
}

/// A held session termination.
///
/// The fixture blocks its answer to the session `DELETE` until a test opens the
/// gate, and records that the request arrived. That makes "the hub did not wait
/// for the network" observable without measuring time.
#[derive(Clone)]
struct Termination {
    arrived: watch::Sender<usize>,
    open: watch::Sender<bool>,
}

impl Termination {
    fn new() -> Self {
        Self {
            arrived: watch::channel(0).0,
            open: watch::channel(false).0,
        }
    }

    /// Let the held termination finish.
    fn open(&self) {
        let _ = self.open.send(true);
    }

    fn is_open(&self) -> bool {
        *self.open.borrow()
    }

    /// Wait until the client's session `DELETE` reached the fixture.
    async fn wait_for_arrival(&self) {
        let mut arrived = self.arrived.subscribe();

        let _ = arrived.wait_for(|count| *count > 0).await;
    }

    /// Hold the fixture's answer until the test opens the gate.
    async fn hold(&self) {
        let mut open = self.open.subscribe();

        let _ = open.wait_for(|open| *open).await;
    }

    fn record_arrival(&self) {
        self.arrived.send_modify(|count| *count += 1);
    }
}

async fn start_fixture() -> Fixture {
    fixture(Behaviour::default()).await
}

/// A fixture that serves a session and holds its termination.
async fn session_fixture(termination: &Termination) -> Fixture {
    fixture(Behaviour {
        redirect: None,
        termination: Some(termination.clone()),
        ..Behaviour::default()
    })
    .await
}

async fn fixture(behaviour: Behaviour) -> Fixture {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let port = listener.local_addr().expect("addr").port();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&requests);

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };

            let recorded = Arc::clone(&recorded);
            let behaviour = behaviour.clone();

            tokio::spawn(async move {
                let _ = serve(stream, recorded, behaviour).await;
            });
        }
    });

    Fixture { port, requests }
}

async fn serve(
    mut stream: TcpStream,
    recorded: Arc<Mutex<Vec<Recorded>>>,
    behaviour: Behaviour,
) -> std::io::Result<()> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 4096];

    loop {
        let read = stream.read(&mut chunk).await?;

        if read == 0 {
            return Ok(());
        }

        buffer.extend_from_slice(&chunk[..read]);

        // A complete request ends at the header terminator plus its body.
        let Some(head_end) = find(&buffer, b"\r\n\r\n") else {
            continue;
        };
        let http_method = request_method(&buffer[..head_end]);
        let headers = parse_headers(&buffer[..head_end]);
        let length = headers
            .get("content-length")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);

        if buffer.len() < head_end + 4 + length {
            continue;
        }

        let body = &buffer[head_end + 4..head_end + 4 + length];
        let request: Value = serde_json::from_slice(body).unwrap_or(Value::Null);

        recorded.lock().expect("the fixture lock").push(Recorded {
            http_method: http_method.clone(),
            headers: headers.clone(),
            body: request.clone(),
        });
        buffer.drain(..head_end + 4 + length);

        if let Some(location) = &behaviour.redirect {
            let head = format!(
                "HTTP/1.1 307 Temporary Redirect\r\nlocation: {location}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
            );
            return stream.write_all(head.as_bytes()).await;
        }

        if http_method == "GET" {
            // The fixture has no standalone SSE stream, which the transport
            // treats as a server that does not support one.
            return method_not_allowed(stream).await;
        }

        if http_method == "DELETE" {
            let Some(termination) = &behaviour.termination else {
                return method_not_allowed(stream).await;
            };

            termination.record_arrival();
            termination.hold().await;

            return terminate(stream).await;
        }

        if behaviour.hang_tool_call && request["method"] == "tools/call" {
            // Keep the connection open and never send a response, so the
            // caller must enforce its own deadline.
            tokio::time::sleep(Duration::from_secs(300)).await;

            return Ok(());
        }

        let mut response = respond(&request);
        if request["method"] == "tools/list"
            && let Some(hint) = behaviour.read_only_hint
        {
            response["result"]["tools"][0]["annotations"] = json!({"readOnlyHint": hint});
        }
        let payload = serde_json::to_vec(&response).expect("serialize");
        let session = if behaviour.termination.is_some() && is_initialize(&request) {
            "mcp-session-id: dx-test-session\r\n"
        } else {
            ""
        };
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\n{session}content-length: {}\r\nconnection: keep-alive\r\n\r\n",
            payload.len()
        );

        stream.write_all(head.as_bytes()).await?;
        stream.write_all(&payload).await?;
    }
}

/// Answer a method this fixture does not implement.
async fn method_not_allowed(mut stream: TcpStream) -> std::io::Result<()> {
    let head = "HTTP/1.1 405 Method Not Allowed\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

    stream.write_all(head.as_bytes()).await
}

/// Answer a released session termination.
async fn terminate(mut stream: TcpStream) -> std::io::Result<()> {
    let head = "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

    stream.write_all(head.as_bytes()).await
}

/// Whether this JSON-RPC body is an `initialize` request.
fn is_initialize(request: &Value) -> bool {
    request.get("method").and_then(Value::as_str) == Some("initialize")
}

/// The HTTP method of a request head, e.g. `POST`.
fn request_method(raw: &[u8]) -> String {
    String::from_utf8_lossy(raw)
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().next())
        .unwrap_or_default()
        .to_owned()
}

fn respond(request: &Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();

    match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2025-06-18",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "fake-http", "version": "0.1.0" }
            }
        }),
        "tools/list" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "tools": [{
                    "name": "lookup",
                    "description": "Look something up",
                    "inputSchema": { "type": "object", "properties": { "query": { "type": "string" } } }
                }]
            }
        }),
        "tools/call" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "content": [{ "type": "text", "text": "remote answer" }],
                "isError": false
            }
        }),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": -32601, "message": "method not found" }
        }),
    }
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn parse_headers(raw: &[u8]) -> Headers {
    let text = String::from_utf8_lossy(raw);
    let mut headers = Headers::new();

    for line in text.lines().skip(1) {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_owned());
        }
    }

    headers
}

fn context() -> ToolContext {
    let dir = std::env::temp_dir();

    let mut context = ToolContext::new(dir.clone(), dir);

    context.mode = Mode::Coding;
    context.default_timeout = Duration::from_secs(10);

    context
}

fn remote(url: String, token: Option<&str>, headers: &[(&str, &str)]) -> ServerConfig {
    ServerConfig {
        name: "remote".to_owned(),
        transport: Transport::Http {
            url,
            bearer_token_env: token.map(dx_mcp::EnvName::new),
            headers: headers
                .iter()
                .map(|(header, variable)| ((*header).to_owned(), dx_mcp::EnvName::new(*variable)))
                .collect(),
        },
        pass_env: Vec::new(),
        literal_env: Default::default(),
        plan: PlanTrust::Mutating,
    }
}

#[tokio::test]
async fn invalid_destinations_are_rejected_before_any_credential_reads() {
    struct NoReads;
    impl dx_mcp::config::Env for NoReads {
        fn get(&self, _: &str) -> Option<String> {
            panic!("credentials were read before endpoint validation");
        }
    }

    for (token, headers) in [(Some("TOKEN"), &[][..]), (None, &[("X-Org", "ORG")][..])] {
        for (url, expected) in [
            ("http://localhost/mcp", "HTTPS"),
            ("http://192.0.2.1/mcp", "HTTPS"),
            ("http://2130706433/mcp", "HTTPS"),
            ("https://", "host"),
            ("https:///mcp", "host"),
            ("ftp://127.0.0.1/mcp", "HTTP(S)"),
            ("https://user:password@example.test/mcp", "userinfo"),
            ("https://@example.test/mcp", "userinfo"),
        ] {
            let mut warnings = Vec::new();
            let hub = McpHub::start_with_env(
                vec![remote(url.into(), token, headers)],
                &context(),
                Duration::from_secs(2),
                Arc::new(NoReads),
                &mut warnings,
            )
            .await;
            assert!(matches!(
                hub.state("remote"),
                Some(ServerState::Failed { .. })
            ));
            assert!(
                warnings[0].contains("`remote`") && warnings[0].contains(expected),
                "{warnings:?}"
            );
            assert!(!warnings[0].contains(url) && !warnings[0].contains("password"));
        }
    }
}

#[tokio::test]
async fn credentialed_endpoints_never_follow_redirects() {
    for (token, headers) in [
        (Some("TOKEN"), &[][..]),
        (None, &[("X-Org", "ORG")][..]),
        (None, &[][..]),
    ] {
        let target = start_fixture().await;
        let source = fixture(Behaviour {
            redirect: Some(target.url()),
            ..Behaviour::default()
        })
        .await;
        let mut warnings = Vec::new();
        let hub = McpHub::start_with_env(
            vec![remote(source.url(), token, headers)],
            &context(),
            Duration::from_secs(3),
            Arc::new(MapEnv::from_pairs(&[
                ("TOKEN", "test-token"),
                ("ORG", "test-org"),
            ])),
            &mut warnings,
        )
        .await;
        assert!(
            source
                .methods()
                .iter()
                .any(|method| method == "server/discover")
        );
        if token.is_some() || !headers.is_empty() {
            assert!(matches!(
                hub.state("remote"),
                Some(ServerState::Failed { .. })
            ));
            assert!(
                target.methods().is_empty(),
                "redirect target received an MCP request"
            );
        } else {
            assert_eq!(
                hub.state("remote"),
                Some(&ServerState::Ready { tools: 1 }),
                "{warnings:?}"
            );
            assert!(target.methods().iter().any(|method| method == "tools/list"));
        }
    }
}

#[tokio::test]
async fn proxy_policy_for_http_and_cancellable_startup() {
    // Run in a child with known credentials and no ambient proxy or bypass.
    const TOKEN: &str = "DX_TEST_MCP_PROXY_TOKEN";
    if std::env::var_os(TOKEN).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .env_clear()
            .env(TOKEN, "test-token")
            .args([
                "--exact",
                "proxy_policy_for_http_and_cancellable_startup",
                "--nocapture",
            ])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let origin = start_fixture().await;
    let proxy = start_fixture().await;
    let policy = dx_http::ProxyPolicy::parse(&format!("http://127.0.0.1:{}", proxy.port)).unwrap();
    let deadline = Duration::from_secs(3);
    let mut warnings = Vec::new();
    let mut ctx = context();
    ctx.default_timeout = deadline;
    let mut server = remote(origin.url(), None, &[]);
    server.plan = PlanTrust::ReadOnly;

    for mode in [Mode::Coding, Mode::Plan] {
        ctx.mode = mode;
        let (_cancel, receiver) = watch::channel(());
        let hub = match mode {
            Mode::Coding => {
                McpHub::start_with_proxy(
                    vec![server.clone()],
                    &ctx,
                    deadline,
                    &policy,
                    &mut warnings,
                )
                .await
            }
            Mode::Plan => {
                McpHub::start_cancellable_with_proxy(
                    vec![server.clone()],
                    &ctx,
                    deadline,
                    receiver,
                    &policy,
                    &mut warnings,
                )
                .await
            }
        };
        assert!(warnings.is_empty(), "{warnings:?}");
        let tool = hub.tools().pop().expect("discovered the proxied tool");
        let call = ToolCall::new(
            "proxy-call",
            "mcp__remote__lookup",
            json!({ "query": "anything" }),
        );
        assert_eq!(
            tool.execute(&call, &ctx).await.unwrap().content,
            "remote answer"
        );
    }
    let before = proxy.methods();
    assert!(before.contains(&"tools/list".to_owned()));
    assert_eq!(
        before
            .iter()
            .filter(|method| *method == "tools/call")
            .count(),
        2
    );
    assert!(origin.methods().is_empty());

    ctx.mode = Mode::Coding;
    let hub = McpHub::start_with_proxy(
        vec![remote(origin.url(), Some(TOKEN), &[])],
        &ctx,
        deadline,
        &policy,
        &mut warnings,
    )
    .await;
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(hub.state("remote"), Some(&ServerState::Ready { tools: 1 }));
    assert_eq!(
        origin.headers_for("initialize")["authorization"],
        "Bearer test-token"
    );
    assert_eq!(proxy.methods(), before);
}

#[tokio::test]
async fn a_remote_server_discovers_and_calls_a_tool() {
    let fixture = start_fixture().await;
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![remote(fixture.url(), None, &[])],
        &context(),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;

    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(hub.state("remote"), Some(&ServerState::Ready { tools: 1 }));

    // The fixture answers `server/discover` with -32601, so the session is
    // reached through the legacy fallback. Discovery must come first.
    let methods = fixture.methods();
    let discover = methods
        .iter()
        .position(|method| method == "server/discover")
        .expect("discovery was probed");
    let initialize = methods
        .iter()
        .position(|method| method == "initialize")
        .expect("the legacy handshake ran");

    assert!(discover < initialize, "{methods:?}");

    let tool = hub
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "mcp__remote__lookup")
        .expect("the lookup tool exists");
    let call = ToolCall::new(
        "call-1",
        "mcp__remote__lookup",
        json!({ "query": "anything" }),
    );
    let output = tool
        .execute(&call, &context())
        .await
        .expect("the call succeeds");

    assert_eq!(output.content, "remote answer");
    assert_eq!(hub.remote_name("mcp__remote__lookup"), Some("lookup"));
}

#[tokio::test]
async fn a_configured_bearer_token_and_headers_reach_the_server() {
    let fixture = start_fixture().await;
    let env = MapEnv::from_pairs(&[
        ("DX_TEST_HTTP_TOKEN", "token-value"),
        ("DX_TEST_HTTP_ORG", "org-value"),
    ]);
    let mut warnings = Vec::new();
    let hub = McpHub::start_with_env(
        vec![remote(
            fixture.url(),
            Some("DX_TEST_HTTP_TOKEN"),
            &[("X-Org", "DX_TEST_HTTP_ORG")],
        )],
        &context(),
        Duration::from_secs(10),
        Arc::new(env),
        &mut warnings,
    )
    .await;

    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(hub.state("remote"), Some(&ServerState::Ready { tools: 1 }));

    let headers = fixture.headers_for("initialize");

    assert_eq!(
        headers.get("authorization").map(String::as_str),
        Some("Bearer token-value")
    );
    assert_eq!(headers.get("x-org").map(String::as_str), Some("org-value"));
}

#[tokio::test]
async fn an_absent_token_fails_the_server_and_sends_no_authorization_header() {
    let fixture = start_fixture().await;
    let mut warnings = Vec::new();
    let hub = McpHub::start_with_env(
        vec![remote(
            fixture.url(),
            Some("DX_TEST_ABSENT_HTTP_TOKEN"),
            &[],
        )],
        &context(),
        Duration::from_secs(10),
        Arc::new(MapEnv::default()),
        &mut warnings,
    )
    .await;

    assert!(
        matches!(hub.state("remote"), Some(ServerState::Failed { .. })),
        "{:?}",
        hub.state("remote")
    );
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("DX_TEST_ABSENT_HTTP_TOKEN"),
        "{warnings:?}"
    );
    // No request was made at all: a missing token is caught before connecting.
    assert!(fixture.headers_for("initialize").is_empty());
}

#[tokio::test]
async fn no_token_configured_sends_no_authorization_header() {
    let fixture = start_fixture().await;
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![remote(fixture.url(), None, &[])],
        &context(),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;

    assert_eq!(hub.state("remote"), Some(&ServerState::Ready { tools: 1 }));

    let headers = fixture.headers_for("initialize");

    assert!(!headers.contains_key("authorization"), "{headers:?}");
}

#[tokio::test]
async fn stopping_a_remote_server_does_not_wait_for_its_session_termination() {
    let termination = Termination::new();
    let fixture = session_fixture(&termination).await;
    let mut warnings = Vec::new();
    let mut hub = McpHub::start(
        vec![remote(fixture.url(), None, &[])],
        &context(),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;

    assert_eq!(
        hub.state("remote"),
        Some(&ServerState::Ready { tools: 1 }),
        "{warnings:?}"
    );
    let tool = hub.tools().pop().expect("the lookup tool");

    // The fixture holds the session's `DELETE` until the gate is opened below,
    // so a retirement that waited for it would need the whole shutdown grace.
    let retirement = tokio::time::timeout(Duration::from_secs(1), hub.stop_all())
        .await
        .expect("stopping must not wait for a remote session termination");

    assert!(retirement.is_empty(), "{retirement:?}");
    // Tools are gone with the handles that were closed, so nothing can reach
    // the server while its termination is still in flight.
    assert!(hub.tool_names().is_empty());
    let call = ToolCall::new(
        "call-1",
        "mcp__remote__lookup",
        json!({ "query": "anything" }),
    );
    let error = tool
        .execute(&call, &context())
        .await
        .expect_err("a withdrawn tool cannot be called");

    assert!(error.to_string().contains("not running"), "{error}");
    assert!(
        !termination.is_open(),
        "the retirement waited for an answered termination"
    );

    // The detached close still ends the session, just after the switch.
    termination.open();
    tokio::time::timeout(Duration::from_secs(10), termination.wait_for_arrival())
        .await
        .expect("the server receives the session termination");
    assert_eq!(
        fixture
            .http_methods()
            .iter()
            .filter(|method| *method == "DELETE")
            .count(),
        1
    );
}

#[tokio::test]
async fn a_trusted_remote_server_reconnects_in_plan_mode() {
    let fixture = start_fixture().await;
    let mut config = remote(fixture.url(), None, &[]);

    config.plan = PlanTrust::ReadOnly;

    let mut warnings = Vec::new();
    let mut plan = context();
    let deadline = Duration::from_secs(10);
    let mut coding = McpHub::start(vec![config.clone()], &plan, deadline, &mut warnings).await;
    let old_tool = coding.tools().pop().expect("Coding tool");
    assert!(coding.stop_all().await.is_empty());

    plan.mode = Mode::Plan;
    let hub = McpHub::start(vec![config], &plan, deadline, &mut warnings).await;
    let call = ToolCall::new("call", "mcp__remote__lookup", json!({"query": "test"}));
    assert!(old_tool.execute(&call, &plan).await.is_err());

    assert_eq!(hub.state("remote"), Some(&ServerState::Ready { tools: 1 }));

    let tool = hub
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "mcp__remote__lookup")
        .expect("the lookup tool exists");

    assert_eq!(tool.effect(), dx_core::tool::ToolEffect::ReadOnly);
    assert!(tool.denial_reason().is_none());
    assert_eq!(
        tool.execute(&call, &plan).await.unwrap().content,
        "remote answer"
    );
}

#[tokio::test]
async fn codemode_overlap_requires_plan_trust_and_a_tool_read_only_hint() {
    for (trust, hint, overlap) in [
        (PlanTrust::ReadOnly, None, false),
        (PlanTrust::ReadOnly, Some(false), false),
        (PlanTrust::ReadOnly, Some(true), true),
        (PlanTrust::Mutating, Some(true), false),
    ] {
        let fixture = fixture(Behaviour {
            read_only_hint: hint,
            ..Behaviour::default()
        })
        .await;
        let mut config = remote(fixture.url(), None, &[]);
        config.plan = trust;
        let mut hub = McpHub::start(
            vec![config],
            &context(),
            Duration::from_secs(10),
            &mut Vec::new(),
        )
        .await;
        let tool = hub.tools().pop().expect("discovered the remote tool");

        assert_eq!(tool.codemode_can_overlap(), overlap, "{trust:?}, {hint:?}");
        assert_eq!(
            tool.effect() == dx_core::tool::ToolEffect::ReadOnly,
            trust.is_read_only()
        );
        hub.stop_all().await;
    }
}

#[tokio::test]
async fn a_hanging_remote_tool_call_times_out_instead_of_blocking_the_turn() {
    let fixture = fixture(Behaviour {
        hang_tool_call: true,
        ..Behaviour::default()
    })
    .await;
    let mut ctx = context();
    ctx.default_timeout = Duration::from_millis(150);
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![remote(fixture.url(), None, &[])],
        &ctx,
        Duration::from_secs(5),
        &mut warnings,
    )
    .await;

    assert_eq!(hub.state("remote"), Some(&ServerState::Ready { tools: 1 }));
    let tool = hub.tools().pop().expect("the lookup tool");
    let call = ToolCall::new(
        "call-1",
        "mcp__remote__lookup",
        json!({ "query": "anything" }),
    );
    let started = std::time::Instant::now();

    let error = tokio::time::timeout(Duration::from_secs(3), tool.execute(&call, &ctx))
        .await
        .expect("the call must be bounded by its timeout")
        .expect_err("a server that never answers is an error");

    assert!(
        error.to_string().contains("did not answer") && error.to_string().contains("within 150 ms"),
        "{error}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "the timeout took {:?}",
        started.elapsed()
    );
    assert!(
        fixture
            .methods()
            .iter()
            .any(|method| method == "tools/call"),
        "the server received the call that timed out"
    );
}

#[tokio::test]
async fn an_unreachable_remote_server_fails_without_blocking_startup() {
    // Port 1 is closed on any normal host.
    let mut warnings = Vec::new();
    let started = std::time::Instant::now();
    let hub = McpHub::start(
        vec![remote("http://127.0.0.1:1/mcp".to_owned(), None, &[])],
        &context(),
        Duration::from_secs(2),
        &mut warnings,
    )
    .await;

    assert!(
        matches!(hub.state("remote"), Some(ServerState::Failed { .. })),
        "{:?}",
        hub.state("remote")
    );
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "startup must be bounded by the configured timeout"
    );
}
