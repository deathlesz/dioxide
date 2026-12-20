//! Managed background processes: what the panels show and what the model is
//! told about them.
//!
//! The process registry belongs to the session; this module owns the driver's
//! side of it: the snapshots stamped for the frontend, the exit notices waiting
//! for delivery, and the progress forwarder.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use dx_core::event::AgentEvent;
use dx_core::notice::ProcessNotice;
use dx_tools::process::ProcessChunk;
use dx_tools::{ManagedProcesses, ProcessExit, ProcessState};
use dx_tui::bridge::{ProcessSnapshot, ProcessView, ScopedSender, UiControl};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc};

use super::events::Events;

/// Display updates are coalesced so a chatty build cannot flood the event
/// stream: one event per process per tick is at most twenty per second.
const PROCESS_PROGRESS_FLUSH: std::time::Duration = std::time::Duration::from_millis(50);

/// Pending bytes per process before the tick; the final result stays
/// authoritative, so excess display bytes are dropped rather than buffered.
pub(super) const PROCESS_PROGRESS_PENDING_CAP: usize = 64 * 1024;

/// The driver's view of the session's managed processes.
pub(super) struct Processes {
    snapshot: ScopedSender<ProcessSnapshot>,
    /// Answers for the detail panel's requests.
    detail: mpsc::UnboundedSender<dx_tui::bridge::ProcessReply>,
    /// Exits of background processes that still need a notice.
    pub(super) notices: Vec<ProcessNotice>,
    /// Ids the frontend has been told about, shared with the forwarder.
    reported: Reported,
    notify_on_exit: bool,
}

impl Processes {
    pub(super) fn new(
        snapshot: ScopedSender<ProcessSnapshot>,
        detail: mpsc::UnboundedSender<dx_tui::bridge::ProcessReply>,
        notify_on_exit: bool,
    ) -> Self {
        Self {
            snapshot,
            detail,
            notices: Vec::new(),
            reported: Reported::default(),
            notify_on_exit,
        }
    }

    /// The ids the display stream has already reported.
    pub(super) fn reported(&self) -> Reported {
        self.reported.clone()
    }

    /// Whether an exit notice should wake an idle driver.
    pub(super) fn notify_on_exit(&self) -> bool {
        self.notify_on_exit
    }

    /// Whether a notice is waiting to be delivered.
    pub(super) fn has_notices(&self) -> bool {
        !self.notices.is_empty()
    }

    pub(super) fn take_notices(&mut self) -> Vec<ProcessNotice> {
        std::mem::take(&mut self.notices)
    }

    pub(super) fn clear_notices(&mut self) {
        self.notices.clear();
    }

    fn publish(&self, views: Vec<ProcessView>) {
        let _ = self
            .snapshot
            .send(ProcessSnapshot::Loaded { processes: views });
    }

    fn reply(&self, reply: dx_tui::bridge::ProcessReply) {
        let _ = self.detail.send(reply);
    }
}

#[derive(Default)]
pub(super) struct PendingProgress {
    pub(super) text: String,
    pub(super) truncated: bool,
}

/// Ids whose exit the frontend has already been told about.
///
/// Shared by the forwarder and the driver loop: a status the loop sends itself
/// (`stop`) must not be repeated when the same exit reaches the forwarder, and a
/// lagged recovery must not repeat what either of them already announced.
#[derive(Debug, Clone, Default)]
pub(super) struct Reported {
    ids: Arc<Mutex<HashSet<String>>>,
}

impl Reported {
    /// Record an id, answering `false` when it was recorded already.
    pub(super) fn insert(&self, id: &str) -> bool {
        self.ids
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(id.to_owned())
    }
}

/// Forward managed-process output and exits to the frontend while the agent is
/// active or idle. This task never touches the conversation or the journal.
///
/// The terminal status is published here, not by the driver loop: the loop does
/// not look at exits again until the turn in flight finishes, so a card would
/// keep spinning for the rest of that turn.
pub(super) async fn forward_progress(
    processes: Arc<ManagedProcesses>,
    events: Events,
    mut progress: broadcast::Receiver<ProcessChunk>,
    mut exits: broadcast::Receiver<ProcessExit>,
    reported: Reported,
) {
    let mut pending: BTreeMap<String, PendingProgress> = BTreeMap::new();
    let mut ticker = tokio::time::interval(PROCESS_PROGRESS_FLUSH);

    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        // Only recorded here: committing an exit drains the progress receiver,
        // which the select below borrows.
        let exited = tokio::select! {
            received = progress.recv() => {
                match received {
                    Ok(chunk) => push_pending(&mut pending, &chunk.id, &chunk.chunk, chunk.truncated),
                    Err(RecvError::Lagged(_)) => replace_with_snapshot(&processes, &events, &mut pending),
                    Err(RecvError::Closed) => break,
                }

                None
            }
            exit = exits.recv() => Some(exit),
            _ = ticker.tick() => {
                flush_pending(&mut pending, &events);

                None
            }
        };

        let Some(exit) = exited else {
            continue;
        };

        match exit {
            Ok(exit) => {
                report_exit(
                    &processes,
                    &events,
                    &mut progress,
                    &mut pending,
                    &reported,
                    exit,
                )
                .await
            }
            Err(RecvError::Lagged(_)) => {
                report_missed_exits(&processes, &events, &mut pending, &reported).await;
            }
            Err(RecvError::Closed) => break,
        }
    }

    flush_pending(&mut pending, &events);
}

/// Commit one exit on the display stream: the output that is still in flight
/// first, then the terminal status that stops the card's spinner.
pub(super) async fn report_exit(
    processes: &ManagedProcesses,
    events: &Events,
    progress: &mut broadcast::Receiver<ProcessChunk>,
    pending: &mut BTreeMap<String, PendingProgress>,
    reported: &Reported,
    exit: ProcessExit,
) {
    let process_id = exit.snapshot.id.clone();

    // Recorded before the staleness check: a stale exit is never a status, but it
    // is accounted for, so a later lagged recovery cannot resurrect it from the
    // registry either. An id that is already accounted for — a recovery reported
    // it, or the loop's own `stop` did — is not news a second time.
    if !reported.insert(&process_id) {
        return;
    }

    // An exit buffered before a session switch belongs to the session that is gone.
    if !processes.is_current(&exit.snapshot) {
        return;
    }

    if drain_progress(progress, pending) {
        // Chunks were dropped in flight, so the authoritative buffer replaces
        // them instead of the partial text they left behind.
        pending.remove(&process_id);
        reset_process(processes, events, &process_id);
    }

    flush_process(pending, events, &process_id);

    events
        .send(AgentEvent::ProcessStatus {
            process_id,
            state: exit.snapshot.state,
            exit_code: exit.snapshot.exit_code,
        })
        .await;
}

/// Take the chunks the frontend has not seen yet, so the card shows the last
/// output before the status commits it.
///
/// Returns whether chunks were dropped: the caller then replaces the buffer.
fn drain_progress(
    progress: &mut broadcast::Receiver<ProcessChunk>,
    pending: &mut BTreeMap<String, PendingProgress>,
) -> bool {
    let mut dropped = false;

    // Draining continues past a lag: whatever follows it was published after the
    // gap, so it would otherwise be appended on top of the replacement text the
    // caller sends.
    loop {
        match progress.try_recv() {
            Ok(chunk) => push_pending(pending, &chunk.id, &chunk.chunk, chunk.truncated),
            Err(broadcast::error::TryRecvError::Lagged(_)) => dropped = true,
            Err(_) => return dropped,
        }
    }
}

/// Recover from a lagged exits subscription: every process that belongs to the
/// session on screen, is no longer running, and has not been announced yet is
/// committed now, so a missed exit event cannot leave a card spinning.
///
/// A process from an earlier session is left out: its card belongs to a
/// conversation that is gone. The reported set keeps the repeat out, since a
/// repeated status is not free — the frontend parks it where nothing consumes it.
pub(super) async fn report_missed_exits(
    processes: &ManagedProcesses,
    events: &Events,
    pending: &mut BTreeMap<String, PendingProgress>,
    reported: &Reported,
) {
    for snapshot in processes.list() {
        if snapshot.state == ProcessState::Running || !processes.is_current(&snapshot) {
            continue;
        }

        // Recorded before the flush, so the answer decides whether this is news.
        if !reported.insert(&snapshot.id) {
            continue;
        }

        flush_process(pending, events, &snapshot.id);

        events
            .send(AgentEvent::ProcessStatus {
                process_id: snapshot.id,
                state: snapshot.state,
                exit_code: snapshot.exit_code,
            })
            .await;
    }
}

/// The frontend may have missed bytes entirely; replace its buffers with the
/// authoritative bounded snapshot.
fn replace_with_snapshot(
    processes: &ManagedProcesses,
    events: &Events,
    pending: &mut BTreeMap<String, PendingProgress>,
) {
    let recently_active = pending.keys().cloned().collect::<Vec<_>>();

    pending.clear();

    for snapshot in processes.list() {
        let relevant =
            snapshot.state == ProcessState::Running || recently_active.contains(&snapshot.id);

        if relevant {
            reset_process(processes, events, &snapshot.id);
        }
    }
}

/// Replace one process's display buffer with its authoritative output.
fn reset_process(processes: &ManagedProcesses, events: &Events, process_id: &str) {
    if let Ok((text, truncated, _)) = processes.output(process_id)
        && !text.is_empty()
    {
        events.control(UiControl::ProcessProgress {
            process_id: process_id.to_owned(),
            chunk: text,
            truncated,
            reset: true,
        });
    }
}

pub(super) fn push_pending(
    pending: &mut BTreeMap<String, PendingProgress>,
    id: &str,
    chunk: &str,
    truncated: bool,
) {
    let entry = pending.entry(id.to_owned()).or_default();

    entry.truncated |= truncated;

    let room = PROCESS_PROGRESS_PENDING_CAP.saturating_sub(entry.text.len());

    if room == 0 {
        entry.truncated = true;

        return;
    }

    let mut take = chunk.len().min(room);

    while take > 0 && !chunk.is_char_boundary(take) {
        take -= 1;
    }

    entry.text.push_str(&chunk[..take]);

    if take < chunk.len() {
        entry.truncated = true;
    }
}

/// Flush one process's buffered output, leaving the others for the next tick.
fn flush_process(
    pending: &mut BTreeMap<String, PendingProgress>,
    events: &Events,
    process_id: &str,
) {
    if let Some(entry) = pending.remove(process_id) {
        send_progress(events, process_id.to_owned(), entry);
    }
}

fn flush_pending(pending: &mut BTreeMap<String, PendingProgress>, events: &Events) {
    for (process_id, entry) in std::mem::take(pending) {
        send_progress(events, process_id, entry);
    }
}

fn send_progress(events: &Events, process_id: String, entry: PendingProgress) {
    if entry.text.is_empty() && !entry.truncated {
        return;
    }

    events.control(UiControl::ProcessProgress {
        process_id,
        chunk: entry.text,
        truncated: entry.truncated,
        reset: false,
    });
}

/// Publish the running rows and the full detail list for `/processes`.
pub(super) fn emit(processes: &ManagedProcesses, panels: &Processes, events: &Events) {
    let listed = processes.list();
    let entries = listed
        .iter()
        .filter(|process| matches!(process.state, dx_tools::ProcessState::Running))
        .map(|process| {
            format!(
                "{} {} {}",
                process.id,
                process.state.as_str(),
                process.command
            )
        })
        .collect::<Vec<_>>();

    events.control(UiControl::ProcessSnapshot { entries });

    let views = listed
        .into_iter()
        .map(|process| ProcessView {
            id: process.id,
            command: process.command,
            state: process.state,
            exit_code: process.exit_code,
            signal: process.signal,
            elapsed_ms: process.elapsed_ms,
            total_bytes: process.total_bytes,
            truncated: process.truncated,
            output_incomplete: process.output_incomplete,
            cleanup_error: process.cleanup_error,
        })
        .collect();

    panels.publish(views);
}

/// Answer the viewer with the bounded output of one process.
pub(super) async fn view(processes: &ManagedProcesses, id: String, events: &Events) {
    match processes.output(&id) {
        Ok((chunk, truncated, _total)) => {
            events.control(UiControl::ProcessOutput {
                process_id: id,
                chunk,
                truncated,
            });
        }
        Err(error) => {
            events
                .send(AgentEvent::Warning {
                    message: error.to_string(),
                })
                .await;
        }
    }
}

pub(super) async fn stop(
    processes: &ManagedProcesses,
    panels: &Processes,
    id: String,
    events: &Events,
) {
    let (state, error) = match processes.stop(&id).await {
        Ok(snapshot) => {
            // The forwarder sees this exit too; whichever of them announces it
            // first, the frontend hears it once.
            if panels.reported.insert(&snapshot.id) {
                events
                    .send(AgentEvent::ProcessStatus {
                        process_id: snapshot.id,
                        state: snapshot.state,
                        exit_code: snapshot.exit_code,
                    })
                    .await;
            }

            (Some(snapshot.state), snapshot.cleanup_error)
        }
        Err(error) => {
            let message = error.to_string();
            events
                .send(AgentEvent::Warning {
                    message: message.clone(),
                })
                .await;
            (None, Some(message))
        }
    };

    emit(processes, panels, events);
    panels.reply(dx_tui::bridge::ProcessReply::Stop { id, state, error });
}

pub(super) fn publish_detail(
    processes: &ManagedProcesses,
    panels: &Processes,
    request: u64,
    id: String,
) {
    let text = match processes.output(&id) {
        Ok((body, truncated, _)) => {
            let tail = ProcessNotice::tail(&body);
            if truncated || tail.len() < body.len() {
                format!("Output truncated\n{tail}")
            } else {
                tail
            }
        }
        Err(error) => error.to_string(),
    };

    panels.reply(dx_tui::bridge::ProcessReply::Detail(
        dx_tui::bridge::ProcessDetail { request, id, text },
    ));
}

/// Remember a natural background-process exit for the next injection.
///
/// The display status is not this function's job: the progress forwarder
/// publishes it the moment the process ends, inside a turn or between turns.
/// A stop the user asked for is not news, and neither is one that happened
/// during shutdown, which goes through the same stop path.
pub(super) fn queue_exit(panels: &mut Processes, processes: &ManagedProcesses, exit: ProcessExit) {
    if !processes.is_current_exit(&exit) {
        return;
    }

    if exit.requested {
        return;
    }

    let tail = processes
        .output(&exit.snapshot.id)
        .map(|(text, _truncated, _total)| ProcessNotice::tail(&text))
        .unwrap_or_default();

    panels.notices.push(ProcessNotice {
        process_id: exit.snapshot.id,
        command: exit.snapshot.command,
        state: exit.snapshot.state.as_str().to_owned(),
        exit_code: exit.snapshot.exit_code,
        signal: exit.snapshot.signal,
        elapsed_ms: exit.snapshot.elapsed_ms,
        total_bytes: exit.snapshot.total_bytes,
        truncated: exit.snapshot.truncated,
        output_tail: tail,
    });
}
