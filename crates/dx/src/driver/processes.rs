//! Managed background processes: what the panels show and what the model is
//! told about them.
//!
//! The process registry belongs to the session; this module owns the driver's
//! side of it: the snapshots stamped for the frontend, the exit notices waiting
//! for delivery, and the progress forwarder.

use std::collections::BTreeMap;
use std::sync::Arc;

use dx_core::event::AgentEvent;
use dx_core::notice::ProcessNotice;
use dx_tools::{ManagedProcesses, ProcessExit, ProcessState};
use dx_tui::bridge::{ProcessSnapshot, ProcessView, ScopedSender, UiControl};
use tokio::sync::mpsc;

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
            notify_on_exit,
        }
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

/// Forward managed-process output to the frontend while the agent is active or
/// idle. This task never touches the conversation or the journal.
pub(super) async fn forward_progress(processes: Arc<ManagedProcesses>, events: Events) {
    let mut receiver = processes.subscribe_progress();
    let mut pending: BTreeMap<String, PendingProgress> = BTreeMap::new();
    let mut ticker = tokio::time::interval(PROCESS_PROGRESS_FLUSH);

    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            received = receiver.recv() => match received {
                Ok(chunk) => {
                    push_pending(&mut pending, &chunk.id, &chunk.chunk, chunk.truncated);
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                    // The frontend may have missed bytes entirely; replace its
                    // buffer with the authoritative bounded snapshot.
                    let recently_active = pending.keys().cloned().collect::<Vec<_>>();

                    pending.clear();

                    for snapshot in processes.list() {
                        let relevant = snapshot.state == ProcessState::Running
                            || recently_active.contains(&snapshot.id);

                        if !relevant {
                            continue;
                        }

                        if let Ok((text, truncated, _)) = processes.output(&snapshot.id)
                            && !text.is_empty()
                        {
                            events.control(UiControl::ProcessProgress {
                                process_id: snapshot.id,
                                chunk: text,
                                truncated,
                                reset: true,
                            });
                        }
                    }
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            },
            _ = ticker.tick() => flush_pending(&mut pending, &events),
        }
    }

    flush_pending(&mut pending, &events);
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

fn flush_pending(pending: &mut BTreeMap<String, PendingProgress>, events: &Events) {
    for (process_id, entry) in std::mem::take(pending) {
        if entry.text.is_empty() && !entry.truncated {
            continue;
        }

        events.control(UiControl::ProcessProgress {
            process_id,
            chunk: entry.text,
            truncated: entry.truncated,
            reset: false,
        });
    }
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
pub(super) fn view(processes: &ManagedProcesses, id: String, events: &Events) {
    match processes.output(&id) {
        Ok((chunk, truncated, _total)) => {
            events.control(UiControl::ProcessOutput {
                process_id: id,
                chunk,
                truncated,
            });
        }
        Err(error) => {
            events.send(AgentEvent::Warning {
                message: error.to_string(),
            });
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
            events.send(AgentEvent::ProcessStatus {
                process_id: snapshot.id,
                state: snapshot.state,
                exit_code: snapshot.exit_code,
            });
            (Some(snapshot.state), snapshot.cleanup_error)
        }
        Err(error) => {
            let message = error.to_string();
            events.send(AgentEvent::Warning {
                message: message.clone(),
            });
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
/// A stop the user asked for is not news, and neither is one that happened
/// during shutdown, which goes through the same stop path.
pub(super) fn queue_exit(
    panels: &mut Processes,
    processes: &ManagedProcesses,
    events: &Events,
    exit: ProcessExit,
) {
    if !processes.is_current_exit(&exit) {
        return;
    }

    // The frontend may be showing a live card for this process; tell it the
    // process ended even when the user requested the stop. Only a natural exit
    // also becomes a conversation notice.
    events.send(AgentEvent::ProcessStatus {
        process_id: exit.snapshot.id.clone(),
        state: exit.snapshot.state,
        exit_code: exit.snapshot.exit_code,
    });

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
