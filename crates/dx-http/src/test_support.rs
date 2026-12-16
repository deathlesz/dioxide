//! Minimal loopback HTTP/1.1 + SSE server shared by provider test suites.
//!
//! It speaks just enough HTTP to serve scripted replies and records each request
//! so tests can assert on authentication, headers, and the JSON body. Replies
//! are written as caller-provided chunks, which lets tests split SSE frames at
//! arbitrary byte boundaries and truncate streams on purpose.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};

#[derive(Debug, Clone)]
pub struct RequestRecord {
    pub method: String,
    pub path: String,
    pub authorization: Option<String>,
    /// Every request header, lowercased by name.
    pub headers: Vec<(String, String)>,
    pub body: serde_json::Value,
    pub raw_body: String,
}

impl RequestRecord {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(candidate, _)| candidate.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

#[derive(Debug, Clone)]
pub struct Reply {
    pub status: u16,
    pub content_type: String,
    /// Extra response headers, written after the fixed ones.
    pub headers: Vec<(String, String)>,
    pub chunks: Vec<Vec<u8>>,
    pub delay: Duration,
    /// Hold the response after the request is recorded until this gate is
    /// notified, so a test can order commands against an in-flight reply.
    pub gate: Option<Arc<Notify>>,
}

impl Reply {
    pub fn sse(chunks: Vec<Vec<u8>>) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream".to_owned(),
            headers: Vec::new(),
            chunks,
            delay: Duration::ZERO,
            gate: None,
        }
    }

    pub fn json(body: impl Into<String>) -> Self {
        Self::status(200, body)
    }

    pub fn status(status: u16, body: impl Into<String>) -> Self {
        Self {
            status,
            content_type: "application/json".to_owned(),
            headers: Vec::new(),
            chunks: vec![body.into().into_bytes()],
            delay: Duration::ZERO,
            gate: None,
        }
    }

    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    /// Hold this reply after its request is recorded until `gate` is notified.
    pub fn with_gate(mut self, gate: Arc<Notify>) -> Self {
        self.gate = Some(gate);
        self
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_owned(), value.to_owned()));
        self
    }
}

pub fn sse_frame(data: &str) -> String {
    format!("data: {data}\n\n")
}

/// Split a payload into small chunks to exercise frame reassembly.
pub fn chunked(payload: Vec<u8>, size: usize) -> Vec<Vec<u8>> {
    payload.chunks(size).map(<[u8]>::to_vec).collect()
}

pub struct FakeServer {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RequestRecord>>>,
    arrivals: watch::Sender<usize>,
    served: watch::Sender<usize>,
    handle: tokio::task::JoinHandle<()>,
}

impl FakeServer {
    pub async fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind fake server");
        let addr = listener.local_addr().expect("fake server address");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new(Mutex::new(VecDeque::from(replies)));
        let recorded = Arc::clone(&requests);
        let (arrivals, _) = watch::channel(0usize);
        let (served, _) = watch::channel(0usize);
        let arrivals_task = arrivals.clone();
        let served_task = served.clone();

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };

                let reply = queue.lock().expect("reply queue").pop_front();
                let recorded = Arc::clone(&recorded);
                let arrivals = arrivals_task.clone();
                let served = served_task.clone();
                let answered = reply.is_some();

                // Every accepted connection has its request recorded, even
                // when the scripted reply queue is empty. A test that queues
                // only the failure replies can therefore still observe a retry
                // that arrived after the queue ran dry.
                tokio::spawn(async move {
                    let _ = serve(&mut stream, reply, recorded, arrivals).await;

                    if answered {
                        served.send_modify(|count| *count += 1);
                    }
                });
            }
        });

        Self {
            addr,
            requests,
            arrivals,
            served,
            handle,
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn requests(&self) -> Vec<RequestRecord> {
        self.requests.lock().expect("request log").clone()
    }

    /// Wait until at least `count` requests have been recorded.
    pub async fn wait_for_requests(&self, count: usize) {
        let mut received = self.arrivals.subscribe();

        loop {
            if *received.borrow_and_update() >= count {
                return;
            }

            received
                .changed()
                .await
                .expect("the fake server stays alive");
        }
    }

    /// Wait until at least `count` responses have finished being served.
    pub async fn wait_for_served(&self, count: usize) {
        let mut served = self.served.subscribe();

        loop {
            if *served.borrow_and_update() >= count {
                return;
            }

            served.changed().await.expect("the fake server stays alive");
        }
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn serve(
    stream: &mut TcpStream,
    reply: Option<Reply>,
    recorded: Arc<Mutex<Vec<RequestRecord>>>,
    arrivals: watch::Sender<usize>,
) -> std::io::Result<()> {
    let (method, path, headers, body) = read_request(stream).await?;

    let parsed_body = serde_json::from_str(&body).unwrap_or(serde_json::Value::Null);
    recorded.lock().expect("request log").push(RequestRecord {
        method,
        path,
        authorization: headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"))
            .map(|(_, value)| value.clone()),
        headers: headers.clone(),
        body: parsed_body,
        raw_body: body,
    });
    arrivals.send_modify(|count| *count += 1);

    let Some(reply) = reply else {
        // No scripted reply left: record the request, then close without a
        // response so a caller that retried is still visible to assertions.
        return Ok(());
    };

    if let Some(gate) = reply.gate.clone() {
        gate.notified().await;
    }

    let reason = match reply.status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        402 => "Payment Required",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        529 => "Site Overloaded",
        _ => "Status",
    };

    let head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nCache-Control: no-cache\r\nConnection: close\r\n{}\r\n",
        reply.status,
        reason,
        reply.content_type,
        reply
            .headers
            .iter()
            .map(|(name, value)| format!("{name}: {value}\r\n"))
            .collect::<String>()
    );

    stream.write_all(head.as_bytes()).await?;
    stream.flush().await?;

    for chunk in reply.chunks {
        stream.write_all(&chunk).await?;
        stream.flush().await?;

        if !reply.delay.is_zero() {
            tokio::time::sleep(reply.delay).await;
        }
    }

    stream.shutdown().await
}

type Headers = Vec<(String, String)>;

async fn read_request(
    stream: &mut TcpStream,
) -> std::io::Result<(String, String, Headers, String)> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 1024];

    let head_end = loop {
        if let Some(position) = find(&buffer, b"\r\n\r\n") {
            break position + 4;
        }

        let read = stream.read(&mut chunk).await?;

        if read == 0 {
            return Ok((String::new(), String::new(), Vec::new(), String::new()));
        }

        buffer.extend_from_slice(&chunk[..read]);
    };

    let head = String::from_utf8_lossy(&buffer[..head_end]).into_owned();
    let mut lines = head.split("\r\n");

    let request_line = lines.next().unwrap_or_default();
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();

    let mut headers = Headers::new();

    for line in lines {
        if line.is_empty() {
            continue;
        }

        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }

    let content_length = headers
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, value)| value.parse::<usize>().ok())
        .unwrap_or(0);

    let mut body = buffer[head_end..].to_vec();

    while body.len() < content_length {
        let read = stream.read(&mut chunk).await?;

        if read == 0 {
            break;
        }

        body.extend_from_slice(&chunk[..read]);
    }

    Ok((
        method,
        path,
        headers,
        String::from_utf8_lossy(&body).into_owned(),
    ))
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use tokio::sync::Notify;

    use super::{FakeServer, Reply};

    async fn get(base_url: &str, path: &str) -> String {
        let address = base_url
            .strip_prefix("http://")
            .expect("fake server base URL");
        let mut stream = TcpStream::connect(address).await.expect("connect");
        let request = format!("GET {path} HTTP/1.1\r\nHost: {address}\r\n\r\n");

        stream
            .write_all(request.as_bytes())
            .await
            .expect("write request");
        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .await
            .expect("read response");

        response
    }

    #[tokio::test]
    async fn concurrent_gated_replies_finish_out_of_order_without_regressing_counts() {
        let first_gate = Arc::new(Notify::new());
        let second_gate = Arc::new(Notify::new());
        let server = FakeServer::start(vec![
            Reply::json("first").with_gate(Arc::clone(&first_gate)),
            Reply::json("second").with_gate(Arc::clone(&second_gate)),
        ])
        .await;
        let base = server.base_url();

        let first = tokio::spawn({
            let base = base.clone();
            async move { get(&base, "/first").await }
        });
        server.wait_for_requests(1).await;
        let second = tokio::spawn({
            let base = base.clone();
            async move { get(&base, "/second").await }
        });
        server.wait_for_requests(2).await;

        // Complete the second gated reply while the first is still held.
        second_gate.notify_one();
        let second_response = second.await.expect("second request task");
        assert!(second_response.ends_with("second"), "{second_response}");
        server.wait_for_served(1).await;

        first_gate.notify_one();
        let first_response = first.await.expect("first request task");
        assert!(first_response.ends_with("first"), "{first_response}");
        server.wait_for_served(2).await;

        assert_eq!(
            server
                .requests()
                .iter()
                .map(|request| request.path.as_str())
                .collect::<Vec<_>>(),
            ["/first", "/second"]
        );
        // Re-observing both thresholds must not hang on a regressed watch count.
        server.wait_for_requests(2).await;
        server.wait_for_served(2).await;
    }

    #[tokio::test]
    async fn a_request_after_the_reply_queue_runs_dry_is_still_recorded() {
        let server = FakeServer::start(vec![Reply::json("first")]).await;
        let base = server.base_url();

        assert!(get(&base, "/first").await.ends_with("first"));
        let unanswered = tokio::spawn({
            let base = base.clone();
            async move { get(&base, "/unanswered").await }
        });
        server.wait_for_requests(2).await;
        let response = unanswered.await.expect("second request task");

        assert!(response.is_empty(), "no scripted response was written");
        assert_eq!(
            server
                .requests()
                .iter()
                .map(|request| request.path.as_str())
                .collect::<Vec<_>>(),
            ["/first", "/unanswered"]
        );
    }
}
