//! Headless rendering.
//!
//! Text output is for people; JSON output is a versioned, one-object-per-line
//! event stream on stdout. All diagnostics go to stderr so a consumer can pipe
//! stdout straight into `jq`.

use std::io::{self, BufWriter, Write};
use std::time::Duration;

use dx_core::tool::ToolStatus;
use serde::Serialize;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::OutputFormat;
use crate::text::{terminal_safe, terminal_safe_line};

/// Frontend numbering excludes internal session transitions.
#[derive(Debug, Clone)]
pub(crate) struct SequencedEvent {
    pub seq: u64,
    pub event: dx_core::event::AgentEvent,
}

/// Bump only with an incompatible change to the JSONL envelope or event schema.
///
/// dx removed the `tool_approval_requested` and `tool_approval_resolved` events
/// when coding mode became autonomous. Consumers that matched those variants
/// must tolerate their absence; the envelope and every remaining event field
/// stay compatible, so the version is unchanged.
pub const JSONL_SCHEMA_VERSION: u64 = 1;

/// How many rendered events may wait for the writer thread.
///
/// The queue is bounded so a stalled reader costs a fixed amount of memory, and
/// small enough that the turn loop notices it is ahead of the writer.
const OUTPUT_QUEUE_DEPTH: usize = 64;

/// How long shutdown waits for the writer thread before abandoning it.
///
/// It bounds both the drain of the trailing events and the final flush, so a
/// stdout whose reader stopped can delay exit by at most this much.
pub(crate) const WRITER_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);

/// The handle the turn loop uses to hand events to the thread that owns stdout.
///
/// Rendering and flushing are blocking calls, so they run on a dedicated thread:
/// the turn loop stays free to poll the agent and to observe cancellation while a
/// pipe with no reader absorbs bytes.
pub struct OutputWriter {
    events: mpsc::Sender<SequencedEvent>,
    done: oneshot::Receiver<io::Result<()>>,
    status: watch::Receiver<WriterStatus>,
}

/// What the writer thread is doing, observable by the pump supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WriterStatus {
    Running,
    Failed,
    Finished,
}

/// What queueing an event produced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendOutcome {
    /// The writer thread will print the event.
    Queued,
    /// Cancellation won while the queue was full; the event was dropped.
    Cancelled,
    /// The writer thread stopped, so the event cannot be printed.
    Closed,
}

/// How the writer thread ended.
#[derive(Debug)]
pub enum WriterStop {
    /// Every queued event was rendered and flushed.
    Flushed,
    /// The writer failed; its error is the one it hit.
    Failed(io::Error),
    /// The writer did not finish in `WRITER_SHUTDOWN_TIMEOUT` (or stopped
    /// without reporting) and was abandoned.
    Abandoned,
}

impl OutputWriter {
    /// Start the writer thread that owns the process's stdout.
    pub fn stdout(format: OutputFormat) -> io::Result<Self> {
        Self::spawn(format, io::stdout())
    }

    /// Start the writer thread over `out`. The unit tests hand it a recording or
    /// a permanently blocked writer.
    pub fn spawn<W: Write + Send + 'static>(format: OutputFormat, out: W) -> io::Result<Self> {
        let (events, queue) = mpsc::channel(OUTPUT_QUEUE_DEPTH);
        let (done, finished) = oneshot::channel();
        let (status, statuses) = watch::channel(WriterStatus::Running);

        // A plain thread, not a blocking task: the runtime must never wait for
        // this one, so an abandoned writer cannot hold up process exit.
        std::thread::Builder::new()
            .name("dx-output".to_owned())
            .spawn(move || {
                let result = render_queued(format, out, queue);

                match &result {
                    Ok(()) => {
                        status.send_replace(WriterStatus::Finished);
                    }
                    Err(_) => {
                        status.send_replace(WriterStatus::Failed);
                    }
                }

                // The receiver is gone whenever shutdown abandoned the thread.
                let _ = done.send(result);
            })?;

        Ok(Self {
            events,
            done: finished,
            status: statuses,
        })
    }

    /// Hand one event to the writer thread.
    ///
    /// Cancellation wins over a full queue: the wait for room is abandoned as
    /// soon as `cancel` fires, so a stalled reader can never keep the turn loop
    /// from noticing Ctrl-C.
    pub async fn send(&self, event: SequencedEvent, cancel: &CancellationToken) -> SendOutcome {
        if cancel.is_cancelled() {
            return SendOutcome::Cancelled;
        }

        tokio::select! {
            _ = cancel.cancelled() => SendOutcome::Cancelled,
            queued = self.events.send(event) => {
                if queued.is_ok() {
                    SendOutcome::Queued
                } else {
                    SendOutcome::Closed
                }
            }
        }
    }

    /// Observe the writer's status before and while the stream settles.
    pub(crate) fn status_watch(&self) -> watch::Receiver<WriterStatus> {
        self.status.clone()
    }

    /// Close the queue, let the writer drain it, and wait a bounded time for it.
    ///
    /// A writer that does not finish is abandoned, never joined, so the caller's
    /// exit code does not depend on a reader that stopped reading.
    pub async fn shutdown(self) -> WriterStop {
        drop(self.events);

        match tokio::time::timeout(WRITER_SHUTDOWN_TIMEOUT, self.done).await {
            Ok(Ok(Ok(()))) => WriterStop::Flushed,
            Ok(Ok(Err(error))) => WriterStop::Failed(error),
            Ok(Err(_)) | Err(_) => WriterStop::Abandoned,
        }
    }
}

/// Write queued events until the queue closes, then flush what is left.
fn render_queued<W: Write>(
    format: OutputFormat,
    out: W,
    mut events: mpsc::Receiver<SequencedEvent>,
) -> io::Result<()> {
    let mut renderer = Renderer::with_writer(format, out);

    while let Some(event) = events.blocking_recv() {
        renderer.write(&event)?;
    }

    renderer.finish()
}

pub struct Renderer<W: Write> {
    format: OutputFormat,
    out: BufWriter<W>,
    open_text: bool,
}

impl<W: Write> Renderer<W> {
    /// Build a renderer over any writer. The unit tests render into a buffer;
    /// the binary renders into stdout.
    fn with_writer(format: OutputFormat, out: W) -> Self {
        Self {
            format,
            out: BufWriter::new(out),
            open_text: false,
        }
    }

    pub fn write(&mut self, event: &SequencedEvent) -> io::Result<()> {
        match self.format {
            OutputFormat::Json => self.write_json(event),
            OutputFormat::Text => self.write_text(event),
        }
    }

    fn write_json(&mut self, event: &SequencedEvent) -> io::Result<()> {
        #[derive(Serialize)]
        struct Envelope<'a> {
            v: u64,
            seq: u64,
            event: &'a dx_core::event::AgentEvent,
        }

        let line = Envelope {
            v: JSONL_SCHEMA_VERSION,
            seq: event.seq,
            event: &event.event,
        };

        serde_json::to_writer(&mut self.out, &line)?;
        self.out.write_all(b"\n")?;
        self.out.flush()
    }

    fn write_text(&mut self, event: &SequencedEvent) -> io::Result<()> {
        match &event.event {
            dx_core::event::AgentEvent::TextDelta { text } => {
                write!(self.out, "{}", terminal_safe(text))?;
                self.open_text = true;
            }
            dx_core::event::AgentEvent::TextCompleted { .. } => {
                if self.open_text {
                    writeln!(self.out)?;
                    self.open_text = false;
                }
            }
            dx_core::event::AgentEvent::ToolCallStarted {
                parent_call_id: Some(_),
                tool,
                ..
            } => {
                self.close_text()?;
                writeln!(self.out, "  → {}", terminal_safe_line(tool))?;
            }
            dx_core::event::AgentEvent::ToolResult {
                parent_call_id: Some(_),
                tool,
                status,
                ..
            } => {
                self.close_text()?;
                writeln!(
                    self.out,
                    "  [{}: {}]",
                    terminal_safe_line(tool),
                    status_label(*status)
                )?;
            }
            dx_core::event::AgentEvent::ToolCallStarted {
                tool, arguments, ..
            } => {
                self.close_text()?;

                writeln!(
                    self.out,
                    "→ {} {}",
                    terminal_safe_line(tool),
                    terminal_safe(&arguments.to_string())
                )?;
            }
            dx_core::event::AgentEvent::ToolResult {
                tool,
                status,
                content,
                truncated,
                ..
            } => {
                self.close_text()?;

                let marker = if *truncated { ", truncated" } else { "" };

                writeln!(
                    self.out,
                    "[{}: {}{marker}]",
                    terminal_safe_line(tool),
                    status_label(*status)
                )?;
                writeln!(self.out, "{}", terminal_safe(content))?;
            }
            dx_core::event::AgentEvent::Error { message } => {
                self.close_text()?;

                writeln!(self.out, "error: {}", terminal_safe(message))?;
            }
            dx_core::event::AgentEvent::Warning { message } => {
                self.close_text()?;

                writeln!(self.out, "warning: {}", terminal_safe(message))?;
            }
            dx_core::event::AgentEvent::InputRequired { kind, detail } => {
                self.close_text()?;

                writeln!(
                    self.out,
                    "input required ({}): {}",
                    terminal_safe_line(kind.as_str()),
                    terminal_safe(detail)
                )?;
            }
            dx_core::event::AgentEvent::ProcessStatus {
                process_id,
                state,
                exit_code,
            } => {
                self.close_text()?;

                let exit = exit_code
                    .map(|code| format!(", exit {code}"))
                    .unwrap_or_default();

                writeln!(
                    self.out,
                    "[{}: {}{exit}]",
                    terminal_safe_line(process_id),
                    terminal_safe_line(state.as_str())
                )?;
            }
            dx_core::event::AgentEvent::AgentSpawned {
                agent,
                role,
                isolation,
                worktree,
                ..
            } => {
                self.close_text()?;

                let where_ = worktree
                    .as_deref()
                    .map(|path| format!(", worktree {}", terminal_safe_line(path)))
                    .unwrap_or_default();

                writeln!(
                    self.out,
                    "[{} started: role {}, {}{where_}]",
                    terminal_safe_line(agent),
                    terminal_safe_line(role),
                    terminal_safe_line(isolation)
                )?;
            }
            dx_core::event::AgentEvent::AgentFinished {
                agent,
                status,
                summary,
                steps,
                elapsed_ms,
                worktree,
                branch,
                ..
            } => {
                self.close_text()?;

                writeln!(
                    self.out,
                    "[{} {} after {steps} step(s) in {elapsed_ms} ms]",
                    terminal_safe_line(agent),
                    terminal_safe_line(status.as_str())
                )?;

                if let Some(path) = worktree {
                    let path_label = terminal_safe_line(path);
                    let branch_label =
                        terminal_safe_line(branch.as_deref().unwrap_or("(detached)"));
                    let quoted_path = terminal_safe_line(&shell_quote(path));
                    let quoted_branch =
                        terminal_safe_line(&shell_quote(branch.as_deref().unwrap_or("HEAD")));

                    writeln!(
                        self.out,
                        "[{} worktree {path_label} on branch {branch_label}]",
                        terminal_safe_line(agent)
                    )?;
                    writeln!(
                        self.out,
                        "[inspect: git -C {quoted_path} diff {quoted_branch}]"
                    )?;
                }

                if !summary.trim().is_empty() {
                    writeln!(self.out, "{}", terminal_safe(summary))?;
                }
            }
            dx_core::event::AgentEvent::TaskChanged {
                id,
                state,
                title,
                blocked,
                ..
            } => {
                self.close_text()?;

                let blocked = if *blocked { ", blocked" } else { "" };

                writeln!(
                    self.out,
                    "[{} {}: {}{blocked}]",
                    terminal_safe_line(id),
                    terminal_safe_line(state.as_str()),
                    terminal_safe_line(title)
                )?;
            }
            dx_core::event::AgentEvent::MemberState {
                agent,
                status,
                queued,
                ..
            } => {
                self.close_text()?;

                let marker = if *queued { " (queued)" } else { "" };

                writeln!(
                    self.out,
                    "[{} {}{marker}]",
                    terminal_safe_line(agent),
                    terminal_safe_line(status.as_str())
                )?;
            }
            dx_core::event::AgentEvent::MemberRemoved { agent } => {
                self.close_text()?;

                writeln!(self.out, "[{} removed]", terminal_safe_line(agent))?;
            }
            dx_core::event::AgentEvent::MemberModel {
                agent,
                model,
                reasoning_effort,
            } => {
                self.close_text()?;

                let effort = reasoning_effort
                    .as_deref()
                    .map(|level| format!(" ({})", terminal_safe_line(level)))
                    .unwrap_or_default();

                writeln!(
                    self.out,
                    "[{} model → {}{effort}]",
                    terminal_safe_line(agent),
                    terminal_safe_line(model)
                )?;
            }
            dx_core::event::AgentEvent::BoardPosted { id, from, text, .. } => {
                self.close_text()?;

                let first = text.lines().next().unwrap_or_default();

                writeln!(
                    self.out,
                    "[board #{} @{}: {}]",
                    id,
                    terminal_safe_line(from),
                    terminal_safe_line(first)
                )?;
            }
            dx_core::event::AgentEvent::SwarmStarted { budget_usd, .. } => {
                self.close_text()?;

                writeln!(
                    self.out,
                    "[swarm started, budget {}]",
                    dx_core::usage::format_usd_str(&terminal_safe_line(budget_usd))
                )?;
            }
            dx_core::event::AgentEvent::SwarmDone { .. } => {
                self.close_text()?;

                writeln!(self.out, "[swarm done]")?;
            }
            dx_core::event::AgentEvent::SwarmFinished {
                spent_usd,
                integration_branch,
                ..
            } => {
                self.close_text()?;

                let integration = integration_branch
                    .as_deref()
                    .map(|branch| format!(", integration {}", terminal_safe_line(branch)))
                    .unwrap_or_default();

                writeln!(
                    self.out,
                    "[swarm finished, spent {}{integration}]",
                    dx_core::usage::format_usd_str(&terminal_safe_line(spent_usd))
                )?;
            }
            dx_core::event::AgentEvent::SwarmBudget {
                budget_usd,
                spent_usd,
                exhausted,
                ..
            } => {
                self.close_text()?;

                let marker = if *exhausted { ", exhausted" } else { "" };

                writeln!(
                    self.out,
                    "[swarm budget {}, spent {}{marker}]",
                    dx_core::usage::format_usd_str(&terminal_safe_line(budget_usd)),
                    dx_core::usage::format_usd_str(&terminal_safe_line(spent_usd))
                )?;
            }
            dx_core::event::AgentEvent::RunFinished { stop_reason, swarm } => {
                self.close_text()?;

                writeln!(
                    self.out,
                    "[stopped: {} · swarm {} · {} of {}]",
                    terminal_safe_line(stop_reason),
                    terminal_safe_line(swarm.phase.as_str()),
                    dx_core::usage::format_usd_str(&terminal_safe_line(&swarm.spent_usd)),
                    dx_core::usage::format_usd_str(&terminal_safe_line(&swarm.budget_usd))
                )?;
            }
            _ => {}
        }

        self.out.flush()
    }

    fn close_text(&mut self) -> io::Result<()> {
        if self.open_text {
            writeln!(self.out)?;
            self.open_text = false;
        }

        Ok(())
    }

    pub fn finish(&mut self) -> io::Result<()> {
        if self.open_text {
            writeln!(self.out)?;
            self.open_text = false;
        }

        self.out.flush()
    }
}

fn status_label(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Ok => "ok",
        ToolStatus::Error => "error",
        ToolStatus::Denied => "denied",
        ToolStatus::Indeterminate => "indeterminate",
        ToolStatus::NotExecuted => "not executed",
        ToolStatus::InputRequired => "input required",
    }
}

#[cfg(test)]
mod writer_tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use dx_core::event::AgentEvent;

    use super::*;

    /// Records every byte the renderer hands it, in order.
    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<u8>>>);

    impl Recorder {
        fn written(&self) -> Vec<u8> {
            self.0.lock().expect("the recording buffer").clone()
        }
    }

    impl Write for Recorder {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("the recording buffer")
                .extend_from_slice(bytes);

            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Announces its first flush and then waits until the test drops the gate,
    /// which is what a stdout whose reader stopped consumes looks like.
    struct Stalled {
        started: Option<tokio::sync::oneshot::Sender<()>>,
        gate: std::sync::mpsc::Receiver<()>,
    }

    impl Write for Stalled {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if let Some(started) = self.started.take() {
                let _ = started.send(());
            }

            let _ = self.gate.recv();

            Ok(())
        }
    }

    /// Fails on every write.
    struct Broken;

    impl Write for Broken {
        fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "no reader"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn event(seq: u64) -> SequencedEvent {
        SequencedEvent {
            seq,
            event: AgentEvent::Warning {
                message: format!("warning {seq}"),
            },
        }
    }

    #[test]
    fn json_preserves_write_errors_inside_and_after_serialization() {
        for size in [1, 64 * 1024] {
            let mut renderer = Renderer::with_writer(OutputFormat::Json, Broken);
            let event = SequencedEvent {
                seq: 1,
                event: AgentEvent::TextDelta {
                    text: "x".repeat(size),
                },
            };

            let error = renderer.write(&event).expect_err("closed pipe");
            assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
        }
    }

    /// A run's last line says how it ended, and it is one line in both formats.
    #[test]
    fn the_completion_event_is_one_line_in_each_format() {
        let finished = SequencedEvent {
            seq: 7,
            event: AgentEvent::RunFinished {
                stop_reason: "budget_exhausted".to_owned(),
                swarm: dx_core::event::SwarmSummary {
                    name: "audit".to_owned(),
                    phase: dx_core::swarm::SwarmPhase::Live,
                    budget_usd: "0.01".to_owned(),
                    spent_usd: "0.02".to_owned(),
                },
            },
        };

        let text = {
            let mut written = Vec::new();

            {
                let mut renderer = Renderer::with_writer(OutputFormat::Text, &mut written);

                renderer
                    .write(&finished)
                    .expect("render the completion event");
                renderer.finish().expect("finish a buffer");
            }

            String::from_utf8(written).expect("the renderer writes utf-8")
        };

        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(text.contains("stopped: budget_exhausted"), "{text}");
        assert!(text.contains("swarm live"), "{text}");
        assert!(!text.contains("swarm audit"), "{text}");
        assert!(text.contains("$0.02 of $0.01"), "{text}");

        let json = {
            let mut written = Vec::new();

            {
                let mut renderer = Renderer::with_writer(OutputFormat::Json, &mut written);

                renderer
                    .write(&finished)
                    .expect("render the completion event");
                renderer.finish().expect("finish a buffer");
            }

            String::from_utf8(written).expect("the renderer writes utf-8")
        };

        assert_eq!(json.lines().count(), 1, "{json}");

        let parsed: serde_json::Value = serde_json::from_str(&json).expect("one JSON object");

        assert_eq!(parsed["event"]["stop_reason"], "budget_exhausted");
        assert_eq!(parsed["event"]["swarm"]["name"], "audit");
        assert_eq!(parsed["event"]["swarm"]["phase"], "live");
        assert_eq!(parsed["event"]["swarm"]["spent_usd"], "0.02");
    }

    #[tokio::test]
    async fn a_healthy_writer_prints_the_same_bytes_in_the_same_order() {
        for format in [OutputFormat::Text, OutputFormat::Json] {
            let events: Vec<SequencedEvent> = (1..=50).map(event).collect();

            let expected = {
                let mut written = Vec::new();

                {
                    let mut renderer = Renderer::with_writer(format, &mut written);

                    for queued in &events {
                        renderer.write(queued).expect("render into a buffer");
                    }

                    renderer.finish().expect("finish a buffer");
                }

                String::from_utf8(written).expect("the renderer writes utf-8")
            };

            let recorded = Recorder::default();
            let output = OutputWriter::spawn(format, recorded.clone()).expect("a writer thread");
            let cancel = CancellationToken::new();

            for queued in &events {
                assert_eq!(
                    output.send(queued.clone(), &cancel).await,
                    SendOutcome::Queued,
                    "{format:?}"
                );
            }

            assert!(matches!(output.shutdown().await, WriterStop::Flushed));
            assert_eq!(
                String::from_utf8(recorded.written()).expect("utf-8 output"),
                expected,
                "{format:?}"
            );
        }
    }

    #[tokio::test]
    async fn cancellation_pre_empts_a_stalled_writer() {
        let (gate, blocked) = std::sync::mpsc::channel::<()>();
        let (started, watching) = tokio::sync::oneshot::channel();
        let output = OutputWriter::spawn(
            OutputFormat::Json,
            Stalled {
                started: Some(started),
                gate: blocked,
            },
        )
        .expect("a writer thread");
        let cancel = CancellationToken::new();

        assert_eq!(output.send(event(1), &cancel).await, SendOutcome::Queued);
        watching.await.expect("the writer reaches its first flush");

        // The writer holds one event and the queue holds the rest, so the next
        // send has nowhere to go until the writer makes progress.
        for seq in 2..=OUTPUT_QUEUE_DEPTH as u64 + 1 {
            assert_eq!(output.send(event(seq), &cancel).await, SendOutcome::Queued);
        }

        let interrupt = tokio::spawn({
            let cancel = cancel.clone();

            async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                cancel.cancel();
            }
        });

        let outcome =
            tokio::time::timeout(Duration::from_secs(2), output.send(event(1_000), &cancel))
                .await
                .expect("cancellation must release a send waiting on a stalled writer");

        assert_eq!(outcome, SendOutcome::Cancelled);
        interrupt.await.expect("the interrupting task finishes");

        // Shutdown gives up on the stalled writer instead of waiting forever.
        let stop = tokio::time::timeout(Duration::from_secs(5), output.shutdown())
            .await
            .expect("shutdown is bounded");

        assert!(matches!(stop, WriterStop::Abandoned), "{stop:?}");

        drop(gate);
    }

    #[tokio::test]
    async fn a_broken_writer_closes_the_queue_and_reports_its_error() {
        let output = OutputWriter::spawn(OutputFormat::Json, Broken).expect("a writer thread");
        let cancel = CancellationToken::new();

        let closed = tokio::time::timeout(Duration::from_secs(2), async {
            for seq in 1..=1_000 {
                if output.send(event(seq), &cancel).await == SendOutcome::Closed {
                    return;
                }

                tokio::task::yield_now().await;
            }
        })
        .await;

        assert!(closed.is_ok(), "a failed writer stops accepting events");
        assert!(
            matches!(output.shutdown().await, WriterStop::Failed(error)
                if error.kind() == io::ErrorKind::BrokenPipe),
            "the writer's own error is reported"
        );
    }
}

/// Quote one shell argument portably when it holds anything beyond safe
/// unquoted characters, so printed inspect commands copy-paste correctly.
fn shell_quote(text: &str) -> String {
    let safe = !text.is_empty()
        && text.chars().all(|character| {
            character.is_ascii_alphanumeric()
                || matches!(
                    character,
                    '_' | '@' | '%' | '+' | '=' | ':' | ',' | '.' | '/' | '-'
                )
        });

    if safe {
        text.to_owned()
    } else {
        format!("'{}'", text.replace('\'', "'\\''"))
    }
}

#[cfg(test)]
mod tests {
    //! What the headless renderer prints, per event and per format.
    //!
    //! These are the two stdout contracts a consumer depends on: a text stream for
    //! people and a versioned JSON object per line for `jq`. Both tables drive the
    //! renderer over a buffer instead of stdout, so an assertion on the output is
    //! an assertion on the bytes a caller would pipe.

    use super::SequencedEvent;
    use dx_core::event::{AgentEvent, InputKind, ProcessState};
    use dx_core::subagent::ChildStatus;
    use dx_core::task::TaskState;
    use dx_core::tool::ToolStatus;
    use serde_json::{Value, json};

    use super::{JSONL_SCHEMA_VERSION, Renderer};
    use crate::OutputFormat;

    /// Render `events` in order, then finish, and return everything written.
    fn render(format: OutputFormat, events: &[AgentEvent]) -> String {
        let mut written = Vec::new();

        {
            let mut renderer = Renderer::with_writer(format, &mut written);

            for (index, event) in events.iter().enumerate() {
                let sequenced = SequencedEvent {
                    seq: index as u64 + 1,
                    event: event.clone(),
                };

                renderer.write(&sequenced).expect("write to a buffer");
            }

            renderer.finish().expect("finish a buffer");
        }

        String::from_utf8(written).expect("the renderer writes utf-8")
    }

    fn text(events: &[AgentEvent]) -> String {
        render(OutputFormat::Text, events)
    }

    fn answer(contents: &str) -> Vec<AgentEvent> {
        vec![
            AgentEvent::TextDelta {
                text: contents.to_owned(),
            },
            AgentEvent::TextCompleted {
                text: contents.to_owned(),
            },
        ]
    }

    fn tool_result(tool: &str, status: ToolStatus, content: &str, truncated: bool) -> AgentEvent {
        AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: tool.to_owned(),
            status,
            content: content.to_owned(),
            truncated,
            process_id: None,
            images: Vec::new(),
            facts: None,
        }
    }

    #[test]
    fn codemode_nested_text_output_prints_only_indented_status() {
        let event = AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: Some("script".into()),
            call_id: "nested".into(),
            tool: "read_file".into(),
            status: ToolStatus::Ok,
            content: "nested-only".into(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        };
        let events = [
            AgentEvent::ToolCallStarted {
                parent_call_id: Some("script".into()),
                call_id: "nested".into(),
                tool: "read_file".into(),
                arguments: serde_json::json!({"path":"private.txt"}),
            },
            event,
        ];
        assert_eq!(text(&events), "  → read_file\n  [read_file: ok]\n");
        let json = render(OutputFormat::Json, &events);
        assert!(json.contains("nested-only") && json.contains("private.txt"));
        assert_eq!(json.matches("\"parent_call_id\":\"script\"").count(), 2);
    }

    #[test]
    fn text_output_follows_the_event_it_renders() {
        let cases: Vec<(&str, Vec<AgentEvent>, &str)> = vec![
            (
                "deltas stream onto one line and the completion ends it",
                vec![
                    AgentEvent::TextDelta {
                        text: "Hel".to_owned(),
                    },
                    AgentEvent::TextDelta {
                        text: "lo".to_owned(),
                    },
                    AgentEvent::TextCompleted {
                        text: "Hello".to_owned(),
                    },
                ],
                "Hello\n",
            ),
            (
                "two answers are separate lines",
                [
                    answer("first"),
                    vec![AgentEvent::TextDelta {
                        text: "second".to_owned(),
                    }],
                ]
                .concat(),
                "first\nsecond\n",
            ),
            (
                "a tool call closes the answer line it interrupted",
                vec![
                    AgentEvent::TextDelta {
                        text: "looking".to_owned(),
                    },
                    AgentEvent::ToolCallStarted {
                        parent_call_id: None,
                        call_id: "call-1".to_owned(),
                        tool: "read_file".to_owned(),
                        arguments: json!({ "path": "a.txt" }),
                    },
                ],
                "looking\n→ read_file {\"path\":\"a.txt\"}\n",
            ),
            (
                "a tool result names the tool, its status, and its content",
                vec![tool_result("read_file", ToolStatus::Ok, "contents", false)],
                "[read_file: ok]\ncontents\n",
            ),
            (
                "a truncated result says so",
                vec![tool_result("bash", ToolStatus::Ok, "partial", true)],
                "[bash: ok, truncated]\npartial\n",
            ),
            (
                "an error ends the answer line and is labelled",
                vec![
                    AgentEvent::TextDelta {
                        text: "so far".to_owned(),
                    },
                    AgentEvent::Error {
                        message: "provider failed".to_owned(),
                    },
                ],
                "so far\nerror: provider failed\n",
            ),
            (
                "a warning ends the answer line and is labelled",
                vec![AgentEvent::Warning {
                    message: "catalog is stale".to_owned(),
                }],
                "warning: catalog is stale\n",
            ),
            (
                "a question names its kind and detail",
                vec![AgentEvent::InputRequired {
                    kind: InputKind::Question,
                    detail: "which file?".to_owned(),
                }],
                "input required (question): which file?\n",
            ),
            (
                "a process status shows the exit code without a debug wrapper",
                vec![AgentEvent::ProcessStatus {
                    process_id: "p1".to_owned(),
                    state: ProcessState::Exited,
                    exit_code: Some(0),
                }],
                "[p1: exited, exit 0]\n",
            ),
            (
                "a running process status omits an absent exit code",
                vec![AgentEvent::ProcessStatus {
                    process_id: "p1".to_owned(),
                    state: ProcessState::Running,
                    exit_code: None,
                }],
                "[p1: running]\n",
            ),
            (
                "a process status closes the answer line it interrupted",
                vec![
                    AgentEvent::TextDelta {
                        text: "still working".to_owned(),
                    },
                    AgentEvent::ProcessStatus {
                        process_id: "p1".to_owned(),
                        state: ProcessState::Running,
                        exit_code: None,
                    },
                ],
                "still working\n[p1: running]\n",
            ),
            (
                "a child that started names its role and isolation",
                vec![AgentEvent::AgentSpawned {
                    agent: "a1".to_owned(),
                    role: "worker".to_owned(),
                    isolation: "shared".to_owned(),
                    worktree: None,
                }],
                "[a1 started: role worker, shared]\n",
            ),
            (
                "a child in a worktree names where it works",
                vec![AgentEvent::AgentSpawned {
                    agent: "a2".to_owned(),
                    role: "worker".to_owned(),
                    isolation: "worktree".to_owned(),
                    worktree: Some("/tmp/tree".to_owned()),
                }],
                "[a2 started: role worker, worktree, worktree /tmp/tree]\n",
            ),
            (
                "a member's state and queued flag are one line",
                vec![
                    AgentEvent::MemberState {
                        agent: "a3".to_owned(),
                        name: Some("worker-3".to_owned()),
                        status: ChildStatus::Paused,
                        queued: false,
                    },
                    AgentEvent::MemberState {
                        agent: "a4".to_owned(),
                        name: None,
                        status: ChildStatus::Sleeping,
                        queued: true,
                    },
                ],
                "[a3 paused]\n[a4 sleeping (queued)]\n",
            ),
            (
                "a removed member and a model change are one line each",
                vec![
                    AgentEvent::MemberRemoved {
                        agent: "a3".to_owned(),
                    },
                    AgentEvent::MemberModel {
                        agent: "a5".to_owned(),
                        model: "vendor/other".to_owned(),
                        reasoning_effort: Some("high".to_owned()),
                    },
                ],
                "[a3 removed]\n[a5 model → vendor/other (high)]\n",
            ),
            (
                "a finished child reports steps, time, its worktree, and its summary",
                vec![AgentEvent::AgentFinished {
                    agent: "a1".to_owned(),
                    role: "worker".to_owned(),
                    status: ChildStatus::Sleeping,
                    summary: "edited two files".to_owned(),
                    steps: 3,
                    worktree: Some("/tmp/tree".to_owned()),
                    branch: Some("dx/a1".to_owned()),
                    elapsed_ms: 1_200,
                }],
                "[a1 sleeping after 3 step(s) in 1200 ms]\n\
             [a1 worktree /tmp/tree on branch dx/a1]\n\
             [inspect: git -C /tmp/tree diff dx/a1]\n\
             edited two files\n",
            ),
            (
                "a worktree path and branch with spaces are shell-quoted in the inspect hint",
                vec![AgentEvent::AgentFinished {
                    agent: "a1".to_owned(),
                    role: "worker".to_owned(),
                    status: ChildStatus::Sleeping,
                    summary: "edited two files".to_owned(),
                    steps: 3,
                    worktree: Some("/tmp/my tree".to_owned()),
                    branch: Some("dx/a 1".to_owned()),
                    elapsed_ms: 1_200,
                }],
                "[a1 sleeping after 3 step(s) in 1200 ms]\n\
             [a1 worktree /tmp/my tree on branch dx/a 1]\n\
             [inspect: git -C '/tmp/my tree' diff 'dx/a 1']\n\
             edited two files\n",
            ),
            (
                "a finished child without a summary prints no empty line",
                vec![AgentEvent::AgentFinished {
                    agent: "a1".to_owned(),
                    role: "worker".to_owned(),
                    status: ChildStatus::Paused,
                    summary: "  ".to_owned(),
                    steps: 0,
                    worktree: None,
                    branch: None,
                    elapsed_ms: 5,
                }],
                "[a1 paused after 0 step(s) in 5 ms]\n",
            ),
            (
                "a task change shows its state and blockage",
                vec![AgentEvent::TaskChanged {
                    id: "task-1".to_owned(),
                    title: "schema".to_owned(),
                    state: TaskState::Pending,
                    blocked: true,
                }],
                "[task-1 pending: schema, blocked]\n",
            ),
            (
                "a terminal-safe line escapes what the tool name carries",
                vec![AgentEvent::ToolCallStarted {
                    parent_call_id: None,
                    call_id: "call-1".to_owned(),
                    tool: "read\u{1b}[31m".to_owned(),
                    arguments: json!(null),
                }],
                "→ read\\x1B[31m null\n",
            ),
            (
                "an answer holds the newlines and tabs it was given",
                vec![AgentEvent::TextDelta {
                    text: "one\ntwo\tthree".to_owned(),
                }],
                "one\ntwo\tthree\n",
            ),
        ];

        for (described, events, expected) in cases {
            assert_eq!(text(&events), expected, "{described}");
        }
    }

    /// Human swarm output keeps status, spending, user posts and real branch
    /// paths while hiding the generated swarm name; JSON keeps its identifier.
    #[test]
    fn headless_reports_omit_generated_swarm_name() {
        let name = "audit-the-parser";
        let branch = format!("dx/s1/swarm-{name}");
        let user_post = format!("keep swarm {name} in this post");
        let events = vec![
            AgentEvent::SwarmStarted {
                name: name.to_owned(),
                budget_usd: "5".to_owned(),
            },
            AgentEvent::SwarmBudget {
                name: name.to_owned(),
                budget_usd: "5".to_owned(),
                spent_usd: "2.17543351".to_owned(),
                exhausted: false,
            },
            AgentEvent::BoardPosted {
                swarm: name.to_owned(),
                id: 1,
                at_ms: 1_000,
                from: "coordinator".to_owned(),
                to: vec!["user".to_owned()],
                text: user_post.clone(),
                done: false,
            },
            AgentEvent::SwarmFinished {
                name: name.to_owned(),
                spent_usd: "2.17543351".to_owned(),
                integration_branch: Some(branch.clone()),
            },
            AgentEvent::RunFinished {
                stop_reason: "done".to_owned(),
                swarm: dx_core::event::SwarmSummary {
                    name: name.to_owned(),
                    phase: dx_core::swarm::SwarmPhase::Finished,
                    budget_usd: "5".to_owned(),
                    spent_usd: "2.17543351".to_owned(),
                },
            },
        ];

        let rendered = text(&events);

        assert!(
            rendered.contains("[swarm started, budget $5.00]"),
            "{rendered}"
        );
        assert!(
            rendered.contains("[swarm budget $5.00, spent $2.18]"),
            "{rendered}"
        );
        assert!(rendered.contains(&user_post), "{rendered}");
        assert!(
            rendered.contains(&format!(
                "[swarm finished, spent $2.18, integration {branch}]"
            )),
            "{rendered}"
        );
        assert!(
            rendered.contains("[stopped: done · swarm finished · $2.18 of $5.00]"),
            "{rendered}"
        );

        let human = rendered.replace(&branch, "").replace(&user_post, "");
        assert!(
            !human.contains(name),
            "generated name leaked into human output: {rendered}"
        );

        let json = render(OutputFormat::Json, &events);
        let parsed: Vec<Value> = json
            .lines()
            .map(|line| serde_json::from_str(line).expect("json line"))
            .collect();

        assert_eq!(parsed[0]["event"]["name"], name);
        assert_eq!(parsed[1]["event"]["name"], name);
        assert_eq!(parsed[1]["event"]["spent_usd"], "2.17543351");
        assert_eq!(parsed[1]["event"]["budget_usd"], "5");
        assert_eq!(parsed[2]["event"]["text"], user_post);
        assert_eq!(parsed[3]["event"]["name"], name);
        assert_eq!(parsed[3]["event"]["spent_usd"], "2.17543351");
        assert_eq!(parsed[4]["event"]["swarm"]["name"], name);
        assert_eq!(parsed[4]["event"]["swarm"]["spent_usd"], "2.17543351");
        assert_eq!(parsed[4]["event"]["swarm"]["budget_usd"], "5");
    }

    #[test]
    fn swarm_events_render_as_bracketed_lines() {
        let cases = vec![
            (
                "a board post names its number, sender, and first line",
                AgentEvent::BoardPosted {
                    swarm: "auth-fix".to_owned(),
                    id: 3,
                    at_ms: 1_000,
                    from: "coordinator".to_owned(),
                    to: vec!["verifier".to_owned(), "all".to_owned()],
                    text: "first line\nsecond line".to_owned(),
                    done: false,
                },
                "[board #3 @coordinator: first line]\n",
            ),
            (
                "a control character in a post is escaped",
                AgentEvent::BoardPosted {
                    swarm: "auth-fix".to_owned(),
                    id: 1,
                    at_ms: 1_000,
                    from: "a1".to_owned(),
                    to: vec!["all".to_owned()],
                    text: "bad\u{1b}[31m".to_owned(),
                    done: false,
                },
                "[board #1 @a1: bad\\x1B[31m]\n",
            ),
            (
                "a swarm start carries its budget",
                AgentEvent::SwarmStarted {
                    name: "auth-fix".to_owned(),
                    budget_usd: "5".to_owned(),
                },
                "[swarm started, budget $5.00]\n",
            ),
            (
                "a malformed budget keeps the currency prefix",
                AgentEvent::SwarmStarted {
                    name: "auth-fix".to_owned(),
                    budget_usd: "n/a".to_owned(),
                },
                "[swarm started, budget $n/a]\n",
            ),
            (
                "an already prefixed malformed budget is not doubled",
                AgentEvent::SwarmStarted {
                    name: "auth-fix".to_owned(),
                    budget_usd: "$n/a".to_owned(),
                },
                "[swarm started, budget $n/a]\n",
            ),
            (
                "a done swarm is marked done",
                AgentEvent::SwarmDone {
                    name: "auth-fix".to_owned(),
                },
                "[swarm done]\n",
            ),
            (
                "a finished swarm reports what it spent",
                AgentEvent::SwarmFinished {
                    name: "auth-fix".to_owned(),
                    spent_usd: "1.20".to_owned(),
                    integration_branch: None,
                },
                "[swarm finished, spent $1.20]\n",
            ),
            (
                "a finished swarm names the branch its work landed on",
                AgentEvent::SwarmFinished {
                    name: "auth-fix".to_owned(),
                    spent_usd: "1.20".to_owned(),
                    integration_branch: Some("dx/s1/swarm-auth-fix".to_owned()),
                },
                "[swarm finished, spent $1.20, integration dx/s1/swarm-auth-fix]\n",
            ),
            (
                "an exhausted budget says so",
                AgentEvent::SwarmBudget {
                    name: "auth-fix".to_owned(),
                    budget_usd: "5".to_owned(),
                    spent_usd: "5.10".to_owned(),
                    exhausted: true,
                },
                "[swarm budget $5.00, spent $5.10, exhausted]\n",
            ),
            (
                "a raised budget is reported without the exhaustion marker",
                AgentEvent::SwarmBudget {
                    name: "auth-fix".to_owned(),
                    budget_usd: "8".to_owned(),
                    spent_usd: "5.10".to_owned(),
                    exhausted: false,
                },
                "[swarm budget $8.00, spent $5.10]\n",
            ),
        ];

        for (described, event, expected) in cases {
            assert_eq!(text(&[event]), expected, "{described}");
        }
    }

    #[test]
    fn text_output_ignores_events_it_has_nothing_to_say_about() {
        // Display-only and bookkeeping events stay off stdout: the text stream is
        // the conversation, and reasoning in particular must never reach it.
        let silent = [
            AgentEvent::TurnStarted { turn: 1 },
            AgentEvent::ModelStarted {
                model: "vendor/model".to_owned(),
                step: 1,
            },
            AgentEvent::ReasoningDelta {
                text: "PRIVATE".to_owned(),
            },
            AgentEvent::ToolProgress {
                call_id: "call-1".to_owned(),
                chunk: "working".to_owned(),
                truncated: false,
            },
            AgentEvent::TextCompleted {
                text: "never streamed".to_owned(),
            },
            AgentEvent::UserMessage {
                text: "hi".to_owned(),
                source: dx_core::event::UserMessageSource::Submitted,
                images: Vec::new(),
                delivery_id: None,
                skill: None,
                skill_truncated: false,
            },
            AgentEvent::TurnFinished {
                turn: 1,
                reason: dx_core::agent::TurnFinishReason::Stop,
            },
        ];

        assert_eq!(text(&silent), "");
    }

    #[test]
    fn ending_a_stream_closes_a_line_that_is_still_open() {
        let unfinished = [AgentEvent::TextDelta {
            text: "no completion".to_owned(),
        }];

        assert_eq!(text(&unfinished), "no completion\n");

        let finished = answer("done");

        assert_eq!(
            text(&finished),
            "done\n",
            "a completed answer is not closed twice"
        );
    }

    #[test]
    fn every_tool_status_has_a_label() {
        let cases = [
            (ToolStatus::Ok, "ok"),
            (ToolStatus::Error, "error"),
            (ToolStatus::Denied, "denied"),
            (ToolStatus::Indeterminate, "indeterminate"),
            (ToolStatus::NotExecuted, "not executed"),
            (ToolStatus::InputRequired, "input required"),
        ];

        for (status, label) in cases {
            let rendered = text(&[tool_result("bash", status, "out", false)]);

            assert_eq!(
                rendered.lines().next(),
                Some(format!("[bash: {label}]").as_str()),
                "status {status:?}"
            );
        }
    }

    #[test]
    fn json_output_writes_one_versioned_object_per_event() {
        let events = [
            AgentEvent::TextDelta {
                text: "hi\n\"雪\"\\🌲".to_owned(),
            },
            AgentEvent::Error {
                message: "boom".to_owned(),
            },
            AgentEvent::TextCompleted {
                text: "hi".to_owned(),
            },
            AgentEvent::ReasoningDelta {
                text: "still an event".to_owned(),
            },
        ];

        let rendered = render(OutputFormat::Json, &events);
        let lines: Vec<Value> = rendered
            .lines()
            .map(|line| serde_json::from_str(line).expect("each line is one JSON object"))
            .collect();

        assert_eq!(lines.len(), events.len(), "{rendered}");

        for (index, (line, event)) in lines.iter().zip(events.iter()).enumerate() {
            assert_eq!(line["v"], json!(JSONL_SCHEMA_VERSION));
            assert_eq!(line["seq"], json!(index as u64 + 1));
            assert_eq!(line["event"], serde_json::to_value(event).expect("event"),);
        }

        assert!(!rendered.contains("→"), "{rendered}");
    }

    #[test]
    fn the_sequence_number_is_the_one_the_event_was_stamped_with() {
        let mut written = Vec::new();

        {
            let mut renderer = Renderer::with_writer(OutputFormat::Json, &mut written);

            renderer
                .write(&SequencedEvent {
                    seq: 42,
                    event: AgentEvent::Warning {
                        message: "late".to_owned(),
                    },
                })
                .expect("write to a buffer");
            renderer.finish().expect("finish a buffer");
        }

        let line: Value =
            serde_json::from_slice(&written).expect("one JSON object on the written line");

        assert_eq!(line["seq"], json!(42));
        assert_eq!(line["event"]["type"], json!("warning"));
        assert_eq!(line["event"]["message"], json!("late"));
    }
}
