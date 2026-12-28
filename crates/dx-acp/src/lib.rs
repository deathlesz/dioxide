//! Agent Client Protocol frontend for dx.
//!
//! The crate owns protocol negotiation, session lifecycle, event translation,
//! and question routing. It drives `dx-session` through its typed handle and
//! consumes the single ordered session event stream; it does not implement an
//! agent loop, tools, journals, or policy.

mod config_options;
mod content;
mod errors;
mod mcp;
mod prompts;
mod protocol;
mod pump;
mod question;
mod server;
mod session;
mod startup;
mod updates;

use std::sync::Arc;

use agent_client_protocol::{ConnectTo, Stdio};

pub use server::AcpOptions;

/// Serve ACP over stdio until the client closes the connection or it fails.
///
/// Stdout carries only the JSON-RPC transport. Diagnostics and warnings go to
/// stderr. Every open dx session is shut down before this returns.
pub async fn run(options: AcpOptions) -> Result<(), String> {
    let server = Arc::new(server::Server::new(options));
    let agent = protocol::router(server.clone());
    let result = agent.connect_to(Stdio::new()).await;

    server.shutdown_all().await;

    result.map_err(|error| format!("ACP connection failed: {error}"))
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use agent_client_protocol::{ByteStreams, ConnectTo};
    use dx_session::state::StatePaths;
    use serde_json::{Value, json};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream};
    use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

    use super::*;

    struct Peer {
        server: Arc<server::Server>,
        writer: Option<DuplexStream>,
        reader: BufReader<DuplexStream>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Peer {
        fn connect(options: AcpOptions) -> Self {
            let server = Arc::new(server::Server::new(options));
            let agent = protocol::router(server.clone());
            let (writer, sdk_reader) = tokio::io::duplex(64 * 1024);
            let (sdk_writer, reader) = tokio::io::duplex(64 * 1024);
            let transport = ByteStreams::new(sdk_writer.compat_write(), sdk_reader.compat());
            let task = tokio::spawn(async move {
                let _ = agent.connect_to(transport).await;
            });

            Self {
                server,
                writer: Some(writer),
                reader: BufReader::new(reader),
                task,
            }
        }

        async fn send(&mut self, value: &Value) {
            let mut bytes = serde_json::to_vec(value).expect("test JSON");
            bytes.push(b'\n');
            let writer = self.writer.as_mut().expect("writer");
            writer.write_all(&bytes).await.expect("write");
            writer.flush().await.expect("flush");
        }

        async fn receive(&mut self) -> Value {
            let mut line = String::new();
            let read =
                tokio::time::timeout(Duration::from_secs(5), self.reader.read_line(&mut line))
                    .await
                    .expect("timed out waiting for a frame")
                    .expect("read frame");
            assert_ne!(read, 0, "connection closed before the expected frame");
            serde_json::from_str(line.trim()).expect("valid JSON frame")
        }

        async fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
            self.send(&json!({"jsonrpc":"2.0", "id":id, "method":method, "params":params}))
                .await;
            loop {
                let frame = self.receive().await;
                if frame["id"] == id {
                    return frame;
                }
            }
        }

        async fn finish(mut self) {
            self.writer.take();
            let result = tokio::time::timeout(Duration::from_secs(5), self.task)
                .await
                .expect("router finished after EOF");
            assert!(result.is_ok(), "router task panicked");
        }
    }

    fn options(dir: &tempfile::TempDir) -> AcpOptions {
        let root = dir.path().join("state");
        AcpOptions {
            paths: StatePaths {
                sessions: root.join("sessions"),
                usage: root.join("usage"),
                root,
            },
            config: None,
            model: None,
            mode: None,
            trust_project: false,
        }
    }

    async fn initialized_peer(dir: &tempfile::TempDir, version: u8) -> Peer {
        let mut peer = Peer::connect(options(dir));
        let init = if version == 1 {
            json!({"protocolVersion":1, "clientCapabilities":{}})
        } else {
            json!({"protocolVersion":2, "info":{"name":"test","version":"1"}, "capabilities":{}})
        };
        let response = peer.request(1, "initialize", init).await;
        assert_eq!(response["result"]["protocolVersion"], version, "{response}");
        peer
    }

    async fn open_session(
        peer: &mut Peer,
        id: u64,
        cwd: &std::path::Path,
    ) -> (String, std::fs::File) {
        let response = peer
            .request(id, "session/new", json!({"cwd":cwd, "mcpServers":[]}))
            .await;
        let sid = response["result"]["sessionId"]
            .as_str()
            .unwrap_or_else(|| panic!("{response}"));
        let lock =
            std::fs::File::open(peer.server.options.paths.session_dir(sid).join("lock")).unwrap();
        assert!(matches!(
            lock.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        (sid.to_owned(), lock)
    }

    const PNG: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    fn image(data: &str) -> Value {
        json!({"type":"image", "data":data, "mimeType":"image/png"})
    }

    async fn send_prompt(peer: &mut Peer, id: u64, params: Value) {
        peer.send(&json!({"jsonrpc":"2.0", "id":id, "method":"session/prompt", "params":params}))
            .await;
    }

    async fn wait_until(mut ready: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while !ready() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("prompt worker reached barrier");
    }

    fn write_listing_journal(paths: &StatePaths, id: &str, project: &std::path::Path, at: u64) {
        let dir = paths.sessions.join(id);
        std::fs::create_dir_all(&dir).unwrap();
        let mut lines = vec![
            json!({
                "v": 1,
                "at": at,
                "kind": "header",
                "session_id": id,
                "project_root": project.to_string_lossy(),
                "created_at": at,
                "model": null,
                "mode": "coding"
            })
            .to_string(),
        ];

        for index in 0..24 {
            lines.push(
                json!({
                    "v": 1,
                    "at": at + index,
                    "kind": "message",
                    "message": {
                        "role": "user",
                        "content": [{
                            "kind": "text",
                            "text": format!("history message {index} with enough padding to decode")
                        }]
                    }
                })
                .to_string(),
            );
        }

        std::fs::write(dir.join("journal.jsonl"), format!("{}\n", lines.join("\n"))).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_list_and_cancel_do_not_wait_for_the_history_scan() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let mut peer = initialized_peer(&dir, 1).await;
        let (sid, _) = open_session(&mut peer, 2, &project).await;
        let session = peer.server.get_session(&sid).unwrap();

        for index in 0..256u64 {
            write_listing_journal(
                &peer.server.options.paths,
                &format!("history-{index:04}"),
                &project,
                100 + index * 100,
            );
        }

        let order = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let listed = {
            let server = peer.server.clone();
            let project = project.clone();
            let order = order.clone();
            async move {
                let rows = session::list_sessions(&server, Some(&project), false)
                    .await
                    .unwrap();
                order.lock().unwrap().push("list");
                rows
            }
        };
        let cancel = {
            let session = session.clone();
            let order = order.clone();
            async move {
                session.cancel_session().await;
                order.lock().unwrap().push("cancel");
            }
        };

        let (rows, ()) = tokio::join!(listed, cancel);

        assert_eq!(*order.lock().unwrap(), ["cancel", "list"]);
        assert_eq!(rows.len(), 256);
        assert_eq!(rows.first().unwrap().id, "history-0255");
        assert_eq!(rows.last().unwrap().id, "history-0000");
        peer.finish().await;
    }

    #[tokio::test]
    async fn image_admission_rejects_oversize_and_full_queue_behind_blocked_turn() {
        for version in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join(".dx")).unwrap();
            std::fs::write(
                dir.path().join(".dx/config.toml"),
                format!("[ui]\nmax_image_encoded_bytes = {}", PNG.len()),
            )
            .unwrap();
            let mut peer = initialized_peer(&dir, version).await;
            let (sid, _) = open_session(&mut peer, 2, dir.path()).await;
            let session = peer.server.get_session(&sid).unwrap();
            let gate = session.submit_gate.lock().await;
            send_prompt(
                &mut peer,
                3,
                json!({"sessionId":sid,"prompt":[{"type":"text","text":"blocked"}]}),
            )
            .await;
            wait_until(|| session.prompt.lock().unwrap().active).await;

            let oversized = image(&"A".repeat(PNG.len() + 4));
            let error = peer
                .request(
                    4,
                    "session/prompt",
                    json!({"sessionId":sid,"prompt":[oversized]}),
                )
                .await;
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("size limit"),
                "{error}"
            );

            let mut params = json!({"sessionId":sid,"prompt":vec![image(PNG);4]});
            if version == 2 {
                params["idempotencyKey"] = json!("original");
            }
            send_prompt(&mut peer, 5, params.clone()).await;
            wait_until(|| !session.prompt.lock().unwrap().queue.is_empty()).await;
            if version == 2 {
                params["prompt"] = json!([oversized]);
                send_prompt(&mut peer, 6, params).await;
                wait_until(|| {
                    let state = session.prompt.lock().unwrap();
                    matches!(state.idempotency.get("original"), Some(session::KeyedPrompt::Pending { inserted }) if inserted.receiver_count() > 0)
                }).await;
            }
            send_prompt(&mut peer, 7, json!({"sessionId":sid,"prompt":[image(PNG)]})).await;
            loop {
                let frame = peer.receive().await;
                if frame.get("id").is_some() {
                    assert_eq!(frame["id"], 7, "{frame}");
                    assert_eq!(frame["error"]["code"], -32602, "{frame}");
                    break;
                }
            }
            session.cancel_session().await;
            drop(gate);
            peer.finish().await;
        }
    }

    #[tokio::test]
    async fn pending_retries_share_a_session_limit_released_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let mut peer = initialized_peer(&dir, 2).await;
        let (sid, _) = open_session(&mut peer, 2, dir.path()).await;
        let session = peer.server.get_session(&sid).unwrap();
        let gate = session.submit_gate.lock().await;
        let prompt = |key: &str| json!({"sessionId":sid,"idempotencyKey":key,"prompt":[{"type":"text","text":"blocked"}]});
        send_prompt(&mut peer, 3, prompt("active")).await;
        wait_until(|| session.prompt.lock().unwrap().active).await;

        for base in [100, 200] {
            send_prompt(&mut peer, base, prompt("queued")).await;
            for id in base + 1..=base + 64 {
                send_prompt(&mut peer, id, prompt("queued")).await;
            }
            wait_until(|| {
                let state = session.prompt.lock().unwrap();
                matches!(state.idempotency.get("queued"), Some(session::KeyedPrompt::Pending { inserted }) if inserted.receiver_count() == 64)
            }).await;

            let excess = peer
                .request(base + 65, "session/prompt", prompt("active"))
                .await;
            assert_eq!(excess["error"]["code"], -32602, "{excess}");

            session.cancel_session().await;
            let mut cancelled = 0;
            while cancelled < 65 {
                let frame = peer.receive().await;
                if frame.get("id").is_some() {
                    assert_eq!(frame["error"]["code"], -32800, "{frame}");
                    cancelled += 1;
                }
            }
        }
        drop(gate);
        peer.finish().await;
    }

    #[tokio::test]
    async fn image_admission_rolls_back_only_rejected_and_cancelled_images_on_reopen() {
        use base64::Engine as _;
        use dx_session::runtime::requests::AttachmentInput;
        use dx_session::runtime::stream::{EventKind, SessionTransition};

        let dir = tempfile::tempdir().unwrap();
        let mut peer = initialized_peer(&dir, 1).await;
        let (sid, _) = open_session(&mut peer, 2, dir.path()).await;
        let session = peer.server.get_session(&sid).unwrap();
        let kept = session
            .handle
            .attach(
                session.startup.epoch,
                AttachmentInput::Bytes {
                    bytes: base64::engine::general_purpose::STANDARD
                        .decode(PNG)
                        .unwrap(),
                    media_type: None,
                },
            )
            .await
            .unwrap();

        let mixed = peer
            .request(
                3,
                "session/prompt",
                json!({"sessionId":sid,"prompt":[image(PNG),image("AAAA")]}),
            )
            .await;
        assert_eq!(mixed["error"]["code"], -32602, "{mixed}");
        let params = json!({"sessionId":sid,"prompt":[image(PNG)]});
        let rejected = peer.request(4, "session/prompt", params.clone()).await;
        assert!(rejected["error"].is_object(), "{rejected}");

        let gate = session.update_gate.lock().await;
        let images = peer.server.options.paths.attachment_dir(&sid);
        let before = images.read_dir().unwrap().count();
        send_prompt(&mut peer, 5, params).await;
        wait_until(|| images.read_dir().unwrap().count() > before).await;
        session.cancel_session().await;
        drop(gate);
        loop {
            let frame = peer.receive().await;
            if frame["id"] == 5 {
                assert_eq!(frame["result"]["stopReason"], "cancelled", "{frame}");
                break;
            }
        }
        session
            .handle
            .set_model(dx_session::ModelPin::parse("litellm:vendor/test-model").unwrap())
            .await
            .unwrap();
        let close = peer
            .request(6, "session/close", json!({"sessionId":sid}))
            .await;
        assert!(close["result"].is_object(), "{close}");

        let mut reopened = startup::open_runtime(
            &peer.server,
            dir.path(),
            vec![],
            dx_session::OpenTarget::Resume(dx_session::SessionId::parse(&sid).unwrap()),
            session.version,
            session.connection.clone(),
            Some(&sid),
        )
        .await
        .unwrap();
        // Removing the original draft provides a stream barrier after replay.
        reopened
            .handle
            .remove_attachment(kept.clone())
            .await
            .unwrap();
        let mut restored = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(5), reopened.events.recv())
                .await
                .unwrap()
                .unwrap();
            match event.kind {
                EventKind::Transition(SessionTransition::AttachmentAdded { id, .. }) => {
                    restored.push(id)
                }
                EventKind::Transition(SessionTransition::AttachmentRemoved { path })
                    if path == kept =>
                {
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(restored, [kept]);
        reopened.handle.shutdown().await.unwrap();
        peer.finish().await;
    }

    #[tokio::test]
    async fn image_admission_reports_failed_rollback_on_cancel() {
        let dir = tempfile::tempdir().unwrap();
        let mut peer = initialized_peer(&dir, 2).await;
        let (sid, _) = open_session(&mut peer, 2, dir.path()).await;
        let session = peer.server.get_session(&sid).unwrap();
        let gate = session.update_gate.lock().await;
        let images = peer.server.options.paths.attachment_dir(&sid);
        send_prompt(&mut peer, 3, json!({"sessionId":sid,"prompt":[image(PNG)]})).await;
        wait_until(|| images.read_dir().is_ok_and(|mut dir| dir.next().is_some())).await;
        session.handle.fail_next_journal_write().await.unwrap();
        session.cancel_session().await;
        drop(gate);

        loop {
            let frame = peer.receive().await;
            if frame["id"] == 3 {
                assert_eq!(frame["error"]["code"], -32603, "{frame}");
                assert!(
                    frame["error"]["message"]
                        .as_str()
                        .unwrap()
                        .contains("failed to remove"),
                    "{frame}"
                );
                break;
            }
        }
        peer.finish().await;
    }

    async fn fail_journal(peer: &Peer, sid: &str) {
        let session = peer.server.get_session(sid).unwrap();
        session.handle.fail_next_journal_write().await.unwrap();
        session.handle.queue("will fail".into()).await.unwrap_err();
    }

    #[tokio::test]
    async fn close_reports_journal_failure_and_releases_lock() {
        for version in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let mut peer = initialized_peer(&dir, version).await;
            let (sid, lock) = open_session(&mut peer, 2, dir.path()).await;
            fail_journal(&peer, &sid).await;

            let params = json!({"sessionId":sid});
            let error = peer.request(3, "session/close", params.clone()).await;
            assert_eq!(error["error"]["code"], -32603, "{error}");
            assert!(
                error["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains("injected journal write failure")
            );
            lock.try_lock().expect("explicit close releases lock");

            let retry = peer.request(4, "session/close", params).await;
            assert!(retry["result"].is_object(), "{retry}");
            peer.finish().await;
        }
    }

    #[tokio::test]
    async fn eof_reports_journal_failure_and_releases_all_locks() {
        let dir = tempfile::tempdir().unwrap();
        let mut peer = initialized_peer(&dir, 1).await;
        let server = peer.server.clone();
        let (sid, failed) = open_session(&mut peer, 2, dir.path()).await;
        let (task_sid, task_lock) = open_session(&mut peer, 3, dir.path()).await;
        let (_, healthy) = open_session(&mut peer, 4, dir.path()).await;
        fail_journal(&peer, &sid).await;

        let task = tokio::spawn(std::future::pending());
        task.abort();
        server.get_session(&task_sid).unwrap().push_task(task);

        peer.finish().await;
        failed.try_lock().expect("failed session lock released");
        task_lock
            .try_lock()
            .expect("aborted task session lock released");
        healthy.try_lock().expect("healthy session lock released");

        let warnings = server.printed_warnings();
        for id in [sid, task_sid] {
            assert!(
                warnings
                    .iter()
                    .any(|warning| warning.contains(&format!("failed to close session {id}")))
            );
        }
        assert!(warnings.iter().all(|warning| !warning.contains("injected")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initialize_selects_v1_for_a_v1_request() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut peer = Peer::connect(options(&dir));

        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {"name": "test", "version": "1"}
            }
        }))
        .await;
        let response = peer.receive().await;

        assert_eq!(response["id"], 1, "{response}");
        assert_eq!(response["result"]["protocolVersion"], 1, "{response}");
        assert_eq!(response["result"]["agentInfo"]["name"], "dx", "{response}");
        assert_eq!(
            response["result"]["agentCapabilities"]["loadSession"], true,
            "{response}"
        );
        assert_eq!(
            response["result"]["agentCapabilities"]["promptCapabilities"]["image"], true,
            "{response}"
        );
        assert_eq!(
            response["result"]["agentCapabilities"]["promptCapabilities"]["audio"], false,
            "{response}"
        );
        assert_eq!(
            response["result"]["agentCapabilities"]["promptCapabilities"]["embeddedContext"], false,
            "{response}"
        );
        assert_eq!(
            response["result"]["agentCapabilities"]["mcpCapabilities"]["http"], false,
            "{response}"
        );
        assert_eq!(
            response["result"]["agentCapabilities"]["mcpCapabilities"]["sse"], false,
            "{response}"
        );
        assert!(
            response["result"]["agentCapabilities"]["sessionCapabilities"]["list"].is_object(),
            "{response}"
        );
        assert!(
            response["result"]["agentCapabilities"]["sessionCapabilities"]["resume"].is_object(),
            "{response}"
        );
        assert!(
            response["result"]["agentCapabilities"]["sessionCapabilities"]["close"].is_object(),
            "{response}"
        );

        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/new",
            "params": {
                "cwd": "/tmp",
                "mcpServers": [],
                "additionalDirectories": ["/tmp/extra"]
            }
        }))
        .await;
        let error = peer.receive().await;
        assert_eq!(error["id"], 2, "{error}");
        assert_eq!(error["error"]["code"], -32602, "{error}");

        peer.finish().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initialize_selects_v2_for_a_v2_request() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut peer = Peer::connect(options(&dir));

        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 2,
                "info": {"name": "test", "version": "1"},
                "capabilities": {}
            }
        }))
        .await;
        let response = peer.receive().await;

        assert_eq!(response["id"], 1, "{response}");
        assert_eq!(response["result"]["protocolVersion"], 2, "{response}");
        assert_eq!(response["result"]["info"]["name"], "dx", "{response}");
        assert!(
            response["result"]["capabilities"]["session"]["prompt"]["image"].is_object(),
            "{response}"
        );
        assert!(
            response["result"]["capabilities"]["session"]["mcp"]["stdio"].is_object(),
            "{response}"
        );
        assert!(
            response["result"]["capabilities"]["session"]["mcp"]
                .get("http")
                .is_none_or(Value::is_null),
            "{response}"
        );

        peer.send(&json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "session/prompt",
            "params": {
                "sessionId": "missing-session",
                "prompt": [{"type": "text", "text": "hello"}]
            }
        }))
        .await;
        let error = peer.receive().await;
        assert_eq!(error["id"], 2, "{error}");
        assert_eq!(error["error"]["code"], -32002, "{error}");
        assert_eq!(
            error["error"]["data"]["sessionId"], "missing-session",
            "{error}"
        );

        peer.finish().await;
    }
}
