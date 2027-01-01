//! Managed child processes: bounded output, status inspection, and termination.
//!
//! On Linux every command owns a process group and a supervisor task. The
//! supervisor polls the leader without reaping it, so the group id stays valid
//! until the whole group has been signalled. Only then is the leader reaped.
//! Dropping a caller cancels the supervisor rather than abandoning the group.

use std::collections::BTreeMap;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub use dx_core::event::ProcessState;
use dx_core::tool::{ProgressReporter, ToolError, Utf8Progress, Utf8Stream};
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{Child, Command};
use tokio::sync::{broadcast, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

/// Maximum output retained per managed process and per foreground command.
pub const OUTPUT_CAPACITY: usize = 1024 * 1024;

const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Grace between the group's SIGTERM and SIGKILL.
pub(crate) const TERM_GRACE: Duration = Duration::from_millis(500);

/// Bound on waiting for the output readers to reach EOF after the command ends.
pub(crate) const READER_GRACE: Duration = Duration::from_millis(250);

pub(crate) const REAP_TIMEOUT: Duration = Duration::from_secs(2);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

/// Bounded byte buffer that remembers how much output was dropped.
#[derive(Debug)]
pub struct OutputBuffer {
    data: Vec<u8>,
    capacity: usize,
    total: u64,
}

impl OutputBuffer {
    pub fn new(capacity: usize) -> Self {
        Self {
            data: Vec::new(),
            capacity,
            total: 0,
        }
    }

    pub fn push(&mut self, chunk: &[u8]) {
        self.total += chunk.len() as u64;

        if self.data.len() >= self.capacity {
            return;
        }

        let remaining = self.capacity - self.data.len();
        let take = remaining.min(chunk.len());

        self.data.extend_from_slice(&chunk[..take]);
    }

    pub fn text(&self) -> String {
        // Binary output cannot expand past the buffer capacity: each invalid
        // byte would otherwise become a three-byte replacement character.
        dx_core::tool::lossy_text(&self.data, self.capacity)
    }

    pub fn total_bytes(&self) -> u64 {
        self.total
    }

    pub fn truncated(&self) -> bool {
        self.total > self.data.len() as u64
    }

    pub fn dropped_bytes(&self) -> u64 {
        self.total - self.data.len() as u64
    }
}

/// One decoded display-only chunk from a background process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessChunk {
    pub id: String,
    pub chunk: String,
    pub truncated: bool,
    pub session_generation: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSnapshot {
    pub id: String,
    pub name: Option<String>,
    pub command: String,
    /// The session scope that started the process; see
    /// [`ProcessManager::advance_session`].
    pub session_generation: u64,
    pub state: ProcessState,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub elapsed_ms: u128,
    pub total_bytes: u64,
    pub truncated: bool,
    /// A descendant kept an output pipe open past the cleanup bound.
    pub output_incomplete: bool,
    /// Process-group cleanup failed or lost ownership; the outcome is unknown.
    pub cleanup_error: Option<String>,
}

#[derive(Debug, Default)]
struct ManagedState {
    state: Option<ProcessState>,
    exit_code: Option<i32>,
    signal: Option<i32>,
    finished: Option<Instant>,
    output_incomplete: bool,
    cleanup_error: Option<String>,
    /// Set when the user asked the process to stop, so its exit is not news.
    requested_stop: bool,
    /// Set when a wait observed the exit, so its notice is not news either.
    notice_claimed: bool,
}

#[derive(Debug)]
struct Managed {
    id: String,
    name: Option<String>,
    command: String,
    /// The session scope the process was started in.
    session_generation: u64,
    started: Instant,
    output: Arc<Mutex<OutputBuffer>>,
    state: Mutex<ManagedState>,
    cancel: CancellationToken,
    done: watch::Sender<bool>,
}

impl Managed {
    fn is_running(&self) -> bool {
        self.lock_state().state.unwrap_or(ProcessState::Running) == ProcessState::Running
    }

    fn lock_state(&self) -> MutexGuard<'_, ManagedState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn lock_output(&self) -> MutexGuard<'_, OutputBuffer> {
        self.output
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn snapshot(&self) -> ProcessSnapshot {
        let state = self.lock_state();
        let output = self.lock_output();
        let ended = state.finished.unwrap_or_else(Instant::now);

        ProcessSnapshot {
            id: self.id.clone(),
            name: self.name.clone(),
            command: self.command.clone(),
            session_generation: self.session_generation,
            state: state.state.unwrap_or(ProcessState::Running),
            exit_code: state.exit_code,
            signal: state.signal,
            elapsed_ms: ended.duration_since(self.started).as_millis(),
            total_bytes: output.total_bytes(),
            truncated: output.truncated(),
            output_incomplete: state.output_incomplete,
            cleanup_error: state.cleanup_error.clone(),
        }
    }
}

#[derive(Debug)]
pub struct ForegroundOutcome {
    pub state: ProcessState,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub output: String,
    pub total_bytes: u64,
    pub truncated: bool,
    pub timed_out: bool,
    pub cancelled: bool,
    pub output_incomplete: bool,
    pub cleanup_error: Option<String>,
    pub elapsed: Duration,
}

/// One background process published when its supervisor finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessExit {
    pub snapshot: ProcessSnapshot,
    /// The exit followed an explicit `stop`, so it carries no notice.
    pub requested: bool,
}

#[derive(Debug)]
struct SupervisorSlot {
    cancel: CancellationToken,
    handle: JoinHandle<()>,
}

/// Owns every child process started by the shell tool and its supervisor.
///
/// Output is memory-only: each process keeps a bounded [`OutputBuffer`] and
/// publishes display-only progress over a broadcast channel. There is no
/// per-process output file, and journals stay append-only, receiving only the
/// bounded exit notice. Do not add a file that streams, rewrites, or truncates
/// background progress.
#[derive(Debug)]
pub struct ProcessManager {
    max_output_bytes: usize,
    next_id: AtomicU64,
    session_generation: AtomicU64,
    processes: Mutex<BTreeMap<String, Arc<Managed>>>,
    supervisors: Mutex<Vec<SupervisorSlot>>,
    exits: broadcast::Sender<ProcessExit>,
    progress: broadcast::Sender<ProcessChunk>,
    changes: watch::Sender<u64>,
    shutting_down: Arc<AtomicBool>,
}

impl ProcessManager {
    pub fn new(max_output_bytes: usize) -> Self {
        let (changes, _) = watch::channel(0);

        Self {
            max_output_bytes,
            next_id: AtomicU64::new(0),
            session_generation: AtomicU64::new(0),
            processes: Mutex::new(BTreeMap::new()),
            supervisors: Mutex::new(Vec::new()),
            exits: broadcast::channel(64).0,
            progress: broadcast::channel(1024).0,
            changes,
            shutting_down: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Start a new session scope without stopping or hiding existing processes.
    pub fn advance_session(&self) {
        self.session_generation.fetch_add(1, Ordering::Relaxed);
    }

    /// Whether a process started in the session this manager is on now.
    ///
    /// A process outlives the session that started it, so its own scope decides:
    /// only the session that started it may report its exits.
    pub fn is_current(&self, snapshot: &ProcessSnapshot) -> bool {
        self.is_current_generation(snapshot.session_generation)
    }

    /// Whether a process from this session scope still belongs to the current one.
    pub fn is_current_generation(&self, generation: u64) -> bool {
        self.session_generation.load(Ordering::Relaxed) == generation
    }

    /// Check at delivery time: an already buffered exit can predate a switch.
    pub fn is_current_exit(&self, exit: &ProcessExit) -> bool {
        self.is_current(&exit.snapshot)
    }

    /// Subscribe to background-process exits. Every subscriber receives every
    /// exit that happens after it subscribed.
    pub fn subscribe_exits(&self) -> broadcast::Receiver<ProcessExit> {
        self.exits.subscribe()
    }

    /// Subscribe to display-only output from background processes. A slow
    /// subscriber may lag; `output()` remains the authoritative snapshot.
    pub fn subscribe_progress(&self) -> broadcast::Receiver<ProcessChunk> {
        self.progress.subscribe()
    }

    /// Subscribe to background-process lifecycle changes without polling.
    ///
    /// Bumped when a process becomes visible and when its final state lands, so
    /// a watcher can recompute its snapshot without issuing an unrelated command.
    pub fn subscribe_changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    pub fn capacity(&self) -> usize {
        self.max_output_bytes
    }

    fn lock_processes(&self) -> MutexGuard<'_, BTreeMap<String, Arc<Managed>>> {
        self.processes
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn lock_supervisors(&self) -> MutexGuard<'_, Vec<SupervisorSlot>> {
        self.supervisors
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn managed(&self, id: &str) -> Result<Arc<Managed>, ToolError> {
        self.lock_processes()
            .get(id)
            .cloned()
            .ok_or_else(|| ToolError::Failed(format!("unknown process id `{id}`")))
    }

    fn track_supervisor(&self, cancel: CancellationToken, handle: JoinHandle<()>) {
        let mut supervisors = self.lock_supervisors();

        supervisors.retain(|slot| !slot.handle.is_finished());
        supervisors.push(SupervisorSlot { cancel, handle });
    }

    /// Run a command to completion with a timeout, capturing bounded output.
    ///
    /// The returned future only waits for the supervisor. Dropping it cancels
    /// the supervisor, which terminates and reaps the process group off to the
    /// side; no side effect is abandoned unmanaged.
    pub async fn run_foreground(
        &self,
        command: Command,
        timeout: Duration,
    ) -> Result<ForegroundOutcome, ToolError> {
        self.run_foreground_with_progress(command, timeout, None)
            .await
    }

    /// Run a command to completion, streaming display-only chunks as they arrive.
    ///
    /// Progress never affects the recorded outcome: only the bounded buffer is
    /// authoritative, and a reporter error cannot fail the command.
    pub async fn run_foreground_with_progress(
        &self,
        mut command: Command,
        timeout: Duration,
        progress: Option<ProgressReporter>,
    ) -> Result<ForegroundOutcome, ToolError> {
        if !group_cleanup_supported() {
            return Err(ToolError::Failed(
                "managed process groups require Linux; refusing to run without cleanup".to_owned(),
            ));
        }

        configure(&mut command, true);

        let started = Instant::now();
        let mut child = command
            .spawn()
            .map_err(|error| ToolError::Failed(format!("cannot start the command: {error}")))?;
        let pid = child
            .id()
            .ok_or_else(|| ToolError::Failed("the command has no process id".to_owned()))?;
        let output = Arc::new(Mutex::new(OutputBuffer::new(self.max_output_bytes)));
        let readers = take_readers(&mut child, Arc::clone(&output), progress);
        let deadline = tokio::time::Instant::now() + timeout;

        let supervisor = ChildSupervisor {
            child: OwnedChild::new(child, pid),
            pid,
            readers,
            deadline: Some(deadline),
        };
        let cancel = CancellationToken::new();
        let task_cancel = cancel.clone();
        let (sender, receiver) = oneshot::channel();

        let handle = tokio::spawn(async move {
            let outcome = supervisor.run(&task_cancel).await;
            let _ = sender.send(outcome);
        });

        self.track_supervisor(cancel.clone(), handle);

        let _caller = CallerGuard::new(cancel);
        let outcome = receiver.await.map_err(|_| {
            ToolError::Failed("the process supervisor stopped without a result".to_owned())
        })?;

        let (state, exit_code, signal) =
            outcome
                .status
                .map(classify)
                .unwrap_or((ProcessState::Failed, None, None));
        let output = output.lock().unwrap_or_else(|poison| poison.into_inner());

        Ok(ForegroundOutcome {
            state,
            exit_code,
            signal,
            output: output.text(),
            total_bytes: output.total_bytes(),
            truncated: output.truncated(),
            timed_out: outcome.timed_out,
            cancelled: outcome.cancelled,
            output_incomplete: outcome.output_incomplete,
            cleanup_error: outcome.cleanup_error,
            elapsed: started.elapsed(),
        })
    }

    /// Start a command and return immediately with a process id.
    pub async fn spawn_background(
        &self,
        command: Command,
        label: String,
    ) -> Result<String, ToolError> {
        self.spawn_named_background(command, label, None).await
    }

    pub(crate) async fn spawn_named_background(
        &self,
        mut command: Command,
        label: String,
        name: Option<String>,
    ) -> Result<String, ToolError> {
        if !group_cleanup_supported() {
            return Err(ToolError::Failed(
                "managed process groups require Linux; refusing to start without cleanup"
                    .to_owned(),
            ));
        }

        let session_generation = self.session_generation.load(Ordering::Relaxed);
        configure(&mut command, false);

        let mut child = command
            .spawn()
            .map_err(|error| ToolError::Failed(format!("cannot start the command: {error}")))?;
        let pid = child
            .id()
            .ok_or_else(|| ToolError::Failed("the command has no process id".to_owned()))?;
        let id = format!(
            "process-{}",
            self.next_id.fetch_add(1, Ordering::Relaxed) + 1
        );
        let output = Arc::new(Mutex::new(OutputBuffer::new(self.max_output_bytes)));
        let progress = background_reporter(
            self.progress.clone(),
            id.clone(),
            self.max_output_bytes,
            session_generation,
        );
        let readers = take_readers(&mut child, Arc::clone(&output), Some(progress));
        let (done, _receiver) = watch::channel(false);
        let managed = Arc::new(Managed {
            id: id.clone(),
            name,
            command: label,
            session_generation,
            started: Instant::now(),
            output,
            state: Mutex::new(ManagedState::default()),
            cancel: CancellationToken::new(),
            done,
        });
        let supervisor = ChildSupervisor {
            child: OwnedChild::new(child, pid),
            pid,
            readers,
            deadline: None,
        };
        let cancel = managed.cancel.clone();
        let waiter = Arc::clone(&managed);
        let exits = self.exits.clone();
        let changes = self.changes.clone();
        let shutdown_flag = Arc::clone(&self.shutting_down);
        let handle = tokio::spawn(async move {
            let outcome = supervisor.run(&cancel).await;
            let mut state = waiter.lock_state();

            match outcome.status {
                Some(status) => {
                    let (process_state, exit_code, signal) = classify(status);

                    state.state = Some(process_state);
                    state.exit_code = exit_code;
                    state.signal = signal;
                }
                None => state.state = Some(ProcessState::Failed),
            }

            state.output_incomplete = outcome.output_incomplete;
            state.cleanup_error = outcome.cleanup_error;
            state.finished = Some(Instant::now());
            let requested = state.requested_stop;
            drop(state);

            let _ = waiter.done.send_replace(true);
            changes.send_modify(|version| *version += 1);

            // Shutdown is not news to an agent that is going away with it.
            if !shutdown_flag.load(Ordering::Acquire) {
                let _ = exits.send(ProcessExit {
                    snapshot: waiter.snapshot(),
                    requested,
                });
            }
        });

        self.track_supervisor(managed.cancel.clone(), handle);
        self.lock_processes().insert(id.clone(), managed);
        self.changes.send_modify(|version| *version += 1);

        Ok(id)
    }

    pub fn snapshot(&self, id: &str) -> Result<ProcessSnapshot, ToolError> {
        Ok(self.managed(id)?.snapshot())
    }

    /// Output collected so far, plus whether older bytes were dropped.
    pub fn output(&self, id: &str) -> Result<(String, bool, u64), ToolError> {
        let managed = self.managed(id)?;
        let output = managed.lock_output();

        Ok((output.text(), output.truncated(), output.total_bytes()))
    }

    /// Every process this dx instance manages, including ones started before a
    /// session switch.
    pub fn list(&self) -> Vec<ProcessSnapshot> {
        self.lock_processes()
            .values()
            .map(|managed| managed.snapshot())
            .collect()
    }

    /// Session activity excludes older jobs, which remain accessible via `list`.
    pub fn list_current(&self) -> Vec<ProcessSnapshot> {
        self.lock_processes()
            .values()
            .filter(|managed| self.is_current_generation(managed.session_generation))
            .map(|managed| managed.snapshot())
            .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.lock_processes().is_empty()
    }

    /// Cancel a supervisor and wait for its bounded cleanup to finish.
    pub async fn stop(&self, id: &str) -> Result<ProcessSnapshot, ToolError> {
        let managed = self.managed(id)?;

        let mut done = managed.done.subscribe();
        managed.lock_state().requested_stop = true;

        if managed.is_running() {
            managed.cancel.cancel();

            let finished = tokio::time::timeout(STOP_TIMEOUT, async {
                while !*done.borrow() {
                    if done.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;

            if finished.is_err() && managed.is_running() {
                return Err(ToolError::Failed(format!(
                    "process `{id}` did not finish cleanup; the outcome is indeterminate"
                )));
            }
        }

        Ok(managed.snapshot())
    }

    /// Wait for a process to exit, or up to `limit` when one is given.
    ///
    /// Returns the snapshot and whether it had exited. A finished process
    /// returns at once. A wait that observes the exit claims its notice, so the
    /// agent is not told about an exit it just read; a wait that gives up claims
    /// nothing, so the notice can still wake an idle agent.
    pub async fn wait_for_exit(
        &self,
        id: &str,
        limit: Option<Duration>,
    ) -> Result<(ProcessSnapshot, bool), ToolError> {
        let managed = self.managed(id)?;

        // Subscribe before inspecting the state: the watch only stores a value
        // while a receiver exists, so a receiver created after the exit would
        // otherwise see a stale `false` and wait for a wake that never comes.
        let mut done = managed.done.subscribe();
        let wait = async {
            // The state is written before the wake, so a finished process is
            // already visible here even when the wake was missed.
            while managed.is_running() && !*done.borrow() {
                if done.changed().await.is_err() {
                    break;
                }
            }
        };

        let exited = match limit {
            Some(limit) => tokio::time::timeout(limit, wait).await.is_ok(),
            None => {
                wait.await;
                true
            }
        };

        if exited {
            managed.lock_state().notice_claimed = true;
        }

        Ok((managed.snapshot(), exited))
    }

    /// Whether a wait already read this process's exit.
    ///
    /// An unknown id has claimed nothing, so a notice whose process is not in
    /// the table is still delivered.
    pub fn notice_claimed(&self, id: &str) -> bool {
        self.lock_processes()
            .get(id)
            .is_some_and(|managed| managed.lock_state().notice_claimed)
    }

    /// Terminate every managed process group and wait for every supervisor.
    pub async fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::Release);

        for managed in self.lock_processes().values() {
            managed.lock_state().requested_stop = true;
        }

        let supervisors = std::mem::take(&mut *self.lock_supervisors());

        for supervisor in &supervisors {
            supervisor.cancel.cancel();
        }

        for supervisor in supervisors {
            let _ = supervisor.handle.await;
        }
    }

    pub fn describe(&self, id: &str) -> Result<serde_json::Value, ToolError> {
        let snapshot = self.snapshot(id)?;

        Ok(json!({
            "process_id": snapshot.id,
            "name": snapshot.name,
            "command": snapshot.command,
            "state": snapshot.state.as_str(),
            "exit_code": snapshot.exit_code,
            "signal": snapshot.signal,
            "elapsed_ms": snapshot.elapsed_ms,
            "total_bytes": snapshot.total_bytes,
            "truncated": snapshot.truncated,
            "output_incomplete": snapshot.output_incomplete,
            "cleanup_error": snapshot.cleanup_error,
        }))
    }
}

fn configure(command: &mut Command, kill_on_drop: bool) {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(kill_on_drop);

    #[cfg(unix)]
    command.process_group(0);
}

/// Build the display-only reporter for one background process.
///
/// The reporter owns its decoder and byte budget, so stdout and stderr share
/// one ordering and a character split across two reads is not corrupted. It
/// announces truncation once and then stops copying bytes; the bounded output
/// buffer stays authoritative.
fn background_reporter(
    sender: broadcast::Sender<ProcessChunk>,
    id: String,
    budget: usize,
    session_generation: u64,
) -> ProgressReporter {
    struct State {
        stream: Utf8Stream,
        sent: usize,
        announced: bool,
    }

    let gate = Arc::new(tokio::sync::Mutex::new(()));
    let state = Arc::new(Mutex::new(State {
        stream: Utf8Stream::new(),
        sent: 0,
        announced: false,
    }));

    ProgressReporter::new(move |bytes: Vec<u8>| {
        let gate = Arc::clone(&gate);
        let state = Arc::clone(&state);
        let sender = sender.clone();
        let id = id.clone();

        async move {
            if bytes.is_empty() {
                return;
            }

            let _gate = gate.lock().await;
            let chunk = {
                let mut state = state.lock().unwrap_or_else(|poison| poison.into_inner());

                if state.announced {
                    None
                } else {
                    let text = state.stream.push(&bytes);

                    if text.is_empty() {
                        None
                    } else {
                        let mut take = text.len().min(budget.saturating_sub(state.sent));

                        while take > 0 && !text.is_char_boundary(take) {
                            take -= 1;
                        }

                        state.sent += take;

                        let truncated = state.sent >= budget;

                        if truncated {
                            state.announced = true;
                        }

                        Some(ProcessChunk {
                            id,
                            chunk: text[..take].to_owned(),
                            truncated,
                            session_generation,
                        })
                    }
                }
            };

            if let Some(chunk) = chunk {
                let _ = sender.send(chunk);
            }
        }
    })
}

/// One spawned pipe reader and the token that stops waiting for pipe input.
///
/// Dropping the task aborts it, so dropping a caller cannot detach a reader
/// that is suspended on progress publication.
pub(crate) struct ReaderTask {
    input_stop: CancellationToken,
    handle: Option<JoinHandle<bool>>,
}

impl ReaderTask {
    pub(crate) fn new(input_stop: CancellationToken, handle: JoinHandle<bool>) -> Self {
        Self {
            input_stop,
            handle: Some(handle),
        }
    }
}

impl Drop for ReaderTask {
    fn drop(&mut self) {
        if let Some(handle) = &self.handle {
            handle.abort();
        }
    }
}

fn take_readers(
    child: &mut Child,
    output: Arc<Mutex<OutputBuffer>>,
    progress: Option<ProgressReporter>,
) -> Vec<ReaderTask> {
    let mut readers = Vec::new();

    if let Some(stdout) = child.stdout.take() {
        let input_stop = CancellationToken::new();

        readers.push(ReaderTask::new(
            input_stop.clone(),
            tokio::spawn(pump(
                stdout,
                Arc::clone(&output),
                progress.clone().map(Utf8Progress::new),
                input_stop,
            )),
        ));
    }

    if let Some(stderr) = child.stderr.take() {
        let input_stop = CancellationToken::new();

        readers.push(ReaderTask::new(
            input_stop.clone(),
            tokio::spawn(pump(
                stderr,
                output,
                progress.map(Utf8Progress::new),
                input_stop,
            )),
        ));
    }

    readers
}

/// Read one pipe into the authoritative buffer and await display progress.
///
/// Returns `true` when waiting for pipe input ended at the inherited-pipe
/// deadline instead of EOF; progress publication is never interrupted here.
async fn pump<R>(
    mut reader: R,
    output: Arc<Mutex<OutputBuffer>>,
    mut progress: Option<Utf8Progress>,
    input_stop: CancellationToken,
) -> bool
where
    R: AsyncRead + Unpin,
{
    let mut buffer = [0_u8; 8192];

    loop {
        let read = tokio::select! {
            biased;
            read = reader.read(&mut buffer) => read,
            () = input_stop.cancelled() => return true,
        };

        match read {
            Ok(0) => break,
            Ok(read) => {
                output
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push(&buffer[..read]);

                if let Some(progress) = &mut progress {
                    progress.report(&buffer[..read]).await;
                }
            }
            Err(_) => break,
        }
    }

    if let Some(progress) = &mut progress {
        progress.finish().await;
    }

    false
}

struct CallerGuard(CancellationToken);

impl CallerGuard {
    fn new(cancel: CancellationToken) -> Self {
        Self(cancel)
    }
}

impl Drop for CallerGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

struct OwnedChild {
    child: Child,
    pid: u32,
    armed: bool,
}

impl OwnedChild {
    fn new(child: Child, pid: u32) -> Self {
        Self {
            child,
            pid,
            armed: true,
        }
    }

    async fn wait(&mut self) -> std::io::Result<ExitStatus> {
        let result = self.child.wait().await;

        // Never signal after a failed reap: the pid may already belong to
        // another process and only the kernel knows.
        self.armed = false;

        result
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for OwnedChild {
    fn drop(&mut self) {
        if self.armed {
            // Best effort: the supervisor is being dropped before reaping.
            let _ = kill_group(self.pid, GroupSignal::Kill);
        }
    }
}

struct SupervisorOutcome {
    status: Option<ExitStatus>,
    timed_out: bool,
    cancelled: bool,
    output_incomplete: bool,
    cleanup_error: Option<String>,
}

struct ChildSupervisor {
    child: OwnedChild,
    pid: u32,
    readers: Vec<ReaderTask>,
    deadline: Option<tokio::time::Instant>,
}

impl ChildSupervisor {
    async fn run(self, cancel: &CancellationToken) -> SupervisorOutcome {
        let mut timed_out = false;
        let mut cancelled = false;
        let mut cleanup_error = None;

        loop {
            if cancel.is_cancelled() {
                cancelled = true;
                break;
            }

            match leader_exited(self.pid) {
                LeaderPoll::Exited => return self.finish_normally(cancel).await,
                LeaderPoll::Running => {}
                LeaderPoll::OwnershipLost => {
                    return self.lost_ownership(cancel, timed_out, cancelled).await;
                }
                LeaderPoll::Failed(message) => {
                    cleanup_error = Some(message);
                    break;
                }
            }

            match self.deadline {
                Some(deadline) => {
                    let now = tokio::time::Instant::now();

                    if now >= deadline {
                        timed_out = true;
                        break;
                    }

                    tokio::select! {
                        () = cancel.cancelled() => {
                            cancelled = true;
                            break;
                        }
                        () = tokio::time::sleep_until((now + POLL_INTERVAL).min(deadline)) => {}
                    }
                }
                None => {
                    tokio::select! {
                        () = cancel.cancelled() => {
                            cancelled = true;
                            break;
                        }
                        () = tokio::time::sleep(POLL_INTERVAL) => {}
                    }
                }
            }
        }

        self.terminate(cancel, timed_out, cancelled, cleanup_error)
            .await
    }

    async fn finish_normally(mut self, cancel: &CancellationToken) -> SupervisorOutcome {
        let mut cleanup_error = None;

        // The shell leader is a zombie and keeps the group id allocated. Kill
        // every remaining member immediately, then reap the leader.
        if let Err(error) = kill_group(self.pid, GroupSignal::Kill) {
            cleanup_error = Some(error);
        }

        let (status, reap_error) = self.reap().await;

        if cleanup_error.is_none() {
            cleanup_error = reap_error;
        }

        // The report timeout covers command execution, not waiting for a slow
        // progress consumer to resume.
        let timed_out = self
            .deadline
            .is_some_and(|deadline| tokio::time::Instant::now() >= deadline);
        let output_incomplete = drain_readers(&mut self.readers, Some(cancel), false).await;

        SupervisorOutcome {
            status,
            timed_out,
            cancelled: false,
            output_incomplete,
            cleanup_error,
        }
    }

    async fn terminate(
        mut self,
        cancel: &CancellationToken,
        timed_out: bool,
        cancelled: bool,
        mut cleanup_error: Option<String>,
    ) -> SupervisorOutcome {
        if let Err(error) = kill_group(self.pid, GroupSignal::Term) {
            cleanup_error.get_or_insert(error);
        }

        let grace_end = Instant::now() + TERM_GRACE;

        loop {
            match leader_exited(self.pid) {
                LeaderPoll::Exited => break,
                LeaderPoll::Running => {
                    if Instant::now() >= grace_end {
                        break;
                    }

                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                LeaderPoll::OwnershipLost => {
                    self.child.disarm();

                    let output_incomplete =
                        drain_readers(&mut self.readers, Some(cancel), true).await;

                    return SupervisorOutcome {
                        status: None,
                        timed_out,
                        cancelled,
                        output_incomplete,
                        cleanup_error: Some(
                            "lost ownership of the process group; cleanup is indeterminate"
                                .to_owned(),
                        ),
                    };
                }
                LeaderPoll::Failed(message) => {
                    cleanup_error.get_or_insert(message);
                    break;
                }
            }
        }

        if let Err(error) = kill_group(self.pid, GroupSignal::Kill) {
            cleanup_error.get_or_insert(error);
        }

        let (status, reap_error) = self.reap().await;

        if cleanup_error.is_none() {
            cleanup_error = reap_error;
        }

        let output_incomplete = drain_readers(&mut self.readers, Some(cancel), true).await;

        SupervisorOutcome {
            status,
            timed_out,
            cancelled,
            output_incomplete,
            cleanup_error,
        }
    }

    async fn lost_ownership(
        mut self,
        cancel: &CancellationToken,
        timed_out: bool,
        cancelled: bool,
    ) -> SupervisorOutcome {
        self.child.disarm();

        let output_incomplete = drain_readers(&mut self.readers, Some(cancel), true).await;

        SupervisorOutcome {
            status: None,
            timed_out,
            cancelled,
            output_incomplete,
            cleanup_error: Some(
                "lost ownership of the process group; cleanup is indeterminate".to_owned(),
            ),
        }
    }

    async fn reap(&mut self) -> (Option<ExitStatus>, Option<String>) {
        match tokio::time::timeout(REAP_TIMEOUT, self.child.wait()).await {
            Ok(Ok(status)) => (Some(status), None),
            Ok(Err(error)) => (None, Some(format!("cannot reap the command: {error}"))),
            Err(_) => (None, Some("timed out while reaping the command".to_owned())),
        }
    }
}

async fn wait_for_cancel(cancel: Option<&CancellationToken>) {
    match cancel {
        Some(token) => token.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

enum ReaderWait {
    Finished(bool),
    TimedOut,
}

async fn wait_for_reader(reader: &mut ReaderTask, deadline: tokio::time::Instant) -> ReaderWait {
    let Some(handle) = reader.handle.as_mut() else {
        return ReaderWait::Finished(false);
    };

    match tokio::time::timeout_at(deadline, &mut *handle).await {
        Ok(result) => ReaderWait::Finished(result.unwrap_or(true)),
        Err(_) => ReaderWait::TimedOut,
    }
}

enum PendingWait {
    Finished(Result<bool, tokio::task::JoinError>),
    Cancelled,
}

async fn wait_for_pending(
    handle: &mut JoinHandle<bool>,
    cancel: Option<&CancellationToken>,
) -> PendingWait {
    let abort = handle.abort_handle();

    tokio::select! {
        biased;
        () = wait_for_cancel(cancel) => {
            abort.abort();
            PendingWait::Cancelled
        }
        result = &mut *handle => PendingWait::Finished(result),
    }
}

/// Wait up to the inherited-pipe grace for the readers to reach EOF.
///
/// Readers waiting for pipe input are stopped at the deadline and mark the
/// output incomplete. A reader blocked delivering progress is not waiting for
/// pipe input: it may finish its publication first, unless the command was
/// terminated/cancelled or cancellation arrives during the wait. The grace
/// itself always runs, so an explicit stop can still collect final output from
/// readers whose pipes already closed.
pub(crate) async fn drain_readers(
    readers: &mut [ReaderTask],
    cancel: Option<&CancellationToken>,
    abort_pending: bool,
) -> bool {
    let deadline = tokio::time::Instant::now() + READER_GRACE;
    let mut incomplete = false;

    for reader in readers.iter_mut() {
        if let ReaderWait::Finished(reader_incomplete) = wait_for_reader(reader, deadline).await {
            incomplete |= reader_incomplete;
            reader.handle = None;
        }
    }

    if abort_pending {
        let mut had_pending = false;

        for reader in readers.iter_mut() {
            if reader.handle.is_some() {
                had_pending = true;
                reader.input_stop.cancel();

                if let Some(handle) = reader.handle.as_ref() {
                    handle.abort();
                }
            }
        }

        for reader in readers.iter_mut() {
            if let Some(handle) = reader.handle.take() {
                let _ = handle.await;
            }
        }

        incomplete |= had_pending;

        return incomplete;
    }

    for reader in readers.iter_mut() {
        if reader.handle.is_some() {
            reader.input_stop.cancel();
        }
    }

    for reader in readers.iter_mut() {
        let Some(handle) = reader.handle.as_mut() else {
            continue;
        };

        match wait_for_pending(handle, cancel).await {
            PendingWait::Finished(Ok(reader_incomplete)) => incomplete |= reader_incomplete,
            PendingWait::Finished(Err(_)) => incomplete = true,
            PendingWait::Cancelled => {
                if let Some(handle) = reader.handle.take() {
                    let _ = handle.await;
                }

                incomplete = true;
            }
        }

        reader.handle = None;
    }

    incomplete
}

#[derive(Clone, Copy)]
pub(crate) enum GroupSignal {
    Term,
    Kill,
}

fn group_cleanup_supported() -> bool {
    cfg!(target_os = "linux")
}

enum LeaderPoll {
    Running,
    Exited,
    OwnershipLost,
    Failed(String),
}

#[cfg(target_os = "linux")]
fn leader_exited(pid: u32) -> LeaderPoll {
    use nix::errno::Errno;
    use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
    use nix::unistd::Pid;

    let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;

    match waitid(Id::Pid(Pid::from_raw(pid as i32)), flags) {
        Ok(WaitStatus::StillAlive) => LeaderPoll::Running,
        Ok(_) => LeaderPoll::Exited,
        Err(Errno::ECHILD) => LeaderPoll::OwnershipLost,
        Err(error) => LeaderPoll::Failed(format!(
            "cannot inspect the process group while it is still owned: {error}"
        )),
    }
}

#[cfg(not(target_os = "linux"))]
fn leader_exited(_pid: u32) -> LeaderPoll {
    LeaderPoll::Failed("managed process groups require Linux".to_owned())
}

#[cfg(target_os = "linux")]
pub(crate) fn kill_group(pid: u32, signal: GroupSignal) -> Result<(), String> {
    use nix::errno::Errno;
    use nix::sys::signal::{Signal, killpg};
    use nix::unistd::Pid;

    let signal = match signal {
        GroupSignal::Term => Signal::SIGTERM,
        GroupSignal::Kill => Signal::SIGKILL,
    };

    match killpg(Pid::from_raw(pid as i32), signal) {
        Ok(()) | Err(Errno::ESRCH) => Ok(()),
        Err(error) => Err(format!("cannot signal process group {pid}: {error}")),
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn kill_group(_pid: u32, _signal: GroupSignal) -> Result<(), String> {
    Err("managed process groups require Linux".to_owned())
}

fn classify(status: ExitStatus) -> (ProcessState, Option<i32>, Option<i32>) {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;

        match status.code() {
            Some(code) => (ProcessState::Exited, Some(code), None),
            None => (ProcessState::Signalled, None, status.signal()),
        }
    }

    #[cfg(not(unix))]
    {
        (ProcessState::Exited, status.code(), None)
    }
}

#[cfg(test)]
mod tests {
    use super::OutputBuffer;
    use std::time::Duration;

    #[test]
    fn output_buffer_keeps_the_first_bytes_and_counts_the_rest() {
        let mut buffer = OutputBuffer::new(8);

        buffer.push(b"abcd");
        buffer.push(b"efghijkl");

        assert_eq!(buffer.text(), "abcdefgh");
        assert_eq!(buffer.total_bytes(), 12);
        assert!(buffer.truncated());
        assert_eq!(buffer.dropped_bytes(), 4);
    }

    #[tokio::test]
    async fn foreground_progress_reports_each_chunk_without_changing_the_outcome() {
        let manager = super::ProcessManager::new(1024);
        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg("printf 'alpha'; printf 'beta'");
        let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let sink = std::sync::Arc::clone(&seen);
        let progress = dx_core::tool::ProgressReporter::new(move |bytes: Vec<u8>| {
            let sink = std::sync::Arc::clone(&sink);

            async move {
                sink.lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .push_str(&String::from_utf8_lossy(&bytes));
            }
        });
        let outcome = manager
            .run_foreground_with_progress(
                command,
                std::time::Duration::from_secs(10),
                Some(progress),
            )
            .await
            .expect("command runs");

        assert_eq!(outcome.output, "alphabeta");
        assert!(outcome.exit_code == Some(0));

        let seen = seen
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();

        assert_eq!(seen, "alphabeta", "every byte is reported exactly once");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn foreground_progress_waits_past_drain_grace_for_the_consumer() {
        use std::sync::Arc;

        use tokio::sync::mpsc;
        use tokio::time::timeout;

        let manager = super::ProcessManager::new(32 * 1024);
        let expected = format!("{}TAIL", "a".repeat(9000));
        let (sender, mut receiver) = mpsc::channel::<Vec<u8>>(1);

        sender
            .send(b"PRIME".to_vec())
            .await
            .expect("prime the capacity-one channel");

        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_reporter = Arc::clone(&entered);
        let progress = dx_core::tool::ProgressReporter::new(move |bytes: Vec<u8>| {
            let sender = sender.clone();
            let entered = Arc::clone(&entered_reporter);

            async move {
                entered.notify_one();
                let _ = sender.send(bytes).await;
            }
        });
        let mut command = tokio::process::Command::new("bash");

        command
            .arg("-c")
            .arg("head -c 9000 /dev/zero | tr '\\0' 'a'; printf 'TAIL'");

        let handle = tokio::spawn(async move {
            manager
                .run_foreground_with_progress(command, Duration::from_secs(10), Some(progress))
                .await
        });

        timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("the reader reaches the blocked report");
        tokio::time::sleep(super::READER_GRACE + Duration::from_millis(300)).await;

        assert!(
            !handle.is_finished(),
            "a pending report must survive the drain grace"
        );

        let reported = timeout(Duration::from_secs(5), async {
            let mut reported = Vec::new();
            let mut primed = false;

            while let Some(chunk) = receiver.recv().await {
                if !primed {
                    assert_eq!(chunk, b"PRIME");
                    primed = true;
                    continue;
                }

                reported.extend(chunk);
            }

            reported
        })
        .await
        .expect("progress completes after the consumer resumes");
        let outcome = timeout(Duration::from_secs(5), handle)
            .await
            .expect("the run completes after the consumer resumes")
            .expect("the supervisor task joins")
            .expect("the command runs");

        assert_eq!(outcome.exit_code, Some(0));
        assert!(!outcome.timed_out);
        assert_eq!(outcome.output, expected);
        assert!(!outcome.output_incomplete);
        assert_eq!(reported, expected.as_bytes());
    }

    #[test]
    fn output_buffer_reports_no_truncation_below_capacity() {
        let mut buffer = OutputBuffer::new(16);

        buffer.push(b"hello");

        assert!(!buffer.truncated());
        assert_eq!(buffer.dropped_bytes(), 0);
    }

    #[test]
    fn invalid_utf8_output_is_bounded_to_the_buffer_capacity() {
        let mut buffer = OutputBuffer::new(64);

        buffer.push(&[0xff; 256]);

        let text = buffer.text();

        assert!(text.len() <= 64, "{} bytes", text.len());
        assert!(text.starts_with('\u{FFFD}'), "{text:?}");
        assert!(buffer.truncated());
        assert_eq!(buffer.total_bytes(), 256);

        // A multibyte character cut by the capture limit stays valid UTF-8.
        let mut split = OutputBuffer::new(4);

        split.push("abéé".as_bytes());

        let text = split.text();

        assert!(text.len() <= 4, "{} bytes", text.len());
        assert_eq!(text, "abé");
        assert!(text.is_char_boundary(text.len()));
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn background_progress_arrives_before_the_process_exits() {
        use std::sync::{Arc, Mutex};

        let manager = super::ProcessManager::new(4096);
        let mut progress = manager.subscribe_progress();
        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg(
        "printf 'first\\n'; printf 'to-stderr\\n' >&2; printf '\\303'; sleep 0.2; printf '\\251\\n'; sleep 10",
    );

        let id = manager
            .spawn_background(command, "stream".to_owned())
            .await
            .expect("spawn");
        let seen = Arc::new(Mutex::new(String::new()));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        while tokio::time::Instant::now() < deadline {
            let Ok(Ok(chunk)) =
                tokio::time::timeout(Duration::from_millis(500), progress.recv()).await
            else {
                continue;
            };

            assert_eq!(chunk.id, id);
            seen.lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push_str(&chunk.chunk);

            let seen = seen
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone();

            if seen.contains("first") && seen.contains("to-stderr") && seen.contains("é") {
                break;
            }
        }

        let seen = seen
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();

        assert!(seen.contains("first"), "{seen:?}");
        assert!(seen.contains("to-stderr"), "{seen:?}");
        assert!(
            seen.contains("é"),
            "a split multibyte character was corrupted: {seen:?}"
        );

        manager.stop(&id).await.expect("stop");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cancelling_foreground_wait_releases_a_blocked_publication() {
        use std::sync::Arc;

        use tokio::time::timeout;

        let manager = Arc::new(super::ProcessManager::new(4096));
        let runner = Arc::clone(&manager);
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let release_slot = Arc::new(std::sync::Mutex::new(Some(release_tx)));
        let entered = Arc::new(tokio::sync::Notify::new());
        let entered_reporter = Arc::clone(&entered);
        let progress = dx_core::tool::ProgressReporter::new(move |_bytes: Vec<u8>| {
            let pending_sender = release_slot
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .take();
            let entered = Arc::clone(&entered_reporter);

            async move {
                let _pending_sender = pending_sender;
                entered.notify_one();
                std::future::pending::<()>().await;
            }
        });
        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg("printf 'blocked'");

        let handle = tokio::spawn(async move {
            runner
                .run_foreground_with_progress(command, Duration::from_secs(10), Some(progress))
                .await
        });

        timeout(Duration::from_secs(5), entered.notified())
            .await
            .expect("the reader reaches the pending report");
        tokio::time::sleep(super::READER_GRACE + Duration::from_millis(300)).await;

        assert!(
            !handle.is_finished(),
            "normal drain must wait for the pending publication"
        );

        handle.abort();
        let _ = handle.await;

        let released = timeout(Duration::from_secs(1), release_rx).await;

        assert!(
            released.is_ok(),
            "cancellation must interrupt an indefinite publication wait"
        );

        timeout(Duration::from_secs(2), manager.shutdown())
            .await
            .expect("the cancelled supervisor finishes cleanup");
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn explicit_stop_after_pipes_close_reports_complete_output() {
        let manager = super::ProcessManager::new(4096);
        let dir = tempfile::tempdir().expect("temp dir");
        let marker = dir.path().join("closed");
        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg(format!(
            "printf 'OUT-MARK'; printf 'ERR-MARK' >&2; exec 1>&- 2>&-; echo closed > '{}'; sleep 30",
            marker.display()
        ));

        let id = manager
            .spawn_background(command, "close pipes then sleep".to_owned())
            .await
            .expect("spawn");

        for _ in 0..500 {
            if marker.exists() {
                break;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(marker.exists(), "the command closed its pipes");

        let mut buffered = String::new();

        for _ in 0..500 {
            let (text, _, _) = manager.output(&id).expect("output");

            if text.contains("OUT-MARK") && text.contains("ERR-MARK") {
                buffered = text;
                break;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert_eq!(buffered.len(), 16, "{buffered:?}");

        let snapshot = manager.stop(&id).await.expect("stop");

        assert!(
            !snapshot.output_incomplete,
            "closing both pipes must not be reported as incomplete output"
        );

        let (output, truncated, total) = manager.output(&id).expect("output");

        assert!(!truncated);
        assert_eq!(total, 16);
        assert!(output.contains("OUT-MARK"), "{output:?}");
        assert!(output.contains("ERR-MARK"), "{output:?}");

        manager.shutdown().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_natural_exit_is_published_exactly_once() {
        use std::time::Duration;

        let manager = super::ProcessManager::new(4096);
        let mut exits = manager.subscribe_exits();
        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg("printf done");

        let id = manager
            .spawn_background(command, "printf done".to_owned())
            .await
            .expect("spawn");
        let exit = tokio::time::timeout(Duration::from_secs(10), exits.recv())
            .await
            .expect("an exit event")
            .expect("sender alive");

        assert_eq!(exit.snapshot.id, id);
        assert_eq!(exit.snapshot.state, super::ProcessState::Exited);
        assert_eq!(exit.snapshot.exit_code, Some(0));
        assert!(!exit.requested);
        assert!(exits.try_recv().is_err(), "the exit was published twice");

        manager.shutdown().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_buffered_exit_is_not_current_after_a_session_switch() {
        let manager = super::ProcessManager::new(4096);
        let mut exits = manager.subscribe_exits();

        for current in [false, true] {
            let id = manager
                .spawn_background(tokio::process::Command::new("true"), "true".into())
                .await
                .unwrap();
            let exit = tokio::time::timeout(std::time::Duration::from_secs(10), exits.recv())
                .await
                .unwrap()
                .unwrap();

            if !current {
                manager.advance_session();
            }

            assert_eq!(exit.snapshot.id, id);
            assert_eq!(manager.is_current_exit(&exit), current);
        }

        manager.shutdown().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_snapshot_names_the_session_that_started_the_process() {
        let manager = super::ProcessManager::new(4096);
        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg("sleep 30");

        let before = manager
            .spawn_background(command, "sleep 30".to_owned())
            .await
            .expect("spawn");

        assert!(manager.is_current(&manager.snapshot(&before).expect("snapshot")));

        manager.advance_session();

        assert!(!manager.is_current(&manager.snapshot(&before).expect("snapshot")));
        assert!(
            manager.list().iter().any(|process| process.id == before),
            "a process started before the switch must stay listed"
        );

        let after = manager
            .spawn_background(tokio::process::Command::new("true"), "true".into())
            .await
            .expect("spawn");

        assert!(manager.is_current(&manager.snapshot(&after).expect("snapshot")));
        assert!(matches!(manager.list_current().as_slice(), [row] if row.id == after));
        assert!(
            !manager.is_current(&manager.snapshot(&before).expect("snapshot")),
            "a later process made the earlier one current again"
        );

        manager.shutdown().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_wait_that_reads_an_exit_claims_its_notice() {
        use std::time::Duration;

        let manager = super::ProcessManager::new(4096);
        let mut exits = manager.subscribe_exits();
        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg("printf done");

        let id = manager
            .spawn_background(command, "printf done".to_owned())
            .await
            .expect("spawn");
        let exit = tokio::time::timeout(Duration::from_secs(10), exits.recv())
            .await
            .expect("an exit event")
            .expect("sender alive");

        assert_eq!(exit.snapshot.id, id);

        // The process is already finished, so the wait must not sleep on a wake
        // that has come and gone.
        let (snapshot, exited) = tokio::time::timeout(
            Duration::from_millis(500),
            manager.wait_for_exit(&id, Some(Duration::from_secs(30))),
        )
        .await
        .expect("a finished process returns at once")
        .expect("wait");

        assert!(exited);
        assert_eq!(snapshot.state, super::ProcessState::Exited);
        assert_eq!(snapshot.exit_code, Some(0));
        assert!(manager.notice_claimed(&id));

        manager.shutdown().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_wait_that_times_out_claims_nothing() {
        use std::time::Duration;

        let manager = super::ProcessManager::new(4096);
        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg("sleep 30");

        let id = manager
            .spawn_background(command, "sleep 30".to_owned())
            .await
            .expect("spawn");
        let (snapshot, exited) = manager
            .wait_for_exit(&id, Some(Duration::from_millis(100)))
            .await
            .expect("wait");

        assert!(!exited);
        assert_eq!(snapshot.state, super::ProcessState::Running);
        assert!(
            !manager.notice_claimed(&id),
            "a timed-out wait claimed the notice"
        );

        manager.shutdown().await;
    }

    #[test]
    fn an_unknown_process_has_claimed_nothing() {
        let manager = super::ProcessManager::new(1024);

        assert!(!manager.notice_claimed("process-999"));
        assert!(manager.snapshot("process-999").is_err());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_requested_stop_is_flagged_and_shutdown_publishes_nothing() {
        use std::time::Duration;

        let manager = super::ProcessManager::new(4096);
        let mut exits = manager.subscribe_exits();
        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg("sleep 30");

        let id = manager
            .spawn_background(command, "sleep 30".to_owned())
            .await
            .expect("spawn");
        let snapshot = manager.stop(&id).await.expect("stop");
        let exit = tokio::time::timeout(Duration::from_secs(10), exits.recv())
            .await
            .expect("an exit event")
            .expect("sender alive");

        assert_eq!(snapshot.id, id);
        assert_eq!(exit.snapshot.id, id);
        assert!(exit.requested);

        let mut shutdown_exits = manager.subscribe_exits();
        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg("sleep 30");
        manager
            .spawn_background(command, "sleep 30".to_owned())
            .await
            .expect("spawn");
        manager.shutdown().await;

        assert!(
            shutdown_exits.try_recv().is_err(),
            "shutdown published a process exit"
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_finished_process_retains_completion_without_waiters() {
        let manager = super::ProcessManager::new(4096);
        let id = manager
            .spawn_background(tokio::process::Command::new("true"), "true".into())
            .await
            .expect("spawn");
        let managed = manager.lock_processes().get(&id).cloned().expect("tracked");

        for _ in 0..500 {
            if !managed.is_running() {
                break;
            }

            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(!managed.is_running(), "the process finished");
        assert!(
            *managed.done.borrow(),
            "completion must be retained when no waiter was subscribed"
        );

        let started = std::time::Instant::now();
        manager
            .stop(&id)
            .await
            .expect("stop an already finished process");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "stop waited after the process had already finished"
        );

        manager.shutdown().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn stop_concurrent_with_natural_exit_does_not_wait_for_the_timeout() {
        let manager = super::ProcessManager::new(4096);

        for _ in 0..20 {
            let mut command = tokio::process::Command::new("bash");
            command.arg("-c").arg("sleep 0.005");
            let id = manager
                .spawn_background(command, "brief".into())
                .await
                .expect("spawn");
            let started = std::time::Instant::now();
            manager.stop(&id).await.expect("stop");
            assert!(
                started.elapsed() < Duration::from_secs(1),
                "stop waited after a concurrent exit"
            );
        }

        manager.shutdown().await;
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn shutdown_cancels_every_slow_process_concurrently() {
        let manager = super::ProcessManager::new(4096);

        for index in 0..4 {
            let mut command = tokio::process::Command::new("bash");
            command
                .arg("-c")
                .arg("trap '' TERM; while :; do sleep 1; done");
            manager
                .spawn_background(command, format!("slow {index}"))
                .await
                .expect("spawn");
        }

        let started = std::time::Instant::now();
        manager.shutdown().await;
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(1200),
            "shutdown stopped slow processes serially: {elapsed:?}"
        );
    }
}
