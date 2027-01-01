//! End-to-end tests for `dx acp` over stdio JSON-RPC.

mod support;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use support::{FakeServer, Reply, text_stream};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command as ProcessCommand};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::timeout;

const FRAME_TIMEOUT: Duration = Duration::from_secs(15);

struct Project {
    dir: TempDir,
    home: TempDir,
    base_url: String,
    trusted: bool,
}

impl Project {
    fn new(server: &FakeServer) -> Self {
        let dir = TempDir::new().expect("project dir");
        let home = TempDir::new().expect("home dir");

        std::fs::create_dir_all(dir.path().join(".dx")).expect("config dir");
        std::fs::write(
            dir.path().join(".dx/config.toml"),
            "[provider]\nmodel = \"litellm:vendor/test-model\"\n",
        )
        .expect("write config");

        Self {
            dir,
            home,
            base_url: server.litellm_base_url(),
            trusted: true,
        }
    }

    fn untrusted(mut self) -> Self {
        self.trusted = false;

        self
    }

    fn without_model(server: &FakeServer) -> Self {
        let project = Self::new(server);
        std::fs::write(project.dir.path().join(".dx/config.toml"), "").expect("write config");

        project
    }

    fn cwd(&self) -> String {
        self.dir
            .path()
            .to_str()
            .expect("project path is UTF-8")
            .to_owned()
    }

    fn state(&self) -> std::path::PathBuf {
        self.home.path().join("state/dx")
    }

    fn command(&self) -> ProcessCommand {
        let mut command = ProcessCommand::new(assert_cmd::cargo::cargo_bin("dx"));

        if self.trusted {
            command.arg("--trust-project");
        }

        command
            .arg("acp")
            .current_dir(self.dir.path())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("XDG_STATE_HOME", self.home.path().join("state"))
            .env("XDG_CACHE_HOME", self.home.path().join("cache"))
            .env("XDG_CONFIG_DIRS", self.home.path().join("xdg"))
            .env("LITELLM_API_KEY", "test-key")
            .env_remove("OPENROUTER_API_KEY")
            .env_remove("OPENCODE_GO_API_KEY")
            .env_remove("OPENAI_API_KEY")
            .env("LITELLM_BASE_URL", &self.base_url)
            .env("DX_LOG", "off")
            .env_remove("DX_TEST_CODEMODE_WORKER")
            .env_remove("DX_TEST_CODEMODE_PROBE")
            .env_remove("DX_MODEL")
            .env_remove("DX_MODE")
            .env_remove("NO_COLOR")
            .env_remove("RUST_LOG")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .kill_on_drop(true)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());

        for variable in [
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "NO_PROXY",
            "no_proxy",
        ] {
            command.env_remove(variable);
        }

        command
    }
}

struct AcpClient {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    stderr: Arc<Mutex<Vec<u8>>>,
    stderr_task: JoinHandle<()>,
}

impl AcpClient {
    fn spawn(command: &mut ProcessCommand) -> Self {
        let mut child = command.spawn().expect("spawn dx acp");
        let stdin = child.stdin.take().expect("stdin");
        let stdout = child.stdout.take().expect("stdout");
        let mut stderr = child.stderr.take().expect("stderr");
        let stderr_buffer = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&stderr_buffer);
        let stderr_task = tokio::spawn(async move {
            let mut chunk = [0_u8; 4096];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => sink
                        .lock()
                        .expect("stderr buffer")
                        .extend_from_slice(&chunk[..read]),
                }
            }
        });

        Self {
            child,
            stdin: Some(stdin),
            stdout: BufReader::new(stdout),
            stderr: stderr_buffer,
            stderr_task,
        }
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr.lock().expect("stderr buffer")).into_owned()
    }

    async fn send(&mut self, message: &Value) {
        let mut line = serde_json::to_vec(message).expect("serialize JSON-RPC");
        line.push(b'\n');
        let stdin = self.stdin.as_mut().expect("stdin open");
        stdin.write_all(&line).await.expect("write JSON-RPC");
        stdin.flush().await.expect("flush JSON-RPC");
    }

    async fn request(&mut self, id: u64, method: &str, params: Value) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .await;
    }

    async fn read_frame(&mut self) -> Value {
        let mut line = String::new();
        let read = match timeout(FRAME_TIMEOUT, self.stdout.read_line(&mut line)).await {
            Ok(Ok(read)) => read,
            Ok(Err(error)) => panic!("failed to read dx acp stdout: {error}"),
            Err(_) => panic!(
                "timed out waiting for an ACP frame; stderr: {}",
                self.stderr_text()
            ),
        };
        assert_ne!(
            read,
            0,
            "dx acp closed stdout before the expected frame; stderr: {}",
            self.stderr_text()
        );

        parse_frame(&line)
    }

    fn record_notification(frame: Value, notifications: &mut Vec<Value>) {
        assert_eq!(frame["jsonrpc"], "2.0", "{frame}");
        assert!(
            frame.get("method").is_some(),
            "unexpected frame while waiting for a response: {frame}"
        );
        assert!(
            frame.get("id").is_none(),
            "unexpected agent request frame: {frame}"
        );
        notifications.push(frame);
    }

    async fn read_until_response(&mut self, id: u64) -> (Value, Vec<Value>) {
        let mut notifications = Vec::new();

        loop {
            let frame = self.read_frame().await;

            if frame.get("id") == Some(&json!(id)) && frame.get("method").is_none() {
                return (frame, notifications);
            }

            Self::record_notification(frame, &mut notifications);
        }
    }

    async fn finish(self) -> (std::process::ExitStatus, String, Vec<Value>) {
        let Self {
            mut child,
            stdin,
            mut stdout,
            stderr,
            stderr_task,
        } = self;
        drop(stdin);

        let mut frames = Vec::new();
        loop {
            let mut line = String::new();
            let read = match timeout(FRAME_TIMEOUT, stdout.read_line(&mut line)).await {
                Ok(Ok(read)) => read,
                Ok(Err(error)) => panic!("failed to read dx acp stdout at shutdown: {error}"),
                Err(_) => panic!(
                    "dx acp did not close stdout after stdin EOF; stderr: {}",
                    String::from_utf8_lossy(&stderr.lock().expect("stderr buffer"))
                ),
            };

            if read == 0 {
                break;
            }

            frames.push(parse_frame(&line));
        }

        let status = timeout(FRAME_TIMEOUT, child.wait())
            .await
            .expect("dx acp did not exit after stdin EOF")
            .expect("wait for dx acp");
        timeout(FRAME_TIMEOUT, stderr_task)
            .await
            .expect("stderr drain finished")
            .expect("stderr drain task");
        let stderr = String::from_utf8_lossy(&stderr.lock().expect("stderr buffer")).into_owned();

        (status, stderr, frames)
    }
}

fn parse_frame(line: &str) -> Value {
    let frame: Value = serde_json::from_str(line.trim())
        .unwrap_or_else(|error| panic!("stdout is not JSON-RPC ({error}): {line:?}"));

    assert_eq!(frame["jsonrpc"], "2.0", "{frame}");
    assert!(
        frame.get("result").is_some()
            || frame.get("error").is_some()
            || frame.get("method").is_some(),
        "not a JSON-RPC frame: {frame}"
    );

    frame
}

fn assert_session_updates(notifications: &[Value]) {
    for frame in notifications {
        assert_eq!(frame["method"], "session/update", "{frame}");
    }
}

fn agent_message_text(notifications: &[Value]) -> String {
    notifications
        .iter()
        .filter(|frame| frame["params"]["update"]["sessionUpdate"] == "agent_message_chunk")
        .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
        .collect()
}

fn is_idle(frame: &Value, stop_reason: &str) -> bool {
    let update = &frame["params"]["update"];

    update["sessionUpdate"] == "state_update"
        && update["state"] == "idle"
        && update["stopReason"] == stop_reason
}

fn is_idle_end_turn(frame: &Value) -> bool {
    is_idle(frame, "end_turn")
}

fn is_current_mode(frame: &Value, mode_id: &str) -> bool {
    let update = &frame["params"]["update"];

    update["sessionUpdate"] == "current_mode_update" && update["currentModeId"] == mode_id
}

async fn wait_for_requests(server: &FakeServer, count: usize) {
    timeout(Duration::from_secs(10), async {
        while server.requests().len() < count {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {count} model request(s)"));
}

async fn read_until_notification<F>(client: &mut AcpClient, mut done: F) -> Vec<Value>
where
    F: FnMut(&Value) -> bool,
{
    let mut notifications = Vec::new();

    loop {
        let frame = client.read_frame().await;
        let matched = done(&frame);
        AcpClient::record_notification(frame, &mut notifications);

        if matched {
            return notifications;
        }
    }
}

fn user_message_ids(notifications: &[Value]) -> Vec<&str> {
    notifications
        .iter()
        .filter(|frame| frame["params"]["update"]["sessionUpdate"] == "user_message")
        .filter_map(|frame| frame["params"]["update"]["messageId"].as_str())
        .collect()
}

async fn initialize_v1(client: &mut AcpClient) -> Value {
    client
        .request(
            1,
            "initialize",
            json!({
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }),
        )
        .await;
    let (response, notifications) = client.read_until_response(1).await;

    assert!(notifications.is_empty(), "{notifications:?}");
    assert!(response.get("error").is_none(), "{response}");

    response
}

async fn initialize_v2(client: &mut AcpClient) -> Value {
    client
        .request(
            1,
            "initialize",
            json!({
                "protocolVersion": 2,
                "info": {"name": "test", "version": "1"},
                "capabilities": {}
            }),
        )
        .await;
    let (response, notifications) = client.read_until_response(1).await;

    assert!(notifications.is_empty(), "{notifications:?}");
    assert!(response.get("error").is_none(), "{response}");

    response
}

async fn new_session(client: &mut AcpClient, cwd: &str, extra: Value) -> (Value, Vec<Value>) {
    let mut params = json!({
        "cwd": cwd,
        "mcpServers": [],
        "additionalDirectories": []
    });
    params
        .as_object_mut()
        .expect("object")
        .extend(extra.as_object().expect("object").clone());

    client.request(2, "session/new", params).await;
    let (response, notifications) = client.read_until_response(2).await;
    assert_session_updates(&notifications);

    (response, notifications)
}

fn session_id(response: &Value) -> String {
    response["result"]["sessionId"]
        .as_str()
        .unwrap_or_else(|| panic!("missing sessionId: {response}"))
        .to_owned()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initialize_v1_negotiates_v1_and_keeps_stdout_jsonrpc_only() {
    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server);
    let mut client = AcpClient::spawn(&mut project.command());

    let response = initialize_v1(&mut client).await;
    assert_eq!(response["result"]["protocolVersion"], 1, "{response}");
    assert_eq!(response["result"]["agentInfo"]["name"], "dx", "{response}");

    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn initialize_v2_negotiates_v2_and_keeps_stdout_jsonrpc_only() {
    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server);
    let mut client = AcpClient::spawn(&mut project.command());

    let response = initialize_v2(&mut client).await;
    assert_eq!(response["result"]["protocolVersion"], 2, "{response}");
    assert_eq!(response["result"]["info"]["name"], "dx", "{response}");

    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v1_session_prompt_round_trip_and_close() {
    let server = FakeServer::start(vec![Reply::body(text_stream("world"))]).await;
    let project = Project::new(&server);
    let cwd = project.cwd();
    let mut client = AcpClient::spawn(&mut project.command());

    initialize_v1(&mut client).await;

    let (new_session, _) = new_session(&mut client, &cwd, json!({})).await;
    assert!(new_session.get("error").is_none(), "{new_session}");
    let id = session_id(&new_session);

    client
        .request(
            3,
            "session/prompt",
            json!({
                "sessionId": id,
                "prompt": [{"type": "text", "text": "hello"}]
            }),
        )
        .await;
    let (prompt, notifications) = client.read_until_response(3).await;
    assert_session_updates(&notifications);
    assert!(prompt.get("error").is_none(), "{prompt}");
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");
    assert!(
        agent_message_text(&notifications).contains("world"),
        "{notifications:?}"
    );
    assert_eq!(server.requests().len(), 1);
    assert_eq!(server.requests()[0].body["model"], "vendor/test-model");

    client
        .request(4, "session/close", json!({"sessionId": id}))
        .await;
    let (close, notifications) = client.read_until_response(4).await;
    assert_session_updates(&notifications);
    assert!(close.get("error").is_none(), "{close}");

    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_session_prompt_round_trip_and_close() {
    let server = FakeServer::start(vec![Reply::body(text_stream("world"))]).await;
    let project = Project::new(&server);
    let cwd = project.cwd();
    let mut client = AcpClient::spawn(&mut project.command());

    initialize_v2(&mut client).await;

    let (new_session, _) = new_session(&mut client, &cwd, json!({})).await;
    assert!(new_session.get("error").is_none(), "{new_session}");
    let id = session_id(&new_session);

    client
        .request(
            3,
            "session/prompt",
            json!({
                "sessionId": id,
                "prompt": [{"type": "text", "text": "hello"}]
            }),
        )
        .await;

    let mut response = None;
    let mut notifications = Vec::new();
    loop {
        let frame = client.read_frame().await;

        if response.is_none() && frame.get("id") == Some(&json!(3)) && frame.get("method").is_none()
        {
            response = Some(frame);
        } else {
            AcpClient::record_notification(frame, &mut notifications);
        }

        if response.is_some() && notifications.iter().any(is_idle_end_turn) {
            break;
        }
    }

    let prompt = response.expect("prompt response");
    assert_session_updates(&notifications);
    assert!(prompt.get("error").is_none(), "{prompt}");
    assert!(
        prompt["result"]["messageId"]
            .as_str()
            .is_some_and(|message_id| !message_id.is_empty()),
        "{prompt}"
    );
    assert!(
        agent_message_text(&notifications).contains("world"),
        "{notifications:?}"
    );
    assert!(
        notifications.iter().any(is_idle_end_turn),
        "{notifications:?}"
    );
    assert_eq!(server.requests().len(), 1);
    assert_eq!(server.requests()[0].body["model"], "vendor/test-model");

    client
        .request(4, "session/close", json!({"sessionId": id}))
        .await;
    let (close, notifications) = client.read_until_response(4).await;
    assert_session_updates(&notifications);
    assert!(close.get("error").is_none(), "{close}");

    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn untrusted_project_rejects_client_supplied_stdio_mcp_server() {
    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server).untrusted();
    let cwd = project.cwd();
    let mut client = AcpClient::spawn(&mut project.command());

    initialize_v1(&mut client).await;

    let (response, notifications) = new_session(
        &mut client,
        &cwd,
        json!({
            "mcpServers": [{
                "type": "stdio",
                "name": "probe",
                "command": "/bin/true",
                "args": [],
                "env": []
            }]
        }),
    )
    .await;
    assert!(notifications.is_empty(), "{notifications:?}");
    assert!(response.get("result").is_none(), "{response}");
    assert_eq!(response["error"]["code"], -32602, "{response}");
    let message = response["error"]["message"]
        .as_str()
        .unwrap_or_else(|| panic!("error response has no message: {response}"));
    assert!(message.contains("trusted project"), "{response}");

    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");
    let sessions = project.state().join("sessions");
    assert!(
        !sessions.exists()
            || std::fs::read_dir(&sessions)
                .expect("read sessions dir")
                .next()
                .is_none(),
        "an untrusted MCP server started a session"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v1_cancel_in_flight_turn_and_recover() {
    let gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(text_stream("interrupted")).with_gate(Arc::clone(&gate)),
        Reply::body(text_stream("after cancel")),
    ])
    .await;
    let project = Project::new(&server);
    let cwd = project.cwd();
    let mut client = AcpClient::spawn(&mut project.command());

    initialize_v1(&mut client).await;
    let (new_session, _) = new_session(&mut client, &cwd, json!({})).await;
    assert!(new_session.get("error").is_none(), "{new_session}");
    let id = session_id(&new_session);

    client
        .request(
            3,
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "first"}]}),
        )
        .await;
    wait_for_requests(&server, 1).await;
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": id}
        }))
        .await;
    let (cancelled, notifications) = client.read_until_response(3).await;
    assert_session_updates(&notifications);
    assert!(cancelled.get("error").is_none(), "{cancelled}");
    assert_eq!(
        cancelled["result"]["stopReason"], "cancelled",
        "{cancelled}"
    );

    client
        .request(
            4,
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "second"}]}),
        )
        .await;
    let (recovered, notifications) = client.read_until_response(4).await;
    assert_session_updates(&notifications);
    assert!(recovered.get("error").is_none(), "{recovered}");
    assert_eq!(recovered["result"]["stopReason"], "end_turn", "{recovered}");
    assert!(
        agent_message_text(&notifications).contains("after cancel"),
        "{notifications:?}"
    );
    assert_eq!(server.requests().len(), 2);

    client
        .request(5, "session/close", json!({"sessionId": id}))
        .await;
    let (close, _) = client.read_until_response(5).await;
    assert!(close.get("error").is_none(), "{close}");
    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_cancel_in_flight_turn_emits_cancelled_idle_and_recovers() {
    let gate = Arc::new(Notify::new());
    let server = FakeServer::start(vec![
        Reply::body(text_stream("interrupted")).with_gate(Arc::clone(&gate)),
        Reply::body(text_stream("after cancel")),
    ])
    .await;
    let project = Project::new(&server);
    let cwd = project.cwd();
    let mut client = AcpClient::spawn(&mut project.command());

    initialize_v2(&mut client).await;
    let (new_session, _) = new_session(&mut client, &cwd, json!({})).await;
    assert!(new_session.get("error").is_none(), "{new_session}");
    let id = session_id(&new_session);

    client
        .request(
            3,
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "first"}]}),
        )
        .await;
    let (accepted, mut notifications) = client.read_until_response(3).await;
    assert_session_updates(&notifications);
    assert!(accepted.get("error").is_none(), "{accepted}");
    assert!(
        accepted["result"]["messageId"]
            .as_str()
            .is_some_and(|message_id| !message_id.is_empty()),
        "{accepted}"
    );

    wait_for_requests(&server, 1).await;
    client
        .send(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": {"sessionId": id}
        }))
        .await;
    notifications
        .extend(read_until_notification(&mut client, |frame| is_idle(frame, "cancelled")).await);
    assert_session_updates(&notifications);
    assert!(
        notifications
            .iter()
            .any(|frame| is_idle(frame, "cancelled")),
        "{notifications:?}"
    );

    client
        .request(
            4,
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "second"}]}),
        )
        .await;
    let (recovered, mut notifications) = client.read_until_response(4).await;
    notifications.extend(read_until_notification(&mut client, is_idle_end_turn).await);
    assert_session_updates(&notifications);
    assert!(recovered.get("error").is_none(), "{recovered}");
    let message_id = recovered["result"]["messageId"]
        .as_str()
        .expect("prompt response message id");
    assert!(
        user_message_ids(&notifications).contains(&message_id),
        "user message update missing response message id {message_id}: {notifications:?}"
    );
    assert!(
        agent_message_text(&notifications).contains("after cancel"),
        "{notifications:?}"
    );
    assert_eq!(server.requests().len(), 2);

    client
        .request(5, "session/close", json!({"sessionId": id}))
        .await;
    let (close, _) = client.read_until_response(5).await;
    assert!(close.get("error").is_none(), "{close}");
    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v1_session_list_load_replays_history_and_eof_closes_cleanly() {
    let server = FakeServer::start(vec![Reply::body(text_stream("remembered reply"))]).await;
    let project = Project::new(&server);
    let cwd = project.cwd();

    let mut client = AcpClient::spawn(&mut project.command());
    initialize_v1(&mut client).await;
    let (new_session, _) = new_session(&mut client, &cwd, json!({})).await;
    assert!(new_session.get("error").is_none(), "{new_session}");
    let id = session_id(&new_session);

    client
        .request(
            3,
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "remember this"}]}),
        )
        .await;
    let (prompt, notifications) = client.read_until_response(3).await;
    assert_session_updates(&notifications);
    assert!(prompt.get("error").is_none(), "{prompt}");
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");
    assert!(
        agent_message_text(&notifications).contains("remembered reply"),
        "{notifications:?}"
    );

    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");

    let mut client = AcpClient::spawn(&mut project.command());
    initialize_v1(&mut client).await;

    client.request(2, "session/list", json!({"cwd": cwd})).await;
    let (list, notifications) = client.read_until_response(2).await;
    assert!(notifications.is_empty(), "{notifications:?}");
    assert!(list.get("error").is_none(), "{list}");
    let expected_cwd = std::fs::canonicalize(project.dir.path()).expect("canonical cwd");
    let expected_cwd = expected_cwd.to_str().expect("cwd is UTF-8");
    let sessions = list["result"]["sessions"]
        .as_array()
        .unwrap_or_else(|| panic!("missing sessions: {list}"));
    assert!(
        sessions
            .iter()
            .any(|session| session["sessionId"] == id && session["cwd"] == expected_cwd),
        "session {id} not listed for {expected_cwd}: {list}"
    );

    client
        .request(
            3,
            "session/load",
            json!({
                "sessionId": id,
                "cwd": cwd,
                "mcpServers": [],
                "additionalDirectories": []
            }),
        )
        .await;
    let (load, notifications) = client.read_until_response(3).await;
    assert!(load.get("error").is_none(), "{load}");
    assert_session_updates(&notifications);
    let replayed_user = notifications
        .iter()
        .filter(|frame| frame["params"]["update"]["sessionUpdate"] == "user_message_chunk")
        .filter_map(|frame| frame["params"]["update"]["content"]["text"].as_str())
        .collect::<String>();
    assert!(
        replayed_user.contains("remember this"),
        "user prompt not replayed: {notifications:?}"
    );
    assert!(
        agent_message_text(&notifications).contains("remembered reply"),
        "assistant reply not replayed: {notifications:?}"
    );

    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert_session_updates(&rest);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v1_set_mode_updates_mode_and_invalid_options_are_errors() {
    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server);
    let cwd = project.cwd();
    let mut client = AcpClient::spawn(&mut project.command());

    initialize_v1(&mut client).await;
    let (new_session, _) = new_session(&mut client, &cwd, json!({})).await;
    assert!(new_session.get("error").is_none(), "{new_session}");
    let id = session_id(&new_session);
    assert_eq!(new_session["result"]["modes"]["currentModeId"], "coding");
    let options = new_session["result"]["configOptions"]
        .as_array()
        .unwrap_or_else(|| panic!("missing configOptions: {new_session}"));
    assert!(
        options.iter().any(|option| {
            option["id"] == "mode"
                && option["category"] == "mode"
                && option["currentValue"] == "coding"
        }),
        "missing mode config: {new_session}"
    );

    client
        .request(
            3,
            "session/set_mode",
            json!({"sessionId": id, "modeId": "plan"}),
        )
        .await;
    let (mode, mut notifications) = client.read_until_response(3).await;
    assert!(mode.get("error").is_none(), "set_mode failed: {mode}");
    if !notifications
        .iter()
        .any(|frame| is_current_mode(frame, "plan"))
    {
        notifications.extend(
            read_until_notification(&mut client, |frame| is_current_mode(frame, "plan")).await,
        );
    }
    assert!(
        notifications
            .iter()
            .any(|frame| is_current_mode(frame, "plan")),
        "mode update missing: {notifications:?}"
    );

    client
        .request(
            7,
            "session/set_config_option",
            json!({"sessionId": id, "configId": "mode", "value": "coding"}),
        )
        .await;
    let (selected, _) = client.read_until_response(7).await;
    let options = selected["result"]["configOptions"]
        .as_array()
        .unwrap_or_else(|| panic!("missing configOptions: {selected}"));
    assert!(
        options
            .iter()
            .any(|option| { option["id"] == "mode" && option["currentValue"] == "coding" }),
        "mode switch failed: {selected}"
    );

    client
        .request(
            4,
            "session/set_mode",
            json!({"sessionId": id, "modeId": "invalid-mode"}),
        )
        .await;
    let (invalid_mode, _) = client.read_until_response(4).await;
    assert_eq!(invalid_mode["error"]["code"], -32602, "{invalid_mode}");

    client
        .request(
            5,
            "session/set_config_option",
            json!({"sessionId": id, "configId": "unknown", "value": "x"}),
        )
        .await;
    let (invalid_option, _) = client.read_until_response(5).await;
    assert_eq!(invalid_option["error"]["code"], -32602, "{invalid_option}");

    client
        .request(6, "session/close", json!({"sessionId": id}))
        .await;
    let (close, _) = client.read_until_response(6).await;
    assert!(close.get("error").is_none(), "{close}");
    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_set_mode_config_option_and_invalid_options_are_errors() {
    let server = FakeServer::start(vec![]).await;
    let project = Project::new(&server);
    let cwd = project.cwd();
    let mut client = AcpClient::spawn(&mut project.command());

    initialize_v2(&mut client).await;
    let (new_session, _) = new_session(&mut client, &cwd, json!({})).await;
    assert!(new_session.get("error").is_none(), "{new_session}");
    let id = session_id(&new_session);
    let initial_options = new_session["result"]["configOptions"]
        .as_array()
        .unwrap_or_else(|| panic!("missing configOptions: {new_session}"));
    assert!(
        initial_options
            .iter()
            .any(|option| option["configId"] == "mode" && option["currentValue"] == "coding"),
        "initial mode option missing: {new_session}"
    );

    client
        .request(
            3,
            "session/set_config_option",
            json!({
                "sessionId": id,
                "configId": "mode",
                "type": "id",
                "value": "plan"
            }),
        )
        .await;
    let (mode, notifications) = client.read_until_response(3).await;
    assert_session_updates(&notifications);
    assert!(
        mode.get("error").is_none(),
        "set_config_option failed: {mode}"
    );
    let options = mode["result"]["configOptions"]
        .as_array()
        .unwrap_or_else(|| panic!("missing configOptions: {mode}"));
    assert!(
        options
            .iter()
            .any(|option| option["configId"] == "mode" && option["currentValue"] == "plan"),
        "mode config option did not switch to plan: {mode}"
    );

    client
        .request(
            4,
            "session/set_config_option",
            json!({
                "sessionId": id,
                "configId": "mode",
                "type": "id",
                "value": "invalid-mode"
            }),
        )
        .await;
    let (invalid_mode, _) = client.read_until_response(4).await;
    assert_eq!(invalid_mode["error"]["code"], -32602, "{invalid_mode}");

    client
        .request(
            5,
            "session/set_config_option",
            json!({
                "sessionId": id,
                "configId": "unknown",
                "type": "id",
                "value": "x"
            }),
        )
        .await;
    let (invalid_option, _) = client.read_until_response(5).await;
    assert_eq!(invalid_option["error"]["code"], -32602, "{invalid_option}");

    client
        .request(6, "session/close", json!({"sessionId": id}))
        .await;
    let (close, _) = client.read_until_response(6).await;
    assert!(close.get("error").is_none(), "{close}");
    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn trusted_client_stdio_mcp_accepts_standard_env_without_leaking_secrets() {
    let server = FakeServer::start(vec![Reply::body(text_stream("mcp ok"))]).await;
    let project = Project::new(&server);
    std::fs::write(
        project.dir.path().join(".dx/config.toml"),
        "[provider]\nmodel = \"litellm:vendor/test-model\"\n[mcp]\nstartup_timeout_ms = 1000\n",
    )
    .expect("write config");
    let cwd = project.cwd();
    let secret = "dx-test-client-secret-9f8e7d6c";
    let path = std::env::var("PATH").expect("PATH is set for test processes");
    let mut client = AcpClient::spawn(&mut project.command());

    initialize_v1(&mut client).await;
    let (new_response, mut recorded) = new_session(
        &mut client,
        &cwd,
        json!({
            "mcpServers": [{
                "type": "stdio",
                "name": "probe",
                "command": "/bin/true",
                "args": [],
                "env": [
                    {"name": "PATH", "value": path},
                    {"name": "HOME", "value": "/home/tester"},
                    {"name": "TMPDIR", "value": "/tmp"},
                    {"name": "DX_TEST_CLIENT_SECRET", "value": secret}
                ]
            }]
        }),
    )
    .await;
    assert!(new_response.get("error").is_none(), "{new_response}");
    recorded.push(new_response.clone());
    let id = session_id(&new_response);

    client
        .request(
            3,
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "hello"}]}),
        )
        .await;
    let (prompt, notifications) = client.read_until_response(3).await;
    assert_session_updates(&notifications);
    assert!(prompt.get("error").is_none(), "{prompt}");
    assert_eq!(prompt["result"]["stopReason"], "end_turn", "{prompt}");
    assert!(
        agent_message_text(&notifications).contains("mcp ok"),
        "{notifications:?}"
    );
    recorded.extend(notifications);
    recorded.push(prompt);

    client
        .request(4, "session/close", json!({"sessionId": id}))
        .await;
    let (close, notifications) = client.read_until_response(4).await;
    assert!(close.get("error").is_none(), "{close}");
    recorded.extend(notifications);
    recorded.push(close);
    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");
    recorded.extend(rest);

    let mut stdout = String::new();
    for frame in &recorded {
        stdout.push_str(&serde_json::to_string(frame).expect("serialize frame"));
        stdout.push('\n');
    }
    assert!(
        !stdout.contains(secret),
        "secret leaked on stdout: {stdout}"
    );
    assert!(
        !stderr.contains(secret),
        "secret leaked on stderr: {stderr}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_failed_prompt_without_model_recovers_with_aligned_message_id() {
    let server = FakeServer::start(vec![Reply::body(text_stream("recovered"))]).await;
    let project = Project::without_model(&server);
    let cwd = project.cwd();
    let mut client = AcpClient::spawn(&mut project.command());

    initialize_v2(&mut client).await;
    let (new_session, _) = new_session(&mut client, &cwd, json!({})).await;
    assert!(new_session.get("error").is_none(), "{new_session}");
    let id = session_id(&new_session);
    let initial_options = new_session["result"]["configOptions"]
        .as_array()
        .unwrap_or_else(|| panic!("missing configOptions: {new_session}"));
    assert!(
        !initial_options
            .iter()
            .any(|option| option["configId"] == "model"),
        "model option must be omitted without a selected model: {new_session}"
    );

    client
        .request(
            3,
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "before model"}]}),
        )
        .await;
    let (failed, notifications) = client.read_until_response(3).await;
    assert_session_updates(&notifications);
    assert!(failed.get("result").is_none(), "{failed}");
    assert!(failed.get("error").is_some(), "{failed}");

    client
        .request(
            4,
            "session/set_config_option",
            json!({
                "sessionId": id,
                "configId": "model",
                "type": "id",
                "value": "litellm:vendor/test-model"
            }),
        )
        .await;
    let (selected, notifications) = client.read_until_response(4).await;
    assert_session_updates(&notifications);
    assert!(selected.get("error").is_none(), "{selected}");
    let options = selected["result"]["configOptions"]
        .as_array()
        .unwrap_or_else(|| panic!("missing configOptions: {selected}"));
    assert!(
        options.iter().any(|option| {
            option["configId"] == "model" && option["currentValue"] == "litellm:vendor/test-model"
        }),
        "selected model option missing: {selected}"
    );

    client
        .request(
            5,
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "after model"}]}),
        )
        .await;
    let (recovered, mut notifications) = client.read_until_response(5).await;
    notifications.extend(read_until_notification(&mut client, is_idle_end_turn).await);
    assert_session_updates(&notifications);
    assert!(recovered.get("error").is_none(), "{recovered}");
    let message_id = recovered["result"]["messageId"]
        .as_str()
        .expect("prompt response message id");
    assert!(
        user_message_ids(&notifications).contains(&message_id),
        "user message update missing response message id {message_id}: {notifications:?}"
    );
    assert!(
        agent_message_text(&notifications).contains("recovered"),
        "{notifications:?}"
    );

    client
        .request(6, "session/close", json!({"sessionId": id}))
        .await;
    let (close, _) = client.read_until_response(6).await;
    assert!(close.get("error").is_none(), "{close}");
    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v1_failed_prompt_without_model_recovers() {
    let server = FakeServer::start(vec![Reply::body(text_stream("recovered"))]).await;
    let project = Project::without_model(&server);
    let cwd = project.cwd();
    let mut client = AcpClient::spawn(&mut project.command());

    initialize_v1(&mut client).await;
    let (new_session, _) = new_session(&mut client, &cwd, json!({})).await;
    assert!(new_session.get("error").is_none(), "{new_session}");
    let id = session_id(&new_session);
    let initial_options = new_session["result"]["configOptions"]
        .as_array()
        .unwrap_or_else(|| panic!("missing configOptions: {new_session}"));
    assert!(
        !initial_options.iter().any(|option| option["id"] == "model"),
        "model option must be omitted without a selected model: {new_session}"
    );

    client
        .request(
            3,
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "before model"}]}),
        )
        .await;
    let (failed, notifications) = client.read_until_response(3).await;
    assert_session_updates(&notifications);
    assert!(failed.get("result").is_none(), "{failed}");
    assert!(failed.get("error").is_some(), "{failed}");

    client
        .request(
            4,
            "session/set_config_option",
            json!({
                "sessionId": id,
                "configId": "model",
                "value": "litellm:vendor/test-model"
            }),
        )
        .await;
    let (selected, notifications) = client.read_until_response(4).await;
    assert_session_updates(&notifications);
    assert!(selected.get("error").is_none(), "{selected}");
    let options = selected["result"]["configOptions"]
        .as_array()
        .unwrap_or_else(|| panic!("missing configOptions: {selected}"));
    assert!(
        options.iter().any(|option| {
            option["id"] == "model" && option["currentValue"] == "litellm:vendor/test-model"
        }),
        "selected model option missing: {selected}"
    );

    client
        .request(
            5,
            "session/prompt",
            json!({"sessionId": id, "prompt": [{"type": "text", "text": "after model"}]}),
        )
        .await;
    let (recovered, notifications) = client.read_until_response(5).await;
    assert_session_updates(&notifications);
    assert!(recovered.get("error").is_none(), "{recovered}");
    assert_eq!(recovered["result"]["stopReason"], "end_turn", "{recovered}");
    assert!(
        agent_message_text(&notifications).contains("recovered"),
        "{notifications:?}"
    );

    client
        .request(6, "session/close", json!({"sessionId": id}))
        .await;
    let (close, _) = client.read_until_response(6).await;
    assert!(close.get("error").is_none(), "{close}");
    let (status, stderr, rest) = client.finish().await;
    assert!(status.success(), "stderr: {stderr}");
    assert!(rest.is_empty(), "unexpected trailing frames: {rest:?}");
}
