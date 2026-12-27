//! `dx run`'s typed session orchestration.
//!
//! CLI input and trust resolution stay in `main.rs`. This module opens the
//! runtime, owns the one bounded output pump, drives the turn through the
//! handle, and settles the session in the order a healthy or interrupted run
//! promises: drain while opening, await the ticket and signals, then close the
//! session and drain to EOF without requiring consumer progress.

use futures_util::{Stream, StreamExt};
use std::path::PathBuf;

use crate::output::SequencedEvent;
use dx_core::agent::TurnOutcome;
use tokio::sync::{oneshot, watch};
#[cfg(test)]
use tokio::task::JoinHandle;
use tokio_util::task::AbortOnDropHandle;

use crate::output::{OutputWriter, SendOutcome, WRITER_SHUTDOWN_TIMEOUT, WriterStatus, WriterStop};
use crate::{OutputFormat, exit};
use dx_session::runtime::stream::{EventKind, SessionEvent};
use dx_session::runtime::subscriptions::{CatalogSnapshot, McpSnapshot};
use dx_session::{
    Capabilities, IdleWake, OpenOptions, Prompt, ResumeRestrictions, SessionError, SessionHandle,
};

/// Input owned by a single noninteractive invocation.
pub struct RunInput {
    pub prompt: String,
    pub skills: Vec<String>,
    pub attachments: Vec<PathBuf>,
    pub format: OutputFormat,
}

/// What one output pump saw when it stopped.
enum PumpOutcome {
    /// The ordered session stream reached EOF and drained normally.
    Eof,
    /// The writer stopped accepting records.
    WriterClosed,
    /// A stop was requested and the tail deadline expired while a writer send
    /// was still pending.
    TailStalled,
}

struct PumpResult {
    outcome: PumpOutcome,
    writer_stop: WriterStop,
    rendered_error: bool,
}

/// The supervisor's handle to the task that owns the event receiver and
/// writer. The task is the only reader, so stream backpressure reaches the
/// actor exactly once.
struct RunningPump {
    tail: watch::Sender<Option<tokio::time::Instant>>,
    done: oneshot::Receiver<PumpResult>,
    result: Option<PumpResult>,
    task: AbortOnDropHandle<()>,
}

impl RunningPump {
    fn spawn(
        events: impl Stream<Item = SessionEvent> + Unpin + Send + 'static,
        writer: OutputWriter,
    ) -> Self {
        let (tail, tail_rx) = watch::channel(None);
        let (done_tx, done) = oneshot::channel();
        let task = tokio::spawn(async move {
            let result = pump_loop(events, writer, tail_rx).await;
            let _ = done_tx.send(result);
        });

        Self {
            tail,
            done,
            result: None,
            task: AbortOnDropHandle::new(task),
        }
    }

    /// Start the tail deadline at the first stop request. Healthy drains keep
    /// running until EOF; a stalled pending send is interrupted at the deadline
    /// before the supervisor waits for EOF.
    fn begin_tail(&self) {
        self.tail
            .send_replace(Some(tokio::time::Instant::now() + WRITER_SHUTDOWN_TIMEOUT));
    }

    async fn wait(&mut self) -> PumpResult {
        if self.result.is_none() {
            let received = (&mut self.done).await;
            self.result = Some(match received {
                Ok(result) => result,
                Err(_) => PumpResult {
                    outcome: PumpOutcome::WriterClosed,
                    writer_stop: WriterStop::Abandoned,
                    rendered_error: false,
                },
            });
        }
        let joined = (&mut self.task).await;
        let _ = joined;
        self.result.take().expect("the pump result is retained")
    }
}

/// One writer-side send that keeps observing the tail request.
enum PumpSend {
    Queued,
    Closed,
    Stalled,
}

async fn pump_loop(
    mut events: impl Stream<Item = SessionEvent> + Unpin + Send + 'static,
    writer: OutputWriter,
    mut tail: watch::Receiver<Option<tokio::time::Instant>>,
) -> PumpResult {
    let mut delivered_seq = 0_u64;
    let mut rendered_error = false;
    let mut tail_deadline = *tail.borrow_and_update();

    let outcome = loop {
        tokio::select! {
            biased;
            changed = tail.changed(), if tail_deadline.is_none() => {
                if changed.is_err() { break PumpOutcome::WriterClosed; }
                tail_deadline = *tail.borrow_and_update();
            }
            event = events.next() => {
                let Some(record) = event else {
                    break PumpOutcome::Eof;
                };
                let EventKind::Agent { event, .. } = record.kind else {
                    continue;
                };
                let is_error = matches!(
                    event.as_ref(),
                    dx_core::event::AgentEvent::Error { .. }
                );

                delivered_seq += 1;
                let sequenced = SequencedEvent {
                    seq: delivered_seq,
                    event: *event,
                };

                match send_public(&writer, sequenced, &mut tail, &mut tail_deadline).await {
                    PumpSend::Queued => rendered_error |= is_error,
                    PumpSend::Closed => break PumpOutcome::WriterClosed,
                    PumpSend::Stalled => break PumpOutcome::TailStalled,
                }
            }
        }
    };

    let writer_stop = writer.shutdown().await;
    PumpResult {
        outcome,
        writer_stop,
        rendered_error,
    }
}

async fn send_public(
    writer: &OutputWriter,
    event: SequencedEvent,
    tail: &mut watch::Receiver<Option<tokio::time::Instant>>,
    tail_deadline: &mut Option<tokio::time::Instant>,
) -> PumpSend {
    let send = writer.send(event);
    tokio::pin!(send);

    loop {
        if tail_deadline.is_none() {
            *tail_deadline = *tail.borrow_and_update();
        }

        match *tail_deadline {
            Some(deadline) => {
                tokio::select! {
                    biased;
                    outcome = &mut send => return pump_send(outcome),
                    _ = tokio::time::sleep_until(deadline) => return PumpSend::Stalled,
                }
            }
            None => {
                tokio::select! {
                    outcome = &mut send => return pump_send(outcome),
                    changed = tail.changed() => {
                        if changed.is_err() { return PumpSend::Closed; }
                        *tail_deadline = *tail.borrow_and_update();
                    }
                }
            }
        }
    }
}

fn pump_send(outcome: SendOutcome) -> PumpSend {
    match outcome {
        SendOutcome::Queued => PumpSend::Queued,
        SendOutcome::Closed => PumpSend::Closed,
    }
}

async fn wait_signal(signal: &mut watch::Receiver<Option<i32>>) -> i32 {
    loop {
        if let Some(code) = *signal.borrow_and_update() {
            return code;
        }
        if signal.changed().await.is_err() {
            return std::future::pending().await;
        }
    }
}

/// Resolve once the writer thread reports a failure. A normally finished
/// writer (which happens only during output shutdown) is not a failure signal.
async fn wait_writer_failed(status: &mut watch::Receiver<WriterStatus>) {
    loop {
        match *status.borrow_and_update() {
            WriterStatus::Failed => return,
            WriterStatus::Finished => return std::future::pending().await,
            WriterStatus::Running => {}
        }
        if status.changed().await.is_err() {
            return;
        }
    }
}

/// A `/swarm` command or an argument-leading `/swarm` is refused before any
/// session exists: swarm commands and active swarms need the terminal
/// interface, while lookalike prompts remain ordinary prompts.
pub fn swarm_command_guidance(prompt: &str) -> Option<&'static str> {
    let trimmed = prompt.trim();
    let rest = trimmed.strip_prefix("/swarm")?;

    if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
        return None;
    }

    Some(
        "cannot run /swarm from dx run: swarm commands and active swarms need the terminal \
         interface; finish an active swarm with `/swarm finish` there",
    )
}

/// Run a resolved headless invocation and return its process exit code.
pub async fn run(mut options: OpenOptions, run: RunInput) -> i32 {
    if let Some(guidance) = swarm_command_guidance(&run.prompt) {
        eprintln!("dx: {guidance}");
        return exit::USAGE;
    }

    options.capabilities = Capabilities {
        questions: None,
        idle_wake: IdleWake::CallerDriven,
        resume: ResumeRestrictions {
            refuse_active_swarm: true,
            refuse_pending_input: true,
        },
    };
    let auth_sources = options.services.auth_sources;
    if let Some(route) = options
        .settings
        .model
        .as_deref()
        .and_then(|model| dx_session::ModelPin::parse(model).ok())
        .map(|pin| pin.route)
        && !auth_sources.route_authenticated(route)
    {
        eprintln!("dx: {}", route.missing_credentials_message());
        return exit::USAGE;
    }

    let model_error = options.settings.require_model().err();
    let already_reported: Vec<_> = options
        .settings
        .warnings
        .iter()
        .chain(&options.services.instructions.warnings)
        .chain(
            options
                .services
                .catalog
                .iter()
                .flat_map(|catalog| catalog.warnings()),
        )
        .cloned()
        .collect();
    let (handle, events) = match dx_session::open(options).await {
        Ok(opened) => opened,
        Err(error) => {
            eprintln!("dx: {error}");

            return exit::FAILURE;
        }
    };

    // A restored session still needs a model: new runs check this before a
    // journal exists, and resume checks the model the accepted journal restored.
    if handle.startup_info().model.trim().is_empty()
        && let Some(error) = model_error
    {
        eprintln!("dx: {error}");
        let _ = handle.shutdown().await;

        return exit::USAGE;
    }

    let info = handle.startup_info();
    if !info.model.trim().is_empty() && !auth_sources.route_authenticated(info.route) {
        eprintln!("dx: {}", info.route.missing_credentials_message());
        let _ = handle.shutdown().await;

        return exit::USAGE;
    }

    for warning in handle.warnings() {
        if !already_reported.contains(warning) {
            eprintln!("dx: warning: {warning}");
        }
    }
    let writer = match OutputWriter::stdout(run.format) {
        Ok(writer) => writer,
        Err(error) => {
            eprintln!("dx: cannot start the output writer: {error}");
            let _ = handle.shutdown().await;

            return exit::FAILURE;
        }
    };
    let mut writer_status = writer.status_watch();
    let mut pump = RunningPump::spawn(events, writer);

    let (signal_tx, mut signal) = watch::channel(None);
    let signal_task = AbortOnDropHandle::new(tokio::spawn(async move {
        let code = termination_signal().await;
        signal_tx.send_replace(Some(code));
    }));

    let mut termination = None;
    let mut write_error = None;
    let mut setup_error = None;
    let mut turn_outcome: Option<Result<TurnOutcome, SessionError>> = None;
    let mut writer_failed = false;
    let mut healthy_turn = false;

    // Setup (attachments, skills, prompt) and the turn ticket run while the
    // pump drains. Signals and writer failure interrupt the pinned future
    // promptly; the ticket future itself owns no event receiver.
    let mut execution = Box::pin(setup_and_turn(&handle, &run));
    let execution_result = tokio::select! {
        biased;
        code = wait_signal(&mut signal), if termination.is_none() => {
            termination = Some(code);
            None
        }
        () = wait_writer_failed(&mut writer_status), if !writer_failed => {
            writer_failed = true;
            write_error = Some(exit::FAILURE);
            None
        }
        result = &mut execution => Some(result),
    };
    drop(execution);

    match execution_result {
        Some(Ok(Ok(outcome))) => {
            healthy_turn = true;
            turn_outcome = Some(Ok(outcome));
        }
        Some(Ok(Err(error))) => {
            healthy_turn = true;
            turn_outcome = Some(Err(error));
        }
        Some(Err(code)) => setup_error = Some(code),
        None => {}
    }
    pump.begin_tail();

    let settlement = async {
        let finish_result = if healthy_turn {
            let result = handle.finish_run().await;
            Some(result)
        } else {
            None
        };
        let shutdown_result = handle.shutdown().await;
        (finish_result, shutdown_result)
    };
    let mut settlement = Box::pin(settlement);
    let settlement_result = tokio::select! {
        biased;
        code = wait_signal(&mut signal), if termination.is_none() => {
            termination = Some(code);
            None
        }
        () = wait_writer_failed(&mut writer_status), if !writer_failed => {
            writer_failed = true;
            write_error = Some(exit::FAILURE);
            None
        }
        result = &mut settlement => Some(result),
    };
    drop(settlement);

    let (finish_result, shutdown_result) = match settlement_result {
        Some(result) => result,
        None => {
            // A signal or writer failure interrupted settlement: lifetime
            // cancellation makes cleanup proceed without consumer progress.
            let shutdown_result = handle.shutdown().await;
            (None, shutdown_result)
        }
    };

    if let Some(Err(error)) = finish_result {
        eprintln!("dx: {error}");
        if write_error.is_none() {
            write_error = Some(exit::FAILURE);
        }
    }
    if let Err(error) = shutdown_result
        && write_error.is_none()
        && termination.is_none()
    {
        eprintln!("dx: {error}");
        write_error = Some(exit::FAILURE);
    }

    let mut pump_result = None;
    loop {
        tokio::select! {
            biased;
            code = wait_signal(&mut signal), if termination.is_none() && pump_result.is_none() => {
                termination = Some(code);
            }
            () = wait_writer_failed(&mut writer_status), if !writer_failed && pump_result.is_none() => {
                writer_failed = true;
                write_error = Some(exit::FAILURE);
            }
            result = pump.wait(), if pump_result.is_none() => {
                pump_result = Some(result);
            }
        }
        if pump_result.is_some() {
            break;
        }
    }
    signal_task.abort();

    let pump_result = pump_result.expect("the pump loop stops with a result");
    let rendered_error = pump_result.rendered_error;
    let write_error = pump_write_error(pump_result).or(write_error);

    if termination.is_none()
        && write_error.is_none()
        && setup_error.is_none()
        && !rendered_error
        && let Some(Err(error)) = &turn_outcome
        && !matches!(error, SessionError::Agent(dx_core::AgentError::Cancelled))
    {
        eprintln!("dx: {error}");
    }

    headless_exit_code(turn_outcome, setup_error, write_error, termination)
}

fn pump_write_error(pump_result: PumpResult) -> Option<i32> {
    let mut write_error = None;
    match pump_result.outcome {
        PumpOutcome::TailStalled => {
            eprintln!("dx: warning: output stopped draining; the end of this run was not written");
            if write_error.is_none() {
                write_error = Some(exit::FAILURE);
            }
        }
        PumpOutcome::WriterClosed => {
            if write_error.is_none() {
                write_error = Some(exit::FAILURE);
            }
        }
        PumpOutcome::Eof => {}
    }

    match pump_result.writer_stop {
        WriterStop::Flushed => {}
        WriterStop::Failed(error) => {
            eprintln!("dx: cannot write output: {error}");
            if write_error.is_none() {
                write_error = Some(exit::FAILURE);
            }
        }
        WriterStop::Abandoned => {
            eprintln!(
                "dx: warning: the output writer is still stalled; exiting without waiting for it"
            );
            if write_error.is_none() {
                write_error = Some(exit::FAILURE);
            }
        }
    }

    write_error
}

async fn setup_and_turn(
    handle: &SessionHandle,
    run: &RunInput,
) -> Result<Result<TurnOutcome, SessionError>, i32> {
    wait_discovery_ready(handle).await;

    let epoch = handle.startup_info().epoch;
    let mut attachments = Vec::with_capacity(run.attachments.len());

    for path in &run.attachments {
        let input = dx_session::runtime::requests::AttachmentInput::Path(path.clone());
        match handle.attach(epoch, input).await {
            Ok(id) => attachments.push(id),
            Err(error) => return Err(report_setup_error(error)),
        }
    }

    for name in &run.skills {
        if let Err(error) = handle
            .load_skill(dx_core::event::SkillInvocation::new(name.clone(), None))
            .await
        {
            return Err(report_setup_error(error));
        }
    }

    let prompt = Prompt::new(run.prompt.clone()).with_attachments(attachments);
    let ticket = match handle.submit(prompt).await {
        Ok(ticket) => ticket,
        Err(error) => return Err(report_setup_error(error)),
    };

    Ok(ticket.finish().await)
}

/// Wait for model metadata and MCP readiness before submitting the prompt.
///
/// Headless execution has no composer to queue behind discovery, and its
/// caller expects the same cold-start settlement as the old one-shot build:
/// no "waiting for model metadata" notice becomes part of the public stream.
/// Subscriptions are opened before checking state so no transition is missed.
async fn wait_discovery_ready(handle: &SessionHandle) {
    let mut catalog = handle.watch_catalog();
    let mut mcp = handle.watch_mcp();

    loop {
        let catalog_ready = !matches!(catalog.borrow_and_update().value, CatalogSnapshot::Pending);
        let mcp_ready = !matches!(mcp.borrow_and_update().value, McpSnapshot::Pending);

        if catalog_ready && mcp_ready {
            return;
        }

        tokio::select! {
            changed = catalog.changed(), if !catalog_ready => {
                if changed.is_err() {
                    return;
                }
            }
            changed = mcp.changed(), if !mcp_ready => {
                if changed.is_err() {
                    return;
                }
            }
        }
    }
}

fn report_setup_error(error: SessionError) -> i32 {
    eprintln!("dx: {error}");
    match error {
        SessionError::InvalidInput(_) => exit::USAGE,
        _ => exit::FAILURE,
    }
}

/// The process exit code for a finished headless run.
///
/// A termination signal owns the exit code after graceful cleanup. A write
/// failure wins over the turn's own outcome: output the consumer did not
/// receive is a failed run even if the model finished.
pub(crate) fn headless_exit_code(
    outcome: Option<Result<TurnOutcome, SessionError>>,
    setup_error: Option<i32>,
    write_error: Option<i32>,
    termination: Option<i32>,
) -> i32 {
    if let Some(code) = termination {
        return code;
    }

    if let Some(code) = write_error {
        return code;
    }

    if let Some(code) = setup_error {
        return code;
    }
    let Some(outcome) = outcome else {
        return exit::SUCCESS;
    };
    match outcome {
        Ok(turn) if turn.finish == dx_core::agent::TurnFinish::InputRequired => {
            exit::INPUT_REQUIRED
        }
        Ok(_) => exit::SUCCESS,
        Err(SessionError::Agent(dx_core::AgentError::Cancelled)) => exit::INTERRUPTED,
        Err(_) => exit::FAILURE,
    }
}

/// The first termination signal (SIGINT, SIGTERM, or SIGHUP), as process exit
/// code 128 + signal number.
async fn termination_signal() -> i32 {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let Ok(mut interrupt) = signal(SignalKind::interrupt()) else {
            std::future::pending::<()>().await;
            unreachable!()
        };
        let Ok(mut terminate) = signal(SignalKind::terminate()) else {
            std::future::pending::<()>().await;
            unreachable!()
        };
        let Ok(mut hangup) = signal(SignalKind::hangup()) else {
            std::future::pending::<()>().await;
            unreachable!()
        };

        tokio::select! {
            _ = interrupt.recv() => exit::INTERRUPTED,
            _ = terminate.recv() => exit::TERMINATED,
            _ = hangup.recv() => exit::HUNG_UP,
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;

        exit::INTERRUPTED
    }
}

#[cfg(test)]
mod pump_tests {
    use std::io::{self, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use dx_core::event::AgentEvent;
    use tokio::sync::oneshot;

    use super::*;
    use crate::output::{OutputWriter, WriterStop};
    use dx_session::runtime::stream::{Origin, SessionTransition};

    #[derive(Clone, Default)]
    struct Recorder(Arc<Mutex<Vec<u8>>>);

    impl Recorder {
        fn written(&self) -> Vec<u8> {
            self.0.lock().expect("recording buffer").clone()
        }
    }

    impl Write for Recorder {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("recording buffer")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// Records every byte, but blocks its first flush until the gate opens.
    struct GatedRecorder {
        bytes: Arc<Mutex<Vec<u8>>>,
        started: Option<oneshot::Sender<()>>,
        gate: Option<std::sync::mpsc::Receiver<()>>,
    }

    impl Write for GatedRecorder {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes
                .lock()
                .expect("recording buffer")
                .extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            if let Some(started) = self.started.take() {
                let _ = started.send(());
            }
            if let Some(gate) = self.gate.take() {
                let _ = gate.recv();
            }
            Ok(())
        }
    }

    struct Stalled {
        started: Option<oneshot::Sender<()>>,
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

    fn events(count: usize) -> Vec<AgentEvent> {
        (1..=count)
            .map(|index| AgentEvent::Warning {
                message: format!("ordered warning {index}"),
            })
            .collect()
    }

    fn event_stream(
        capacity: usize,
    ) -> (
        tokio::sync::mpsc::Sender<SessionEvent>,
        impl Stream<Item = SessionEvent> + Unpin,
    ) {
        let (tx, mut rx) = tokio::sync::mpsc::channel(capacity);
        (
            tx,
            futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)),
        )
    }

    fn spawn_producer(
        publisher: tokio::sync::mpsc::Sender<SessionEvent>,
        queued: Vec<AgentEvent>,
        published: Arc<AtomicUsize>,
    ) -> JoinHandle<()> {
        tokio::spawn(async move {
            let mut seq = 0;
            for event in queued {
                for kind in [
                    EventKind::Transition(SessionTransition::SessionChanged {
                        session_id: "session".into(),
                    }),
                    EventKind::Agent {
                        event: Box::new(event),
                        origin: Origin::Root,
                        failure: None,
                    },
                ] {
                    seq += 1;
                    publisher
                        .send(SessionEvent {
                            seq,
                            epoch: 0,
                            turn: None,
                            identity: None,
                            kind,
                        })
                        .await
                        .expect("receiver open");
                }
                published.fetch_add(1, Ordering::SeqCst);
            }
        })
    }

    #[tokio::test]
    async fn direct_run_refuses_swarm_before_opening() {
        use dx_core::policy::Mode;
        use dx_openai::test_support::{FakeServer, Reply};
        use dx_session::{
            OpenTarget, Services,
            config::{ConfigPaths, EnvSource, ProjectConfigSnapshot},
            root::{RootInfo, RootSource},
            state::StatePaths,
            trust::ProjectTrust,
        };
        use std::collections::BTreeMap;
        let server =
            FakeServer::start(vec![Reply::json(r#"{"data":[{"id":"vendor/model-a"}]}"#)]).await;
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let env = EnvSource::Map(BTreeMap::from([
            ("LITELLM_API_KEY".to_owned(), "test-key".to_owned()),
            ("LITELLM_BASE_URL".to_owned(), server.base_url()),
        ]));
        let config_paths = ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let mut settings = dx_session::config::resolve(
            RootInfo {
                path: project.clone(),
                source: RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &dx_session::config::CliOverrides::default(),
            &env,
            false,
            (
                &ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                ProjectTrust::Restricted,
            ),
        )
        .expect("settings resolve");
        settings.model = Some("litellm:vendor/model-a".to_owned());
        settings.mode = Mode::Coding;
        let options = |lazy| OpenOptions {
            settings: settings.clone(),
            paths: paths.clone(),
            target: OpenTarget::New { lazy },
            explicit_model: true,
            explicit_mode: true,
            remember_model: false,
            capabilities: Capabilities::default(),
            services: Services {
                auth_sources: Default::default(),
                instructions: Default::default(),
                catalog: None,
            },
        };
        for prompt in ["/swarm", "  /swarm\tstart demo "] {
            let code = run(
                options(false),
                RunInput {
                    prompt: prompt.into(),
                    skills: vec![],
                    attachments: vec![],
                    format: OutputFormat::Json,
                },
            )
            .await;
            assert_eq!(code, exit::USAGE);
            assert!(!paths.sessions.exists());
            assert!(server.requests().is_empty());
        }
    }

    #[tokio::test]
    async fn dropping_supervisor_releases_idle_pump() {
        let (publisher, session_events) = event_stream(1);
        let writer = OutputWriter::spawn(OutputFormat::Json, Recorder::default()).unwrap();
        let pump = RunningPump::spawn(session_events, writer);
        drop(pump);
        tokio::time::timeout(Duration::from_secs(2), publisher.closed())
            .await
            .expect("pump releases receiver even without EOF");
    }

    #[tokio::test]
    async fn dropping_supervisor_releases_stalled_pump() {
        let (gate, blocked) = std::sync::mpsc::channel::<()>();
        let (started, watching) = oneshot::channel();
        let (publisher, session_events) = event_stream(4);
        let writer = OutputWriter::spawn(
            OutputFormat::Json,
            Stalled {
                started: Some(started),
                gate: blocked,
            },
        )
        .unwrap();
        let pump = RunningPump::spawn(session_events, writer);
        let producer = spawn_producer(
            publisher.clone(),
            events(200),
            Arc::new(AtomicUsize::new(0)),
        );
        watching.await.unwrap();
        producer.abort();
        drop(pump);
        tokio::time::timeout(Duration::from_secs(2), publisher.closed())
            .await
            .expect("pump releases receiver");
        drop(gate);
    }

    #[tokio::test]
    async fn a_stalled_writer_after_eof_fails_the_run() {
        let (gate, blocked) = std::sync::mpsc::channel::<()>();
        let (started, watching) = oneshot::channel();
        let (publisher, session_events) = event_stream(2);
        let writer = OutputWriter::spawn(
            OutputFormat::Json,
            Stalled {
                started: Some(started),
                gate: blocked,
            },
        )
        .unwrap();
        let mut pump = RunningPump::spawn(session_events, writer);
        spawn_producer(publisher, events(1), Arc::new(AtomicUsize::new(0)))
            .await
            .unwrap();
        watching.await.unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), pump.wait())
            .await
            .unwrap();
        drop(gate);
        assert!(matches!(result.outcome, PumpOutcome::Eof));
        assert!(matches!(result.writer_stop, WriterStop::Abandoned));
        assert_eq!(
            headless_exit_code(None, None, pump_write_error(result), None),
            exit::FAILURE
        );
    }

    #[tokio::test]
    async fn a_stalled_writer_interrupts_the_tail_before_eof() {
        let (gate, blocked) = std::sync::mpsc::channel::<()>();
        let (started, watching) = oneshot::channel();
        let (publisher, session_events) = event_stream(4);
        let writer = OutputWriter::spawn(
            OutputFormat::Json,
            Stalled {
                started: Some(started),
                gate: blocked,
            },
        )
        .expect("writer thread");
        let mut pump = RunningPump::spawn(session_events, writer);

        let published = Arc::new(AtomicUsize::new(0));
        let producer = spawn_producer(publisher.clone(), events(200), Arc::clone(&published));

        watching.await.expect("the writer reaches its first flush");
        // Keep the publisher alive: EOF must not be available while the tail
        // deadline interrupts the pending writer send.
        pump.begin_tail();

        let result = tokio::time::timeout(Duration::from_secs(8), pump.wait())
            .await
            .expect("the tail deadline bounds the stalled writer");

        assert!(matches!(result.outcome, PumpOutcome::TailStalled));
        assert!(matches!(result.writer_stop, WriterStop::Abandoned));
        producer.abort();
        drop(gate);
        drop(publisher);
    }

    #[tokio::test]
    async fn a_slow_reader_resumes_losslessly() {
        let queued = events(80);

        let fast_recorder = Recorder::default();
        let fast_writer =
            OutputWriter::spawn(OutputFormat::Json, fast_recorder.clone()).expect("writer thread");
        let (fast_publisher, fast_events) = event_stream(8);
        let mut fast_pump = RunningPump::spawn(fast_events, fast_writer);
        let fast_published = Arc::new(AtomicUsize::new(0));
        let fast_producer =
            spawn_producer(fast_publisher, queued.clone(), Arc::clone(&fast_published));
        fast_producer.await.expect("fast producer");
        let fast_result = fast_pump.wait().await;

        assert!(matches!(fast_result.outcome, PumpOutcome::Eof));
        assert!(matches!(fast_result.writer_stop, WriterStop::Flushed));

        let slow_bytes = Arc::new(Mutex::new(Vec::new()));
        let (gate, blocked) = std::sync::mpsc::channel::<()>();
        let (started, watching) = oneshot::channel();
        let slow_writer = OutputWriter::spawn(
            OutputFormat::Json,
            GatedRecorder {
                bytes: Arc::clone(&slow_bytes),
                started: Some(started),
                gate: Some(blocked),
            },
        )
        .expect("writer thread");
        let (slow_publisher, slow_events) = event_stream(8);
        let mut slow_pump = RunningPump::spawn(slow_events, slow_writer);
        let slow_published = Arc::new(AtomicUsize::new(0));
        let slow_producer =
            spawn_producer(slow_publisher, queued.clone(), Arc::clone(&slow_published));

        watching.await.expect("the slow writer blocks");
        tokio::time::timeout(Duration::from_secs(2), async {
            while slow_published.load(Ordering::SeqCst) < 10 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the reader stalls while the producer is ahead");

        drop(gate);

        slow_producer.await.expect("slow producer");
        let slow_result = slow_pump.wait().await;

        assert!(matches!(slow_result.outcome, PumpOutcome::Eof));
        assert!(matches!(slow_result.writer_stop, WriterStop::Flushed));

        let slow_output = slow_bytes.lock().expect("recording buffer").clone();
        assert_eq!(
            slow_output,
            fast_recorder.written(),
            "the stalled reader loses no ordered public record"
        );

        let parsed: Vec<serde_json::Value> = String::from_utf8(slow_output)
            .expect("json output")
            .lines()
            .map(|line| serde_json::from_str(line).expect("json line"))
            .collect();
        assert_eq!(parsed.len(), queued.len());
        for (index, line) in parsed.iter().enumerate() {
            assert_eq!(line["seq"], serde_json::json!(index as u64 + 1));
            assert_eq!(
                line["event"]["message"],
                serde_json::json!(format!("ordered warning {}", index + 1))
            );
        }
    }
}
