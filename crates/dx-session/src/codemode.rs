//! Process adapter for core's broker. It has no tool registry or dispatch path.

use std::io;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dx_codemode_protocol::{
    Budget, DEADLINE_LIMIT_MS, EncodedText, FromWorker, Payload, Request, ToWorker, VERSION,
};
use dx_core::codemode::{self, Reply, Runner, Worker, WorkerEvent};
use dx_sandbox::Bubblewrap;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Child;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

pub(crate) struct ProcessRunner;
static SLOTS: Semaphore = Semaphore::const_new(4);

#[async_trait]
impl Runner for ProcessRunner {
    async fn start(&self, deadline: Instant) -> Result<Box<dyn Worker>, String> {
        let started = Instant::now();
        let slot = SLOTS
            .acquire()
            .await
            .map_err(|_| startup_failure("slots closed"))?;
        if std::env::var("DX_SANDBOX").is_ok_and(|value| value.eq_ignore_ascii_case("disabled")) {
            return Err(startup_failure("sandbox disabled"));
        }

        let sandbox = Bubblewrap::discover().map_err(|_| startup_failure("sandbox unavailable"))?;
        let executable = std::env::current_exe()
            .map_err(|_| startup_failure("installation path unavailable"))?
            .with_file_name("dx-codemode-worker");
        let mut child = sandbox
            .spawn_codemode(&executable)
            .await
            .map_err(|_| startup_failure("worker launch failed"))?
            .child;
        let mut input = child
            .stdin
            .take()
            .ok_or_else(|| startup_failure("stdin unavailable"))?;
        let mut output = child
            .stdout
            .take()
            .ok_or_else(|| startup_failure("stdout unavailable"))?;

        let budget = Arc::new(Mutex::new(Budget::default()));
        let (inbound, received) = mpsc::unbounded_channel();
        let (send, mut outbound) = mpsc::unbounded_channel::<Vec<u8>>();
        let writer_errors = inbound.clone();
        let writer = tokio::spawn(async move {
            while let Some(frame) = outbound.recv().await {
                if input.write_all(&frame).await.is_err() {
                    let _ = writer_errors.send(Err("worker stdin closed".to_owned()));
                    return;
                }
            }
        });
        let read_budget = Arc::clone(&budget);
        let reader = tokio::spawn(async move {
            loop {
                let frame = read_frame(&mut output, &read_budget).await;
                let failed = frame.is_err();
                if inbound
                    .send(frame.map_err(|error| error.to_string()))
                    .is_err()
                    || failed
                {
                    return;
                }
            }
        });
        let stop = CancellationToken::new();
        let manage = stop.clone();
        let supervisor = tokio::spawn(async move {
            let _slot = slot;
            reap(&mut child, &manage, deadline).await;
        });
        tracing::debug!(
            elapsed_ms = started.elapsed().as_millis(),
            "codemode worker launched"
        );

        Ok(Box::new(ProcessWorker {
            stop,
            received,
            send,
            budget,
            deadline,
            reader,
            writer,
            supervisor: Some(supervisor),
        }))
    }
}

// Only fixed categories: IO/parser errors can include the installation path
// or text supplied by an incompatible worker.
fn startup_failure(category: &'static str) -> String {
    tracing::warn!(category, "codemode worker startup failed");

    category.to_owned()
}

/// The process and its slot outlive dropped startup/IPC futures until reaped.
async fn reap(child: &mut Child, stop: &CancellationToken, deadline: Instant) {
    tokio::select! {
        biased;
        () = stop.cancelled() => {}
        () = sleep_until(deadline) => {}
        result = child.wait() => if result.is_ok() { return; },
    }
    let _ = child.start_kill();
    let _ = child.wait().await;
}

struct ProcessWorker {
    stop: CancellationToken,
    received: mpsc::UnboundedReceiver<Result<FromWorker, String>>,
    send: mpsc::UnboundedSender<Vec<u8>>,
    budget: Arc<Mutex<Budget>>,
    /// The run's wall budget: the worker's own JS timer is set to what is left
    /// of it, so a slow nested call cannot outlive the host's deadline.
    deadline: Instant,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
    supervisor: Option<JoinHandle<()>>,
}

impl ProcessWorker {
    async fn next(&mut self) -> Result<FromWorker, String> {
        self.received
            .recv()
            .await
            .ok_or_else(|| "worker IPC closed".to_owned())?
    }

    fn send(&self, message: ToWorker) -> Result<(), String> {
        // Both channels are byte-bounded by this shared budget. Never wait for
        // a pipe write in the broker: the worker may still be flushing a batch
        // of requests before it reads any replies.
        let mut frame = Vec::new();
        self.budget
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .write(&mut frame, &message)
            .map_err(|error| error.to_string())?;
        self.send
            .send(frame)
            .map_err(|_| "worker IPC closed".to_owned())
    }
}

impl Drop for ProcessWorker {
    fn drop(&mut self) {
        self.stop.cancel();
        self.reader.abort();
        self.writer.abort();
    }
}

#[async_trait]
impl Worker for ProcessWorker {
    async fn handshake(&mut self, code: String) -> Result<(), String> {
        match self
            .next()
            .await
            .map_err(|_| startup_failure("invalid or closed handshake stream"))?
        {
            FromWorker::Ready { version: VERSION } => {
                let remaining = self
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .as_millis();
                let timeout_ms = u64::try_from(remaining)
                    .unwrap_or(DEADLINE_LIMIT_MS)
                    .clamp(1, DEADLINE_LIMIT_MS);

                self.send(ToWorker::Start {
                    version: VERSION,
                    code,
                    timeout_ms,
                })
                .map_err(|_| startup_failure("could not send handshake"))
            }
            _ => Err(startup_failure("unexpected handshake message or version")),
        }
    }

    async fn receive(&mut self) -> Result<WorkerEvent, String> {
        match self.next().await? {
            FromWorker::Ready { .. } => Err("duplicate worker handshake".to_owned()),
            FromWorker::Finished { result } => Ok(WorkerEvent::Finished(result.map(|text| text.0))),
            FromWorker::Request { id, request } => {
                let request = match request {
                    Request::Search { query } => codemode::Request::Search { query },
                    Request::Schema { name } => codemode::Request::Schema { name },
                    Request::Call { name, args } => codemode::Request::Call { name, args },
                };
                Ok(WorkerEvent::Request { id, request })
            }
        }
    }

    fn reply(&mut self, id: u32, reply: Reply) -> Result<(), String> {
        let response = match reply {
            Reply::Json(value) => Ok(Payload::Json { value }),
            Reply::Tool {
                status,
                content,
                truncated,
                images,
                metadata,
            } => Ok(Payload::Tool {
                status: serde_json::to_value(status)
                    .expect("serialize ToolStatus")
                    .as_str()
                    .expect("string status")
                    .to_owned(),
                content: EncodedText(content),
                truncated,
                mime_types: images.into_iter().map(|image| image.mime_type).collect(),
                metadata,
            }),
            Reply::Invalid(reason) => Err(reason),
        };
        self.send(ToWorker::Reply { id, response })
    }

    async fn close(mut self: Box<Self>) {
        self.stop.cancel();
        if let Some(task) = self.supervisor.take() {
            let _ = task.await;
        }
    }
}

async fn read_frame(
    input: &mut (impl AsyncRead + Unpin),
    budget: &Mutex<Budget>,
) -> io::Result<FromWorker> {
    let len = input.read_u32().await? as usize;
    budget
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .charge(len)?;
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes).await?;
    Ok(serde_json::from_slice(&bytes)?)
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt;
    use std::time::Duration;

    use super::*;

    /// Startup failures must not leak the process-wide worker slot: a leak
    /// would make the fifth codemode invocation block forever.
    #[tokio::test]
    async fn a_failed_startup_releases_its_slot() {
        let sibling = std::env::current_exe()
            .unwrap()
            .with_file_name("dx-codemode-worker");
        assert!(
            !sibling.exists(),
            "the test binary must not have a sibling worker: {sibling:?}"
        );

        for attempt in 1..=5 {
            let outcome = tokio::time::timeout(
                Duration::from_secs(5),
                ProcessRunner.start(Instant::now() + Duration::from_secs(5)),
            )
            .await;

            assert!(
                matches!(outcome, Ok(Err(_))),
                "attempt {attempt} must fail after releasing its slot"
            );
        }
    }

    #[tokio::test]
    async fn cancellation_and_deadline_kill_and_reap_the_process() {
        for cancel in [false, true] {
            let stop = CancellationToken::new();
            let mut child = tokio::process::Command::new("sleep")
                .arg("30")
                .kill_on_drop(true)
                .spawn()
                .unwrap();
            if cancel {
                stop.cancel();
            }
            tokio::time::timeout(
                Duration::from_secs(2),
                reap(
                    &mut child,
                    &stop,
                    Instant::now() + Duration::from_millis(20),
                ),
            )
            .await
            .unwrap();
            assert_eq!(child.try_wait().unwrap().unwrap().signal(), Some(9));
            assert!(child.id().is_none());
        }
    }
}
