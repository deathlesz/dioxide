//! Transport and hub integration tests against the fake stdio server.
//!
//! These prove the parts the plan flagged as unverifiable offline: that
//! `rmcp`'s `AsyncRwTransport` accepts a child's stdout/stdin pair, that
//! `serve_client` completes the handshake over it, and that the hub surfaces
//! discovery and call results as dx tools.

use std::path::PathBuf;
use std::time::Duration;

use dx_core::policy::Mode;
use dx_core::tool::{ToolCall, ToolContext, ToolEffect, ToolStatus};
use dx_mcp::config::{MapEnv, PlanTrust, ServerConfig, Transport};
use dx_mcp::{McpHub, ServerState};

fn script() -> PathBuf {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/support/fake_server.sh");

    // A missing fixture would otherwise surface as "unknown tool" or a failed
    // handshake and look like a client bug.
    assert!(
        path.is_file(),
        "the fake MCP server fixture is missing: {}",
        path.display()
    );

    path
}

/// `bash` from `PATH`, so the fixture is launched explicitly rather than
/// through its shebang: a Nix build sandbox has no `/usr/bin/env`.
fn bash() -> String {
    std::env::var("PATH")
        .ok()
        .and_then(|path| {
            std::env::split_paths(&path)
                .map(|directory| directory.join("bash"))
                .find(|candidate| candidate.is_file())
        })
        .expect("bash must be on PATH for the MCP tests")
        .display()
        .to_string()
}

fn context(mode: Mode) -> ToolContext {
    let dir = std::env::temp_dir();

    let mut context = ToolContext::new(dir.clone(), dir);

    context.mode = mode;
    context.default_timeout = Duration::from_secs(10);
    context.max_output_bytes = 8 * 1024;

    context
}

/// An injected environment with the real `PATH`, so the fake server's
/// `#!/usr/bin/env bash` shebang resolves, plus the given extra values.
fn env_with(pairs: &[(&str, &str)]) -> MapEnv {
    let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".to_owned());
    let mut entries = vec![("PATH".to_owned(), path)];

    entries.extend(
        pairs
            .iter()
            .map(|(name, value)| ((*name).to_owned(), (*value).to_owned())),
    );

    MapEnv::new(entries)
}

fn server(name: &str, mode: &str) -> ServerConfig {
    ServerConfig {
        name: name.to_owned(),
        transport: Transport::Stdio {
            command: vec![bash(), script().display().to_string(), mode.to_owned()],
            cwd: std::env::temp_dir(),
        },
        pass_env: Vec::new(),
        literal_env: Default::default(),
        plan: PlanTrust::Mutating,
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn cancellation_reaps_stdio_during_initialization_and_discovery() {
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::TcpListener;
    use tokio::sync::watch;
    use tokio::time::timeout;

    for phase in ["initialize", "tools/list"] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut config = server("fake", &format!("pause-{phase}"));
        if let Transport::Stdio { command, .. } = &mut config.transport {
            command.push(listener.local_addr().unwrap().port().to_string());
        }
        let (cancel, rx) = watch::channel(());
        let startup = tokio::spawn(async move {
            McpHub::start_cancellable(
                vec![config],
                &context(Mode::Coding),
                Duration::from_secs(20),
                rx,
                &mut Vec::new(),
            )
            .await
        });
        let budget = Duration::from_secs(8);
        let (stream, _) = timeout(budget, listener.accept())
            .await
            .expect(phase)
            .unwrap();
        let mut ready = BufReader::new(stream);
        let mut message = String::new();
        timeout(budget, ready.read_line(&mut message))
            .await
            .unwrap()
            .unwrap();
        let pid: u32 = message.trim().parse().unwrap();
        let proc_entry = PathBuf::from(format!("/proc/{pid}"));
        assert!(proc_entry.exists());

        drop(cancel);
        let mut hub = timeout(budget, startup).await.unwrap().unwrap();
        assert!(hub.tools().is_empty());
        assert!(hub.stop_all().await.is_empty());
        assert!(
            !proc_entry.exists(),
            "stdio child survived cancellation during {phase}"
        );
        assert_eq!(
            timeout(budget, ready.read_line(&mut message))
                .await
                .expect("a descendant kept the socket open")
                .unwrap(),
            0
        );
    }
}

#[tokio::test]
async fn a_stdio_server_starts_over_a_child_pipe_pair() {
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![server("fake", "ok")],
        &context(Mode::Coding),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;

    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(hub.state("fake"), Some(&ServerState::Ready { tools: 4 }));

    let names = hub.tool_names();
    assert!(names.contains(&"mcp__fake__echo"), "{names:?}");
    assert!(names.contains(&"mcp__fake__fail"), "{names:?}");

    // The reverse map keeps the server's own spelling.
    assert_eq!(hub.remote_name("mcp__fake__echo"), Some("echo"));
    assert_eq!(hub.server_of("mcp__fake__echo"), Some("fake"));
}

#[tokio::test]
async fn a_tool_call_round_trips_through_the_transport() {
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![server("fake", "ok")],
        &context(Mode::Coding),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;
    let tool = hub
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "mcp__fake__echo")
        .expect("the echo tool exists");
    let call = ToolCall::new(
        "call-1",
        "mcp__fake__echo",
        serde_json::json!({"text": "hi"}),
    );

    let output = tool
        .execute(&call, &context(Mode::Coding))
        .await
        .expect("the call succeeds");

    assert_eq!(output.content, "echoed");
    assert!(!output.truncated);
}

/// Security tier: plan mode must not reach a local server that the coding
/// generation started on the host, even when that server is trusted for
/// planning. A plan-mode child keeps its mode across a parent's coding switch
/// and is rebuilt from the live registry, so this is exactly the tool it would
/// otherwise call.
#[tokio::test]
async fn a_plan_agent_cannot_use_a_local_server_started_for_coding() {
    let mut warnings = Vec::new();
    let mut config = server("fake", "ok");

    // Trusted for planning, so the trust rule is not what refuses the call:
    // the generation the server was spawned for is.
    config.plan = PlanTrust::ReadOnly;

    let hub = McpHub::start(
        vec![config],
        &context(Mode::Coding),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;
    let tool = hub
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "mcp__fake__echo")
        .expect("the echo tool exists");
    let call = ToolCall::new(
        "call-1",
        "mcp__fake__echo",
        serde_json::json!({"text": "hi"}),
    );

    assert_eq!(tool.effect(), ToolEffect::ReadOnly);

    let gate = dx_core::Policy::new(Mode::Plan);
    let reason = gate
        .mode_denial(tool.as_ref())
        .expect("a coding-generation local tool is refused in plan mode");
    assert_eq!(
        gate.evaluate(tool.as_ref(), &call, &dx_core::subagent::AgentId::root()),
        dx_core::policy::Decision::Deny {
            reason: reason.clone()
        }
    );

    assert!(reason.contains("started for coding mode"), "{reason}");
    assert!(reason.contains("planning sandbox"), "{reason}");
}

#[tokio::test]
async fn an_error_result_surfaces_as_a_failure() {
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![server("fake", "ok")],
        &context(Mode::Coding),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;
    let tool = hub
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "mcp__fake__fail")
        .expect("the fail tool exists");
    let call = ToolCall::new("call-1", "mcp__fake__fail", serde_json::json!({}));

    let error = tool
        .execute(&call, &context(Mode::Coding))
        .await
        .expect_err("isError is a failure");

    assert!(error.to_string().contains("deliberate failure"), "{error}");
}

#[tokio::test]
async fn an_oversized_result_is_truncated() {
    let mut warnings = Vec::new();
    let mut ctx = context(Mode::Coding);

    ctx.max_output_bytes = 256;

    let hub = McpHub::start(
        vec![server("fake", "ok")],
        &ctx,
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;
    let tool = hub
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "mcp__fake__huge")
        .expect("the huge tool exists");
    let call = ToolCall::new("call-1", "mcp__fake__huge", serde_json::json!({}));

    let output = tool.execute(&call, &ctx).await.expect("the call succeeds");

    assert!(output.truncated);
    assert!(output.content.len() <= 256, "{}", output.content.len());
}

#[tokio::test]
async fn a_passed_variable_reaches_only_its_own_server() {
    let mut warnings = Vec::new();
    let mut config = server("fake", "ok");
    // The environment is injected, so this test never mutates the process
    // environment another test might read.
    let env = env_with(&[
        ("DX_TEST_MCP_TOKEN", "only-for-fake"),
        ("DX_TEST_OTHER_TOKEN", "not-for-fake"),
    ]);

    config.pass_env = vec![dx_mcp::EnvName::new("DX_TEST_MCP_TOKEN")];

    let hub = McpHub::start_with_env(
        vec![config],
        &context(Mode::Coding),
        Duration::from_secs(10),
        std::sync::Arc::new(env),
        &mut warnings,
    )
    .await;
    let tool = hub
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "mcp__fake__env")
        .expect("the env tool exists");
    let call = ToolCall::new("call-1", "mcp__fake__env", serde_json::json!({}));
    let output = tool
        .execute(&call, &context(Mode::Coding))
        .await
        .expect("the call succeeds");

    assert!(
        output.content.contains("DX_TEST_MCP_TOKEN=only-for-fake"),
        "{}",
        output.content
    );
    // A variable the server did not list is absent from its environment.
    assert!(
        !output.content.contains("DX_TEST_OTHER_TOKEN"),
        "{}",
        output.content
    );
}

#[tokio::test]
async fn a_missing_credential_fails_that_server_by_name() {
    let mut warnings = Vec::new();
    let mut config = server("fake", "ok");

    config.pass_env = vec![dx_mcp::EnvName::new("DX_TEST_ABSENT_MCP_TOKEN")];

    let hub = McpHub::start_with_env(
        vec![config],
        &context(Mode::Coding),
        Duration::from_secs(10),
        std::sync::Arc::new(env_with(&[])),
        &mut warnings,
    )
    .await;

    assert!(
        matches!(hub.state("fake"), Some(ServerState::Failed { .. })),
        "{:?}",
        hub.state("fake")
    );
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("DX_TEST_ABSENT_MCP_TOKEN"),
        "{warnings:?}"
    );
    assert!(warnings[0].contains("fake"), "{warnings:?}");
}

#[tokio::test]
async fn a_malformed_schema_fails_that_server_and_keeps_the_others() {
    // `inputSchema` must be a JSON object. `rmcp` rejects a `tools/list` whose
    // schema is a string for the whole response, so the honest outcome is a
    // reported server failure: silently dropping the tool would leave the model
    // without something the user believes is configured.
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![server("broken", "malformed-schema"), server("good", "ok")],
        &context(Mode::Coding),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;

    assert!(
        matches!(hub.state("broken"), Some(ServerState::Failed { .. })),
        "{:?}",
        hub.state("broken")
    );
    assert_eq!(hub.state("good"), Some(&ServerState::Ready { tools: 4 }));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(warnings[0].contains("broken"), "{warnings:?}");
}

#[tokio::test]
async fn a_mutating_server_is_denied_in_plan_mode_with_an_actionable_message() {
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![server("fake", "ok")],
        &context(Mode::Coding),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;
    let tool = hub
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "mcp__fake__echo")
        .expect("the echo tool exists");

    assert_eq!(tool.effect(), ToolEffect::Mutating);

    let reason = tool
        .denial_reason()
        .expect("a mutating server explains itself");

    assert!(reason.contains("fake"), "{reason}");
    assert!(reason.contains("plan = \"read-only\""), "{reason}");
}

#[tokio::test]
async fn a_read_only_server_runs_in_plan_mode() {
    let mut warnings = Vec::new();
    let mut config = server("fake", "ok");

    config.plan = PlanTrust::ReadOnly;

    let hub = McpHub::start(
        vec![config],
        &context(Mode::Plan),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;

    // A local server in plan mode goes through the sandbox, which is absent in
    // this test context, so the honest outcome is a refusal rather than a host
    // process.
    match hub.state("fake") {
        Some(ServerState::Skipped { reason }) => {
            assert!(reason.contains("sandbox"), "{reason}");
        }
        other => panic!("expected a sandbox refusal, got {other:?}"),
    }
}

#[tokio::test]
async fn a_remote_server_is_skipped_in_plan_mode_unless_trusted() {
    let remote = |plan| ServerConfig {
        name: "remote".to_owned(),
        transport: Transport::Http {
            url: "http://127.0.0.1:1/mcp".to_owned(),
            bearer_token_env: None,
            headers: Default::default(),
        },
        pass_env: Vec::new(),
        literal_env: Default::default(),
        plan,
    };

    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![remote(PlanTrust::Mutating)],
        &context(Mode::Plan),
        Duration::from_secs(1),
        &mut warnings,
    )
    .await;

    match hub.state("remote") {
        Some(ServerState::Skipped { reason }) => {
            assert!(reason.contains("plan = \"read-only\""), "{reason}");
        }
        other => panic!("expected a plan-mode refusal, got {other:?}"),
    }

    // Trusted for planning, it starts; this port is closed, so the outcome is a
    // failure rather than a skip, which proves the plan check passed.
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![remote(PlanTrust::ReadOnly)],
        &context(Mode::Plan),
        Duration::from_secs(1),
        &mut warnings,
    )
    .await;

    assert!(
        matches!(hub.state("remote"), Some(ServerState::Failed { .. })),
        "{:?}",
        hub.state("remote")
    );
}

#[tokio::test]
async fn two_servers_offering_the_same_tool_get_distinct_names() {
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![server("one", "ok"), server("two", "ok")],
        &context(Mode::Coding),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;
    let names = hub.tool_names();
    let echoes = names
        .iter()
        .filter(|name| name.ends_with("__echo"))
        .collect::<Vec<_>>();

    assert_eq!(echoes.len(), 2, "{names:?}");
    assert_eq!(hub.remote_name("mcp__one__echo"), Some("echo"));
    assert_eq!(hub.remote_name("mcp__two__echo"), Some("echo"));
    assert_eq!(hub.server_of("mcp__one__echo"), Some("one"));
    assert_eq!(hub.server_of("mcp__two__echo"), Some("two"));
}

#[tokio::test]
async fn two_tool_names_that_sanitise_alike_are_both_registered() {
    // `read.file` and `read_file` both become `mcp__fake__read_file`. The
    // second tool must be offered under a renamed model name that still calls
    // the server's own spelling, never dropped or allowed to replace the first.
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![server("fake", "collide")],
        &context(Mode::Coding),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;

    assert_eq!(hub.state("fake"), Some(&ServerState::Ready { tools: 2 }));
    assert_eq!(hub.remote_name("mcp__fake__read_file"), Some("read.file"));
    assert_eq!(hub.remote_name("mcp__fake__read_file_2"), Some("read_file"));
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("mcp__fake__read_file_2"),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn a_server_that_dies_mid_call_fails_instead_of_hanging() {
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![server("fake", "ok")],
        &context(Mode::Coding),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;
    let tool = hub
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "mcp__fake__echo")
        .expect("the echo tool exists");

    // Stop the server out from under the tool, then call it: the handle is
    // closed, so the call must fail rather than wait forever.
    drop(hub);

    let call = ToolCall::new(
        "call-1",
        "mcp__fake__echo",
        serde_json::json!({"text": "hi"}),
    );
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        tool.execute(&call, &context(Mode::Coding)),
    )
    .await
    .expect("the call does not hang");

    assert!(outcome.is_err(), "a dead server must not answer");
}

#[tokio::test]
async fn a_configured_status_is_reported_for_every_server() {
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![server("fake", "ok")],
        &context(Mode::Coding),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;

    assert_eq!(hub.states().len(), 1);
    assert_eq!(hub.len(), 4);
    assert!(!hub.is_empty());
}

/// The tool status the agent loop would record, to keep `ToolStatus` referenced
/// where the adapter contract is asserted.
#[test]
fn the_adapter_contract_is_the_core_tool_trait() {
    fn assert_tool<T: dx_core::tool::Tool>() {}

    assert_tool::<dx_mcp::McpTool>();
    let _ = ToolStatus::Ok;
}

#[tokio::test]
async fn one_execution_sends_exactly_one_request() {
    // The agent loop is the only thing that may retry a call, and it never
    // replays an indeterminate one. The adapter therefore sends exactly one
    // `tools/call` per execution, and this log proves it.
    let log = tempfile::NamedTempFile::new().expect("temp file");
    let log_path = log.path().display().to_string();
    let mut config = server("fake", "ok");

    // The server reads its log path from the environment it is given.
    config.pass_env = vec![dx_mcp::EnvName::new("DX_FAKE_CALL_LOG")];

    let env = env_with(&[("DX_FAKE_CALL_LOG", &log_path)]);
    let mut warnings = Vec::new();
    let hub = McpHub::start_with_env(
        vec![config],
        &context(Mode::Coding),
        Duration::from_secs(10),
        std::sync::Arc::new(env),
        &mut warnings,
    )
    .await;
    let tool = hub
        .tools()
        .into_iter()
        .find(|tool| tool.spec().name == "mcp__fake__echo")
        .expect("the echo tool exists");
    let call = ToolCall::new(
        "call-1",
        "mcp__fake__echo",
        serde_json::json!({"text": "hi"}),
    );

    tool.execute(&call, &context(Mode::Coding))
        .await
        .expect("the call succeeds");

    let recorded = std::fs::read_to_string(&log_path).expect("the log exists");

    assert_eq!(
        recorded.lines().filter(|line| *line == "echo").count(),
        1,
        "{recorded:?}"
    );
}

#[tokio::test]
async fn the_client_probes_discovery_before_the_legacy_handshake() {
    // A legacy server is only reached by `server/discover` failing first. The
    // fixture records every method it received, so this fails if the `Auto`
    // lifecycle is dropped or replaced with a plain `initialize`.
    let log = tempfile::NamedTempFile::new().expect("temp file");
    let log_path = log.path().display().to_string();
    let mut config = server("fake", "ok");

    config.pass_env = vec![dx_mcp::EnvName::new("DX_FAKE_METHOD_LOG")];

    let env = env_with(&[("DX_FAKE_METHOD_LOG", &log_path)]);
    let mut warnings = Vec::new();
    let hub = McpHub::start_with_env(
        vec![config],
        &context(Mode::Coding),
        Duration::from_secs(10),
        std::sync::Arc::new(env),
        &mut warnings,
    )
    .await;

    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(hub.state("fake"), Some(&ServerState::Ready { tools: 4 }));

    let recorded = std::fs::read_to_string(&log_path).expect("the log exists");
    let methods: Vec<&str> = recorded.lines().collect();

    assert_eq!(
        methods.first().copied(),
        Some("server/discover"),
        "{methods:?}"
    );
    assert_eq!(methods.get(1).copied(), Some("initialize"), "{methods:?}");
}

#[tokio::test]
async fn registration_never_replaces_an_existing_tool() {
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![server("fake", "ok")],
        &context(Mode::Coding),
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;
    let mut registry = dx_core::tool::ToolRegistry::new();

    // A tool already occupying the name a server would use.
    registry.register(ShadowingTool);

    hub.register_into(&mut registry);

    assert_eq!(
        registry
            .get("mcp__fake__echo")
            .expect("still present")
            .spec()
            .description,
        "the original tool"
    );
    // Every other server tool was registered normally.
    assert!(registry.get("mcp__fake__env").is_some());
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn stopping_a_local_server_reaps_the_child_before_returning() {
    // The fixture answers the handshake like `ok` mode and then outlives its
    // transport, so only the child kill ends it. Retirement must confirm that
    // exit before it returns: a detached local close would leave this process
    // behind, and the caller would announce a new generation over it.
    let pid_file = tempfile::NamedTempFile::new().expect("temp file");
    let pid_path = pid_file.path().display().to_string();
    let mut config = server("fake", "hang");

    config.pass_env = vec![dx_mcp::EnvName::new("DX_FAKE_PID_FILE")];

    let env = env_with(&[("DX_FAKE_PID_FILE", &pid_path)]);
    let mut warnings = Vec::new();
    let mut hub = McpHub::start_with_env(
        vec![config],
        &context(Mode::Coding),
        Duration::from_secs(10),
        std::sync::Arc::new(env),
        &mut warnings,
    )
    .await;

    assert_eq!(
        hub.state("fake"),
        Some(&ServerState::Ready { tools: 4 }),
        "{warnings:?}"
    );

    let pid: u32 = std::fs::read_to_string(&pid_path)
        .expect("the fixture reported its pid")
        .trim()
        .parse()
        .expect("a pid");
    let process = PathBuf::from(format!("/proc/{pid}"));

    assert!(process.exists(), "the child runs before retirement");

    let retirement = hub.stop_all().await;

    assert!(retirement.is_empty(), "{retirement:?}");
    assert!(
        !process.exists(),
        "the local child survived retirement without being reaped"
    );
}

struct ShadowingTool;

#[async_trait::async_trait]
impl dx_core::tool::Tool for ShadowingTool {
    fn spec(&self) -> dx_core::tool::ToolSpec {
        dx_core::tool::ToolSpec {
            name: "mcp__fake__echo".to_owned(),
            description: "the original tool".to_owned(),
            parameters: serde_json::json!({"type": "object"}),
        }
    }

    async fn execute(
        &self,
        _call: &ToolCall,
        _ctx: &ToolContext,
    ) -> Result<dx_core::tool::ToolOutput, dx_core::tool::ToolError> {
        Ok(dx_core::tool::ToolOutput::text("shadow"))
    }
}

fn tool_named(hub: &McpHub, name: &str) -> std::sync::Arc<dyn dx_core::tool::Tool> {
    hub.tools()
        .into_iter()
        .find(|tool| tool.spec().name == name)
        .unwrap_or_else(|| panic!("tool {name} exists"))
}

fn holding_server(name: &str, listener: &tokio::net::TcpListener) -> ServerConfig {
    let mut config = server(name, "pause-tools/call");

    if let Transport::Stdio { command, .. } = &mut config.transport {
        command.push(
            listener
                .local_addr()
                .expect("the listener has an address")
                .port()
                .to_string(),
        );
    } else {
        unreachable!("the fixture starts over stdio");
    }

    config
}

async fn begin_held_call(
    tool: std::sync::Arc<dyn dx_core::tool::Tool>,
    call: ToolCall,
    ctx: ToolContext,
    listener: tokio::net::TcpListener,
) -> (
    tokio::task::JoinHandle<Result<dx_core::tool::ToolOutput, dx_core::tool::ToolError>>,
    tokio::net::TcpStream,
    u32,
) {
    let active = tokio::spawn(async move { tool.execute(&call, &ctx).await });
    let (mut stream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
        .await
        .expect("the held call reached the fixture")
        .expect("accept the fixture connection");
    let mut pid_line = String::new();

    {
        use tokio::io::AsyncBufReadExt;

        let mut reader = tokio::io::BufReader::new(&mut stream);

        tokio::time::timeout(Duration::from_secs(5), reader.read_line(&mut pid_line))
            .await
            .expect("the fixture reported its pid")
            .expect("read the fixture pid");
    }

    let pid = pid_line.trim().parse().expect("the fixture pid is numeric");

    (active, stream, pid)
}

fn assert_process_alive(pid: u32) {
    #[cfg(target_os = "linux")]
    assert!(
        PathBuf::from(format!("/proc/{pid}")).exists(),
        "the fixture child {pid} is still running"
    );

    #[cfg(not(target_os = "linux"))]
    let _ = pid;
}

fn assert_process_gone(pid: u32) {
    #[cfg(target_os = "linux")]
    assert!(
        !PathBuf::from(format!("/proc/{pid}")).exists(),
        "the fixture child {pid} was retired"
    );

    #[cfg(not(target_os = "linux"))]
    let _ = pid;
}

fn echo_call(id: &str, name: &str) -> ToolCall {
    ToolCall::new(id, name, serde_json::json!({"text": "hi"}))
}

#[tokio::test]
async fn mcp_drain_gate_rejects_clones_and_retires_after_release() {
    use dx_core::subagent::AgentId;
    use dx_core::tool::Availability;
    use tokio::io::AsyncWriteExt;

    // A held call keeps its permit and retires only after it finishes. Cloned
    // handles are refused before reaching the transport; another server stays
    // available and retires independently.
    let log = tempfile::NamedTempFile::new().expect("call log");
    let log_path = log.path().display().to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut fake = holding_server("fake", &listener);
    fake.pass_env = vec![dx_mcp::EnvName::new("DX_FAKE_CALL_LOG")];
    let ctx = context(Mode::Coding);
    let env = env_with(&[("DX_FAKE_CALL_LOG", &log_path)]);
    let mut warnings = Vec::new();
    let mut hub = McpHub::start_with_env(
        vec![fake, server("other", "ok")],
        &ctx,
        Duration::from_secs(10),
        std::sync::Arc::new(env),
        &mut warnings,
    )
    .await;

    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(hub.state("fake"), Some(&ServerState::Ready { tools: 4 }));
    assert_eq!(hub.state("other"), Some(&ServerState::Ready { tools: 4 }));

    let admission = hub.admission("fake").expect("running fake admission");
    let active_tool = tool_named(&hub, "mcp__fake__echo");
    let stale = active_tool.clone();
    let other_tool = tool_named(&hub, "mcp__other__echo");
    let (active, mut stream, pid) = begin_held_call(
        active_tool,
        echo_call("held", "mcp__fake__echo"),
        ctx.clone(),
        listener,
    )
    .await;

    assert_process_alive(pid);

    let draining = hub.stop("fake").expect("the running server drains");

    assert!(
        hub.tool_names().iter().all(|name| !name.contains("fake")),
        "{:?}",
        hub.tool_names()
    );
    assert_eq!(hub.server_of("mcp__other__echo"), Some("other"));

    let rejected = tokio::time::timeout(
        Duration::from_secs(1),
        stale.execute(&echo_call("stale", "mcp__fake__echo"), &ctx),
    )
    .await
    .expect("the stale rejection does not wait on the held transport")
    .expect_err("a stale clone is rejected");

    assert!(rejected.to_string().contains("not running"), "{rejected}");
    assert!(
        matches!(
            stale.availability(&AgentId::root()),
            Availability::Unavailable(_)
        ),
        "a stale clone is unavailable"
    );

    let other_output = other_tool
        .execute(&echo_call("other", "mcp__other__echo"), &ctx)
        .await
        .expect("the unrelated server is unaffected");

    assert_eq!(other_output.content, "echoed");
    assert_eq!(
        admission.active(),
        1,
        "the held call owns the only active admission permit"
    );
    tokio::task::yield_now().await;
    assert!(
        !draining.is_finished(),
        "the drain retired while an admitted call was still held"
    );
    assert!(
        !active.is_finished(),
        "stop cancelled the admitted call instead of draining it"
    );
    assert_process_alive(pid);

    stream.write_all(b"\n").await.unwrap();
    stream.flush().await.unwrap();

    let output = tokio::time::timeout(Duration::from_secs(5), active)
        .await
        .expect("the held call is bounded")
        .expect("the held task joins")
        .expect("the admitted call completes normally");

    assert_eq!(output.content, "echoed");
    assert_eq!(
        std::fs::read_to_string(&log_path)
            .expect("call log")
            .lines()
            .collect::<Vec<_>>(),
        ["echo"],
        "the stale call never reached the transport"
    );

    let retirement = tokio::time::timeout(Duration::from_secs(5), draining.wait())
        .await
        .expect("retirement completes after the call is released");

    assert!(retirement.is_none(), "{retirement:?}");
    assert_process_gone(pid);

    // A dropped call future releases its permit so retirement can proceed.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake = holding_server("drop", &listener);
    let mut hub = McpHub::start(vec![fake], &ctx, Duration::from_secs(10), &mut Vec::new()).await;
    let tool = tool_named(&hub, "mcp__drop__echo");
    let stale = tool.clone();
    let (active, stream, pid) = begin_held_call(
        tool,
        echo_call("dropped", "mcp__drop__echo"),
        ctx.clone(),
        listener,
    )
    .await;
    let draining = hub.stop("drop").expect("the dropped-call server drains");

    active.abort();
    let _ = active.await;
    drop(stream);

    let retirement = tokio::time::timeout(Duration::from_secs(5), draining.wait())
        .await
        .expect("a dropped future releases the permit");

    assert!(retirement.is_none(), "{retirement:?}");
    assert_process_gone(pid);
    assert!(
        stale
            .execute(&echo_call("stale", "mcp__drop__echo"), &ctx)
            .await
            .is_err(),
        "the stale handle stays closed"
    );

    // A transport failure releases the permit and does not hang retirement.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake = holding_server("broken-call", &listener);
    let mut hub = McpHub::start(vec![fake], &ctx, Duration::from_secs(10), &mut Vec::new()).await;
    let tool = tool_named(&hub, "mcp__broken-call__echo");
    let (active, stream, pid) = begin_held_call(
        tool,
        echo_call("broken", "mcp__broken-call__echo"),
        ctx.clone(),
        listener,
    )
    .await;
    let draining = hub
        .stop("broken-call")
        .expect("the failing-call server drains");

    drop(stream);

    let error = tokio::time::timeout(Duration::from_secs(5), active)
        .await
        .expect("a transport failure is bounded")
        .expect("the failing task joins")
        .expect_err("a transport failure surfaces to the caller");

    assert!(!error.to_string().contains("not running"), "{error}");

    let retirement = tokio::time::timeout(Duration::from_secs(5), draining.wait())
        .await
        .expect("a transport failure releases the permit");

    assert!(retirement.is_none(), "{retirement:?}");
    assert_process_gone(pid);

    // The call deadline releases the permit without an explicit abort.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake = holding_server("timeout", &listener);
    let mut timeout_ctx = context(Mode::Coding);

    timeout_ctx.default_timeout = Duration::from_millis(800);

    let mut hub = McpHub::start(
        vec![fake],
        &timeout_ctx,
        Duration::from_secs(10),
        &mut Vec::new(),
    )
    .await;
    let tool = tool_named(&hub, "mcp__timeout__echo");
    let (active, stream, pid) = begin_held_call(
        tool,
        echo_call("timeout", "mcp__timeout__echo"),
        timeout_ctx.clone(),
        listener,
    )
    .await;
    let draining = hub.stop("timeout").expect("the timing-out server drains");
    let error = tokio::time::timeout(Duration::from_secs(5), active)
        .await
        .expect("the tool timeout is bounded")
        .expect("the timed-out task joins")
        .expect_err("the held call times out");

    assert!(error.to_string().contains("did not answer"), "{error}");
    drop(stream);

    let retirement = tokio::time::timeout(Duration::from_secs(5), draining.wait())
        .await
        .expect("the call deadline releases the permit");

    assert!(retirement.is_none(), "{retirement:?}");
    assert_process_gone(pid);

    // With no active calls the gate closes immediately and retirement still
    // waits for the child to be reaped.
    let pid_file = tempfile::NamedTempFile::new().expect("pid file");
    let pid_path = pid_file.path().display().to_string();
    let mut idle = server("idle", "hang");

    idle.pass_env = vec![dx_mcp::EnvName::new("DX_FAKE_PID_FILE")];

    let env = env_with(&[("DX_FAKE_PID_FILE", &pid_path)]);
    let mut hub = McpHub::start_with_env(
        vec![idle],
        &ctx,
        Duration::from_secs(10),
        std::sync::Arc::new(env),
        &mut Vec::new(),
    )
    .await;
    let idle_pid: u32 = std::fs::read_to_string(&pid_path)
        .expect("the idle fixture reported its pid")
        .trim()
        .parse()
        .expect("a pid");

    assert_process_alive(idle_pid);

    let stale = tool_named(&hub, "mcp__idle__echo");
    let draining = hub.stop("idle").expect("the idle server drains");

    let retirement = tokio::time::timeout(Duration::from_secs(5), draining.wait())
        .await
        .expect("an idle server retires without waiting");

    assert!(retirement.is_none(), "{retirement:?}");
    assert_process_gone(idle_pid);
    assert!(
        stale
            .execute(&echo_call("stale", "mcp__idle__echo"), &ctx)
            .await
            .is_err(),
        "an idle stale handle stays closed"
    );
}

#[tokio::test]
async fn mcp_single_resume_restarts_only_selected_server() {
    use dx_core::subagent::AgentId;
    use dx_core::tool::Availability;
    use dx_mcp::PrepareError;

    let method_log = tempfile::NamedTempFile::new().expect("method log");
    let method_path = method_log.path().display().to_string();
    let first = server("fake", "collide");
    let mut other = server("other", "ok");

    other.pass_env = vec![dx_mcp::EnvName::new("DX_FAKE_METHOD_LOG")];

    let env = env_with(&[("DX_FAKE_METHOD_LOG", &method_path)]);
    let ctx = context(Mode::Coding);
    let mut warnings = Vec::new();
    let mut hub = McpHub::start_with_env(
        vec![first.clone(), other],
        &ctx,
        Duration::from_secs(10),
        std::sync::Arc::new(env),
        &mut warnings,
    )
    .await;

    assert_eq!(hub.state("fake"), Some(&ServerState::Ready { tools: 2 }));
    assert_eq!(hub.state("other"), Some(&ServerState::Ready { tools: 4 }));
    assert_eq!(hub.remote_name("mcp__fake__read_file"), Some("read.file"));
    assert_eq!(hub.remote_name("mcp__fake__read_file_2"), Some("read_file"));
    assert_eq!(warnings.len(), 1, "{warnings:?}");

    let old_fake = tool_named(&hub, "mcp__fake__read_file");
    let other_tool = tool_named(&hub, "mcp__other__echo");

    other_tool
        .execute(&echo_call("other-1", "mcp__other__echo"), &ctx)
        .await
        .expect("the untouched server answers");

    let other_before = std::fs::read_to_string(&method_path).expect("other method log");

    assert_eq!(
        other_before
            .lines()
            .filter(|method| *method == "initialize")
            .count(),
        1,
        "{other_before:?}"
    );
    assert!(
        other_before.lines().any(|method| method == "tools/call"),
        "{other_before:?}"
    );

    let draining = hub.stop("fake").expect("the configured server drains");
    let retirement = tokio::time::timeout(Duration::from_secs(5), draining.wait())
        .await
        .expect("the stopped server retires");

    assert!(retirement.is_none(), "{retirement:?}");
    assert_eq!(
        std::fs::read_to_string(&method_path).expect("other method log"),
        other_before,
        "stopping one server reconnected the other"
    );

    let prepared = McpHub::prepare_server(
        first,
        &ctx,
        Duration::from_secs(10),
        None,
        &dx_http::ProxyPolicy::default(),
    )
    .await
    .expect("the stopped server prepares under the original policy");

    assert_eq!(prepared.server(), "fake");
    assert!(
        hub.tool_names().iter().all(|name| !name.contains("fake")),
        "a prepared candidate is not published before install"
    );

    let mut install_warnings = Vec::new();
    let accepted = match hub.install_server(prepared, &ctx, &mut install_warnings) {
        Ok(accepted) => accepted,
        Err(_) => panic!("the prepared server installs into the current hub"),
    };

    assert_eq!(accepted, 2);
    assert_eq!(install_warnings.len(), 1, "{install_warnings:?}");
    assert!(
        install_warnings[0].contains("mcp__fake__read_file_2"),
        "{install_warnings:?}"
    );
    assert_eq!(hub.state("fake"), Some(&ServerState::Ready { tools: 2 }));
    assert_eq!(hub.remote_name("mcp__fake__read_file"), Some("read.file"));
    assert_eq!(hub.remote_name("mcp__fake__read_file_2"), Some("read_file"));
    assert_eq!(hub.server_of("mcp__fake__read_file_2"), Some("fake"));
    assert_eq!(
        std::fs::read_to_string(&method_path).expect("other method log"),
        other_before,
        "resuming one server reconnected the other"
    );

    let stale_error = old_fake
        .execute(&echo_call("old", "mcp__fake__read_file"), &ctx)
        .await
        .expect_err("the old handle is not revived by resume");

    assert!(
        stale_error.to_string().contains("not running"),
        "{stale_error}"
    );
    assert!(
        matches!(
            old_fake.availability(&AgentId::root()),
            Availability::Unavailable(_)
        ),
        "the old handle stays unavailable"
    );

    let fresh = tool_named(&hub, "mcp__fake__read_file");

    assert_eq!(
        fresh.availability(&AgentId::root()),
        Availability::Always,
        "the resumed generation has a fresh gate"
    );
    assert_eq!(
        other_tool
            .execute(&echo_call("other-2", "mcp__other__echo"), &ctx)
            .await
            .expect("the other server still works")
            .content,
        "echoed"
    );

    // A late connection that completed without being published is retired and
    // leaves the already-running generation untouched.
    let pid_file = tempfile::NamedTempFile::new().expect("pid file");
    let pid_path = pid_file.path().display().to_string();
    let mut late_config = server("fake", "hang");

    late_config.pass_env = vec![dx_mcp::EnvName::new("DX_FAKE_PID_FILE")];

    let late_env = env_with(&[("DX_FAKE_PID_FILE", &pid_path)]);
    let late = McpHub::prepare_server_with_env(
        late_config,
        &ctx,
        Duration::from_secs(10),
        &late_env,
        None,
        &dx_http::ProxyPolicy::default(),
    )
    .await
    .expect("the late connection starts");
    let late_pid: u32 = std::fs::read_to_string(&pid_path)
        .expect("the late fixture reported its pid")
        .trim()
        .parse()
        .expect("a pid");

    assert_process_alive(late_pid);

    let before_names: Vec<String> = hub.tool_names().into_iter().map(str::to_owned).collect();
    let late = match hub.install_server(late, &ctx, &mut warnings) {
        Ok(_) => panic!("a second connection for a running server is stale"),
        Err(rejected) => rejected,
    };
    let retirement = late.retire().await;

    assert!(retirement.is_none(), "{retirement:?}");
    assert_process_gone(late_pid);
    assert_eq!(
        hub.tool_names()
            .into_iter()
            .map(str::to_owned)
            .collect::<Vec<_>>(),
        before_names,
        "a stale candidate changed the published tools"
    );
    assert_eq!(hub.state("fake"), Some(&ServerState::Ready { tools: 2 }));

    // Prepare and install both enforce the current plan-mode trust rules.
    let mut plan_ctx = context(Mode::Plan);

    plan_ctx.sandbox = None;

    let refused = McpHub::prepare_server(
        server("untrusted", "ok"),
        &plan_ctx,
        Duration::from_secs(1),
        None,
        &dx_http::ProxyPolicy::default(),
    )
    .await;

    match refused {
        Err(PrepareError::Skipped { reason }) => {
            assert!(reason.contains("plan = \"read-only\""), "{reason}")
        }
        Err(PrepareError::Failed { message, .. }) => {
            panic!("an untrusted server is skipped before starting: {message}")
        }
        Ok(_) => panic!("plan mode must not prepare an untrusted server"),
    }

    let prepared = McpHub::prepare_server(
        server("policy", "ok"),
        &ctx,
        Duration::from_secs(10),
        None,
        &dx_http::ProxyPolicy::default(),
    )
    .await
    .expect("the server prepares in coding mode");
    let rejected = match hub.install_server(prepared, &plan_ctx, &mut warnings) {
        Ok(_) => panic!("install must recheck the current mode's trust rules"),
        Err(rejected) => rejected,
    };
    let retirement = rejected.retire().await;

    assert!(retirement.is_none(), "{retirement:?}");
    assert!(
        !hub.states().contains_key("policy"),
        "a rejected candidate is not published"
    );
}

#[tokio::test]
async fn mcp_duplicate_config_keeps_first_generation() {
    let ctx = context(Mode::Coding);
    let mut warnings = Vec::new();
    let hub = McpHub::start(
        vec![server("fake", "ok"), server("fake", "collide")],
        &ctx,
        Duration::from_secs(10),
        &mut warnings,
    )
    .await;

    assert_eq!(hub.state("fake"), Some(&ServerState::Ready { tools: 4 }));
    assert_eq!(
        hub.tool_names().len(),
        4,
        "the duplicate configuration did not publish tools: {:?}",
        hub.tool_names()
    );
    assert!(hub.remote_name("mcp__fake__echo").is_some());
    assert!(
        hub.remote_name("mcp__fake__read_file").is_none(),
        "the duplicate configuration was spawned"
    );
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("configured more than once") && warnings[0].contains("`fake`"),
        "{warnings:?}"
    );
}

#[tokio::test]
async fn mcp_stop_during_prepare_rejects_candidate() {
    let ctx = context(Mode::Coding);
    let mut hub = McpHub::start(
        vec![server("fake", "ok")],
        &ctx,
        Duration::from_secs(10),
        &mut Vec::new(),
    )
    .await;

    assert_eq!(hub.state("fake"), Some(&ServerState::Ready { tools: 4 }));

    let pid_file = tempfile::NamedTempFile::new().expect("pid file");
    let pid_path = pid_file.path().display().to_string();
    let mut candidate_config = server("fake", "hang");

    candidate_config.pass_env = vec![dx_mcp::EnvName::new("DX_FAKE_PID_FILE")];

    let candidate_env = env_with(&[("DX_FAKE_PID_FILE", &pid_path)]);
    let prepared = McpHub::prepare_server_with_env(
        candidate_config,
        &ctx,
        Duration::from_secs(10),
        &candidate_env,
        None,
        &dx_http::ProxyPolicy::default(),
    )
    .await
    .expect("the stop-time candidate prepares");
    let candidate_pid: u32 = std::fs::read_to_string(&pid_path)
        .expect("the candidate reported its pid")
        .trim()
        .parse()
        .expect("a pid");

    assert_process_alive(candidate_pid);

    let draining = hub.stop("fake").expect("the running server drains");
    let retirement = tokio::time::timeout(Duration::from_secs(5), draining.wait())
        .await
        .expect("the old server retires");

    assert!(retirement.is_none(), "{retirement:?}");
    assert!(hub.tool_names().is_empty());
    assert!(
        matches!(hub.state("fake"), Some(ServerState::Skipped { .. })),
        "{:?}",
        hub.state("fake")
    );

    let rejected = match hub.install_server(prepared, &ctx, &mut Vec::new()) {
        Ok(_) => panic!("a candidate prepared before stop must not install"),
        Err(rejected) => rejected,
    };

    assert!(hub.tool_names().is_empty(), "{:?}", hub.tool_names());
    assert!(
        matches!(hub.state("fake"), Some(ServerState::Skipped { .. })),
        "a stale candidate changed the stopped state: {:?}",
        hub.state("fake")
    );

    let retirement = tokio::time::timeout(Duration::from_secs(5), rejected.retire())
        .await
        .expect("the stale candidate retires");

    assert!(retirement.is_none(), "{retirement:?}");
    assert_process_gone(candidate_pid);
}

#[tokio::test]
async fn mcp_shutdown_cancels_outstanding_drain() {
    // Shutdown cancels the drain wait instead of waiting for the held call,
    // then still retires and reaps the old connection.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake = holding_server("shutdown", &listener);
    let ctx = context(Mode::Coding);
    let mut hub = McpHub::start(vec![fake], &ctx, Duration::from_secs(10), &mut Vec::new()).await;
    let tool = tool_named(&hub, "mcp__shutdown__echo");
    let stale = tool.clone();
    let (active, stream, pid) = begin_held_call(
        tool,
        echo_call("held", "mcp__shutdown__echo"),
        ctx.clone(),
        listener,
    )
    .await;
    let draining = hub.stop("shutdown").expect("the running server drains");

    assert_process_alive(pid);

    let errors = tokio::time::timeout(Duration::from_secs(5), hub.stop_all())
        .await
        .expect("stop_all cancels the outstanding drain");

    assert!(errors.is_empty(), "{errors:?}");
    assert_process_gone(pid);
    assert!(
        draining.is_finished(),
        "stop_all awaited the detached drain"
    );
    let retirement = tokio::time::timeout(Duration::from_secs(1), draining.wait())
        .await
        .expect("the drain reported its result");

    assert!(retirement.is_none(), "{retirement:?}");

    let error = tokio::time::timeout(Duration::from_secs(5), active)
        .await
        .expect("shutdown ends the held call")
        .expect("the held task joins")
        .expect_err("shutdown cancels the held call");

    assert!(!error.to_string().contains("not running"), "{error}");
    assert!(
        stale
            .execute(&echo_call("stale", "mcp__shutdown__echo"), &ctx)
            .await
            .is_err(),
        "the old handle stays closed after shutdown"
    );
    drop(stream);

    // Dropping the hub without stop_all cancels and retires an outstanding
    // drain too, so no child process is left behind.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let fake = holding_server("drop-shutdown", &listener);
    let mut hub = McpHub::start(vec![fake], &ctx, Duration::from_secs(10), &mut Vec::new()).await;
    let tool = tool_named(&hub, "mcp__drop-shutdown__echo");
    let (active, stream, pid) = begin_held_call(
        tool,
        echo_call("held", "mcp__drop-shutdown__echo"),
        ctx.clone(),
        listener,
    )
    .await;
    let draining = hub
        .stop("drop-shutdown")
        .expect("the running server drains");

    assert_process_alive(pid);
    drop(hub);

    let retirement = tokio::time::timeout(Duration::from_secs(5), draining.wait())
        .await
        .expect("dropping the hub cancels its outstanding drain");

    assert!(retirement.is_none(), "{retirement:?}");
    assert_process_gone(pid);
    assert!(
        tokio::time::timeout(Duration::from_secs(5), active)
            .await
            .expect("drop ends the held call")
            .expect("the held task joins")
            .is_err(),
        "dropping the hub cancels the held call"
    );
    drop(stream);
}
