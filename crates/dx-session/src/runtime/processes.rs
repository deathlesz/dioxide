//! Ordered display progress for managed background processes.
//!
//! The process registry belongs to the session. This task only translates its
//! bounded broadcast chunks and exits into ordered session records, so a chatty
//! build cannot flood the stream and a lagged frontend recovers from the
//! authoritative bounded output.

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
#[cfg(test)]
use std::sync::Mutex;
use std::time::Duration;

use dx_core::event::AgentEvent;
use dx_tools::process::ProcessChunk;
use dx_tools::{ManagedProcesses, ProcessExit, ProcessState};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

use super::stream::{Origin, Publisher, SessionTransition};

/// Display updates are coalesced so a chatty build cannot flood the event
/// stream: one event per process per tick is at most twenty per second.
const PROCESS_PROGRESS_FLUSH: Duration = Duration::from_millis(50);

/// Pending bytes per process before the tick; the final result stays
/// authoritative, so excess display bytes are dropped rather than buffered.
pub(super) const PROCESS_PROGRESS_PENDING_CAP: usize = 64 * 1024;

#[cfg(test)]
type ExitPark = tokio::sync::oneshot::Sender<()>;

/// Actor control for the session's process progress forwarder.
#[derive(Debug, Clone, Default)]
pub(super) struct ProgressControl {
    pub(super) drain: CancellationToken,
    #[cfg(test)]
    pub(super) stop_cleanup_error: Arc<Mutex<Option<String>>>,
    #[cfg(test)]
    progress_exit_park: Arc<Mutex<Option<ExitPark>>>,
}

#[cfg(test)]
impl ProgressControl {
    pub(super) fn arm_progress_exit_park(&self, entered: tokio::sync::oneshot::Sender<()>) {
        *self
            .progress_exit_park
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(entered);
    }

    fn take_progress_exit_park(&self) -> Option<ExitPark> {
        self.progress_exit_park
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
    }
}

#[derive(Default)]
struct PendingProgress {
    text: String,
    truncated: bool,
    session_generation: u64,
}

/// Forward managed-process output and exits while the session lives.
pub(super) async fn forward_progress(
    processes: Arc<ManagedProcesses>,
    publisher: Publisher,
    cancel: CancellationToken,
    mut progress: broadcast::Receiver<ProcessChunk>,
    mut exits: broadcast::Receiver<ProcessExit>,
    control: ProgressControl,
) {
    let mut reported = HashSet::new();
    let mut pending: BTreeMap<String, PendingProgress> = BTreeMap::new();
    let mut ticker = tokio::time::interval(PROCESS_PROGRESS_FLUSH);

    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        let exited = tokio::select! {
            biased;
            () = cancel.cancelled() => break,
            received = progress.recv() => {
                match received {
                    Ok(chunk) => {
                        if processes.is_current_generation(chunk.session_generation) {
                            push_pending(
                                &mut pending,
                                &chunk.id,
                                &chunk.chunk,
                                chunk.truncated,
                                chunk.session_generation,
                            );
                        }
                    }
                    Err(RecvError::Lagged(_)) => {
                        if !replace_with_snapshot(&processes, &publisher, &cancel, &mut pending).await {
                            break;
                        }
                    }
                    Err(RecvError::Closed) => break,
                }

                None
            }
            exit = exits.recv() => Some(exit),
            () = control.drain.cancelled() => {
                // All supervisors have joined. Recheck both queues: a final
                // send could have raced the receive polls above.
                if progress.is_empty() && exits.is_empty() {
                    break;
                }
                None
            }
            _ = ticker.tick() => {
                if !flush_pending(&mut pending, &processes, &publisher, &cancel).await {
                    break;
                }

                None
            }
        };

        let Some(exit) = exited else {
            continue;
        };

        #[cfg(test)]
        if exit.is_ok()
            && let Some(entered) = control.take_progress_exit_park()
        {
            let _ = entered.send(());
            tokio::select! {
                () = control.drain.cancelled() => {}
                () = cancel.cancelled() => break,
            }
        }

        match exit {
            Ok(exit) => {
                if !report_exit(
                    &processes,
                    &publisher,
                    &cancel,
                    &mut progress,
                    &mut pending,
                    &mut reported,
                    exit,
                )
                .await
                {
                    break;
                }
            }
            Err(RecvError::Lagged(_)) => {
                if !report_missed_exits(
                    &processes,
                    &publisher,
                    &cancel,
                    &mut pending,
                    &mut reported,
                )
                .await
                {
                    break;
                }
            }
            Err(RecvError::Closed) => break,
        }
    }

    let _ = flush_pending(&mut pending, &processes, &publisher, &cancel).await;
}

// Capture before checking generation: a switch invalidates old processes
// before advancing the shared epoch. Both final records must keep this scope
// even when reserving stream capacity spans the switch.
fn exit_scope(publisher: &Publisher) -> Publisher {
    publisher.scoped(publisher.epoch(), None, Origin::Root)
}

async fn report_exit(
    processes: &ManagedProcesses,
    publisher: &Publisher,
    cancel: &CancellationToken,
    progress: &mut broadcast::Receiver<ProcessChunk>,
    pending: &mut BTreeMap<String, PendingProgress>,
    reported: &mut HashSet<String>,
    exit: ProcessExit,
) -> bool {
    let process_id = exit.snapshot.id.clone();

    if !reported.insert(process_id.clone()) {
        return true;
    }

    let publisher = &exit_scope(publisher);
    if !processes.is_current(&exit.snapshot) {
        return true;
    }

    if drain_progress(progress, processes, pending) {
        pending.remove(&process_id);
        if !reset_process(processes, publisher, cancel, &process_id).await {
            return false;
        }
    }

    if !flush_process(pending, publisher, cancel, &process_id).await {
        return false;
    }

    publish_status(
        publisher,
        cancel,
        process_id,
        exit.snapshot.state,
        exit.snapshot.exit_code,
    )
    .await
}

fn drain_progress(
    progress: &mut broadcast::Receiver<ProcessChunk>,
    processes: &ManagedProcesses,
    pending: &mut BTreeMap<String, PendingProgress>,
) -> bool {
    let mut dropped = false;

    loop {
        match progress.try_recv() {
            Ok(chunk) => {
                if processes.is_current_generation(chunk.session_generation) {
                    push_pending(
                        pending,
                        &chunk.id,
                        &chunk.chunk,
                        chunk.truncated,
                        chunk.session_generation,
                    );
                }
            }
            Err(broadcast::error::TryRecvError::Lagged(_)) => dropped = true,
            Err(_) => return dropped,
        }
    }
}

async fn report_missed_exits(
    processes: &ManagedProcesses,
    publisher: &Publisher,
    cancel: &CancellationToken,
    pending: &mut BTreeMap<String, PendingProgress>,
    reported: &mut HashSet<String>,
) -> bool {
    for snapshot in processes.list() {
        let publisher = &exit_scope(publisher);
        if snapshot.state == ProcessState::Running || !processes.is_current(&snapshot) {
            continue;
        }

        if !reported.insert(snapshot.id.clone()) {
            continue;
        }

        if !flush_process(pending, publisher, cancel, &snapshot.id).await {
            return false;
        }

        if !publish_status(
            publisher,
            cancel,
            snapshot.id,
            snapshot.state,
            snapshot.exit_code,
        )
        .await
        {
            return false;
        }
    }

    true
}

async fn replace_with_snapshot(
    processes: &ManagedProcesses,
    publisher: &Publisher,
    cancel: &CancellationToken,
    pending: &mut BTreeMap<String, PendingProgress>,
) -> bool {
    let recently_active = pending.keys().cloned().collect::<Vec<_>>();

    pending.clear();

    for snapshot in processes.list() {
        let relevant = processes.is_current(&snapshot)
            && (snapshot.state == ProcessState::Running || recently_active.contains(&snapshot.id));

        if relevant && !reset_process(processes, publisher, cancel, &snapshot.id).await {
            return false;
        }
    }

    true
}

async fn reset_process(
    processes: &ManagedProcesses,
    publisher: &Publisher,
    cancel: &CancellationToken,
    process_id: &str,
) -> bool {
    if let Ok((text, truncated, _)) = processes.output(process_id)
        && !text.is_empty()
    {
        return publisher
            .publish_transition(
                SessionTransition::ProcessProgress {
                    process_id: process_id.to_owned(),
                    chunk: text,
                    truncated,
                    reset: true,
                },
                cancel,
            )
            .await;
    }

    true
}

fn push_pending(
    pending: &mut BTreeMap<String, PendingProgress>,
    id: &str,
    chunk: &str,
    truncated: bool,
    session_generation: u64,
) {
    let entry = pending.entry(id.to_owned()).or_default();
    entry.session_generation = session_generation;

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

async fn flush_process(
    pending: &mut BTreeMap<String, PendingProgress>,
    publisher: &Publisher,
    cancel: &CancellationToken,
    process_id: &str,
) -> bool {
    if let Some(entry) = pending.remove(process_id) {
        return send_progress(publisher, cancel, process_id.to_owned(), entry).await;
    }

    true
}

async fn flush_pending(
    pending: &mut BTreeMap<String, PendingProgress>,
    processes: &ManagedProcesses,
    publisher: &Publisher,
    cancel: &CancellationToken,
) -> bool {
    for (process_id, entry) in std::mem::take(pending) {
        if !processes.is_current_generation(entry.session_generation) {
            continue;
        }

        if !send_progress(publisher, cancel, process_id, entry).await {
            return false;
        }
    }

    true
}

async fn send_progress(
    publisher: &Publisher,
    cancel: &CancellationToken,
    process_id: String,
    entry: PendingProgress,
) -> bool {
    if entry.text.is_empty() && !entry.truncated {
        return true;
    }

    publisher
        .publish_transition(
            SessionTransition::ProcessProgress {
                process_id,
                chunk: entry.text,
                truncated: entry.truncated,
                reset: false,
            },
            cancel,
        )
        .await
}

async fn publish_status(
    publisher: &Publisher,
    cancel: &CancellationToken,
    process_id: String,
    state: ProcessState,
    exit_code: Option<i32>,
) -> bool {
    publisher
        .publish_agent(
            AgentEvent::ProcessStatus {
                process_id,
                state,
                exit_code,
            },
            cancel,
        )
        .await
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, HashSet};
    use std::sync::Arc;
    use std::time::Duration;

    use dx_core::event::{AgentEvent, ProcessState};

    use super::{
        PROCESS_PROGRESS_PENDING_CAP, ProgressControl, flush_pending, push_pending, report_exit,
        report_missed_exits,
    };
    use crate::runtime::stream::{EventKind, Publisher, SessionTransition};

    #[test]
    fn pending_process_progress_is_bounded_and_keeps_character_boundaries() {
        let mut pending = BTreeMap::new();
        let chunk = "\u{e9}".repeat(PROCESS_PROGRESS_PENDING_CAP);

        push_pending(&mut pending, "process-1", &chunk, false, 0);

        let entry = pending.get("process-1").expect("pending entry");

        assert!(entry.text.len() <= PROCESS_PROGRESS_PENDING_CAP);
        assert!(entry.text.is_char_boundary(entry.text.len()));
        assert!(entry.truncated);
    }

    #[tokio::test]
    async fn a_background_exit_is_reported_by_the_forwarder_alone() {
        let processes = Arc::new(dx_tools::ManagedProcesses::new(4096));
        let (publisher, mut receiver) = Publisher::open(32);
        let cancel = tokio_util::sync::CancellationToken::new();
        let forwarder = tokio::spawn(super::forward_progress(
            Arc::clone(&processes),
            publisher,
            cancel.clone(),
            processes.subscribe_progress(),
            processes.subscribe_exits(),
            ProgressControl::default(),
        ));
        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg("printf done");
        let id = processes
            .spawn_background(command, "printf done".to_owned())
            .await
            .expect("spawn the background process");
        let (snapshot, exited) = tokio::time::timeout(
            Duration::from_secs(30),
            processes.wait_for_exit(&id, Some(Duration::from_secs(30))),
        )
        .await
        .expect("the wait must return")
        .expect("wait for the exit");

        assert!(exited);
        assert_eq!(snapshot.state, ProcessState::Exited);

        let mut progress_before_status = None;
        let mut saw_status = None;
        tokio::time::timeout(Duration::from_secs(10), async {
            while saw_status.is_none() {
                let record = receiver.recv().await.expect("stream stays open");
                match record.kind {
                    EventKind::Transition(SessionTransition::ProcessProgress {
                        process_id,
                        chunk,
                        ..
                    }) if process_id == id => {
                        progress_before_status = Some((record.seq, chunk));
                    }
                    EventKind::Agent { event, .. } => {
                        if let AgentEvent::ProcessStatus {
                            process_id,
                            state,
                            exit_code,
                        } = event.as_ref()
                            && process_id == &id
                        {
                            saw_status = Some((record.seq, *state, *exit_code));
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("the forwarder must report the exit");

        let (status_seq, state, exit_code) = saw_status.expect("status event");
        assert_eq!(state, ProcessState::Exited);
        assert_eq!(exit_code, Some(0));
        let (progress_seq, chunk) =
            progress_before_status.expect("the exit flushed streamed output");
        assert!(chunk.contains("done"), "{chunk:?}");
        assert!(
            progress_seq < status_seq,
            "the status overtook the output it commits"
        );

        cancel.cancel();
        let _ = forwarder.await;
        processes.shutdown().await;
    }

    #[tokio::test]
    async fn stale_pending_progress_is_dropped_at_flush() {
        let processes = dx_tools::ManagedProcesses::new(4096);
        let (publisher, mut receiver) = Publisher::open(8);
        let cancel = tokio_util::sync::CancellationToken::new();
        let mut pending = BTreeMap::new();

        push_pending(&mut pending, "process-old", "old output", false, 0);
        processes.advance_session();
        assert!(
            flush_pending(&mut pending, &processes, &publisher, &cancel).await,
            "stale entries are skipped without stopping the forwarder"
        );
        assert!(receiver.try_recv().is_err());

        push_pending(&mut pending, "process-new", "new output", false, 1);
        assert!(flush_pending(&mut pending, &processes, &publisher, &cancel).await);
        let record = receiver.try_recv().expect("current progress is published");
        assert!(matches!(
            record.kind,
            EventKind::Transition(SessionTransition::ProcessProgress {
                process_id,
                chunk,
                ..
            }) if process_id == "process-new" && chunk == "new output"
        ));
    }

    #[tokio::test]
    async fn progress_from_a_previous_session_is_ignored_after_switch() {
        let processes = Arc::new(dx_tools::ManagedProcesses::new(4096));
        let (progress, progress_rx) =
            tokio::sync::broadcast::channel::<dx_tools::process::ProcessChunk>(8);
        let (exits, exit_rx) = tokio::sync::broadcast::channel::<dx_tools::ProcessExit>(8);
        let _keep_exits_open = exits;
        let (publisher, mut receiver) = Publisher::open(16);
        let cancel = tokio_util::sync::CancellationToken::new();
        let forwarder = tokio::spawn(super::forward_progress(
            Arc::clone(&processes),
            publisher.clone(),
            cancel.clone(),
            progress_rx,
            exit_rx,
            ProgressControl::default(),
        ));

        processes.advance_session();
        publisher.advance_epoch();
        progress
            .send(dx_tools::process::ProcessChunk {
                id: "process-old".to_owned(),
                chunk: "old output".to_owned(),
                truncated: false,
                session_generation: 0,
            })
            .expect("progress receiver stays open");

        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            receiver.try_recv().is_err(),
            "old-session progress reached the new session stream"
        );

        progress
            .send(dx_tools::process::ProcessChunk {
                id: "process-new".to_owned(),
                chunk: "new output".to_owned(),
                truncated: false,
                session_generation: 1,
            })
            .expect("progress receiver stays open");
        let record = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("current-session progress arrives")
            .expect("stream stays open");
        assert!(matches!(
            record.kind,
            EventKind::Transition(SessionTransition::ProcessProgress {
                process_id,
                chunk,
                ..
            }) if process_id == "process-new" && chunk == "new output"
        ));

        cancel.cancel();
        let _ = forwarder.await;
    }

    #[tokio::test]
    async fn blocked_process_exit_keeps_its_original_epoch() {
        for recover in [false, true] {
            let processes = dx_tools::ManagedProcesses::new(4096);
            let mut exits = processes.subscribe_exits();
            let mut progress = processes.subscribe_progress();
            let mut command = tokio::process::Command::new("bash");
            command.arg("-c").arg("exit 0");
            let id = processes
                .spawn_background(command, "exit 0".into())
                .await
                .unwrap();
            let exit = tokio::time::timeout(Duration::from_secs(10), exits.recv())
                .await
                .unwrap()
                .unwrap();
            let (publisher, mut receiver) = Publisher::open(1);
            let original = publisher.epoch();
            let cancel = tokio_util::sync::CancellationToken::new();
            let mut reported = HashSet::new();
            let mut pending = BTreeMap::new();
            push_pending(&mut pending, &id, "last", false, 0);
            assert!(
                publisher
                    .publish_agent(
                        AgentEvent::Warning {
                            message: "full".into()
                        },
                        &cancel
                    )
                    .await
            );
            let mut delivery = std::pin::pin!(async {
                if recover {
                    report_missed_exits(
                        &processes,
                        &publisher,
                        &cancel,
                        &mut pending,
                        &mut reported,
                    )
                    .await
                } else {
                    report_exit(
                        &processes,
                        &publisher,
                        &cancel,
                        &mut progress,
                        &mut pending,
                        &mut reported,
                        exit,
                    )
                    .await
                }
            });
            assert!(futures_util::poll!(&mut delivery).is_pending());
            processes.advance_session();
            publisher.advance_epoch();
            receiver.try_recv().unwrap();
            assert!(futures_util::poll!(&mut delivery).is_pending());
            let chunk = receiver.try_recv().unwrap();
            assert!(matches!(
                chunk.kind,
                EventKind::Transition(SessionTransition::ProcessProgress { .. })
            ));
            assert_eq!(
                futures_util::poll!(&mut delivery),
                std::task::Poll::Ready(true)
            );
            let status = receiver.try_recv().unwrap();
            assert!(
                matches!(status.kind, EventKind::Agent { event, .. } if matches!(*event, AgentEvent::ProcessStatus { .. }))
            );
            assert_eq!(
                (chunk.epoch, status.epoch),
                (original, original),
                "lag recovery: {recover}"
            );
        }
    }

    #[tokio::test]
    async fn a_lag_reports_only_the_exits_it_has_not_reported() {
        let cases = [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ];

        for (already_reported, session_advanced, redelivered) in cases {
            let processes = Arc::new(dx_tools::ManagedProcesses::new(4096));
            let mut exits = processes.subscribe_exits();
            let mut command = tokio::process::Command::new("bash");

            command.arg("-c").arg("printf done");
            let id = processes
                .spawn_background(command, "printf done".to_owned())
                .await
                .expect("spawn the background process");
            let (_, exited) = tokio::time::timeout(
                Duration::from_secs(30),
                processes.wait_for_exit(&id, Some(Duration::from_secs(30))),
            )
            .await
            .expect("the wait must return")
            .expect("wait for the exit");

            assert!(exited);

            if session_advanced {
                processes.advance_session();
            }

            let redelivered = if redelivered {
                Some(
                    tokio::time::timeout(Duration::from_secs(10), exits.recv())
                        .await
                        .expect("the exit is published")
                        .expect("the sender stays alive"),
                )
            } else {
                None
            };

            let (publisher, mut receiver) = Publisher::open(16);
            let cancel = tokio_util::sync::CancellationToken::new();
            let mut pending = BTreeMap::new();
            let mut reported = HashSet::new();

            if already_reported {
                reported.insert(id.clone());
            }

            for _recovery in 0..2 {
                assert!(
                    report_missed_exits(
                        &processes,
                        &publisher,
                        &cancel,
                        &mut pending,
                        &mut reported,
                    )
                    .await
                );
            }

            let expected = if already_reported || session_advanced {
                Vec::new()
            } else {
                vec![AgentEvent::ProcessStatus {
                    process_id: id.clone(),
                    state: ProcessState::Exited,
                    exit_code: Some(0),
                }]
            };
            let mut statuses = Vec::new();
            while let Ok(record) = receiver.try_recv() {
                if let EventKind::Agent { event, .. } = record.kind
                    && let AgentEvent::ProcessStatus { .. } = event.as_ref()
                {
                    statuses.push(event.as_ref().clone());
                }
            }
            assert_eq!(
                statuses, expected,
                "already reported: {already_reported}, session advanced: {session_advanced}"
            );

            if let Some(exit) = redelivered {
                let mut progress = processes.subscribe_progress();
                assert!(
                    report_exit(
                        &processes,
                        &publisher,
                        &cancel,
                        &mut progress,
                        &mut pending,
                        &mut reported,
                        exit,
                    )
                    .await
                );
                let mut repeated = Vec::new();
                while let Ok(record) = receiver.try_recv() {
                    if let EventKind::Agent { event, .. } = record.kind
                        && let AgentEvent::ProcessStatus { .. } = event.as_ref()
                    {
                        repeated.push(event.as_ref().clone());
                    }
                }
                assert!(
                    repeated.is_empty(),
                    "the redelivered exit was announced again: {repeated:?}"
                );
            }

            cancel.cancel();
            processes.shutdown().await;
        }
    }
}
