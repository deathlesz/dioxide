//! One bounded, ordered stream for a session's agent events and transitions.
//!
//! Capacity is reserved before a sequence number is assigned and the record is
//! committed under the same short lock, so cancellation can never strand a
//! number and controls cannot overtake the agent events around them.

#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dx_core::error::ProviderFailure;
use dx_core::event::{AgentEvent, EventEmitter, EventSink};
use dx_core::policy::Mode;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::sync::CancellationToken;

/// How many records may wait in the production session stream.
pub const STREAM_CAPACITY: usize = 256;

/// The identity of one turn in a session's lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TurnId(u64);

impl TurnId {
    pub fn new(value: u64) -> Self {
        Self(value)
    }

    pub fn value(self) -> u64 {
        self.0
    }
}

/// Which producer published an agent event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Root,
    Member { agent: String },
}

/// The provider failure paired with an error event, never serialized into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderFailureMetadata {
    route: &'static str,
    category: ProviderFailure,
}

impl ProviderFailureMetadata {
    fn new(route: &'static str, category: ProviderFailure) -> Self {
        Self { route, category }
    }

    pub fn route(&self) -> &'static str {
        self.route
    }

    pub fn category(&self) -> ProviderFailure {
        self.category
    }
}

/// A neutral session transition that shares the agent event order.
///
/// Display-only terminal messages and request replies stay outside this type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTransition {
    SessionChanged {
        session_id: String,
    },
    HistoryRestored {
        entries: Vec<dx_core::event::HistoryEntry>,
    },
    Rewound {
        entries: Vec<dx_core::event::HistoryEntry>,
        prompt: String,
    },
    ModeChanged {
        mode: Mode,
    },
    /// A user-initiated mode switch, with the mode it left for the divider.
    ModelChanged {
        model: String,
        supports_reasoning: Option<bool>,
    },
    ReasoningEffortChanged {
        effort: dx_core::provider::ReasoningEffort,
    },
    QueueUpdated {
        items: Vec<String>,
        paused: bool,
    },
    SkillLoaded {
        name: String,
        content: String,
        truncated: bool,
    },
    AttachmentAdded {
        id: String,
        path: String,
        media_type: String,
        width: u32,
        height: u32,
        bytes: u64,
    },
    AttachmentRemoved {
        path: String,
    },
    PendingInputRetracted {
        steering: Vec<String>,
        follow_ups: Vec<String>,
    },
    MemberMessage {
        target: String,
        text: String,
    },
    SwarmCard {
        name: String,
        task: String,
    },
    SwarmSnapshot {
        view: super::requests::SwarmView,
    },
    ProcessProgress {
        process_id: String,
        chunk: String,
        truncated: bool,
        reset: bool,
    },
    /// Running process rows in the session's current process table.
    Processes {
        processes: Vec<dx_tools::ProcessSnapshot>,
    },
}

/// What one ordered record carries.
#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    Agent {
        event: Box<AgentEvent>,
        origin: Origin,
        failure: Option<ProviderFailureMetadata>,
    },
    Transition(SessionTransition),
}

/// One record in a session's ordered stream.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionEvent {
    pub seq: u64,
    pub epoch: u64,
    pub turn: Option<TurnId>,
    pub kind: EventKind,
}

struct Stream {
    sender: mpsc::Sender<SessionEvent>,
    next_seq: Mutex<u64>,
    /// Members currently waiting for stream capacity, for actor-level
    /// backpressure tests. Never touched in production builds.
    #[cfg(test)]
    member_waiting: Arc<AtomicUsize>,
}

#[cfg(test)]
struct MemberWaitGuard(Arc<AtomicUsize>);

#[cfg(test)]
impl MemberWaitGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

#[cfg(test)]
impl Drop for MemberWaitGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Where a publisher's immutable epoch comes from.
///
/// The base publisher shares one epoch cell with its clones so a successful
/// session switch can advance the epoch for background session emitters too;
/// publishers created by `scoped`, `turn`, or `member` carry a fixed epoch.
#[derive(Clone)]
enum EpochSource {
    Fixed(u64),
    Shared(Arc<AtomicU64>),
}

impl EpochSource {
    fn get(&self) -> u64 {
        match self {
            Self::Fixed(epoch) => *epoch,
            Self::Shared(epoch) => epoch.load(Ordering::SeqCst),
        }
    }
}

/// The bounded publisher behind one scope of a session stream.
///
/// Cloning shares the sender and sequence lock while the epoch, optional turn
/// ID, and origin remain immutable metadata for that emitter. The base
/// publisher shares an epoch cell so a session switch advances every inherited
/// background metadata together.
#[derive(Clone)]
pub struct Publisher {
    stream: Arc<Stream>,
    epoch: EpochSource,
    turn: Option<TurnId>,
    origin: Origin,
}

impl std::fmt::Debug for Publisher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Publisher")
            .field("epoch", &self.epoch.get())
            .field("turn", &self.turn)
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

impl Publisher {
    /// Open a bounded stream with an explicit capacity.
    ///
    /// # Panics
    ///
    /// Panics when `capacity` is zero, like [`mpsc::channel`].
    pub fn open(capacity: usize) -> (Self, mpsc::Receiver<SessionEvent>) {
        let (sender, receiver) = mpsc::channel(capacity);

        (
            Self {
                stream: Arc::new(Stream {
                    sender,
                    next_seq: Mutex::new(1),
                    #[cfg(test)]
                    member_waiting: Arc::new(AtomicUsize::new(0)),
                }),
                epoch: EpochSource::Shared(Arc::new(AtomicU64::new(1))),
                turn: None,
                origin: Origin::Root,
            },
            receiver,
        )
    }

    /// Open a production-size session stream.
    pub fn session() -> (Self, mpsc::Receiver<SessionEvent>) {
        Self::open(STREAM_CAPACITY)
    }

    /// The epoch this publisher stamps on its records.
    pub fn epoch(&self) -> u64 {
        self.epoch.get()
    }

    #[cfg(test)]
    pub(crate) fn member_waiting_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.stream.member_waiting)
    }

    /// Advance the shared epoch once after a successful session switch.
    ///
    /// A fixed publisher is unaffected; the base session publisher is shared
    /// and returns the new epoch.
    pub fn advance_epoch(&self) -> u64 {
        match &self.epoch {
            EpochSource::Fixed(epoch) => *epoch,
            EpochSource::Shared(epoch) => epoch.fetch_add(1, Ordering::SeqCst) + 1,
        }
    }

    /// A publisher over the same stream with immutable scope metadata.
    pub fn scoped(&self, epoch: u64, turn: Option<TurnId>, origin: Origin) -> Self {
        Self {
            stream: Arc::clone(&self.stream),
            epoch: EpochSource::Fixed(epoch),
            turn,
            origin,
        }
    }

    /// A publisher for one turn, rooted in the session's origin.
    pub fn turn(&self, epoch: u64, turn: TurnId) -> Self {
        self.scoped(epoch, Some(turn), Origin::Root)
    }

    /// A publisher for one member's output over the same stream.
    pub fn member(&self, epoch: u64, agent: impl Into<String>) -> Self {
        self.scoped(
            epoch,
            None,
            Origin::Member {
                agent: agent.into(),
            },
        )
    }

    /// A publisher for one member's output at this publisher's current epoch.
    pub fn member_for(&self, agent: impl Into<String>) -> Self {
        let epoch = self.epoch.get();

        self.member(epoch, agent)
    }

    /// Build an emitter scoped to `cancel` over this publisher.
    pub fn emitter(&self, cancel: CancellationToken) -> EventEmitter {
        EventEmitter::from_sink(Arc::new(self.clone()), cancel)
    }

    /// Publish a neutral session transition in the same stream as agent events.
    pub async fn publish_transition(
        &self,
        transition: SessionTransition,
        cancel: &CancellationToken,
    ) -> bool {
        self.send_record(EventKind::Transition(transition), cancel)
            .await
    }

    /// Publish an actor-prepared agent event in this publisher's scope.
    pub async fn publish_agent(&self, event: AgentEvent, cancel: &CancellationToken) -> bool {
        self.send_record(
            EventKind::Agent {
                event: Box::new(event),
                origin: self.origin.clone(),
                failure: None,
            },
            cancel,
        )
        .await
    }

    async fn send_record(&self, kind: EventKind, cancel: &CancellationToken) -> bool {
        // The actor's pause announcement is the one member-pause record for a
        // cancellation; a paused member's own late state report must not
        // duplicate it on a healthy stream.
        let duplicate_member_pause = matches!(self.origin, Origin::Member { .. })
            && matches!(
                &kind,
                EventKind::Agent { event, .. }
                    if matches!(
                        event.as_ref(),
                        AgentEvent::MemberState {
                            status: dx_core::subagent::ChildStatus::Paused,
                            ..
                        }
                    )
            );
        if duplicate_member_pause && cancel.is_cancelled() {
            return false;
        }

        // Cancellation interrupts a blocked reservation, but an immediately
        // available slot still carries an event produced while the turn
        // settles, such as a cancelled tool result or final turn boundary.
        let permit = match self.stream.sender.try_reserve() {
            Ok(permit) => permit,
            Err(TrySendError::Closed(())) => return false,
            Err(TrySendError::Full(())) => {
                #[cfg(test)]
                let _member_wait = matches!(self.origin, Origin::Member { .. })
                    .then(|| MemberWaitGuard::new(Arc::clone(&self.stream.member_waiting)));
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return false,
                    permit = self.stream.sender.reserve() => match permit {
                        Ok(permit) => permit,
                        Err(_) => return false,
                    },
                }
            }
        };

        let mut next = self
            .stream
            .next_seq
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let seq = *next;
        *next += 1;

        permit.send(SessionEvent {
            seq,
            epoch: self.epoch.get(),
            turn: self.turn,
            kind,
        });
        true
    }
}

#[async_trait]
impl EventSink for Publisher {
    async fn publish(
        &self,
        event: AgentEvent,
        failure: Option<(&'static str, ProviderFailure)>,
        cancel: &CancellationToken,
    ) -> bool {
        let kind = EventKind::Agent {
            event: Box::new(event),
            origin: self.origin.clone(),
            failure: failure.map(|(route, category)| ProviderFailureMetadata::new(route, category)),
        };

        self.send_record(kind, cancel).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use dx_core::provider::ReasoningEffort;
    use dx_core::subagent::{
        AgentId, AgentLimits, AgentRegistry, Isolation, MemberCommand, MemberHandle,
        MemberLauncher, SpawnRequest,
    };
    use dx_core::usage::{Decimal, Usage};
    use dx_core::{
        Agent, AgentConfig, AgentError, AgentJournal, CompactionRecord, Conversation, FinishReason,
        JournalError, Message, Mode, ModelAttempt, ModelInfo, Policy, Provider, ProviderError,
        ProviderEvent, ProviderRequest, ProviderStream, ToolCall, ToolContext, ToolRegistry,
        ToolResult, ToolStatus, UsageRecord,
    };
    use dx_tools::BashTool;
    use futures_util::StreamExt;
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn ordered_controls() {
        let (publisher, mut receiver) = Publisher::open(1);
        let turn = TurnId::new(7);
        let root = publisher.turn(4, turn);
        let cancel = CancellationToken::new();
        let emitter = root.emitter(cancel.clone());

        let first = AgentEvent::TurnStarted { turn: 1 };
        assert!(
            emitter.send(first.clone()).await,
            "the agent event takes the slot"
        );

        let interrupted_cancel = CancellationToken::new();
        let mut interrupted = Box::pin(root.publish_transition(
            SessionTransition::SessionChanged {
                session_id: "ses_late".to_owned(),
            },
            &interrupted_cancel,
        ));
        assert!(
            matches!(
                futures_util::poll!(interrupted.as_mut()),
                std::task::Poll::Pending
            ),
            "a full stream blocks the transition reservation"
        );
        interrupted_cancel.cancel();
        assert!(matches!(
            futures_util::poll!(interrupted.as_mut()),
            std::task::Poll::Ready(false)
        ));

        let first_record = receiver.recv().await.expect("first record");
        assert_eq!(first_record.seq, 1);
        assert_eq!(first_record.epoch, 4);
        assert_eq!(first_record.turn, Some(turn));
        assert!(matches!(
            &first_record.kind,
            EventKind::Agent {
                event,
                origin: Origin::Root,
                failure: None
            } if **event == first
        ));

        let session_changed = SessionTransition::SessionChanged {
            session_id: "ses_next".to_owned(),
        };
        assert!(
            root.publish_transition(session_changed.clone(), &cancel)
                .await
        );
        let transition = receiver.recv().await.expect("transition record");
        assert_eq!(
            transition.seq, 2,
            "an interrupted reserve consumes no sequence number"
        );
        assert_eq!(transition.epoch, 4);
        assert_eq!(transition.turn, Some(turn));
        assert_eq!(transition.kind, EventKind::Transition(session_changed));

        let last = AgentEvent::TurnFinished {
            turn: 1,
            reason: dx_core::agent::TurnFinishReason::Stop,
        };
        assert!(emitter.send(last.clone()).await);
        let second_record = receiver.recv().await.expect("last record");
        assert_eq!(second_record.seq, 3);
        assert!(matches!(
            &second_record.kind,
            EventKind::Agent {
                event,
                origin: Origin::Root,
                failure: None
            } if **event == last
        ));
    }

    #[tokio::test]
    async fn cancellation_keeps_final_events_when_the_stream_has_capacity() {
        let (publisher, mut receiver) = Publisher::open(4);
        let turn = TurnId::new(3);
        let scoped = publisher.turn(2, turn);
        let cancel = CancellationToken::new();
        let emitter = scoped.emitter(cancel.clone());
        cancel.cancel();

        let cancelled_tool = AgentEvent::ToolResult {
            call_id: "call-1".to_owned(),
            parent_call_id: None,
            nested_arguments: None,
            tool: "bash".to_owned(),
            status: ToolStatus::Indeterminate,
            content: "cancelled while running".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
        };
        let error = AgentEvent::Error {
            message: "turn cancelled while waiting for the model".to_owned(),
        };
        let finished = AgentEvent::TurnFinished {
            turn: 1,
            reason: dx_core::agent::TurnFinishReason::Cancelled,
        };
        assert!(
            emitter.send(cancelled_tool.clone()).await,
            "an available slot still carries the cancelled tool settlement"
        );
        assert!(
            emitter.send(error.clone()).await,
            "an available slot still carries the cancellation error"
        );
        assert!(
            emitter.send(finished.clone()).await,
            "an available slot still carries the turn boundary"
        );

        let first = receiver.recv().await.expect("tool result record");
        assert!(matches!(
            first.kind,
            EventKind::Agent { event, .. } if *event == cancelled_tool
        ));
        let second = receiver.recv().await.expect("error record");
        assert!(matches!(
            second.kind,
            EventKind::Agent { event, .. } if *event == error
        ));
        let third = receiver.recv().await.expect("finished record");
        assert!(matches!(
            third.kind,
            EventKind::Agent { event, .. } if *event == finished
        ));
    }

    #[tokio::test]
    async fn cancellation_suppresses_a_members_late_pause_announcement() {
        let (publisher, mut receiver) = Publisher::open(4);
        let cancel = CancellationToken::new();
        let emitter = publisher.member(2, "a1").emitter(cancel.clone());
        cancel.cancel();

        assert!(
            !emitter
                .send(AgentEvent::MemberState {
                    agent: "a1".to_owned(),
                    name: None,
                    status: dx_core::subagent::ChildStatus::Paused,
                    queued: false,
                })
                .await,
            "the actor's pause cursor is the member's only pause announcement"
        );
        assert!(
            receiver.try_recv().is_err(),
            "no suppressed event consumes stream capacity"
        );
    }

    #[tokio::test]
    async fn member_output_is_distinguished_from_root_completion() {
        let (publisher, mut receiver) = Publisher::open(2);
        let cancel = CancellationToken::new();
        let root = publisher.turn(3, TurnId::new(1));
        let member = publisher.member(3, "a1");
        let completion = AgentEvent::TurnFinished {
            turn: 1,
            reason: dx_core::agent::TurnFinishReason::Stop,
        };
        let progress = AgentEvent::ToolProgress {
            call_id: "call-1".to_owned(),
            chunk: "working".to_owned(),
            truncated: false,
        };

        assert!(root.emitter(cancel.clone()).send(completion.clone()).await);
        assert!(member.emitter(cancel.clone()).send(progress.clone()).await);

        let first = receiver.recv().await.expect("root record");
        let second = receiver.recv().await.expect("member record");

        assert_eq!(first.seq, 1);
        assert_eq!(second.seq, 2);
        assert_eq!(first.epoch, 3);
        assert_eq!(second.epoch, 3);
        assert_eq!(first.turn, Some(TurnId::new(1)));
        assert_eq!(second.turn, None);
        assert!(matches!(
            first.kind,
            EventKind::Agent {
                event,
                origin: Origin::Root,
                failure: None
            } if *event == completion
        ));
        assert!(matches!(
            &second.kind,
            EventKind::Agent {
                event,
                origin: Origin::Member { agent },
                failure: None
            } if **event == progress && agent == "a1"
        ));
    }

    struct ScriptedProvider {
        steps: Mutex<VecDeque<Vec<ProviderEvent>>>,
    }

    impl ScriptedProvider {
        fn new(steps: Vec<Vec<ProviderEvent>>) -> Self {
            Self {
                steps: Mutex::new(steps.into()),
            }
        }
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            let step = self
                .steps
                .lock()
                .expect("script lock")
                .pop_front()
                .unwrap_or_default();

            Box::pin(futures_util::stream::iter(step.into_iter().map(Ok)))
        }
    }

    #[derive(Default)]
    struct RecordingJournal {
        results: Mutex<Vec<ToolResult>>,
    }

    #[async_trait]
    impl AgentJournal for RecordingJournal {
        async fn record_message(&self, _message: &Message) -> Result<(), JournalError> {
            Ok(())
        }

        async fn record_model_attempt(&self, _attempt: &ModelAttempt) -> Result<(), JournalError> {
            Ok(())
        }

        async fn record_dispatch(&self, _call: &ToolCall) -> Result<(), JournalError> {
            Ok(())
        }

        async fn record_tool_result(&self, result: &ToolResult) -> Result<(), JournalError> {
            self.results
                .lock()
                .expect("result log")
                .push(result.clone());
            Ok(())
        }

        async fn record_usage(
            &self,
            _usage: &UsageRecord,
        ) -> Result<Vec<AgentEvent>, JournalError> {
            Ok(Vec::new())
        }

        async fn record_compaction(&self, _record: &CompactionRecord) -> Result<(), JournalError> {
            Ok(())
        }

        async fn sync(&self) -> Result<(), JournalError> {
            Ok(())
        }
    }

    fn shell_agent(
        provider: ScriptedProvider,
        processes: Arc<dx_tools::ManagedProcesses>,
        dir: &Path,
        journal: Arc<RecordingJournal>,
    ) -> Agent {
        let mut registry = ToolRegistry::new();
        registry.register(BashTool::new(processes));

        let mut context = ToolContext::new(dir.to_path_buf(), dir.to_path_buf());
        context.mode = Mode::Coding;
        context.default_timeout = Duration::from_secs(10);
        context.max_output_bytes = 4096;

        let mut agent = Agent::new(
            Arc::new(provider),
            Arc::new(registry),
            Policy::new(Mode::Coding),
            AgentConfig::new("test/model", "you are a test agent"),
            context,
        );
        agent.set_journal(journal);

        agent
    }

    fn tool_step(command: &str) -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::ToolCallComplete(ToolCall::new(
                "call-1",
                "bash",
                json!({ "command": command }),
            )),
            ProviderEvent::Finished(FinishReason::ToolCalls),
        ]
    }

    fn finished_step() -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::TextDelta("done".to_owned()),
            ProviderEvent::Finished(FinishReason::Stop),
        ]
    }

    async fn observed_or_turn<T, F>(
        observed: &mut mpsc::UnboundedReceiver<T>,
        run: std::pin::Pin<&mut F>,
        what: &str,
    ) -> T
    where
        F: std::future::Future,
        F::Output: std::fmt::Debug,
    {
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                item = observed.recv() => item.expect("the observer is open"),
                result = run => panic!("the turn ended before {what}: {result:?}"),
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    fn journal_results(journal: &RecordingJournal) -> Vec<ToolResult> {
        journal.results.lock().expect("result log").clone()
    }

    struct ProgressBarrierSink {
        inner: Publisher,
        entered: tokio::sync::mpsc::UnboundedSender<String>,
        completed: tokio::sync::mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl EventSink for ProgressBarrierSink {
        async fn publish(
            &self,
            event: AgentEvent,
            failure: Option<(&'static str, ProviderFailure)>,
            cancel: &CancellationToken,
        ) -> bool {
            let chunk = match &event {
                AgentEvent::ToolProgress { chunk, .. } => Some(chunk.clone()),
                _ => None,
            };

            if let Some(chunk) = &chunk {
                let _ = self.entered.send(chunk.clone());
            }

            let published = self.inner.publish(event, failure, cancel).await;

            if published && let Some(chunk) = chunk {
                let _ = self.completed.send(chunk);
            }

            published
        }
    }

    #[tokio::test]
    async fn shell_progress_waits_for_capacity_and_keeps_split_utf8_through_result() {
        let dir = tempfile::tempdir().expect("temp dir");
        let resume = dir.path().join("resume");
        let finish = dir.path().join("finish");
        let processes = Arc::new(dx_tools::ManagedProcesses::new(4096));
        let journal = Arc::new(RecordingJournal::default());
        let (publisher, mut receiver) = Publisher::open(4);
        let cancel = CancellationToken::new();
        let (entered_tx, mut entered) = mpsc::unbounded_channel();
        let (completed_tx, mut completed) = mpsc::unbounded_channel();
        let probe = Arc::new(ProgressBarrierSink {
            inner: publisher.turn(5, TurnId::new(11)),
            entered: entered_tx,
            completed: completed_tx,
        });
        let emitter = EventEmitter::from_sink(probe, cancel.clone());
        let command = format!(
            "printf 'before\\342'; while [ ! -e '{}' ]; do sleep 0.02; done; \
             printf '\\202\\254tail'; while [ ! -e '{}' ]; do sleep 0.02; done; \
             printf 'after'",
            resume.display(),
            finish.display()
        );
        let agent = shell_agent(
            ScriptedProvider::new(vec![tool_step(&command), finished_step()]),
            Arc::clone(&processes),
            dir.path(),
            Arc::clone(&journal),
        );
        let mut conversation = Conversation::new();

        let records = {
            let mut records = Vec::new();
            let run = agent.run(&mut conversation, &emitter, &cancel);
            tokio::pin!(run);

            let first = observed_or_turn(
                &mut entered,
                run.as_mut(),
                "the shell reporter reaches the sink",
            )
            .await;
            assert_eq!(first, "before", "the first complete UTF-8 prefix reports");
            assert_eq!(receiver.len(), 4, "the bounded stream is full");
            assert!(
                completed.try_recv().is_err(),
                "the reporter cannot pass the full stream"
            );
            assert!(
                matches!(futures_util::poll!(run.as_mut()), std::task::Poll::Pending),
                "the shell reporter is stalled at publication"
            );

            records.push(receiver.recv().await.expect("first queued record"));
            let first_completed = observed_or_turn(
                &mut completed,
                run.as_mut(),
                "capacity releases the first progress report",
            )
            .await;
            assert_eq!(first_completed, "before");

            std::fs::write(&resume, "go").expect("resume the shell");

            let resumed = observed_or_turn(
                &mut entered,
                run.as_mut(),
                "the shell reports its resumed UTF-8",
            )
            .await;
            assert_eq!(resumed, "€tail", "the split character resumes intact");
            assert_eq!(receiver.len(), 4, "the resumed report stalls on capacity");
            assert!(
                completed.try_recv().is_err(),
                "resumed output waits for stream capacity"
            );
            assert!(matches!(
                futures_util::poll!(run.as_mut()),
                std::task::Poll::Pending
            ));

            records.push(receiver.recv().await.expect("second queued record"));
            let resumed_completed = observed_or_turn(
                &mut completed,
                run.as_mut(),
                "capacity releases the resumed report",
            )
            .await;
            assert_eq!(resumed_completed, "€tail");

            std::fs::write(&finish, "go").expect("finish the shell");

            let last = observed_or_turn(
                &mut entered,
                run.as_mut(),
                "the shell reports its final output",
            )
            .await;
            assert_eq!(last, "after");
            assert_eq!(receiver.len(), 4, "the final report stalls on capacity");
            assert!(
                completed.try_recv().is_err(),
                "the final report waits for stream capacity"
            );
            assert!(matches!(
                futures_util::poll!(run.as_mut()),
                std::task::Poll::Pending
            ));

            records.push(receiver.recv().await.expect("third queued record"));
            let last_completed = observed_or_turn(
                &mut completed,
                run.as_mut(),
                "capacity releases the final report",
            )
            .await;
            assert_eq!(last_completed, "after");

            let mut outcome = None;

            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    tokio::select! {
                        record = receiver.recv() => {
                            match record {
                                Some(record) => records.push(record),
                                None => break,
                            }
                        }
                        result = &mut run => {
                            outcome = Some(result);
                            break;
                        }
                    }
                }
            })
            .await
            .expect("draining the stream lets the turn finish");

            let outcome = outcome.expect("the run completed");
            outcome.expect("the turn succeeds");

            while let Ok(record) = receiver.try_recv() {
                records.push(record);
            }

            records
        };

        let seqs: Vec<u64> = records.iter().map(|record| record.seq).collect();
        assert_eq!(seqs, (1..=records.len() as u64).collect::<Vec<_>>());

        let mut progress = String::new();
        let mut progress_seq = Vec::new();
        let mut result_content = None;
        let mut result_seq = None;

        for record in &records {
            assert_eq!(record.epoch, 5);
            assert_eq!(record.turn, Some(TurnId::new(11)));

            let EventKind::Agent {
                event,
                origin: Origin::Root,
                failure: None,
            } = &record.kind
            else {
                panic!("unexpected record kind: {:?}", record.kind);
            };

            match event.as_ref() {
                AgentEvent::ToolProgress { chunk, .. } => {
                    progress.push_str(chunk);
                    progress_seq.push(record.seq);
                }
                AgentEvent::ToolResult {
                    content, status, ..
                } => {
                    assert_eq!(*status, ToolStatus::Ok);
                    result_content = Some(content.clone());
                    result_seq = Some(record.seq);
                }
                _ => {}
            }
        }

        assert_eq!(
            progress, "before€tailafter",
            "the progress is the exact output, split across messages"
        );
        assert!(!progress.contains('\u{FFFD}'));

        let result_seq = result_seq.expect("a tool result event");
        assert!(
            progress_seq.iter().all(|seq| *seq < result_seq),
            "every progress report precedes the result: {progress_seq:?} vs {result_seq}"
        );

        let content = result_content.expect("a tool result event");
        assert!(
            content.ends_with("before€tailafter"),
            "the result carries the full output: {content:?}"
        );

        let results = journal_results(&journal);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, ToolStatus::Ok);
        assert!(
            results[0].content.ends_with("before€tailafter"),
            "{}",
            results[0].content
        );

        let final_results: Vec<_> = conversation
            .messages()
            .iter()
            .flat_map(Message::results)
            .collect();
        assert_eq!(final_results.len(), 1);
        assert_eq!(final_results[0].status, ToolStatus::Ok);

        processes.shutdown().await;
    }

    struct ProbeSink {
        inner: Publisher,
        started: tokio::sync::Notify,
        cancelled: AtomicBool,
    }

    #[async_trait]
    impl EventSink for ProbeSink {
        async fn publish(
            &self,
            event: AgentEvent,
            failure: Option<(&'static str, ProviderFailure)>,
            cancel: &CancellationToken,
        ) -> bool {
            let progress = matches!(event, AgentEvent::ToolProgress { .. });

            if progress {
                self.started.notify_one();
            }

            let published = self.inner.publish(event, failure, cancel).await;

            if progress && !published {
                self.cancelled.store(true, Ordering::SeqCst);
            }

            published
        }
    }

    #[tokio::test]
    async fn shell_progress_cancellation_reaps_child_and_journals_indeterminate() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pid_file = dir.path().join("pid");
        let processes = Arc::new(dx_tools::ManagedProcesses::new(4096));
        let journal = Arc::new(RecordingJournal::default());
        let (publisher, mut receiver) = Publisher::open(4);
        let cancel = CancellationToken::new();
        let probe = Arc::new(ProbeSink {
            inner: publisher.clone(),
            started: tokio::sync::Notify::new(),
            cancelled: AtomicBool::new(false),
        });
        let emitter = EventEmitter::from_sink(probe.clone(), cancel.clone());
        let command = "echo $$ > pid; printf 'blocked-output'; sleep 30";
        let agent = shell_agent(
            ScriptedProvider::new(vec![tool_step(command), finished_step()]),
            Arc::clone(&processes),
            dir.path(),
            Arc::clone(&journal),
        );
        let mut conversation = Conversation::new();

        let run = agent.run(&mut conversation, &emitter, &cancel);
        tokio::pin!(run);

        let started = probe.started.notified();
        tokio::pin!(started);

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = &mut started => {}
                result = &mut run => panic!("the turn ended before shell progress blocked: {result:?}"),
            }
        })
        .await
        .expect("the shell's progress report blocks on the full sink");

        assert!(!probe.cancelled.load(Ordering::SeqCst));
        cancel.cancel();

        let outcome = tokio::time::timeout(Duration::from_secs(5), &mut run)
            .await
            .expect("cancellation releases the turn")
            .expect_err("the turn is cancelled");
        assert!(matches!(outcome, AgentError::Cancelled), "{outcome:?}");
        let cancel_deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        while !probe.cancelled.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < cancel_deadline,
                "cancellation must wake the blocked reporter with false"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let pid: u32 = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&pid_file)
                    && let Ok(pid) = text.trim().parse::<u32>()
                {
                    break pid;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the shell recorded its pid");

        let status = Path::new("/proc").join(pid.to_string());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        while status.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the cancelled shell child was not reaped: pid {pid} still exists"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let results = journal_results(&journal);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, ToolStatus::Indeterminate);
        assert_eq!(results[0].name, "bash");

        let mut records = Vec::new();
        while let Ok(record) = receiver.try_recv() {
            records.push(record);
        }
        assert_eq!(
            records.iter().map(|record| record.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert!(records.iter().all(|record| matches!(
            record.kind,
            EventKind::Agent {
                origin: Origin::Root,
                failure: None,
                ..
            }
        )));
        assert!(records.iter().all(|record| !matches!(
            &record.kind,
            EventKind::Agent { event, .. }
                if matches!(event.as_ref(), AgentEvent::ToolProgress { .. })
        )));

        let next = publisher
            .publish_transition(
                SessionTransition::SessionChanged {
                    session_id: "next".to_owned(),
                },
                &CancellationToken::new(),
            )
            .await;
        assert!(next);
        let record = receiver.recv().await.expect("next record after cancel");
        assert_eq!(
            record.seq, 5,
            "the interrupted reserve consumed no sequence"
        );

        processes.shutdown().await;
    }
    struct UsageThenPendingProvider {
        usage: Usage,
    }

    #[async_trait]
    impl Provider for UsageThenPendingProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            let usage = self.usage.clone();

            Box::pin(
                futures_util::stream::once(async move { Ok(ProviderEvent::Usage(usage)) })
                    .chain(futures_util::stream::pending()),
            )
        }
    }

    struct RecordingLauncher {
        soft_stops: Arc<Mutex<Vec<tokio_util::sync::CancellationToken>>>,
    }

    impl MemberLauncher for RecordingLauncher {
        fn launch(&self, _request: SpawnRequest, mut handle: MemberHandle) {
            let soft_stops = Arc::clone(&self.soft_stops);

            tokio::spawn(async move {
                while let Some(command) = handle.commands.recv().await {
                    if let MemberCommand::Turn { soft_stop, .. } = command {
                        soft_stops.lock().expect("soft stops").push(soft_stop);
                    }
                }
            });
        }
    }

    #[tokio::test]
    async fn swarm_usage_accounting_cancels_with_a_full_capacity_one_stream() {
        let dir = tempfile::tempdir().expect("state dir");
        let paths = crate::state::StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        };
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let journal = Arc::new(
            crate::session::SessionJournal::create(
                &paths,
                dir.path(),
                Some("test/model".to_owned()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .expect("journal"),
        );
        let registry = AgentRegistry::new(AgentLimits::default());
        let soft_stops = Arc::new(Mutex::new(Vec::new()));
        registry.set_launcher(Arc::new(RecordingLauncher {
            soft_stops: Arc::clone(&soft_stops),
        }));
        let binding = Arc::new(Mutex::new(crate::children::SessionBinding {
            id: journal.id().to_string(),
            journal: Some(Arc::clone(&journal)),
        }));
        let (publisher, receiver) = Publisher::open(1);
        let hub_events =
            EventEmitter::from_sink(Arc::new(publisher.clone()), CancellationToken::new());
        let hub = Arc::new(crate::swarm_hub::SwarmHub::new(
            registry.clone(),
            Arc::clone(&binding),
            hub_events,
            Arc::new(Mutex::new(None)),
            false,
            Decimal::parse("1").expect("budget"),
        ));
        journal.set_spend_tap(crate::swarm_hub::WeakSpendTap::tap(&hub));

        let swarm = hub
            .start("account for usage", Decimal::parse("1").expect("budget"))
            .await
            .expect("the swarm starts");
        let mut member = crate::children::tests::request(Isolation::Shared, None);
        member.id = AgentId::new("a1");
        member.session_id = journal.id().to_string();
        member.swarm = Some(swarm);
        registry.register(member).expect("member registers");
        assert_eq!(receiver.len(), 1, "the capacity-one hub stream is full");

        let mut agent = Agent::new(
            Arc::new(UsageThenPendingProvider {
                usage: Usage {
                    cost_usd: Some("2".to_owned()),
                    ..Usage::default()
                },
            }),
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            AgentConfig::new("test/model", "you are a test agent"),
            ToolContext::new(dir.path().to_path_buf(), dir.path().to_path_buf()),
        );
        let journal_trait: Arc<dyn AgentJournal> = Arc::clone(&journal) as Arc<dyn AgentJournal>;
        agent.set_journal(journal_trait);
        let (turn_events, _turn_receiver) = EventEmitter::channel();
        let cancel = CancellationToken::new();
        let mut conversation = Conversation::new();
        let run = agent.run(&mut conversation, &turn_events, &cancel);
        tokio::pin!(run);

        // Wait until the usage record has updated the budget; from there the
        // old implementation blocked inside the hub's publication forever.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if hub.is_exhausted() {
                    break;
                }

                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(5)) => {}
                    result = &mut run => panic!("turn ended before accounting: {result:?}"),
                }
            }
        })
        .await
        .expect("the spend reaches the budget");
        assert_eq!(receiver.len(), 1, "the hub stream was never drained");

        cancel.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(5), &mut run)
            .await
            .expect("cancellation is not blocked by the full hub stream")
            .expect_err("the turn is cancelled");
        assert!(matches!(outcome, AgentError::Cancelled), "{outcome:?}");

        assert_eq!(
            ledger.entries().expect("ledger entries").len(),
            1,
            "the usage ledger append completes before publication"
        );
        assert_eq!(
            receiver.len(),
            1,
            "the capacity-one hub receiver was never drained"
        );

        let journal_text =
            std::fs::read_to_string(paths.journal_path(journal.id().as_str())).expect("journal");
        let kinds: Vec<String> = journal_text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json line"))
            .filter_map(|line| line["kind"].as_str().map(str::to_owned))
            .collect();
        assert!(kinds.iter().any(|kind| kind == "usage"), "{kinds:?}");
        assert!(kinds.iter().any(|kind| kind == "swarm_spend"), "{kinds:?}");

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if soft_stops
                    .lock()
                    .expect("soft stops")
                    .iter()
                    .any(|stop| stop.is_cancelled())
                {
                    break;
                }

                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("exhaustion soft-stops the working member independently of publication");
    }
}
