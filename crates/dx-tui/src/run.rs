use std::time::{Duration, Instant};

use ratatui::crossterm::event::{Event, KeyEventKind};
use tokio::sync::oneshot;

use dx_core::provider::ReasoningEffort;

use crate::bridge::{TuiBridge, TuiCommand, TuiCommandSender};
use crate::clipboard::{CopyCoordinator, TextClipboard};
use crate::input::{EventReader, InputClosed};
use crate::notify::{Attention, Notifier, SystemNotifier};
use crate::question::{PendingQuestion, QuestionProgress};
use crate::session::BrowserOpener;
use crate::state::{AppState, Header};
use crate::terminal::TerminalGuard;
use crate::ui::{TranscriptLayout, render};

mod attention;
mod commands;
mod copy;
mod keys;
mod modals;
mod mouse;
mod onboarding;

use self::attention::{absorb_one, drain_events};
use self::commands::apply_skill_snapshot;
use self::copy::finish_copy;
use self::keys::handle_key;
use self::mouse::handle_mouse_with_commands;

/// Minimum gap between content-driven redraws.
///
/// The loop waits on channels and one deadline instead of polling the terminal,
/// so a delta arriving mid-frame is drawn at this boundary rather than deferred
/// to a later poll. Input and turn completion bypass it.
const FRAME_INTERVAL: Duration = Duration::from_millis(16);

/// Cap input handled between draws so a paste or key burst becomes one frame.
const MAX_INPUT_EVENTS_PER_FRAME: usize = 64;

/// How often a working member's row is redrawn when nothing else happens.
///
/// The elapsed and step columns are computed at draw time, so they move only
/// when a frame is drawn. A member at work is the only thing changing while the
/// root waits at the prompt, and its work arrives as display detail no view
/// renders, so without this beat the loop parks and the clocks stand still.
const LIVE_CLOCK_TICK: Duration = Duration::from_secs(1);

/// How often an in-flight clipboard copy is checked for completion.
const COPY_POLL_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone)]
pub struct TuiConfig {
    pub header: Header,
    /// Totals already recorded by the session this UI opens, so a resumed
    /// footer starts from the journal instead of zero.
    pub usage: crate::state::UsageTotals,
    pub show_reasoning: bool,
    pub reasoning_effort: ReasoningEffort,
    pub models: Vec<crate::bridge::ModelRow>,
    pub mouse: bool,
    /// Open guided first-run setup at launch.
    pub start_onboarding: bool,
    /// Ring the terminal bell and raise a desktop notification.
    pub notifications: bool,
    /// Command that replaces the `notify-send` fallback.
    pub notify_command: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum TuiError {
    #[error("terminal error: {0}")]
    Io(#[from] std::io::Error),
    /// The agent driver task ended while the interface was still running.
    #[error("the agent driver stopped unexpectedly")]
    DriverStopped,
    /// The agent driver task panicked; the message is the runtime's report.
    #[error("the agent driver panicked: {0}")]
    DriverPanicked(String),
    /// The driver's frontend bus closed while the interface was still running.
    #[error("the driver's event bus closed unexpectedly")]
    EventStreamClosed,
    /// The terminal input stream closed while the interface was still running.
    #[error("the terminal input stream closed unexpectedly")]
    InputClosed,
    /// A termination signal ended the interface; carries the process exit code.
    #[error("terminated by signal")]
    Terminated(i32),
}

/// How the agent driver task ended, reported to the interface.
#[derive(Debug)]
pub enum DriverEnd {
    /// The task returned on its own, which only happens once the interface is
    /// gone.
    Finished,
    /// The task panicked; the message is the runtime's report.
    Panicked(String),
}

/// Run the full-screen interface until the user quits.
///
/// The agent runs in a separate task; this loop only drains its events, renders,
/// and forwards input, so a slow provider or tool never blocks the UI. `driver`
/// reports that task's end, so a driver that dies first ends the interface with
/// a visible error instead of a frozen dashboard.
pub async fn run(
    config: TuiConfig,
    bridge: TuiBridge,
    driver: oneshot::Receiver<DriverEnd>,
) -> Result<(), TuiError> {
    run_with_clipboard(
        config,
        bridge,
        std::sync::Arc::new(crate::clipboard::SystemTextClipboard),
        driver,
    )
    .await
}

/// Run the interface with a specific text clipboard.
///
/// Tests drive this path with a recording clipboard; the production entry point
/// keeps its signature and supplies the system implementation.
pub async fn run_with_clipboard(
    config: TuiConfig,
    bridge: TuiBridge,
    clipboard: std::sync::Arc<dyn TextClipboard>,
    driver: oneshot::Receiver<DriverEnd>,
) -> Result<(), TuiError> {
    let notifier = std::sync::Arc::new(SystemNotifier::new(
        config.notifications,
        config.notify_command.clone(),
    ));

    run_with_services(config, bridge, clipboard, notifier, driver).await
}

/// Run the interface with specific clipboard and notifier implementations.
///
/// Tests drive this path with recording implementations; the production entry
/// points keep their signatures and supply the system versions.
pub async fn run_with_services(
    config: TuiConfig,
    bridge: TuiBridge,
    clipboard: std::sync::Arc<dyn TextClipboard>,
    notifier: std::sync::Arc<dyn Notifier>,
    driver: oneshot::Receiver<DriverEnd>,
) -> Result<(), TuiError> {
    let browser = std::sync::Arc::new(crate::session::SystemBrowser);
    run_with_services_and_browser(config, bridge, clipboard, notifier, browser, driver).await
}

/// Run the interface with a specific browser opener, for tests.
async fn run_with_services_and_browser(
    config: TuiConfig,
    bridge: TuiBridge,
    clipboard: std::sync::Arc<dyn TextClipboard>,
    notifier: std::sync::Arc<dyn Notifier>,
    browser: std::sync::Arc<dyn BrowserOpener>,
    driver: oneshot::Receiver<DriverEnd>,
) -> Result<(), TuiError> {
    let mut terminal = TerminalGuard::enter(config.mouse)?;
    let mut layout = TranscriptLayout::default();

    // Probe once in raw mode, before the event reader can consume the reply.
    // Use environment detection if the terminal doesn't answer in time.
    layout.detect_picker();

    run_interface(
        config,
        bridge,
        Services {
            clipboard,
            notifier,
            browser,
        },
        driver,
        layout,
        EventReader::spawn()?,
        &mut terminal,
    )
    .await
}

/// The out-of-process work the interface delegates: copying text, raising
/// notifications and opening trusted sign-in links.
struct Services {
    clipboard: std::sync::Arc<dyn TextClipboard>,
    notifier: std::sync::Arc<dyn Notifier>,
    browser: std::sync::Arc<dyn BrowserOpener>,
}

/// The drawing surface the run loop owns.
///
/// Production draws into the alternate-screen terminal. Tests hand the loop an
/// in-memory screen so its termination rules can be driven without a tty.
trait Screen {
    fn draw(&mut self, state: &mut AppState, layout: &mut TranscriptLayout) -> std::io::Result<()>;
}

impl Screen for TerminalGuard {
    fn draw(&mut self, state: &mut AppState, layout: &mut TranscriptLayout) -> std::io::Result<()> {
        self.terminal()
            .draw(|frame| render(frame, state, layout))
            .map(|_| ())
    }
}

/// External termination signals that ask the interface to shut down cleanly.
///
/// SIGTERM, SIGHUP, and an external SIGINT are caught through tokio so the
/// run loop can send Quit, restore the terminal through [`TerminalGuard`], and
/// let the driver pause members, retire MCP servers, stop managed processes,
/// and sync the journal before the process exits. The exit code follows the
/// shell convention 128 + signal number.
struct TerminationSignals {
    #[cfg(unix)]
    inner: Option<UnixTerminationSignals>,
}

#[cfg(unix)]
struct UnixTerminationSignals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl UnixTerminationSignals {
    fn new() -> std::io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn recv(&mut self) -> i32 {
        tokio::select! {
            _ = self.terminate.recv() => 143,
            _ = self.hangup.recv() => 129,
            _ = self.interrupt.recv() => 130,
        }
    }
}

impl TerminationSignals {
    fn new() -> Self {
        Self {
            #[cfg(unix)]
            inner: UnixTerminationSignals::new().ok(),
        }
    }

    async fn recv(&mut self) -> i32 {
        #[cfg(unix)]
        if let Some(inner) = &mut self.inner {
            return inner.recv().await;
        }

        std::future::pending::<i32>().await
    }
}

/// Run the dashboard until the user quits or a source the interface depends on
/// disappears while it is still running.
async fn run_interface<S: Screen>(
    config: TuiConfig,
    mut bridge: TuiBridge,
    services: Services,
    mut driver: oneshot::Receiver<DriverEnd>,
    mut layout: TranscriptLayout,
    mut input: EventReader,
    screen: &mut S,
) -> Result<(), TuiError> {
    let browser = services.browser;
    let mut attention = Attention::new(services.notifier);
    let start_onboarding = config.start_onboarding;
    let mut state = AppState::new(config.header);
    state.usage = config.usage;
    state.reasoning.show_reasoning = config.show_reasoning;
    state.reasoning.effort = config.reasoning_effort;
    state.catalog.models = config.models;
    state.apply_catalog(bridge.catalog_rx.borrow_and_update().clone());
    state.apply_mcp(bridge.mcp_rx.borrow_and_update().clone());
    state.apply_reasoning(bridge.reasoning_rx.borrow_and_update().clone());
    state.set_auth(bridge.auth_rx.borrow_and_update().clone());
    state.apply_sessions(bridge.sessions_rx.borrow_and_update().clone());
    state.apply_skills(bridge.skills_rx.borrow_and_update().clone());
    state.apply_files(bridge.files_rx.borrow_and_update().clone());
    state.apply_history(bridge.history_rx.borrow_and_update().clone());
    state.apply_processes(bridge.process_rx.borrow_and_update().clone());
    state.apply_agents(bridge.agents_rx.borrow_and_update().clone());
    state.apply_tasks(bridge.tasks_rx.borrow_and_update().clone());
    state.apply_context(bridge.context_rx.borrow_and_update().clone());
    if start_onboarding {
        state.begin_onboarding();
    }

    let mut copies = CopyCoordinator::new(services.clipboard);
    let mut pending_question = None;
    let mut active_question: Option<PendingQuestion> = None;
    // A closed receiver returns `None` immediately, so an armed branch for it
    // would spin the select at 100% CPU and freeze the interface. A closed
    // branch is disarmed here; losing the driver's bus is fatal, losing the
    // side-answer stream only stops showing side answers.
    let mut events_open = true;
    let mut failure: Option<TuiError> = None;
    let mut terminated: Option<i32> = None;
    let mut signals = TerminationSignals::new();
    let mut dirty = true;
    // A keystroke or a finished turn is drawn at once; content arriving from
    // the provider is coalesced to one frame per `FRAME_INTERVAL`.
    let mut urgent = true;
    let mut last_draw = Instant::now()
        .checked_sub(Duration::from_secs(1))
        .unwrap_or_else(Instant::now);

    loop {
        // The terminal is restored on the way out, so a fatal end finishes the
        // frame in flight and reports the reason to the caller, which prints it
        // once the screen is sane again.
        if failure.is_some() || terminated.is_some() {
            break;
        }

        if !bridge.event_rx.is_empty() {
            let drained = drain_events(&mut bridge.event_rx, &mut state, &mut attention);

            flush_usage_limits_close(&mut state, &bridge.command_tx);
            flush_pending_attachment_removals(&mut state, &bridge.command_tx);
            urgent |= drained.urgent;
            dirty |= drained.applied;
        }

        if active_question
            .as_ref()
            .is_some_and(PendingQuestion::is_closed)
        {
            active_question = None;
            state.overlays.question = None;
            dirty = true;
        }

        if active_question.is_none()
            && let Some(question) = pending_question
                .take()
                .or_else(|| bridge.question_rx.try_recv().ok())
            && !question.is_closed()
        {
            attention.question();
            state.overlays.question = Some(QuestionProgress::begin(question.request.clone()));
            active_question = Some(question);
            state.set_status("question".to_owned());
            dirty = true;
            urgent = true;
        }

        for _ in 0..MAX_INPUT_EVENTS_PER_FRAME {
            let event = match input.try_recv() {
                Ok(Some(event)) => event,
                Ok(None) => break,
                Err(InputClosed) => {
                    failure = Some(TuiError::InputClosed);

                    break;
                }
            };

            match handle_input_event(
                &mut state,
                event,
                &bridge.command_tx,
                &layout,
                &mut active_question,
                &mut copies,
            ) {
                Handled::Ignored => {}
                Handled::Redraw => {
                    dirty = true;
                    urgent = true;
                }
                Handled::Resize => {
                    // Recompute the viewport before interpreting further keys,
                    // so a page step uses the new transcript height.
                    dirty = true;
                    urgent = true;

                    break;
                }
            }
        }

        flush_login_browser_request(&mut state, &browser);

        if bridge.command_tx.take_refusal() {
            state.refuse("input queue full; command refused");
            dirty = true;
            urgent = true;
        }

        if failure.is_some() {
            break;
        }

        if let Some(completion) = copies.poll() {
            finish_copy(&mut state, completion, crate::clipboard::write_osc52);
            dirty = true;
        }

        // A member view caches its own layout, so its decodes are polled here
        // too; otherwise a preview inside a member transcript never resolves.
        let member_preview = state
            .member
            .as_mut()
            .is_some_and(|member| member.layout.apply_image_results());

        if layout.apply_image_results() || member_preview {
            dirty = true;
            urgent = true;
        }

        // The glyph follows whichever turn is on screen: the root's own while it
        // runs, the viewed member's work while the root sits idle at the prompt.
        if let Some(started) = state.spinner_anchor() {
            let phase = crate::spinner::frame_phase(started.elapsed());

            if phase != state.turn.spinner_phase {
                state.turn.spinner_phase = phase;
                dirty = true;
            }
        }

        // A working member's row changes nothing the driver publishes, so the
        // clock beat above is the only reason to draw while the root waits.
        if live_clock_due(&state, last_draw) {
            dirty = true;
        }

        // The frame deadline replaces the old 33 ms streaming-only throttle and
        // the 16 ms blocking poll: content-driven redraws are coalesced here,
        // and the loop sleeps until the next one instead of spinning.
        if dirty && (urgent || !state.busy_indicator() || last_draw.elapsed() >= FRAME_INTERVAL) {
            state.reconcile_drawer(&bridge.command_tx);
            screen.draw(&mut state, &mut layout)?;
            last_draw = Instant::now();
            dirty = false;
            urgent = false;
        }

        if state.should_quit {
            let _ = bridge.command_tx.send(TuiCommand::Quit);

            break;
        }

        let mut deadline = frame_deadline(&state, dirty, last_draw);

        // A copy runs in its own task; poll for its completion while it is in
        // flight instead of waiting for the next terminal event.
        if copies.busy() {
            let poll_at = Instant::now() + COPY_POLL_INTERVAL;

            deadline = Some(deadline.map_or(poll_at, |deadline| deadline.min(poll_at)));
        }

        // A preview decode runs on a worker thread; poll its channel while one
        // is in flight, even when the UI is otherwise idle.
        let member_pending = state
            .member
            .as_ref()
            .is_some_and(|member| member.layout.has_pending_previews());

        if layout.has_pending_previews() || member_pending {
            let poll_at = Instant::now() + Duration::from_millis(40);

            deadline = Some(deadline.map_or(poll_at, |deadline| deadline.min(poll_at)));
        }

        tokio::select! {
            biased;
            // The driver owns the command and event channels. A driver that
            // died first is reported with its own reason before the closed
            // channels it leaves behind.
            end = &mut driver => {
                failure = Some(driver_error(end));
            }
            signal = signals.recv() => {
                terminated = Some(signal);
            }
            event = input.recv() => {
                match event {
                    Some(event) => {
                        match handle_input_event(
                            &mut state,
                            event,
                            &bridge.command_tx,
                            &layout,
                            &mut active_question,
                            &mut copies,
                        ) {
                            Handled::Ignored => {}
                            Handled::Redraw | Handled::Resize => {
                                dirty = true;
                                urgent = true;
                            }
                        }
                        flush_login_browser_request(&mut state, &browser);
                    }
                    None => failure = Some(TuiError::InputClosed),
                }
            }
            Some(question) = bridge.question_rx.recv(), if active_question.is_none() => {
                pending_question = Some(question);
            }
            event = bridge.event_rx.recv(), if events_open => {
                match event {
                    Some(event) => {
                        let drained = absorb_one(&mut state, &mut attention, event);

                        flush_usage_limits_close(&mut state, &bridge.command_tx);
                        flush_pending_attachment_removals(&mut state, &bridge.command_tx);
                        urgent |= drained.urgent;
                        dirty |= drained.applied;
                    }
                    None => {
                        // The driver is the only sender, so the dashboard can
                        // never update again. Ending the loop without polling
                        // the closed branch is what keeps it from spinning.
                        events_open = false;
                        failure = Some(TuiError::EventStreamClosed);
                    }
                }
            }
            // A watch branch applies the snapshot itself: awaiting `changed`
            // marks it as seen, so a later `has_changed` poll would miss it.
            () = watch_changed(&mut bridge.catalog_rx) => {
                let snapshot = bridge.catalog_rx.borrow_and_update().clone();

                state.apply_catalog(snapshot);
                dirty = true;
            }
            () = watch_changed(&mut bridge.mcp_rx) => {
                state.apply_mcp(bridge.mcp_rx.borrow_and_update().clone());
                dirty = true;
            }
            () = watch_changed(&mut bridge.reasoning_rx) => {
                let snapshot = bridge.reasoning_rx.borrow_and_update().clone();

                state.apply_reasoning(snapshot);
                dirty = true;
            }
            () = watch_changed(&mut bridge.auth_rx) => {
                let snapshot = bridge.auth_rx.borrow_and_update().clone();

                state.set_auth(snapshot);
                dirty = true;
            }
            () = watch_changed(&mut bridge.limits_rx) => {
                let snapshot = bridge.limits_rx.borrow_and_update().clone();

                state.apply_usage_limits(snapshot);
                dirty = true;
            }
            () = watch_changed(&mut bridge.chatgpt_login_rx) => {
                let update = bridge.chatgpt_login_rx.borrow_and_update().clone();
                if let Some(snapshot) = update {
                    let applied = state.apply_chatgpt_login(snapshot);
                    if let Some(url) = applied.open_browser {
                        spawn_browser_open(&browser, url);
                    }
                    dirty |= applied.changed;
                }
            }
            Some(reply) = bridge.process_detail_rx.recv() => {
                state.apply_process_reply(reply);
                dirty = true;
            }
            () = watch_changed(&mut bridge.sessions_rx) => {
                let snapshot = bridge.sessions_rx.borrow_and_update().clone();

                state.apply_sessions(snapshot);
                dirty = true;
            }
            () = watch_changed(&mut bridge.skills_rx) => {
                let snapshot = bridge.skills_rx.borrow_and_update().clone();

                apply_skill_snapshot(&mut state, &bridge.command_tx, snapshot);
                dirty = true;
            }
            () = watch_changed(&mut bridge.files_rx) => {
                let snapshot = bridge.files_rx.borrow_and_update().clone();

                state.apply_files(snapshot);
                dirty = true;
            }
            () = watch_changed(&mut bridge.history_rx) => {
                let snapshot = bridge.history_rx.borrow_and_update().clone();

                state.apply_history(snapshot);
                dirty = true;
            }
            () = watch_changed(&mut bridge.process_rx) => {
                let snapshot = bridge.process_rx.borrow_and_update().clone();

                state.apply_processes(snapshot);
                dirty = true;
            }
            () = watch_changed(&mut bridge.agents_rx) => {
                let snapshot = bridge.agents_rx.borrow_and_update().clone();

                state.apply_agents(snapshot);
                dirty = true;
            }
            () = watch_changed(&mut bridge.tasks_rx) => {
                let snapshot = bridge.tasks_rx.borrow_and_update().clone();

                state.apply_tasks(snapshot);
                dirty = true;
            }
            () = watch_changed(&mut bridge.context_rx) => {
                let snapshot = bridge.context_rx.borrow_and_update().clone();

                state.apply_context(snapshot);
                dirty = true;
            }
            // A side answer streams in until it settles, so it repaints at once
            // rather than waiting for the frame deadline.
            () = watch_changed(&mut bridge.btw_rx) => {
                let update = bridge.btw_rx.borrow_and_update().clone();
                if let Some(update) = update {
                    state.apply_btw(update);
                    dirty = true;
                    urgent = true;
                }
            }
            () = sleep_until(deadline) => {}
        }
    }

    // A fatal end or a termination signal still tells the driver to stop: it
    // can outlive the event stream (a panicking forwarder leaves it running),
    // and the caller waits for it before the process exits.
    if failure.is_some() || terminated.is_some() {
        let _ = bridge.command_tx.send(TuiCommand::Quit);
    }

    input.shutdown();

    copies.shutdown().await;

    match failure {
        Some(error) => Err(error),
        None => match terminated {
            Some(code) => Err(TuiError::Terminated(code)),
            None => Ok(()),
        },
    }
}

/// Open a sign-in link without blocking or surfacing an automatic failure: the
/// same URL stays on screen with the explicit Ctrl+O retry.
fn spawn_browser_open(browser: &std::sync::Arc<dyn BrowserOpener>, url: dx_core::Secret) {
    let browser = std::sync::Arc::clone(browser);
    tokio::spawn(async move {
        let _ = browser.open(url.expose()).await;
    });
}

/// Open the current link once for an explicit Ctrl+O request.
fn flush_login_browser_request(state: &mut AppState, browser: &std::sync::Arc<dyn BrowserOpener>) {
    if let Some((_generation, url)) = state.take_login_browser_request() {
        spawn_browser_open(browser, url);
    }
}

/// Release the driver's limits read when a session switch closed the usage
/// panel from inside state, where no command sender was available.
fn flush_usage_limits_close(state: &mut AppState, commands: &TuiCommandSender) {
    if let Some(panel_generation) = state.take_usage_limits_close() {
        let _ = commands.send(TuiCommand::UsageLimitsClosed { panel_generation });
    }
}

fn flush_pending_attachment_removals(state: &mut AppState, commands: &TuiCommandSender) {
    for id in state.take_pending_attachment_removals() {
        let _ = commands.send(TuiCommand::RemoveAttachment { id });
    }
}

/// The error reported when the driver task ends before the interface does.
fn driver_error(end: Result<DriverEnd, oneshot::error::RecvError>) -> TuiError {
    match end {
        Ok(DriverEnd::Panicked(reason)) => TuiError::DriverPanicked(reason),
        // A closed signal means whatever reported the driver's result is gone,
        // which leaves the interface just as unable to update.
        Ok(DriverEnd::Finished) | Err(_) => TuiError::DriverStopped,
    }
}

/// What the loop should do after one terminal event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Handled {
    /// Nothing to redraw, such as a key release.
    Ignored,
    /// Repaint, and do it now rather than at the frame deadline.
    Redraw,
    /// The terminal changed size; recompute the viewport first.
    Resize,
}

/// Apply one terminal event, shared by the burst drain and the awaiting branch.
fn handle_input_event(
    state: &mut AppState,
    event: Event,
    command_tx: &TuiCommandSender,
    layout: &TranscriptLayout,
    active_question: &mut Option<PendingQuestion>,
    copies: &mut CopyCoordinator,
) -> Handled {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => {
            handle_key(state, key, command_tx, active_question);

            Handled::Redraw
        }
        Event::Paste(value) if state.overlays.question.is_some() => {
            crate::question::paste(state, &value);

            Handled::Redraw
        }
        Event::Paste(value)
            if state.login.modal.is_some() && state.overlays.plan_choice.is_none() =>
        {
            // Dispatch by sign-in stage before checking size: an oversized URL
            // paste must never fall through into the API key buffer.
            if let Some(modal) = state.login.modal.as_mut()
                && modal.litellm_stage == Some(crate::state::LitellmLoginStage::Url)
            {
                if modal.litellm_url_input.len().saturating_add(value.len()) <= 2048 {
                    modal.litellm_url_input.push_str(&value);
                    modal.litellm_error = None;
                } else {
                    modal.litellm_error =
                        Some("pasted URL is too long; enter a gateway URL".to_owned());
                }
            } else if let Some(modal) = state.login.modal.as_mut()
                && modal.litellm_stage == Some(crate::state::LitellmLoginStage::Key)
            {
                if modal.buffer.expose().len().saturating_add(value.len()) <= 8192 {
                    let value = dx_core::Secret::new(value);
                    modal.buffer.push_str(value.expose());
                } else {
                    modal.litellm_error =
                        Some("pasted API key is too long; enter the key alone".to_owned());
                }
            } else if let Some(modal) = state.login.modal.as_mut()
                && modal.buffer.expose().len().saturating_add(value.len()) <= 8192
            {
                let value = dx_core::Secret::new(value);
                modal.buffer.push_str(value.expose());
            }
            Handled::Redraw
        }
        Event::Paste(value)
            if state.overlays.question.is_none()
                && state.onboarding.is_none()
                && !state.help
                && state.login.picker.is_none()
                && state.sessions.picker.is_none()
                && state.reasoning.picker.is_none()
                && state.catalog.picker.is_none()
                && !state.activity.shown()
                && !state.board.shown()
                && !state.usage_panel_open()
                && !state.rewind_active() =>
        {
            state.paste_input(&value);
            Handled::Redraw
        }
        Event::Mouse(mouse) if state.login.modal.is_none() && state.login.picker.is_none() => {
            handle_mouse_with_commands(state, mouse, layout, command_tx, &mut |text| {
                copies.enqueue(text);
            });

            Handled::Redraw
        }
        Event::Mouse(_) => {
            state.active_transcript_mut().cancel_row_press();

            Handled::Ignored
        }
        Event::Resize(_, _) => Handled::Resize,
        _ => Handled::Ignored,
    }
}

/// Await one change on a watch channel, parking forever once it closes.
///
/// A closed watch would otherwise report `Err` immediately on every poll and
/// turn the `select!` into a busy loop.
async fn watch_changed<T>(rx: &mut tokio::sync::watch::Receiver<T>) {
    if rx.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Sleep until the frame deadline, or forever when there is nothing pending.
async fn sleep_until(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => {
            tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await;
        }
        None => std::future::pending::<()>().await,
    }
}

/// Whether a member is working, so its row's clock has to keep moving.
fn has_working_member(state: &AppState) -> bool {
    state
        .agents
        .views
        .iter()
        .any(|view| view.status.is_working())
}

/// Whether the live clock owes a frame.
///
/// One second is the coarsest beat a reader sees move, and it keeps an idle
/// interface at one frame a second instead of one per delta.
fn live_clock_due(state: &AppState, last_draw: Instant) -> bool {
    has_working_member(state) && last_draw.elapsed() >= LIVE_CLOCK_TICK
}

/// When the loop must wake next, given what the last frame left behind.
fn frame_deadline(state: &AppState, dirty: bool, last_draw: Instant) -> Option<Instant> {
    if dirty {
        return Some(last_draw + FRAME_INTERVAL);
    }

    let clock = has_working_member(state).then(|| last_draw + LIVE_CLOCK_TICK);

    match next_tick(state.spinner_anchor()) {
        Some(tick) => Some(clock.map_or(tick, |clock| tick.min(clock))),
        None => clock,
    }
}

/// The next moment the busy line changes: a spinner frame or a whole second.
fn next_tick(started: Option<Instant>) -> Option<Instant> {
    let started = started?;
    let elapsed = started.elapsed();
    let frame = crate::spinner::FRAME_INTERVAL.as_millis().max(1);
    let frames = elapsed.as_millis() / frame + 1;
    let frame_at = started + Duration::from_millis((frames * frame) as u64);
    let second_at = started + Duration::from_secs(elapsed.as_secs() + 1);

    Some(frame_at.min(second_at))
}

/// The chosen option index from [`ask`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskOutcome {
    /// The option at this index was chosen.
    Chosen(usize),
    /// The user dismissed the prompt.
    Cancelled,
    /// The terminal could not be used, so no answer was inferred.
    Unavailable,
}

/// Ask one question before the session starts and return the chosen option.
///
/// Startup decisions (trusting a project) must be made before settings are
/// resolved, which is before the main loop exists. Rather than duplicate the
/// question grammar, this drives the same [`QuestionProgress`] state in a
/// standalone panel and returns the row the user picked. `Esc` cancels; the
/// caller supplies the hint describing what it does on cancellation.
pub async fn ask(request: dx_core::question::QuestionRequest, cancel_hint: &str) -> AskOutcome {
    let count = request
        .questions
        .first()
        .map(|question| question.options.len())
        .unwrap_or(0);

    if count == 0 {
        return AskOutcome::Unavailable;
    }

    let mut terminal = match TerminalGuard::enter(false) {
        Ok(terminal) => terminal,
        Err(_) => return AskOutcome::Unavailable,
    };
    let mut state = AppState::new(Header {
        model: String::new(),
        mode: dx_core::policy::Mode::Coding,
        session_id: String::new(),
        project_root: std::path::PathBuf::new(),
        launch_dir: std::path::PathBuf::new(),
        version: String::new(),
        branch: None,
    });
    let mut progress = QuestionProgress::begin(request);
    // The question is answered locally: no `PendingQuestion` channel is
    // involved, because nothing is waiting on a router for this decision.
    let mut pending: Option<PendingQuestion> = None;
    let mut input = match EventReader::spawn() {
        Ok(input) => input,
        Err(_) => {
            drop(terminal);

            return AskOutcome::Unavailable;
        }
    };

    let outcome = startup_answer_loop(
        &mut input,
        &mut state,
        &mut progress,
        &mut pending,
        |state, progress| {
            terminal
                .terminal()
                .draw(|frame| {
                    crate::ui::render_startup_question(frame, progress, &state.theme, cancel_hint)
                })
                .is_ok()
        },
    )
    .await;

    drop(terminal);

    outcome
}

/// Drive one startup question until it is answered or the input disappears.
///
/// Split from [`ask`] so a closed input channel is testable without a terminal:
/// it returns [`AskOutcome::Unavailable`] instead of polling an empty closed
/// channel forever.
async fn startup_answer_loop(
    input: &mut EventReader,
    state: &mut AppState,
    progress: &mut QuestionProgress,
    pending: &mut Option<PendingQuestion>,
    mut draw: impl FnMut(&AppState, &QuestionProgress) -> bool,
) -> AskOutcome {
    loop {
        if !draw(state, progress) {
            return AskOutcome::Unavailable;
        }

        let Some(event) = input.recv().await else {
            return AskOutcome::Unavailable;
        };

        if let Event::Key(key) = event
            && key.kind == KeyEventKind::Press
            && crate::question::handle_progress_key(state, progress, key, pending)
        {
            return progress
                .answers
                .first()
                .and_then(|answer| answer.selected.first().copied())
                .map_or(AskOutcome::Cancelled, AskOutcome::Chosen);
        }
    }
}

#[cfg(test)]
mod test_support {
    //! Helpers shared by the unit tests under `run::`.

    use std::path::PathBuf;

    use dx_core::policy::Mode;
    use dx_core::question::{Question, QuestionOption, QuestionRequest};
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use crate::bridge::{SessionSnapshot, SessionSummary, SkillView, SkillsSnapshot};
    use crate::state::{AppState, Header};

    use super::keys::handle_key;

    pub(crate) fn state() -> AppState {
        AppState::new(Header {
            model: "vendor/model".to_owned(),
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: PathBuf::from("/work/project"),
            launch_dir: PathBuf::from("/work/project"),
            version: "0.1.0".to_owned(),
            branch: None,
        })
    }

    pub(crate) fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Draw one frame through the production renderer, so what a frame publishes
    /// (the drawer's rect, the panes' heights) is what the keys then read.
    pub(crate) fn draw(state: &mut AppState, width: u16, height: u16) {
        let mut layout = crate::ui::TranscriptLayout::default();
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");

        terminal
            .draw(|frame| crate::ui::render(frame, state, &mut layout))
            .expect("draw succeeds");
    }

    /// A catalog row with no provider, as a single-provider build produces.
    pub(crate) fn row(id: &str) -> crate::bridge::ModelRow {
        crate::bridge::ModelRow::new(id, None)
    }

    pub(crate) fn session(id: &str, title: &str, last_message_at: u64) -> SessionSummary {
        SessionSummary {
            id: id.to_owned(),
            title: title.to_owned(),
            last_message_at,
            project: "project".to_owned(),
            resumable: true,
        }
    }

    pub(crate) fn load_sessions(state: &mut AppState, sessions: Vec<SessionSummary>) {
        state.apply_sessions(SessionSnapshot::Loaded { sessions });
    }

    /// Put a live swarm on screen, which is what locks the session's mode.
    pub(crate) fn live_swarm(state: &mut AppState) {
        state.swarm = Some(crate::state::SwarmView {
            name: "audit".to_owned(),
            phase: dx_core::swarm::SwarmPhase::Live,
            budget_usd: "5.00".to_owned(),
            spent_usd: "0".to_owned(),
            posts: Vec::new(),
            integration_branch: None,
        });
    }

    pub(crate) fn skill(name: &str, description: &str, commit: Option<&str>) -> SkillView {
        SkillView {
            name: name.to_owned(),
            description: description.to_owned(),
            source: "user".to_owned(),
            commit: commit.map(str::to_owned),
            accepts_value: false,
        }
    }

    pub(crate) fn value_skill(name: &str, description: &str, commit: Option<&str>) -> SkillView {
        SkillView {
            accepts_value: true,
            ..skill(name, description, commit)
        }
    }

    pub(crate) fn load_skills(state: &mut AppState, skills: Vec<SkillView>) {
        state.apply_skills(SkillsSnapshot {
            loaded: true,
            epoch: state.session_epoch(),
            target: None,
            generation: 1,
            skills,
        });
    }

    pub(crate) fn type_text(
        state: &mut AppState,
        commands: &crate::bridge::TuiCommandSender,
        text: &str,
    ) {
        for character in text.chars() {
            press(state, commands, KeyCode::Char(character));
        }
    }

    pub(crate) fn press(
        state: &mut AppState,
        commands: &crate::bridge::TuiCommandSender,
        code: KeyCode,
    ) {
        press_with(state, commands, code, KeyModifiers::NONE);
    }

    pub(crate) fn press_with(
        state: &mut AppState,
        commands: &crate::bridge::TuiCommandSender,
        code: KeyCode,
        modifiers: KeyModifiers,
    ) {
        let mut question = None;

        handle_key(
            state,
            KeyEvent::new(code, modifiers),
            commands,
            &mut question,
        );
    }

    pub(crate) fn question_request() -> QuestionRequest {
        QuestionRequest {
            questions: vec![Question {
                header: "Scope".to_owned(),
                question: "Which file?".to_owned(),
                options: vec![
                    QuestionOption {
                        label: "a.rs".to_owned(),
                        description: "first".to_owned(),
                        preview: None,
                    },
                    QuestionOption {
                        label: "b.rs".to_owned(),
                        description: "second".to_owned(),
                        preview: None,
                    },
                ],
                multi_select: false,
            }],
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    use dx_core::policy::Mode;
    use dx_core::provider::ReasoningEffort;
    use ratatui::crossterm::event::Event;
    use tokio::sync::{mpsc, oneshot};

    use super::{
        AppState, DriverEnd, FRAME_INTERVAL, Header, LIVE_CLOCK_TICK, Screen, Services,
        TranscriptLayout, TuiConfig, TuiError, frame_deadline, live_clock_due, run_interface,
    };
    use crate::clipboard::TextCopyOutcome;
    use crate::notify::RecordingNotifier;
    use crate::state::UsageTotals;

    struct NeverOpensBrowser;

    #[async_trait::async_trait]
    impl crate::session::BrowserOpener for NeverOpensBrowser {
        async fn open(&self, _url: &str) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// A screen that records frames instead of drawing them, so the loop can be
    /// driven without a terminal.
    #[derive(Default)]
    struct RecordingScreen {
        draws: usize,
    }

    impl Screen for RecordingScreen {
        fn draw(
            &mut self,
            _state: &mut AppState,
            _layout: &mut TranscriptLayout,
        ) -> std::io::Result<()> {
            self.draws += 1;

            Ok(())
        }
    }

    fn member(status: dx_core::subagent::ChildStatus) -> crate::bridge::AgentView {
        crate::bridge::AgentView {
            id: "a2".to_owned(),
            name: Some("planner".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status,
            elapsed_ms: 780_000,
            steps: 2,
            swarm: Some("audit".to_owned()),
            worktree: None,
            branch: None,
            report: None,
        }
    }

    #[test]
    fn composer_paste_respects_keyboard_ownership() {
        for (panel, accepts) in [
            ("board", false),
            ("rewind", false),
            ("usage", false),
            ("activity", false),
            ("clipped activity", true),
            ("none", true),
        ] {
            let mut state = super::test_support::state();
            let (commands, _received) = crate::bridge::command_channel();
            match panel {
                "board" => crate::board::open_board(&mut state),
                "rewind" => state.rewind.active = true,
                "usage" => state.open_usage_panel(&commands),
                "activity" => state.activity.open = true,
                "clipped activity" => {
                    state.activity.open = true;
                    state.activity.area = Some(Default::default());
                }
                _ => {}
            }
            let mut copies =
                crate::clipboard::CopyCoordinator::new(std::sync::Arc::new(NeverCopiesClipboard));
            let handled = super::handle_input_event(
                &mut state,
                Event::Paste("a draft".to_owned()),
                &commands,
                &TranscriptLayout::default(),
                &mut None,
                &mut copies,
            );
            assert_eq!(
                state.input(),
                if accepts { "a draft" } else { "" },
                "{panel}"
            );
            assert_eq!(
                handled,
                if accepts {
                    super::Handled::Redraw
                } else {
                    super::Handled::Ignored
                },
                "{panel}"
            );
        }
    }

    #[test]
    fn a_paste_in_the_litellm_url_prompt_edits_the_url_not_the_key() {
        let mut state = super::test_support::state();
        let (commands, _received) = crate::bridge::command_channel();
        let layout = TranscriptLayout::default();
        let mut copies =
            crate::clipboard::CopyCoordinator::new(std::sync::Arc::new(NeverCopiesClipboard));
        let mut question = None;

        state.login.modal = Some(crate::state::LoginModal {
            api_key_provider: Some("litellm"),
            litellm_stage: Some(crate::state::LitellmLoginStage::Url),
            ..Default::default()
        });
        super::handle_input_event(
            &mut state,
            Event::Paste("http://gateway.example:4000".to_owned()),
            &commands,
            &layout,
            &mut question,
            &mut copies,
        );
        let modal = state
            .login
            .modal
            .as_ref()
            .expect("the URL prompt stayed open");
        assert_eq!(modal.litellm_url_input, "http://gateway.example:4000");
        assert!(modal.buffer.expose().is_empty());

        state.login.modal.as_mut().unwrap().litellm_stage =
            Some(crate::state::LitellmLoginStage::Key);
        super::handle_input_event(
            &mut state,
            Event::Paste("sk-litellm-key".to_owned()),
            &commands,
            &layout,
            &mut question,
            &mut copies,
        );
        let modal = state
            .login
            .modal
            .as_ref()
            .expect("the key prompt stayed open");
        assert_eq!(modal.buffer.expose(), "sk-litellm-key");
        assert_eq!(modal.litellm_url_input, "http://gateway.example:4000");
    }

    #[test]
    fn an_oversized_url_paste_is_rejected_and_never_reaches_the_key_buffer() {
        let mut state = super::test_support::state();
        let (commands, _received) = crate::bridge::command_channel();
        let layout = TranscriptLayout::default();
        let mut copies =
            crate::clipboard::CopyCoordinator::new(std::sync::Arc::new(NeverCopiesClipboard));
        let mut question = None;

        state.login.modal = Some(crate::state::LoginModal {
            api_key_provider: Some("litellm"),
            litellm_stage: Some(crate::state::LitellmLoginStage::Url),
            litellm_url_input: "http://keep".to_owned(),
            ..Default::default()
        });
        // Larger than the URL cap but still within the key cap: a stage-blind
        // handler would have put this into the hidden API key field.
        let oversized = format!("http://{}", "a".repeat(4096));
        super::handle_input_event(
            &mut state,
            Event::Paste(oversized),
            &commands,
            &layout,
            &mut question,
            &mut copies,
        );

        let modal = state
            .login
            .modal
            .as_ref()
            .expect("the URL prompt stayed open");
        assert_eq!(modal.litellm_url_input, "http://keep");
        assert!(
            modal.buffer.expose().is_empty(),
            "the key buffer took the paste"
        );
        assert!(
            modal
                .litellm_error
                .as_deref()
                .is_some_and(|error| error.contains("too long")),
            "the oversized URL was not visibly rejected: {:?}",
            modal.litellm_error
        );
    }

    #[test]
    fn an_oversized_key_paste_is_rejected_visibly_and_leaves_the_buffer_untouched() {
        let mut state = super::test_support::state();
        let (commands, _received) = crate::bridge::command_channel();
        let layout = TranscriptLayout::default();
        let mut copies =
            crate::clipboard::CopyCoordinator::new(std::sync::Arc::new(NeverCopiesClipboard));
        let mut question = None;

        state.login.modal = Some(crate::state::LoginModal {
            api_key_provider: Some("litellm"),
            litellm_stage: Some(crate::state::LitellmLoginStage::Key),
            buffer: dx_core::Secret::new("sk-keep"),
            ..Default::default()
        });
        let oversized = "k".repeat(9000);
        super::handle_input_event(
            &mut state,
            Event::Paste(oversized),
            &commands,
            &layout,
            &mut question,
            &mut copies,
        );

        let modal = state
            .login
            .modal
            .as_ref()
            .expect("the key prompt stayed open");
        assert_eq!(modal.buffer.expose(), "sk-keep");
        assert!(
            modal
                .litellm_error
                .as_deref()
                .is_some_and(|error| error.contains("too long")),
            "the oversized key was not visibly rejected: {:?}",
            modal.litellm_error
        );
    }

    #[test]
    fn a_working_member_keeps_the_loop_waking_for_its_clock() {
        use dx_core::event::AgentEvent;
        use dx_core::subagent::ChildStatus;

        let mut state = super::test_support::state();
        let last_draw = Instant::now() - Duration::from_secs(2);

        // Nothing to draw and an idle root: the loop parks.
        assert_eq!(frame_deadline(&state, false, last_draw), None);

        // A member at work is the only thing changing, so its row needs a beat.
        state.agents.views = vec![member(ChildStatus::Working)];

        assert_eq!(
            frame_deadline(&state, false, last_draw),
            Some(last_draw + LIVE_CLOCK_TICK),
            "the loop parked while a member worked, so its clock froze"
        );
        assert!(live_clock_due(&state, last_draw));
        assert!(!live_clock_due(&state, Instant::now()));

        // A sleeping member's clock is stopped, so nothing needs a beat.
        state.agents.views = vec![member(ChildStatus::Sleeping)];

        assert_eq!(frame_deadline(&state, false, last_draw), None);

        // A busy turn keeps its own tick, and the clock never delays it.
        state.apply_event(AgentEvent::TurnStarted { turn: 1 });

        let busy = frame_deadline(&state, false, Instant::now()).expect("the busy line's tick");

        assert!(busy <= Instant::now() + Duration::from_secs(1), "{busy:?}");
    }

    #[test]
    fn a_dirty_frame_outranks_the_clock() {
        let mut state = super::test_support::state();
        let last_draw = Instant::now() - Duration::from_secs(2);

        state.agents.views = vec![member(dx_core::subagent::ChildStatus::Working)];

        assert_eq!(
            frame_deadline(&state, true, last_draw),
            Some(last_draw + FRAME_INTERVAL)
        );
    }

    struct NeverCopiesClipboard;

    #[async_trait::async_trait]
    impl crate::clipboard::TextClipboard for NeverCopiesClipboard {
        async fn copy(&self, _text: &str) -> Result<TextCopyOutcome, String> {
            Err("the interface test never copies".to_owned())
        }
    }

    fn interface_config() -> TuiConfig {
        TuiConfig {
            start_onboarding: false,
            header: Header {
                model: "vendor/model".to_owned(),
                mode: Mode::Coding,
                session_id: "session-1".to_owned(),
                project_root: PathBuf::from("/work/project"),
                launch_dir: PathBuf::from("/work/project"),
                version: "0.1.0".to_owned(),
                branch: None,
            },
            usage: UsageTotals::default(),
            show_reasoning: false,
            reasoning_effort: ReasoningEffort::default(),
            models: Vec::new(),
            mouse: false,
            notifications: false,
            notify_command: Vec::new(),
        }
    }

    /// One run of the interface loop, with everything the test controls.
    async fn run_interface_to(
        bridge: crate::bridge::TuiBridge,
        input: mpsc::UnboundedReceiver<Event>,
        driver: oneshot::Receiver<DriverEnd>,
        screen: &mut RecordingScreen,
    ) -> Result<(), TuiError> {
        run_interface(
            interface_config(),
            bridge,
            Services {
                clipboard: std::sync::Arc::new(NeverCopiesClipboard),
                notifier: std::sync::Arc::new(RecordingNotifier::default()),
                browser: std::sync::Arc::new(NeverOpensBrowser),
            },
            driver,
            TranscriptLayout::default(),
            crate::input::EventReader::from_channel(input),
            screen,
        )
        .await
    }

    /// Run the loop and fail the test instead of hanging when it never ends.
    async fn run_interface_until_it_ends(
        bridge: crate::bridge::TuiBridge,
        input: mpsc::UnboundedReceiver<Event>,
        driver: oneshot::Receiver<DriverEnd>,
        screen: &mut RecordingScreen,
    ) -> Result<(), TuiError> {
        tokio::time::timeout(
            Duration::from_secs(5),
            run_interface_to(bridge, input, driver, screen),
        )
        .await
        .expect("the interface loop never ended")
    }

    #[tokio::test]
    async fn a_closed_input_stream_ends_the_interface_with_an_error() {
        let (bridge, _endpoints) = crate::bridge::bridge();
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let (_driver_tx, driver_rx) = oneshot::channel();
        let mut screen = RecordingScreen::default();

        drop(input_tx);

        let outcome = run_interface_until_it_ends(bridge, input_rx, driver_rx, &mut screen).await;

        assert!(
            matches!(outcome, Err(TuiError::InputClosed)),
            "a closed terminal input must stop the interface, not disable it: {outcome:?}"
        );
        assert!(
            screen.draws <= 1,
            "the interface drew {} frames after input closed",
            screen.draws
        );
    }

    #[tokio::test]
    async fn startup_waits_for_a_key_without_redrawing() {
        let mut state = super::test_support::state();
        let mut progress = super::QuestionProgress::begin(super::test_support::question_request());
        let mut pending = None;
        let (tx, rx) = mpsc::unbounded_channel();
        let mut input = crate::input::EventReader::from_channel(rx);
        let draws = std::cell::Cell::new(0);
        let mut answer = std::pin::pin!(super::startup_answer_loop(
            &mut input,
            &mut state,
            &mut progress,
            &mut pending,
            |_, _| {
                draws.set(draws.get() + 1);

                true
            },
        ));

        assert!(futures_util::poll!(&mut answer).is_pending());
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(futures_util::poll!(&mut answer).is_pending());
        assert_eq!(draws.get(), 1, "the idle prompt kept redrawing");

        tx.send(Event::Key(super::test_support::key(
            ratatui::crossterm::event::KeyCode::Enter,
        )))
        .unwrap();

        assert_eq!(answer.await, super::AskOutcome::Chosen(0));
        assert_eq!(draws.get(), 1);
    }

    #[tokio::test]
    async fn a_closed_startup_input_returns_unavailable_instead_of_spinning() {
        let mut state = super::test_support::state();
        let mut progress = super::QuestionProgress::begin(super::test_support::question_request());
        let mut pending = None;
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let mut input = crate::input::EventReader::from_channel(input_rx);
        let mut draws = 0;

        drop(input_tx);

        let outcome = tokio::time::timeout(
            Duration::from_secs(1),
            super::startup_answer_loop(
                &mut input,
                &mut state,
                &mut progress,
                &mut pending,
                |_, _| {
                    draws += 1;

                    true
                },
            ),
        )
        .await
        .expect("closed startup input never finished");

        assert_eq!(outcome, super::AskOutcome::Unavailable);
        assert_eq!(draws, 1, "the loop should stop as soon as input is closed");
    }

    #[tokio::test]
    async fn a_closed_event_stream_ends_the_interface_with_an_error() {
        let (bridge, endpoints) = crate::bridge::bridge();

        // The driver's forwarder is the only sender on this bus: with it gone
        // the dashboard can never update again.
        drop(endpoints);

        let (_input_tx, input_rx) = mpsc::unbounded_channel();
        let (_driver_tx, driver_rx) = oneshot::channel();
        let mut screen = RecordingScreen::default();

        let outcome = run_interface_until_it_ends(bridge, input_rx, driver_rx, &mut screen).await;

        assert!(
            matches!(outcome, Err(TuiError::EventStreamClosed)),
            "{outcome:?}"
        );
        assert_eq!(
            screen.draws, 1,
            "the interface ended before its first frame"
        );
    }

    #[tokio::test]
    async fn a_stopped_driver_ends_the_interface_with_its_reason() {
        let (bridge, _endpoints) = crate::bridge::bridge();
        let (_input_tx, input_rx) = mpsc::unbounded_channel();
        let (driver_tx, driver_rx) = oneshot::channel();
        let mut screen = RecordingScreen::default();

        driver_tx
            .send(DriverEnd::Panicked("a child agent panicked".to_owned()))
            .expect("the interface is listening");

        let outcome = run_interface_until_it_ends(bridge, input_rx, driver_rx, &mut screen).await;

        // Reported before the closed event stream it leaves behind, so the
        // panic itself is what the user sees.
        let reason = match outcome {
            Err(TuiError::DriverPanicked(reason)) => reason,
            other => panic!("the interface ended with {other:?}"),
        };

        assert_eq!(reason, "a child agent panicked");
    }

    #[tokio::test]
    async fn a_closed_side_answer_stream_keeps_the_interface_running() {
        let (bridge, endpoints) = crate::bridge::bridge();

        // Only the side-answer sender goes away; the driver is still there.
        drop(endpoints.btw_tx);

        let (_input_tx, input_rx) = mpsc::unbounded_channel();
        let (_driver_tx, driver_rx) = oneshot::channel();
        let mut screen = RecordingScreen::default();

        // Side answers are an extra: losing them must not end the dashboard.
        let ended = tokio::time::timeout(
            Duration::from_millis(50),
            run_interface_to(bridge, input_rx, driver_rx, &mut screen),
        )
        .await;

        assert!(
            ended.is_err(),
            "a closed side-answer stream ended the interface"
        );
    }

    async fn next_ui_command(
        received: &mut mpsc::Receiver<crate::bridge::TuiCommand>,
    ) -> crate::bridge::TuiCommand {
        tokio::time::timeout(Duration::from_secs(2), received.recv())
            .await
            .expect("the interface sent a command")
            .expect("the command channel stays open")
    }

    #[tokio::test]
    async fn a_session_switch_closes_the_usage_panel_and_releases_limits() {
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        use crate::bridge::{TuiCommand, UiControl, UiEvent};

        let (bridge, mut endpoints) = crate::bridge::bridge();
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let (driver_tx, driver_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut screen = RecordingScreen::default();

            run_interface_to(bridge, input_rx, driver_rx, &mut screen).await
        });

        for character in "/usage".chars() {
            input_tx
                .send(Event::Key(KeyEvent::new(
                    KeyCode::Char(character),
                    KeyModifiers::NONE,
                )))
                .unwrap();
        }
        input_tx
            .send(Event::Key(KeyEvent::new(
                KeyCode::Enter,
                KeyModifiers::NONE,
            )))
            .unwrap();

        let limits = next_ui_command(&mut endpoints.command_rx).await;
        let TuiCommand::UsageLimits { panel_generation } = limits else {
            panic!("unexpected command {limits:?}");
        };
        let snapshot = next_ui_command(&mut endpoints.command_rx).await;
        let TuiCommand::UsageSnapshot {
            panel_generation: snapshot_generation,
            ..
        } = snapshot
        else {
            panic!("unexpected command {snapshot:?}");
        };
        assert_eq!(snapshot_generation, panel_generation);

        endpoints
            .event_tx
            .send(UiEvent::Control(UiControl::SessionChanged {
                session_id: "session-2".to_owned(),
            }))
            .await
            .unwrap();

        let closed = next_ui_command(&mut endpoints.command_rx).await;
        assert_eq!(
            closed,
            TuiCommand::UsageLimitsClosed { panel_generation },
            "a session switch must release the panel's limits read"
        );

        let _ = driver_tx.send(DriverEnd::Finished);
        let _ = task.await;
    }

    fn history_entry(
        role: dx_core::event::HistoryRole,
        text: &str,
    ) -> dx_core::event::HistoryEntry {
        dx_core::event::HistoryEntry {
            compaction: None,
            nested_audit: Vec::new(),
            role,
            text: text.to_owned(),
            images: Vec::new(),
            tool: None,
            arguments: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
        }
    }

    /// Draws by reporting how many user prompts the dashboard holds, so a test
    /// can wait until an event has been applied before typing keys.
    struct PromptCountScreen {
        prompts: mpsc::UnboundedSender<usize>,
    }

    impl Screen for PromptCountScreen {
        fn draw(
            &mut self,
            state: &mut AppState,
            _layout: &mut TranscriptLayout,
        ) -> std::io::Result<()> {
            let _ = self.prompts.send(state.rewind_candidates());

            Ok(())
        }
    }

    #[tokio::test]
    async fn keyboard_rewind_sends_the_selected_prompt_ordinal() {
        use dx_core::event::HistoryRole;
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        use crate::bridge::{TuiCommand, UiControl, UiEvent};

        let (bridge, mut endpoints) = crate::bridge::bridge();
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let (driver_tx, driver_rx) = oneshot::channel();
        let (prompt_tx, mut prompt_rx) = mpsc::unbounded_channel();
        let config = interface_config();
        let services = Services {
            clipboard: std::sync::Arc::new(NeverCopiesClipboard),
            notifier: std::sync::Arc::new(RecordingNotifier::default()),
            browser: std::sync::Arc::new(NeverOpensBrowser),
        };
        let task = tokio::spawn(async move {
            let mut screen = PromptCountScreen { prompts: prompt_tx };

            run_interface(
                config,
                bridge,
                services,
                driver_rx,
                TranscriptLayout::default(),
                crate::input::EventReader::from_channel(input_rx),
                &mut screen,
            )
            .await
        });

        endpoints
            .event_tx
            .send(UiEvent::Control(UiControl::HistoryRestored {
                entries: vec![
                    history_entry(HistoryRole::User, "first"),
                    history_entry(HistoryRole::Assistant, "reply one"),
                    history_entry(HistoryRole::User, "second"),
                    history_entry(HistoryRole::Assistant, "reply two"),
                ],
            }))
            .await
            .unwrap();

        loop {
            let count = tokio::time::timeout(Duration::from_secs(2), prompt_rx.recv())
                .await
                .expect("the dashboard drew the restored history")
                .expect("the screen channel stays open");
            if count == 2 {
                break;
            }
        }

        for code in [KeyCode::Esc, KeyCode::Esc, KeyCode::Up, KeyCode::Enter] {
            input_tx
                .send(Event::Key(KeyEvent::new(code, KeyModifiers::NONE)))
                .unwrap();
        }

        assert_eq!(
            next_ui_command(&mut endpoints.command_rx).await,
            TuiCommand::Rewind { user_index: 0 }
        );

        let _ = driver_tx.send(DriverEnd::Finished);
        let _ = task.await;
    }

    #[tokio::test]
    async fn rewound_forwards_pending_draft_image_removals() {
        use crate::bridge::{TuiCommand, UiControl, UiEvent};

        let (bridge, mut endpoints) = crate::bridge::bridge();
        let (_input_tx, input_rx) = mpsc::unbounded_channel();
        let (driver_tx, driver_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let mut screen = RecordingScreen::default();

            run_interface_to(bridge, input_rx, driver_rx, &mut screen).await
        });

        endpoints
            .event_tx
            .send(UiEvent::Control(UiControl::AttachmentAdded {
                path: "/tmp/draft.png".to_owned(),
                media_type: "image/png".to_owned(),
                width: 1,
                height: 1,
                bytes: 2,
            }))
            .await
            .unwrap();
        endpoints
            .event_tx
            .send(UiEvent::Control(UiControl::Rewound {
                entries: Vec::new(),
                prompt: "redo".to_owned(),
            }))
            .await
            .unwrap();

        assert_eq!(
            next_ui_command(&mut endpoints.command_rx).await,
            TuiCommand::RemoveAttachment {
                id: "/tmp/draft.png".to_owned(),
            }
        );

        let _ = driver_tx.send(DriverEnd::Finished);
        let _ = task.await;
    }
    struct RecordingBrowser {
        opened: std::sync::Mutex<Vec<String>>,
        fail_first: std::sync::atomic::AtomicBool,
        notify: tokio::sync::Notify,
    }

    impl RecordingBrowser {
        fn new(fail_first: bool) -> Self {
            Self {
                opened: std::sync::Mutex::new(Vec::new()),
                fail_first: std::sync::atomic::AtomicBool::new(fail_first),
                notify: tokio::sync::Notify::new(),
            }
        }

        fn opened(&self) -> Vec<String> {
            self.opened.lock().unwrap().clone()
        }
    }

    #[async_trait::async_trait]
    impl crate::session::BrowserOpener for RecordingBrowser {
        async fn open(&self, url: &str) -> std::io::Result<()> {
            self.opened.lock().unwrap().push(url.to_owned());
            self.notify.notify_waiters();
            if self
                .fail_first
                .swap(false, std::sync::atomic::Ordering::SeqCst)
            {
                Err(std::io::Error::other("no browser available"))
            } else {
                Ok(())
            }
        }
    }

    #[derive(Debug, Clone)]
    struct LoginProbe {
        modal_open: bool,
        modal_url: Option<String>,
        modal_buffer_len: usize,
        picker_open: bool,
        info: Vec<String>,
        input: String,
    }

    struct LoginProbingScreen {
        tx: mpsc::UnboundedSender<LoginProbe>,
    }

    impl Screen for LoginProbingScreen {
        fn draw(
            &mut self,
            state: &mut AppState,
            _layout: &mut TranscriptLayout,
        ) -> std::io::Result<()> {
            let info = state
                .transcript
                .entries
                .iter()
                .filter_map(|entry| match entry {
                    crate::state::Entry::Info(text)
                    | crate::state::Entry::Warning(text)
                    | crate::state::Entry::Error(text) => Some(text.clone()),
                    _ => None,
                })
                .collect();
            let _ = self.tx.send(LoginProbe {
                modal_open: state.login.modal.is_some(),
                modal_url: state
                    .login
                    .modal
                    .as_ref()
                    .and_then(|modal| modal.authorization_url.as_ref())
                    .map(|url| url.expose().to_owned()),
                modal_buffer_len: state
                    .login
                    .modal
                    .as_ref()
                    .map_or(0, |modal| modal.buffer.expose().len()),
                picker_open: state.login.picker.is_some(),
                info,
                input: state.input(),
            });

            Ok(())
        }
    }

    struct RunningInterface {
        input_tx: mpsc::UnboundedSender<Event>,
        probes: mpsc::UnboundedReceiver<LoginProbe>,
        endpoints: crate::bridge::TuiEndpoints,
        driver_tx: oneshot::Sender<DriverEnd>,
        task: tokio::task::JoinHandle<Result<(), TuiError>>,
    }

    fn spawn_probing_interface(
        browser: std::sync::Arc<dyn crate::session::BrowserOpener>,
    ) -> RunningInterface {
        let (bridge, endpoints) = crate::bridge::bridge();
        let (input_tx, input_rx) = mpsc::unbounded_channel();
        let (driver_tx, driver_rx) = oneshot::channel();
        let (probe_tx, probes) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let mut screen = LoginProbingScreen { tx: probe_tx };
            run_interface(
                interface_config(),
                bridge,
                Services {
                    clipboard: std::sync::Arc::new(NeverCopiesClipboard),
                    notifier: std::sync::Arc::new(RecordingNotifier::default()),
                    browser,
                },
                driver_rx,
                TranscriptLayout::default(),
                crate::input::EventReader::from_channel(input_rx),
                &mut screen,
            )
            .await
        });

        RunningInterface {
            input_tx,
            probes,
            endpoints,
            driver_tx,
            task,
        }
    }

    fn send_key(
        tx: &mpsc::UnboundedSender<Event>,
        code: ratatui::crossterm::event::KeyCode,
        mods: ratatui::crossterm::event::KeyModifiers,
    ) {
        tx.send(Event::Key(ratatui::crossterm::event::KeyEvent::new(
            code, mods,
        )))
        .unwrap();
    }

    fn send_text(tx: &mpsc::UnboundedSender<Event>, text: &str) {
        for ch in text.chars() {
            send_key(
                tx,
                ratatui::crossterm::event::KeyCode::Char(ch),
                ratatui::crossterm::event::KeyModifiers::NONE,
            );
        }
    }

    async fn wait_login_probe(
        probes: &mut mpsc::UnboundedReceiver<LoginProbe>,
        mut matches: impl FnMut(&LoginProbe) -> bool,
    ) -> LoginProbe {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let probe = probes.recv().await.expect("probe channel stays open");
                if matches(&probe) {
                    return probe;
                }
            }
        })
        .await
        .expect("expected interface state")
    }

    async fn wait_browser_opens(browser: &RecordingBrowser, count: usize) {
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if browser.opened().len() >= count {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("browser opener called");
    }

    async fn start_chatgpt_login(run: &mut RunningInterface) -> u64 {
        use crate::bridge::TuiCommand;

        send_text(&run.input_tx, "/login chatgpt");
        send_key(
            &run.input_tx,
            ratatui::crossterm::event::KeyCode::Enter,
            ratatui::crossterm::event::KeyModifiers::NONE,
        );
        match next_ui_command(&mut run.endpoints.command_rx).await {
            TuiCommand::ChatGptLogin { generation } => generation,
            other => panic!("expected ChatGptLogin, got {other:?}"),
        }
    }

    fn login_update(
        generation: u64,
        update: crate::bridge::ChatGptLoginUpdate,
    ) -> crate::bridge::ChatGptLoginSnapshot {
        crate::bridge::ChatGptLoginSnapshot {
            attempt: crate::bridge::ChatGptLoginAttempt {
                epoch: 1,
                generation,
            },
            update,
        }
    }

    #[tokio::test]
    async fn stale_login_update_opens_only_current_attempt_once() {
        use crate::bridge::{ChatGptLoginUpdate, TuiCommand, UiEvent};
        use dx_core::event::AgentEvent;
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};

        let browser = std::sync::Arc::new(RecordingBrowser::new(false));
        let trait_browser: std::sync::Arc<dyn crate::session::BrowserOpener> = browser.clone();
        let mut run = spawn_probing_interface(trait_browser);

        let generation_a = start_chatgpt_login(&mut run).await;
        send_key(&run.input_tx, KeyCode::Esc, KeyModifiers::NONE);
        assert!(matches!(
            next_ui_command(&mut run.endpoints.command_rx).await,
            TuiCommand::ChatGptCancel { generation } if generation == generation_a
        ));
        let generation_b = start_chatgpt_login(&mut run).await;
        assert!(generation_b > generation_a);

        let url_a = "https://auth.example/attempt-a".to_owned();
        let url_b = "https://auth.example/attempt-b".to_owned();
        // Coalesced updates: A's link, A's cancellation and B's link sent
        // before the watch consumer runs must leave only B opening.
        run.endpoints
            .chatgpt_login_tx
            .send(Some(login_update(
                generation_a,
                ChatGptLoginUpdate::Link(dx_core::Secret::new(url_a.clone())),
            )))
            .unwrap();
        run.endpoints
            .chatgpt_login_tx
            .send(Some(login_update(
                generation_a,
                ChatGptLoginUpdate::Cancelled,
            )))
            .unwrap();
        run.endpoints
            .chatgpt_login_tx
            .send(Some(login_update(
                generation_b,
                ChatGptLoginUpdate::Link(dx_core::Secret::new(url_b.clone())),
            )))
            .unwrap();
        wait_browser_opens(&browser, 1).await;
        let _probe = wait_login_probe(&mut run.probes, |probe| {
            probe.modal_open && probe.modal_url.as_deref() == Some(url_b.as_str())
        })
        .await;
        assert_eq!(browser.opened(), vec![url_b.clone()]);

        // Duplicate B updates, stale A link/result and redraws must neither
        // reopen B nor close it. Yielding after each send lets the single
        // current-thread event loop apply each watch snapshot before the next.
        let stale_updates = [
            login_update(
                generation_b,
                ChatGptLoginUpdate::Link(dx_core::Secret::new(url_b.clone())),
            ),
            login_update(
                generation_b,
                ChatGptLoginUpdate::Link(dx_core::Secret::new(url_b.clone())),
            ),
            login_update(
                generation_a,
                ChatGptLoginUpdate::Link(dx_core::Secret::new(url_a)),
            ),
            login_update(generation_a, ChatGptLoginUpdate::Result { saved: true }),
        ];
        for update in stale_updates {
            run.endpoints.chatgpt_login_tx.send(Some(update)).unwrap();
            tokio::task::yield_now().await;
        }
        while run.probes.try_recv().is_ok() {}
        for _ in 0..3 {
            run.input_tx.send(Event::Resize(80, 24)).unwrap();
        }
        let probe = wait_login_probe(&mut run.probes, |probe| {
            probe.modal_open && probe.modal_url.as_deref() == Some(url_b.as_str())
        })
        .await;
        assert!(probe.modal_open);
        assert_eq!(browser.opened(), vec![url_b.clone()]);

        // A real credential failure is not suppressed.
        let real_error = "ChatGPT sign-in was denied; approve ChatGPT plan use to connect";
        run.endpoints
            .event_tx
            .send(UiEvent::Agent(AgentEvent::Warning {
                message: real_error.to_owned(),
            }))
            .await
            .unwrap();
        wait_login_probe(&mut run.probes, |probe| {
            probe
                .info
                .iter()
                .any(|message| message.contains(real_error))
        })
        .await;

        let _ = run.driver_tx.send(DriverEnd::Finished);
        let _ = run.task.await;
    }

    #[tokio::test]
    async fn stale_login_opener_failure_keeps_url_and_ctrl_o_retry() {
        use crate::bridge::ChatGptLoginUpdate;
        use ratatui::crossterm::event::{KeyCode, KeyModifiers};

        let browser = std::sync::Arc::new(RecordingBrowser::new(true));
        let trait_browser: std::sync::Arc<dyn crate::session::BrowserOpener> = browser.clone();
        let mut run = spawn_probing_interface(trait_browser);
        let generation = start_chatgpt_login(&mut run).await;
        let url = "https://auth.example/retry".to_owned();
        run.endpoints
            .chatgpt_login_tx
            .send(Some(login_update(
                generation,
                ChatGptLoginUpdate::Link(dx_core::Secret::new(url.clone())),
            )))
            .unwrap();
        wait_browser_opens(&browser, 1).await;
        let probe = wait_login_probe(&mut run.probes, |probe| {
            probe.modal_open && probe.modal_url.as_deref() == Some(url.as_str())
        })
        .await;
        assert!(
            probe.info.iter().all(|message| {
                !message.to_ascii_lowercase().contains("browser")
                    && !message.to_ascii_lowercase().contains("window")
            }),
            "auto-open failure must be silent: {:?}",
            probe.info
        );

        // Ctrl+O retries manually with the same URL, exactly once per press.
        send_key(&run.input_tx, KeyCode::Char('o'), KeyModifiers::CONTROL);
        wait_browser_opens(&browser, 2).await;
        while run.probes.try_recv().is_ok() {}
        tokio::task::yield_now().await;
        run.input_tx.send(Event::Resize(80, 24)).unwrap();
        let probe = wait_login_probe(&mut run.probes, |probe| {
            probe.modal_open && probe.modal_url.as_deref() == Some(url.as_str())
        })
        .await;
        assert_eq!(browser.opened(), vec![url.clone(), url.clone()]);
        assert!(
            probe
                .info
                .iter()
                .all(|message| { !message.to_ascii_lowercase().contains("could not launch") }),
            "the retry produced a warning: {:?}",
            probe.info
        );

        let _ = run.driver_tx.send(DriverEnd::Finished);
        let _ = run.task.await;
    }

    #[tokio::test]
    async fn stale_login_session_reset_clears_form_and_picker() {
        use crate::bridge::{ChatGptLoginUpdate, UiControl, UiEvent};

        let browser = std::sync::Arc::new(RecordingBrowser::new(false));
        let trait_browser: std::sync::Arc<dyn crate::session::BrowserOpener> = browser.clone();
        let mut run = spawn_probing_interface(trait_browser);
        let generation = start_chatgpt_login(&mut run).await;
        let url = "https://auth.example/reset".to_owned();
        run.endpoints
            .chatgpt_login_tx
            .send(Some(login_update(
                generation,
                ChatGptLoginUpdate::Link(dx_core::Secret::new(url.clone())),
            )))
            .unwrap();
        wait_login_probe(&mut run.probes, |probe| {
            probe.modal_open && probe.modal_url.as_deref() == Some(url.as_str())
        })
        .await;
        let callback = "private-callback";
        send_text(&run.input_tx, callback);
        wait_login_probe(&mut run.probes, |probe| {
            probe.modal_buffer_len == callback.len()
        })
        .await;

        run.endpoints
            .event_tx
            .send(UiEvent::Control(UiControl::SessionChanged {
                session_id: "session-2".to_owned(),
            }))
            .await
            .unwrap();
        let probe = wait_login_probe(&mut run.probes, |probe| {
            !probe.modal_open && !probe.picker_open && probe.modal_buffer_len == 0
        })
        .await;
        assert!(
            probe
                .info
                .iter()
                .all(|message| !message.contains("private-callback")),
            "{:?}",
            probe.info
        );
        assert!(probe.input.is_empty(), "input={:?}", probe.input);

        let _ = run.driver_tx.send(DriverEnd::Finished);
        let _ = run.task.await;
    }
}
