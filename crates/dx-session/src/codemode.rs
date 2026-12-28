//! Process adapter for core's broker. It has no tool registry or dispatch path.

use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dx_codemode_protocol::{
    Budget, DEADLINE_LIMIT_MS, EncodedText, FromWorker, Payload, Request, ToWorker, VERSION,
};
use dx_core::codemode::{self, Reply, Runner, Worker, WorkerEvent};
use dx_sandbox::Bubblewrap;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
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
        let executable = worker_path().map_err(startup_failure)?;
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
                let frame = read_frame(&mut output, &read_budget)
                    .await
                    .map_err(FrameReadError::into_io);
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

const PREFLIGHT_CODE: &str = "return 1 + 1";
const PREFLIGHT_RESULT: &str = "2";
const PREFLIGHT_TIMEOUT_MS: u64 = 5_000;

/// Why the codemode companion or its isolated probe could not run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodemodePreflightError {
    WorkerMissing {
        path: PathBuf,
    },
    WorkerInvalid {
        path: PathBuf,
        reason: &'static str,
    },
    Incompatible {
        expected: u32,
        found: Option<u32>,
        detail: &'static str,
    },
    Launch {
        detail: String,
    },
    Operation {
        detail: &'static str,
    },
    Timeout {
        seconds: u64,
    },
}

fn worker_path() -> Result<PathBuf, &'static str> {
    std::env::current_exe()
        .map(|executable| executable.with_file_name("dx-codemode-worker"))
        .map_err(|_| "installation path unavailable")
}

fn inspect_worker(path: &Path) -> Result<(), CodemodePreflightError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Err(CodemodePreflightError::WorkerMissing {
                path: path.to_owned(),
            });
        }
        Err(_) => {
            return Err(CodemodePreflightError::WorkerInvalid {
                path: path.to_owned(),
                reason: "cannot be inspected",
            });
        }
    };

    if !metadata.file_type().is_file() {
        return Err(CodemodePreflightError::WorkerInvalid {
            path: path.to_owned(),
            reason: "is not a regular file",
        });
    }

    if metadata.len() == 0 {
        return Err(CodemodePreflightError::WorkerInvalid {
            path: path.to_owned(),
            reason: "is empty",
        });
    }

    if metadata.permissions().mode() & 0o111 == 0 {
        return Err(CodemodePreflightError::WorkerInvalid {
            path: path.to_owned(),
            reason: "is not executable",
        });
    }

    Ok(())
}

/// Locate and inspect the companion worker beside this executable without
/// launching it. Read-only for dx state.
pub fn worker_status() -> Result<PathBuf, CodemodePreflightError> {
    let worker = worker_path().map_err(|detail| CodemodePreflightError::Launch {
        detail: detail.to_owned(),
    })?;

    inspect_worker(&worker)?;

    Ok(worker)
}

/// Check worker discovery and protocol compatibility, then run one trivial
/// script in the empty-root sandbox. Read-only for dx state.
pub async fn preflight(timeout: Duration) -> Result<(), CodemodePreflightError> {
    let worker = worker_status()?;

    let sandbox = Bubblewrap::discover().map_err(|error| CodemodePreflightError::Launch {
        detail: error.to_string(),
    })?;
    let process =
        sandbox
            .spawn_codemode(&worker)
            .await
            .map_err(|error| CodemodePreflightError::Launch {
                detail: error.to_string(),
            })?;
    let mut child = process.child;
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| CodemodePreflightError::Launch {
            detail: "the codemode worker has no input pipe".to_owned(),
        })?;
    let mut output = child
        .stdout
        .take()
        .ok_or_else(|| CodemodePreflightError::Launch {
            detail: "the codemode worker has no output pipe".to_owned(),
        })?;
    let outcome = tokio::time::timeout(timeout, probe_worker(&mut input, &mut output)).await;
    let _ = child.kill().await;

    match outcome {
        Ok(result) => result,
        Err(_) => Err(CodemodePreflightError::Timeout {
            seconds: timeout.as_secs().max(1),
        }),
    }
}

async fn probe_worker(
    input: &mut (impl AsyncWrite + Unpin),
    output: &mut (impl AsyncRead + Unpin),
) -> Result<(), CodemodePreflightError> {
    let mut budget = Mutex::new(Budget::default());
    let ready = read_frame(output, &budget)
        .await
        .map_err(|failure| match failure {
            FrameReadError::NoFrame(_) => CodemodePreflightError::Launch {
                detail: "the worker exited before the handshake".to_owned(),
            },
            FrameReadError::Failed { detail, .. } => CodemodePreflightError::Incompatible {
                expected: VERSION,
                found: None,
                detail,
            },
        })?;

    match ready {
        FromWorker::Ready { version } if version == VERSION => {}
        FromWorker::Ready { version } => {
            return Err(CodemodePreflightError::Incompatible {
                expected: VERSION,
                found: Some(version),
                detail: "the worker reports a different protocol version",
            });
        }
        _ => {
            return Err(CodemodePreflightError::Incompatible {
                expected: VERSION,
                found: None,
                detail: "the worker did not begin with a protocol handshake",
            });
        }
    }

    let mut frame = Vec::new();

    budget
        .get_mut()
        .unwrap_or_else(|poison| poison.into_inner())
        .write(
            &mut frame,
            &ToWorker::Start {
                version: VERSION,
                code: PREFLIGHT_CODE.to_owned(),
                timeout_ms: PREFLIGHT_TIMEOUT_MS,
            },
        )
        .map_err(|_| CodemodePreflightError::Operation {
            detail: "cannot encode the probe request",
        })?;
    input
        .write_all(&frame)
        .await
        .map_err(|_| CodemodePreflightError::Operation {
            detail: "the worker closed its input before the probe started",
        })?;

    let frame =
        read_frame(output, &budget)
            .await
            .map_err(|failure| CodemodePreflightError::Operation {
                detail: failure.detail(),
            })?;

    match frame {
        FromWorker::Finished { result: Ok(value) } if value.0 == PREFLIGHT_RESULT => Ok(()),
        FromWorker::Finished { result: Ok(_) } => Err(CodemodePreflightError::Operation {
            detail: "the sandboxed probe returned an unexpected result",
        }),
        FromWorker::Finished { result: Err(_) } => Err(CodemodePreflightError::Operation {
            detail: "the sandboxed probe failed",
        }),
        FromWorker::Request { .. } => Err(CodemodePreflightError::Operation {
            detail: "the sandboxed probe attempted a tool call",
        }),
        FromWorker::Ready { .. } => Err(CodemodePreflightError::Incompatible {
            expected: VERSION,
            found: None,
            detail: "the worker sent a second handshake",
        }),
    }
}

enum FrameReadError {
    /// No header byte arrived: the worker exited or broke its stream before
    /// sending a frame.
    NoFrame(io::Error),
    Failed {
        error: io::Error,
        detail: &'static str,
    },
}

impl FrameReadError {
    fn into_io(self) -> io::Error {
        match self {
            Self::NoFrame(error) | Self::Failed { error, .. } => error,
        }
    }

    fn detail(&self) -> &'static str {
        match self {
            Self::NoFrame(_) => "the worker closed or broke the protocol stream",
            Self::Failed { detail, .. } => detail,
        }
    }
}

async fn read_frame(
    input: &mut (impl AsyncRead + Unpin),
    budget: &Mutex<Budget>,
) -> Result<FromWorker, FrameReadError> {
    let mut header = [0; 4];
    let mut filled = 0;

    while filled < header.len() {
        let read = input.read(&mut header[filled..]).await.map_err(|error| {
            if filled == 0 {
                FrameReadError::NoFrame(error)
            } else {
                FrameReadError::Failed {
                    error,
                    detail: "the worker closed the protocol stream mid-frame",
                }
            }
        })?;

        if read == 0 {
            return Err(if filled == 0 {
                FrameReadError::NoFrame(io::ErrorKind::UnexpectedEof.into())
            } else {
                FrameReadError::Failed {
                    error: io::ErrorKind::UnexpectedEof.into(),
                    detail: "the worker closed the protocol stream mid-frame",
                }
            });
        }
        filled += read;
    }

    let len = u32::from_be_bytes(header) as usize;
    budget
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .charge(len)
        .map_err(|error| FrameReadError::Failed {
            error,
            detail: "the worker sent an oversized protocol frame",
        })?;
    let mut bytes = vec![0; len];
    input
        .read_exact(&mut bytes)
        .await
        .map_err(|error| FrameReadError::Failed {
            error,
            detail: "the worker closed the protocol stream mid-frame",
        })?;
    serde_json::from_slice(&bytes).map_err(|error| FrameReadError::Failed {
        error: error.into(),
        detail: "the worker sent a malformed protocol frame",
    })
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

    #[test]
    fn worker_status_inspects_the_missing_sibling_without_launching_it() {
        let sibling = std::env::current_exe()
            .unwrap()
            .with_file_name("dx-codemode-worker");
        assert!(
            !sibling.exists(),
            "the test binary must not have a sibling worker: {sibling:?}"
        );

        let error = worker_status().expect_err("missing sibling worker");

        assert!(
            matches!(
                error,
                CodemodePreflightError::WorkerMissing { ref path } if *path == sibling
            ),
            "unexpected worker status: {error:?}"
        );
    }

    fn encode_frame(message: &impl serde::Serialize) -> Vec<u8> {
        let mut bytes = Vec::new();
        Budget::default()
            .write(&mut bytes, message)
            .expect("encode frame");
        bytes
    }

    #[tokio::test]
    async fn probe_worker_succeeds_after_a_matching_handshake_and_result() {
        let mut output = encode_frame(&FromWorker::Ready { version: VERSION });
        output.extend(encode_frame(&FromWorker::Finished {
            result: Ok(EncodedText(PREFLIGHT_RESULT.to_owned())),
        }));
        let mut input = tokio::io::sink();

        let outcome = probe_worker(&mut input, &mut output.as_slice()).await;

        assert_eq!(outcome, Ok(()));
    }

    #[tokio::test]
    async fn probe_worker_reports_empty_startup_stream_as_launch_failure() {
        let mut input = tokio::io::sink();
        let mut output = tokio::io::empty();

        let outcome = probe_worker(&mut input, &mut output).await;

        assert!(
            matches!(outcome, Err(CodemodePreflightError::Launch { .. })),
            "unexpected preflight outcome: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn probe_worker_reports_a_mismatched_ready_version_as_incompatible() {
        let output = encode_frame(&FromWorker::Ready {
            version: VERSION + 1,
        });
        let mut input = tokio::io::sink();

        let outcome = probe_worker(&mut input, &mut output.as_slice()).await;

        assert!(
            matches!(
                outcome,
                Err(CodemodePreflightError::Incompatible {
                    expected,
                    found: Some(found),
                    ..
                }) if expected == VERSION && found == VERSION + 1
            ),
            "unexpected preflight outcome: {outcome:?}"
        );
    }

    #[tokio::test]
    async fn probe_worker_reports_a_malformed_frame_as_incompatible() {
        let mut output = vec![0, 0, 0, 5];
        output.extend_from_slice(b"nope!");
        let mut input = tokio::io::sink();

        let outcome = probe_worker(&mut input, &mut output.as_slice()).await;

        assert!(
            matches!(
                outcome,
                Err(CodemodePreflightError::Incompatible {
                    found: None,
                    detail,
                    ..
                }) if detail == "the worker sent a malformed protocol frame"
            ),
            "unexpected preflight outcome: {outcome:?}"
        );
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
