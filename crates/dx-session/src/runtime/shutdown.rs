//! Shared lifetime, direct turn cancellation, coalesced child pause, and the
//! one terminal result observed by every shutdown caller.
//!
//! The controller never enqueues cancellation behind a blocked publisher and
//! never spawns cleanup from `Drop`. Dropping either owner only begins the
//! shutdown lifetime; the actor owns cleanup and publishes the terminal result
//! after it has released the session's owner and journal.

use std::sync::Mutex;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};

use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use super::open::SessionError;
use super::stream::TurnId;
use crate::session::PauseFailureReceipt;

/// Failure preserved across the shared terminal result and pause settlement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TerminalFailure {
    Closed,
    Storage(String),
    Failed(String),
    Busy(String),
    Io {
        kind: std::io::ErrorKind,
        message: String,
    },
    Other(String),
}

impl TerminalFailure {
    pub(crate) fn from_error(error: SessionError) -> Self {
        match error {
            SessionError::Closed => Self::Closed,
            SessionError::Storage(message) => Self::Storage(message),
            SessionError::Failed(message) => Self::Failed(message),
            SessionError::Busy(message) => Self::Busy(message),
            SessionError::Io(error) => Self::Io {
                kind: error.kind(),
                message: error.to_string(),
            },
            other => Self::Other(other.to_string()),
        }
    }

    pub(crate) fn into_error(self) -> SessionError {
        match self {
            Self::Closed => SessionError::Closed,
            Self::Storage(message) => SessionError::Storage(message),
            Self::Failed(message) => SessionError::Failed(message),
            Self::Busy(message) => SessionError::Busy(message),
            Self::Io { kind, message } => SessionError::Io(std::io::Error::new(kind, message)),
            Self::Other(message) => SessionError::Storage(message),
        }
    }
}

pub(crate) type TerminalResult = Result<(), TerminalFailure>;

struct ActiveTurn {
    id: TurnId,
    cancel: CancellationToken,
}

struct CancelState {
    shutting_down: bool,
    active: Option<ActiveTurn>,
    /// The manual compaction pass in flight, if any.
    compaction: Option<CancellationToken>,
    /// Automatic wake suppression until a successful qualifying explicit
    /// operation re-arms it. An idle `cancel()` leaves this untouched.
    suppressed: bool,
    /// The one batch shared by callers whose pause requests coalesce before
    /// the actor claims it. Once claimed, a later request starts a fresh batch.
    pending_pause: Option<std::sync::Arc<PauseBatch>>,
}

#[derive(Clone)]
struct PauseOutcome {
    result: TerminalResult,
    receipt: Option<PauseFailureReceipt>,
}

impl PauseOutcome {
    fn observe(self) -> Result<(), SessionError> {
        // No suspension between acknowledging the failure and returning it
        // to cancel_all. Completing or dropping a batch is not observation.
        if let Some(receipt) = self.receipt {
            receipt.observe();
        }
        terminal_result(self.result)
    }
}

/// One coalesced member-pause operation. The actor completes it once with the
/// immutable result that every caller sharing this batch observes, even after
/// a later session switch.
pub(crate) struct PauseBatch {
    result: watch::Sender<Option<PauseOutcome>>,
    #[cfg(test)]
    wait_park: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
}

impl PauseBatch {
    fn new() -> std::sync::Arc<Self> {
        let (result, _) = watch::channel(None);
        std::sync::Arc::new(Self {
            result,
            #[cfg(test)]
            wait_park: Mutex::new(None),
        })
    }

    #[cfg(test)]
    pub(crate) fn arm_wait_park_for_test(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (parked_tx, parked_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self
            .wait_park
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some((parked_tx, release_rx));
        (parked_rx, release_tx)
    }

    pub(crate) fn complete(&self, result: TerminalResult) {
        self.complete_with_receipt(result, None);
    }

    pub(crate) fn complete_with_receipt(
        &self,
        result: TerminalResult,
        receipt: Option<PauseFailureReceipt>,
    ) {
        self.result
            .send_replace(Some(PauseOutcome { result, receipt }));
    }

    async fn wait(
        &self,
        terminal: &mut watch::Receiver<Option<TerminalResult>>,
    ) -> Result<(), SessionError> {
        let mut result = self.result.subscribe();

        loop {
            if let Some(result) = result.borrow().clone() {
                return result.observe();
            }
            #[cfg(test)]
            {
                let park = self
                    .wait_park
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .take();

                if let Some((parked, release)) = park {
                    let _ = parked.send(());
                    let _ = release.await;
                }
            }
            if let Some(terminal) = terminal.borrow().clone() {
                // The two watch snapshots are independent. A terminal result
                // observed here may have been published after this operation
                // already completed, so re-read the authoritative batch result
                // before accepting terminal fallback.
                if let Some(result) = result.borrow().clone() {
                    return result.observe();
                }
                return terminal_result(terminal);
            }

            tokio::select! {
                biased;
                changed = result.wait_for(|result| result.is_some()) => {
                    if changed.is_err() {
                        return Err(SessionError::Closed);
                    }
                }
                changed = terminal.wait_for(|terminal| terminal.is_some()) => {
                    if changed.is_err() {
                        return Err(SessionError::Closed);
                    }
                }
            }
        }
    }
}

pub(crate) enum CancelAllRequest {
    Batch(std::sync::Arc<PauseBatch>),
    Terminal,
}

pub(crate) struct SessionShutdown {
    lifetime: CancellationToken,
    state: Mutex<CancelState>,
    pause_requested: watch::Sender<u64>,
    terminal: watch::Sender<Option<TerminalResult>>,
    #[cfg(test)]
    force_pause_pending: AtomicBool,
    #[cfg(test)]
    cancel_signal_park: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<()>,
        )>,
    >,
}

impl SessionShutdown {
    pub(crate) fn new() -> std::sync::Arc<Self> {
        let (pause_requested, _) = watch::channel(0);
        let (terminal, _) = watch::channel(None);

        std::sync::Arc::new(Self {
            lifetime: CancellationToken::new(),
            state: Mutex::new(CancelState {
                shutting_down: false,
                active: None,
                compaction: None,
                suppressed: false,
                pending_pause: None,
            }),
            pause_requested,
            terminal,
            #[cfg(test)]
            force_pause_pending: AtomicBool::new(false),
            #[cfg(test)]
            cancel_signal_park: Mutex::new(None),
        })
    }

    pub(crate) fn lifetime(&self) -> &CancellationToken {
        &self.lifetime
    }

    #[cfg(test)]
    pub(crate) fn arm_cancel_all_signal_park_for_test(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Sender<()>,
    ) {
        let (parked_tx, parked_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *self
            .cancel_signal_park
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some((parked_tx, release_rx));
        (parked_rx, release_tx)
    }

    #[cfg(test)]
    pub(crate) async fn park_cancel_all_signal_for_test(&self) {
        let park = self
            .cancel_signal_park
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        if let Some((parked, release)) = park {
            let _ = parked.send(());
            let _ = release.await;
        }
    }

    fn state_lock(&self) -> std::sync::MutexGuard<'_, CancelState> {
        self.state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Begin the one shutdown lifetime. Idempotent; serialized with
    /// cancellation requests so a new pause request cannot slip past teardown.
    pub(crate) fn begin_shutdown(&self) {
        let mut state = self.state_lock();
        if !state.shutting_down {
            state.shutting_down = true;
            self.lifetime.cancel();
        }
    }

    /// Install an explicit turn's fresh token and re-arm automatic wake on
    /// successful explicit admission. The lock is the admission boundary: a
    /// concurrent `cancel()` or `cancel_all()` either sees this active turn or
    /// completes before it and never targets a later one.
    pub(crate) fn begin_explicit_turn(&self, id: TurnId) -> CancellationToken {
        let mut state = self.state_lock();
        let cancel = self.lifetime.child_token();
        state.active = Some(ActiveTurn {
            id,
            cancel: cancel.clone(),
        });
        if !state.shutting_down && !self.lifetime.is_cancelled() {
            state.suppressed = false;
        }
        cancel
    }

    /// Atomically verify cancellation eligibility and install an automatic
    /// turn. A cancellation admitted before this lock denies the turn; no
    /// later check is required.
    pub(crate) fn begin_automatic_turn(&self, id: TurnId) -> Option<CancellationToken> {
        let mut state = self.state_lock();
        if state.shutting_down
            || self.lifetime.is_cancelled()
            || state.suppressed
            || state.pending_pause.is_some()
        {
            return None;
        }

        let cancel = self.lifetime.child_token();
        state.active = Some(ActiveTurn {
            id,
            cancel: cancel.clone(),
        });
        Some(cancel)
    }

    /// Clear only the matching turn; a later turn is never cleared by an older
    /// settlement.
    pub(crate) fn finish_turn(&self, id: TurnId) {
        let mut state = self.state_lock();
        if state.active.as_ref().is_some_and(|active| active.id == id) {
            state.active = None;
        }
    }

    /// Install a fresh token for one manual compaction pass.
    pub(crate) fn begin_compaction(&self) -> CancellationToken {
        let mut state = self.state_lock();
        let cancel = self.lifetime.child_token();
        state.compaction = Some(cancel.clone());
        cancel
    }

    /// Cancel the active root turn like Esc and install a compaction token for
    /// the pass that will run after that turn settles.
    pub(crate) fn begin_compaction_after_cancel(&self) -> CancellationToken {
        let mut state = self.state_lock();
        Self::cancel_locked(&mut state);
        let cancel = self.lifetime.child_token();
        state.compaction = Some(cancel.clone());
        cancel
    }

    /// Clear the active manual compaction token once its pass has ended.
    pub(crate) fn finish_compaction(&self) {
        self.state_lock().compaction = None;
    }

    /// Re-arm automatic wake after a successful qualifying explicit operation:
    /// accepted submit/steer/queue input (including discovery-deferred queue
    /// acceptance), a successful resume, and any `Ok` set-mode or set-model
    /// acknowledgement (a no-op same-mode success counts). Failed commands
    /// leave suppression unchanged.
    pub(crate) fn rearm(&self) {
        let mut state = self.state_lock();
        if !state.shutting_down && !self.lifetime.is_cancelled() {
            state.suppressed = false;
        }
    }

    pub(crate) fn is_suppressed(&self) -> bool {
        self.state_lock().suppressed
    }

    /// Cancel whichever root work is active: the turn or a manual compaction.
    fn cancel_locked(state: &mut CancelState) -> bool {
        let mut cancelled = false;
        if let Some(active) = state.active.as_ref() {
            active.cancel.cancel();
            state.suppressed = true;
            cancelled = true;
        }
        if let Some(compaction) = state.compaction.as_ref() {
            compaction.cancel();
            state.suppressed = true;
            cancelled = true;
        }
        cancelled
    }

    /// Cancel the root turn captured at this linearization point. An idle
    /// session is a no-op so an older cancellation never reaches a later turn.
    /// Returns whether a live turn was cancelled.
    pub(crate) fn cancel_active(&self) -> bool {
        let mut state = self.state_lock();
        Self::cancel_locked(&mut state)
    }

    /// Atomically capture the active root, record cancellation intent, and
    /// create or join the pending member-pause batch. Caller cannot be
    /// descheduled between root capture and member signalling inside this
    /// state transition.
    pub(crate) fn begin_cancel_all(&self) -> CancelAllRequest {
        let mut state = self.state_lock();
        if state.shutting_down || self.lifetime.is_cancelled() {
            return CancelAllRequest::Terminal;
        }

        Self::cancel_locked(&mut state);
        state.suppressed = true;

        let batch = match &state.pending_pause {
            Some(batch) => std::sync::Arc::clone(batch),
            None => {
                let batch = PauseBatch::new();
                state.pending_pause = Some(std::sync::Arc::clone(&batch));
                batch
            }
        };

        CancelAllRequest::Batch(batch)
    }

    /// Wake the actor for a batch announced by the caller. Kept separate from
    /// the state transition so callers parked between capture and signalling
    /// have already recorded the atomic cancellation intent.
    pub(crate) fn announce_pause(&self) {
        self.pause_requested
            .send_modify(|generation| *generation = generation.wrapping_add(1));
    }

    pub(crate) fn subscribe_pause_requests(&self) -> watch::Receiver<u64> {
        self.pause_requested.subscribe()
    }

    pub(crate) fn pause_pending(&self) -> bool {
        #[cfg(test)]
        if self.force_pause_pending.load(Ordering::SeqCst) {
            return true;
        }
        self.state_lock().pending_pause.is_some()
    }

    #[cfg(test)]
    pub(crate) fn force_pause_pending_for_test(&self, forced: bool) {
        self.force_pause_pending.store(forced, Ordering::SeqCst);
    }

    pub(crate) fn take_pending_pause(&self) -> Option<std::sync::Arc<PauseBatch>> {
        self.state_lock().pending_pause.take()
    }

    pub(crate) async fn wait_for_batch(
        &self,
        batch: &std::sync::Arc<PauseBatch>,
    ) -> Result<(), SessionError> {
        let mut terminal = self.terminal.subscribe();
        batch.wait(&mut terminal).await
    }

    /// Publish the actor's one terminal result and resolve any batch still
    /// pending, so no caller can observe teardown finishing without its pause
    /// operation resolving to the same result.
    pub(crate) fn finish(&self, result: TerminalResult) {
        let pending = self.take_pending_pause();
        if let Some(batch) = pending {
            batch.complete(result.clone());
        }
        self.terminal.send_replace(Some(result));
    }

    pub(crate) async fn wait_terminal(&self) -> Result<(), SessionError> {
        if let Some(result) = self.terminal_snapshot() {
            return terminal_result(result);
        }

        let mut receiver = self.terminal.subscribe();
        match receiver.wait_for(|terminal| terminal.is_some()).await {
            Ok(result) => match result.clone() {
                Some(result) => terminal_result(result),
                None => Err(SessionError::Closed),
            },
            Err(_) => Err(SessionError::Closed),
        }
    }

    fn terminal_snapshot(&self) -> Option<TerminalResult> {
        self.terminal.borrow().clone()
    }
}

fn terminal_result(result: TerminalResult) -> Result<(), SessionError> {
    result.map_err(TerminalFailure::into_error)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::task::Poll;

    use super::{CancelAllRequest, SessionShutdown, TerminalFailure, TurnId};

    #[tokio::test]
    async fn pause_batches_keep_immutable_results_per_operation() {
        let shutdown = SessionShutdown::new();
        let first = match shutdown.begin_cancel_all() {
            CancelAllRequest::Batch(batch) => batch,
            CancelAllRequest::Terminal => panic!("idle cancel_all starts a batch"),
        };
        assert!(shutdown.pause_pending());
        let first_claimed = shutdown.take_pending_pause().expect("first batch claimed");
        assert!(Arc::ptr_eq(&first, &first_claimed));
        assert!(!shutdown.pause_pending());

        let second = match shutdown.begin_cancel_all() {
            CancelAllRequest::Batch(batch) => batch,
            CancelAllRequest::Terminal => panic!("later cancel_all starts a fresh batch"),
        };
        assert!(!Arc::ptr_eq(&first, &second));

        first.complete(Err(TerminalFailure::Storage("pause failed".into())));
        second.complete(Ok(()));

        let first_error = shutdown
            .wait_for_batch(&first)
            .await
            .expect_err("failed operation keeps its own failure");
        assert_eq!(
            first_error.to_string(),
            "session storage error: pause failed"
        );
        shutdown
            .wait_for_batch(&second)
            .await
            .expect("successful operation keeps its own success");
        shutdown.finish(Ok(()));
        let delayed = shutdown
            .wait_for_batch(&first)
            .await
            .expect_err("delayed observer still sees its original failure");
        assert_eq!(delayed.to_string(), "session storage error: pause failed");
    }

    #[tokio::test]
    async fn later_pause_request_waits_for_its_own_settlement() {
        let shutdown = SessionShutdown::new();
        let first = match shutdown.begin_cancel_all() {
            CancelAllRequest::Batch(batch) => batch,
            CancelAllRequest::Terminal => panic!("first batch"),
        };
        let _claimed = shutdown.take_pending_pause().expect("first claimed");
        first.complete(Err(TerminalFailure::Busy("pressure".into())));

        let second = match shutdown.begin_cancel_all() {
            CancelAllRequest::Batch(batch) => batch,
            CancelAllRequest::Terminal => panic!("second batch"),
        };
        let mut second_wait = Box::pin(shutdown.wait_for_batch(&second));
        assert!(
            matches!(futures_util::poll!(second_wait.as_mut()), Poll::Pending),
            "later batch does not inherit the earlier failure before its settlement"
        );
        let claimed = shutdown.take_pending_pause().expect("second claimed");
        assert!(Arc::ptr_eq(&claimed, &second));
        claimed.complete(Ok(()));
        second_wait
            .await
            .expect("second batch settles on its own immutable result");
        shutdown.finish(Ok(()));
    }

    #[tokio::test]
    async fn successful_pause_observer_survives_later_failure() {
        let shutdown = SessionShutdown::new();
        let first = match shutdown.begin_cancel_all() {
            CancelAllRequest::Batch(batch) => batch,
            CancelAllRequest::Terminal => panic!("first batch"),
        };
        let claimed = shutdown.take_pending_pause().expect("first claimed");
        claimed.complete(Ok(()));

        let second = match shutdown.begin_cancel_all() {
            CancelAllRequest::Batch(batch) => batch,
            CancelAllRequest::Terminal => panic!("second batch"),
        };
        let claimed = shutdown.take_pending_pause().expect("second claimed");
        claimed.complete(Err(TerminalFailure::Storage("later failure".into())));
        shutdown.finish(Err(TerminalFailure::Failed("teardown failed".into())));

        shutdown
            .wait_for_batch(&first)
            .await
            .expect("already issued success stays successful after later failure");
        let second_error = shutdown
            .wait_for_batch(&second)
            .await
            .expect_err("later operation retains its own failure");
        assert!(second_error.to_string().contains("later failure"));
    }

    #[tokio::test]
    async fn completed_batch_result_wins_over_contradictory_terminal_result() {
        let cases = [
            (
                Ok(()),
                Err(TerminalFailure::Failed("teardown failed".into())),
            ),
            (Err(TerminalFailure::Storage("pause failed".into())), Ok(())),
        ];

        for (batch_result, terminal_result) in cases {
            let shutdown = SessionShutdown::new();
            let batch = match shutdown.begin_cancel_all() {
                CancelAllRequest::Batch(batch) => batch,
                CancelAllRequest::Terminal => panic!("batch"),
            };
            let claimed = shutdown.take_pending_pause().expect("claimed");
            let (parked, release) = batch.arm_wait_park_for_test();
            let waiting = tokio::spawn({
                let shutdown = Arc::clone(&shutdown);
                let batch = Arc::clone(&batch);
                async move { shutdown.wait_for_batch(&batch).await }
            });
            tokio::time::timeout(std::time::Duration::from_secs(5), parked)
                .await
                .expect("waiter reaches the empty batch snapshot")
                .expect("park channel stays open");
            claimed.complete(batch_result.clone());
            shutdown.finish(terminal_result);
            let _ = release.send(());

            let result = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
                .await
                .expect("waiter completes")
                .expect("waiter task finishes");
            assert_eq!(
                result.map_err(TerminalFailure::from_error),
                batch_result,
                "the completed operation result must win over the contradictory terminal result"
            );
        }
    }

    #[tokio::test]
    async fn completed_batch_keeps_its_own_failure_instead_of_terminal_fallback() {
        let shutdown = SessionShutdown::new();
        let batch = match shutdown.begin_cancel_all() {
            CancelAllRequest::Batch(batch) => batch,
            CancelAllRequest::Terminal => panic!("batch"),
        };
        let claimed = shutdown.take_pending_pause().expect("claimed");
        claimed.complete(Err(TerminalFailure::Storage("pause failed".into())));
        shutdown.finish(Err(TerminalFailure::Failed("teardown failed".into())));
        let error = shutdown
            .wait_for_batch(&batch)
            .await
            .expect_err("batch keeps its own failure instead of terminal fallback");
        assert!(
            matches!(error, crate::session::SessionError::Storage(ref message) if message == "pause failed"),
            "unexpected error variant: {error:?}"
        );
        let terminal = shutdown
            .wait_terminal()
            .await
            .expect_err("terminal failure is shared");
        assert!(
            matches!(terminal, crate::session::SessionError::Failed(ref message) if message == "teardown failed"),
            "unexpected terminal error variant: {terminal:?}"
        );
    }

    #[tokio::test]
    async fn unsettled_claimed_batch_falls_back_to_exact_terminal_result() {
        let shutdown = SessionShutdown::new();
        let batch = match shutdown.begin_cancel_all() {
            CancelAllRequest::Batch(batch) => batch,
            CancelAllRequest::Terminal => panic!("batch"),
        };
        let _claimed = shutdown.take_pending_pause().expect("claimed");
        shutdown.finish(Err(TerminalFailure::Failed("teardown failed".into())));
        let error = shutdown
            .wait_for_batch(&batch)
            .await
            .expect_err("an unresolved batch observes the terminal failure");
        assert!(
            matches!(error, crate::session::SessionError::Failed(ref message) if message == "teardown failed"),
            "unexpected terminal fallback error: {error:?}"
        );
    }

    #[tokio::test]
    async fn pressure_refusal_for_one_batch_does_not_poison_later_shutdown() {
        let shutdown = SessionShutdown::new();
        let pressured = match shutdown.begin_cancel_all() {
            CancelAllRequest::Batch(batch) => batch,
            CancelAllRequest::Terminal => panic!("batch"),
        };
        let _ = shutdown.take_pending_pause();
        pressured.complete(Err(TerminalFailure::Busy("stream is full".into())));
        let error = shutdown
            .wait_for_batch(&pressured)
            .await
            .expect_err("pressure refusal is reported to that operation");
        assert!(error.to_string().contains("stream is full"));

        let later = match shutdown.begin_cancel_all() {
            CancelAllRequest::Batch(batch) => batch,
            CancelAllRequest::Terminal => panic!("later batch"),
        };
        let _ = shutdown.take_pending_pause();
        later.complete(Ok(()));
        shutdown
            .wait_for_batch(&later)
            .await
            .expect("transient pressure does not poison a later pause");
        shutdown.finish(Ok(()));
        shutdown
            .wait_terminal()
            .await
            .expect("shutdown still succeeds after transient pause pressure");
    }

    #[test]
    fn cancel_and_rearm_linearize_atomically_with_admission() {
        let shutdown = SessionShutdown::new();
        assert!(!shutdown.cancel_active(), "idle cancel is a no-op");
        assert!(!shutdown.is_suppressed());

        let first_id = TurnId::new(1);
        let first = shutdown.begin_explicit_turn(first_id);
        let batch = match shutdown.begin_cancel_all() {
            CancelAllRequest::Batch(batch) => batch,
            CancelAllRequest::Terminal => panic!("batch"),
        };
        assert!(first.is_cancelled());
        assert!(shutdown.is_suppressed());
        assert!(shutdown.pause_pending());
        assert_eq!(
            shutdown
                .take_pending_pause()
                .map(|b| Arc::ptr_eq(&b, &batch)),
            Some(true)
        );

        shutdown.finish_turn(first_id);
        let second_id = TurnId::new(2);
        let second = shutdown.begin_explicit_turn(second_id);
        assert!(
            !second.is_cancelled(),
            "the earlier cancellation never targets a later explicit turn"
        );
        assert!(
            !shutdown.is_suppressed(),
            "successful explicit admission re-arms automatic wake"
        );
        shutdown.finish_turn(second_id);

        // An old cancellation pending batch must not cancel newer automatic
        // admission silently; automatic use requires an explicit re-arm.
        let third_id = TurnId::new(3);
        assert!(
            shutdown.begin_automatic_turn(third_id).is_some(),
            "healthy automatic admission installs atomically"
        );
        assert!(shutdown.cancel_active(), "active turn cancels");
        assert!(shutdown.is_suppressed());
        shutdown.finish_turn(third_id);
        let fourth_id = TurnId::new(4);
        assert!(
            shutdown.begin_automatic_turn(fourth_id).is_none(),
            "cancellation beats automatic admission atomically"
        );
        assert!(
            shutdown.begin_automatic_turn(fourth_id).is_none(),
            "denied automatic admission installs nothing"
        );

        let fourth = shutdown.begin_explicit_turn(fourth_id);
        assert!(!fourth.is_cancelled());
        assert!(!shutdown.is_suppressed());
        shutdown.finish_turn(fourth_id);
    }

    #[tokio::test]
    async fn begin_shutdown_turns_later_cancel_all_into_terminal_observers() {
        let shutdown = SessionShutdown::new();
        let batch = match shutdown.begin_cancel_all() {
            CancelAllRequest::Batch(batch) => batch,
            CancelAllRequest::Terminal => panic!("batch"),
        };
        let _ = shutdown.take_pending_pause();
        batch.complete(Ok(()));
        shutdown.begin_shutdown();
        assert!(shutdown.lifetime().is_cancelled());
        assert!(matches!(
            shutdown.begin_cancel_all(),
            CancelAllRequest::Terminal
        ));
        let waiter = tokio::spawn({
            let shutdown = Arc::clone(&shutdown);
            async move { shutdown.wait_terminal().await }
        });
        tokio::task::yield_now().await;
        shutdown.finish(Err(TerminalFailure::Storage("terminal failed".into())));
        let error = waiter
            .await
            .expect("waiter task finishes")
            .expect_err("terminal observer sees failure");
        assert_eq!(error.to_string(), "session storage error: terminal failed");
    }

    #[test]
    fn terminal_failure_round_trips_error_classes() {
        for failure in [
            TerminalFailure::Closed,
            TerminalFailure::Storage("s".into()),
            TerminalFailure::Failed("f".into()),
            TerminalFailure::Busy("b".into()),
            TerminalFailure::Io {
                kind: std::io::ErrorKind::Other,
                message: "io".into(),
            },
        ] {
            let error = failure.clone().into_error();
            assert_eq!(TerminalFailure::from_error(error), failure);
        }
    }
}
