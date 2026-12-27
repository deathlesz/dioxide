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
        writer: Option<DuplexStream>,
        reader: BufReader<DuplexStream>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Peer {
        fn connect(options: AcpOptions) -> Self {
            let server = Arc::new(server::Server::new(options));
            let agent = protocol::router(server);
            let (writer, sdk_reader) = tokio::io::duplex(64 * 1024);
            let (sdk_writer, reader) = tokio::io::duplex(64 * 1024);
            let transport = ByteStreams::new(sdk_writer.compat_write(), sdk_reader.compat());
            let task = tokio::spawn(async move {
                let _ = agent.connect_to(transport).await;
            });

            Self {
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
