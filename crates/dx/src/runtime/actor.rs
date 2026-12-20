//! The one actor that owns a live session, its queue, and its turns.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use dx_core::event::{AgentEvent, EventEmitter, UserMessageSource};
use dx_core::notice::ProcessNotice;
use dx_core::policy::Mode;
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::discovery::RuntimeDiscovery;
use super::handle::{Prompt, SessionEvents, SessionHandle, TurnTicket};
use super::open::{
    IdleWake, OpenOptions, ResumeRestrictions, SessionError, compose_session, map_session_error,
    prepare_journal,
};
use super::shutdown::{SessionShutdown, TerminalFailure, TerminalResult};
use super::stream::{Origin, Publisher, STREAM_CAPACITY, SessionTransition, TurnId};
use super::subscriptions::{
    AgentSnapshot, AgentsSnapshot, ContextSnapshot, ProcessesSnapshot, QueueSnapshot,
    TasksSnapshot, WatchHub,
};
use crate::compose::Session;
use crate::driver::mode;
use crate::driver::notices::{NoticeScope, deliver_pending};
use crate::driver::{
    Adoption, Attachments, Queue, ResumePolicyError, TurnContext, Warming, bind_prepared_session,
    commit_prompt_message, journal_failure, prepare_turn, resume_policy, session_has_model,
};
use crate::model_select::ModelPin;
use crate::session::{PauseFailureReceipt, QueuedInput, SessionId, SessionJournal};
use crate::skills::SkillCatalog;
use crate::state::StatePaths;
use crate::usage::UsageLedger;
use dx_tools::{ManagedProcesses, ProcessExit};

/// Bounded command slots; backpressure starts once this many requests wait.
const COMMAND_CAPACITY: usize = 32;

/// Maximum FIFO slots, including the in-flight front. A slot holds one
/// record or a cursor over a domain result. Operations reserve their slots
/// before mutating; once the budget is exhausted, admissions fail with a
/// retryable error instead of growing an unbounded outbox.
pub(super) const PUBLICATION_CAPACITY: usize = 32;

/// One physical outbox slot stays outside normal admission thresholds so a
/// coalesced cancel-all member pause can always be queued while output is
/// saturated.
pub(super) const PAUSE_PUBLICATION_RESERVE: usize = 1;

/// Slots kept back at the start of every turn for its announcement and its
/// settlement records, so an active turn can always publish its outcome even
/// when commands have filled the rest of the publication budget.
const TURN_PUBLICATION_RESERVE: usize = 3;

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedSessionState {
    pub model: String,
    pub route: Option<String>,
    pub session_mode: Mode,
    pub policy_mode: Mode,
    pub reasoning_effort: dx_core::provider::ReasoningEffort,
    pub supports_reasoning: Option<bool>,
    pub context_limit: Option<u64>,
    pub max_output_tokens: Option<u32>,
    pub has_pending_notice: bool,
}

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ObservedDiagnostics {
    pub cancelled_by_user: bool,
    pub wake_pending: bool,
    pub swarm_user_paused: Option<bool>,
    pub discovery_pending: bool,
    pub has_pending_notice: bool,
}

pub(super) enum ActorCommand {
    Submit {
        prompt: Prompt,
        reply: oneshot::Sender<Result<TurnTicket, SessionError>>,
    },
    Steer {
        text: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    Queue {
        text: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    Resume {
        id: SessionId,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    SetMode {
        mode: Mode,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    SetModel {
        pin: ModelPin,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    #[cfg(test)]
    FailNextJournalWrite {
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    #[cfg(test)]
    ObserveState {
        reply: oneshot::Sender<Result<ObservedSessionState, SessionError>>,
    },
    #[cfg(test)]
    ObserveDiagnostics {
        reply: oneshot::Sender<Result<ObservedDiagnostics, SessionError>>,
    },
    #[cfg(test)]
    AbortCatalogTask {
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    #[cfg(test)]
    FailJournalWriteContaining {
        text: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    #[cfg(test)]
    ArmAdmissionPark {
        parked: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    #[cfg(test)]
    ArmAutomaticAdmissionPark {
        parked: oneshot::Sender<()>,
        release: oneshot::Receiver<()>,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    #[cfg(test)]
    HoldJournalWriteContaining {
        text: String,
        reply: oneshot::Sender<Result<Arc<crate::session::WriteHold>, SessionError>>,
    },
    #[cfg(test)]
    TaskWriterForTest {
        reply:
            oneshot::Sender<Result<mpsc::UnboundedSender<crate::spawner::TaskWrite>, SessionError>>,
    },
    #[cfg(test)]
    WatchPendingWriteBarrier {
        reply: oneshot::Sender<Result<watch::Receiver<u64>, SessionError>>,
    },
    #[cfg(test)]
    InjectPressurePublication {
        marker: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    #[cfg(test)]
    WaitForJournalIdle {
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    #[cfg(test)]
    SteerMemberForTest {
        agent: String,
        text: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    #[cfg(test)]
    FailNextWatchdogStop {
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
}

struct PendingTurn {
    id: TurnId,
    finish: Option<oneshot::Sender<Result<dx_core::agent::TurnOutcome, SessionError>>>,
    /// True for an explicit caller submission deferred while discovery settles;
    /// caller-driven sessions still execute it once ready.
    explicit: bool,
    images: Vec<dx_core::content::ImageInput>,
}

struct TurnSpec {
    id: TurnId,
    text: String,
    images: Vec<dx_core::content::ImageInput>,
    source: UserMessageSource,
    announce: bool,
    finish: Option<oneshot::Sender<Result<dx_core::agent::TurnOutcome, SessionError>>>,
}

/// A record waiting for bounded stream capacity, with the immutable epoch it
/// was committed in captured in its scoped publisher.
enum PendingPublication {
    Batch {
        publisher: Publisher,
        events: Box<dyn Iterator<Item = AgentEvent> + Send>,
    },
    Transition {
        publisher: Publisher,
        transition: SessionTransition,
    },
    Agent {
        publisher: Publisher,
        event: Box<AgentEvent>,
    },
    Pause {
        publisher: Publisher,
        events: Arc<[AgentEvent]>,
    },
}

impl PendingPublication {
    fn transition(publisher: &Publisher, epoch: u64, transition: SessionTransition) -> Self {
        Self::Transition {
            publisher: publisher.scoped(epoch, None, Origin::Root),
            transition,
        }
    }

    fn agent(publisher: &Publisher, epoch: u64, event: AgentEvent) -> Self {
        Self::Agent {
            publisher: publisher.scoped(epoch, None, Origin::Root),
            event: Box::new(event),
        }
    }

    fn turn_transition(publisher: Publisher, transition: SessionTransition) -> Self {
        Self::Transition {
            publisher,
            transition,
        }
    }

    fn turn_agent(publisher: Publisher, event: AgentEvent) -> Self {
        Self::Agent {
            publisher,
            event: Box::new(event),
        }
    }

    async fn publish(self, cancel: CancellationToken) -> bool {
        match self {
            Self::Batch { publisher, events } => {
                for event in events {
                    if !publisher.publish_agent(event, &cancel).await {
                        return false;
                    }
                }
                true
            }
            Self::Transition {
                publisher,
                transition,
            } => publisher.publish_transition(transition, &cancel).await,
            Self::Agent { publisher, event } => publisher.publish_agent(*event, &cancel).await,
            Self::Pause { publisher, events } => {
                for event in events.iter() {
                    if !publisher.publish_agent(event.clone(), &cancel).await {
                        return false;
                    }
                }
                true
            }
        }
    }
}

type PublicationFuture = Pin<Box<dyn Future<Output = bool> + Send>>;

/// Bounded outbox for actor-created records. Its front future is retained
/// across select iterations so a cancelled branch never loses the record's
/// position behind an in-flight agent publication.
struct Publications {
    items: VecDeque<PendingPublication>,
    flushing: Option<PublicationFuture>,
    /// True while the publication future in `flushing` is a pause cursor, so
    /// completing it can release the registry's work-admission gate.
    flushing_pause: bool,
    turn_reserved: usize,
}

impl Publications {
    fn new() -> Self {
        Self {
            items: VecDeque::new(),
            flushing: None,
            flushing_pause: false,
            turn_reserved: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty() && self.flushing.is_none()
    }

    fn used(&self) -> usize {
        self.items.len() + usize::from(self.flushing.is_some()) + self.turn_reserved
    }

    fn available(&self) -> usize {
        PUBLICATION_CAPACITY.saturating_sub(self.used() + PAUSE_PUBLICATION_RESERVE)
    }

    fn has_space(&self, slots: usize) -> bool {
        self.available() >= slots
    }

    fn reserve_turn(&mut self) -> bool {
        // Every source must clear the same threshold. Otherwise a direct turn
        // or wake could overtake a queued turn waiting for its consumption
        // update. Allow for that update and one committed-notice cursor.
        if self.has_space(TURN_PUBLICATION_RESERVE + 2) {
            self.turn_reserved = TURN_PUBLICATION_RESERVE;
            true
        } else {
            false
        }
    }

    fn finish_turn(&mut self) {
        self.turn_reserved = 0;
    }

    fn push_available(&mut self, publication: PendingPublication) {
        assert!(
            self.available() >= 1,
            "publication budget must be reserved before mutation"
        );
        self.items.push_back(publication);
    }

    fn push_turn(&mut self, publication: PendingPublication) {
        assert!(
            self.turn_reserved > 0,
            "turn publication reserve must be held"
        );
        self.turn_reserved -= 1;
        self.items.push_back(publication);
    }

    /// Queue one coalesced pause publication in the physical slot kept outside
    /// normal admission thresholds. The settled event list is immutable once
    /// queued: a later pause is a separate cursor behind any intervening records.
    ///
    /// Accounts for outstanding turn reservations as well as the pending front.
    fn push_pause(&mut self, publisher: Publisher, epoch: u64, events: Vec<AgentEvent>) -> bool {
        if self.used() >= PUBLICATION_CAPACITY {
            return false;
        }

        self.items.push_back(PendingPublication::Pause {
            publisher: publisher.scoped(epoch, None, Origin::Root),
            events: Arc::from(events),
        });
        true
    }

    fn push_failure(&mut self, publication: PendingPublication) {
        if self.turn_reserved > 0 {
            self.push_turn(publication);
        } else {
            self.push_available(publication);
        }
    }

    fn clear(&mut self) {
        self.items.clear();
        self.flushing = None;
        self.flushing_pause = false;
        self.turn_reserved = 0;
    }

    async fn flush_front(&mut self, cancel: CancellationToken) -> bool {
        if self.flushing.is_none() {
            let Some(front) = self.items.pop_front() else {
                return std::future::pending().await;
            };
            self.flushing_pause = matches!(&front, PendingPublication::Pause { .. });
            self.flushing = Some(Box::pin(async move { front.publish(cancel).await }));
        }

        match self.flushing.as_mut() {
            Some(future) => future.as_mut().await,
            None => false,
        }
    }

    /// Complete the front publication and report whether it was a pause
    /// announcement whose work-admission gate can now be released.
    fn complete_front(&mut self) -> bool {
        let was_pause = self.flushing_pause;
        self.flushing_pause = false;
        self.flushing = None;
        was_pause
    }

    /// The retained front future resumes this cursor at the exact event
    /// that was waiting for capacity when another select arm won.
    fn push_batch(
        &mut self,
        publisher: &Publisher,
        epoch: u64,
        events: impl Iterator<Item = AgentEvent> + Send + 'static,
    ) {
        let mut events = events.peekable();
        if events.peek().is_some() {
            self.push_available(PendingPublication::Batch {
                publisher: publisher.scoped(epoch, None, Origin::Root),
                events: Box::new(events),
            });
        }
    }

    fn push_warnings(
        &mut self,
        publisher: &Publisher,
        epoch: u64,
        warnings: impl Iterator<Item = String> + Send + 'static,
    ) {
        self.push_batch(
            publisher,
            epoch,
            warnings.map(|message| AgentEvent::Warning { message }),
        );
    }
}

struct ActorState {
    session: Session,
    paths: StatePaths,
    project_root: PathBuf,
    ledger: Arc<UsageLedger>,
    queue: Queue,
    attachments: Attachments,
    warming: Warming,
    reported_journal_failure: bool,
    publisher: Publisher,
    pending_publications: Publications,
    session_cancel: CancellationToken,
    shutdown: Arc<SessionShutdown>,
    pause_rx: watch::Receiver<u64>,
    session_id: String,
    idle_wake: IdleWake,
    wake_on_finish: bool,
    notify_on_exit: bool,
    process_exits: broadcast::Receiver<ProcessExit>,
    process_notices: Vec<ProcessNotice>,
    wake_pending: bool,
    process_changes: watch::Receiver<u64>,
    agent_changes: Option<watch::Receiver<u64>>,
    task_changes: Option<watch::Receiver<u64>>,
    discovery: RuntimeDiscovery,
    resume_restrictions: ResumeRestrictions,
    watches: Arc<WatchHub>,
    next_turn: u64,
    pending_queued: HashMap<String, PendingTurn>,
    #[cfg(test)]
    admission_park: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    #[cfg(test)]
    automatic_admission_park: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    retired: Option<RetiredJournal>,
    terminal_failure: Option<TerminalFailure>,
    wake: Option<Arc<Notify>>,
    command_rx: mpsc::Receiver<ActorCommand>,
}

/// Only a dispatched write whose caller was cancelled can outlive a switch.
/// Keep at most one finalizer, joined before the next open or terminal result.
enum RetiredJournal {
    Pending(tokio::task::JoinHandle<Result<(), RetirementFailure>>),
    Failed(RetirementFailure),
}

struct RetirementFailure {
    error: TerminalFailure,
    receipt: Option<PauseFailureReceipt>,
}

async fn finalize_journal(
    journal: Arc<SessionJournal>,
    reported_by_turn: bool,
) -> Result<(), RetirementFailure> {
    dx_core::metrics::flush_sink(Some(journal.metrics_sink())).await;
    journal.wait_for_pending_writes().await;
    let Err(error) = journal.sync().await else {
        return Ok(());
    };
    let receipt = match &error {
        SessionError::Failed(cause) if journal.failure() == Some(cause.as_str()) => {
            if reported_by_turn {
                return Ok(());
            }
            Some(journal.pause_failure_receipt())
        }
        _ => None,
    };
    Err(RetirementFailure {
        error: TerminalFailure::from_error(error),
        receipt,
    })
}

enum IdleEvent {
    Command(Option<ActorCommand>),
    Publication(bool),
    ProcessExit(Result<ProcessExit, broadcast::error::RecvError>),
    Watch,
    Pause,
    Wake,
    Discovery,
    Shutdown,
}

fn reply<T>(reply: oneshot::Sender<Result<T, SessionError>>, result: Result<T, SessionError>) {
    let _ = reply.send(result);
}

fn allocate_turn_id(next: &mut u64) -> TurnId {
    *next = next.saturating_add(1);
    TurnId::new(*next)
}

fn publication_busy() -> SessionError {
    SessionError::Busy("the session event stream is backed up; drain events and retry".into())
}

fn queued_pause_error(closed: bool) -> SessionError {
    if closed {
        SessionError::Closed
    } else {
        SessionError::Busy("the queue was paused before the queued prompt could run".into())
    }
}

fn fail_pending_queued(
    pending_queued: &mut HashMap<String, PendingTurn>,
    error: impl Fn() -> SessionError,
) {
    for (_, pending) in pending_queued.drain() {
        if let Some(finish) = pending.finish {
            let _ = finish.send(Err(error()));
        }
    }
}

/// Pause an execution queue as one operation: resolve every accepted ticket,
/// optionally journal the pause, and publish replacement queue state through
/// the turn's reserved publication slots.
struct QueueFailure<'a> {
    session: &'a Session,
    queue: &'a mut Queue,
    pending_queued: &'a mut HashMap<String, PendingTurn>,
    pending_publications: &'a mut Publications,
    publisher: &'a Publisher,
    turn_publisher: Option<&'a Publisher>,
    watches: &'a WatchHub,
    reported_journal_failure: &'a mut bool,
}

impl QueueFailure<'_> {
    async fn pause_and_fail(
        self,
        current: Option<(String, SessionError)>,
        generic: impl Fn() -> SessionError,
        persist_pause: bool,
        error_event: Option<String>,
    ) {
        let QueueFailure {
            session,
            queue,
            pending_queued,
            pending_publications,
            publisher,
            turn_publisher,
            watches,
            reported_journal_failure,
        } = self;
        queue.pause();

        let mut current = current;
        for (id, pending) in pending_queued.drain() {
            let Some(finish) = pending.finish else {
                continue;
            };
            let error = if current
                .as_ref()
                .is_some_and(|(current_id, _)| current_id == &id)
            {
                current
                    .take()
                    .expect("the matching ticket is still pending")
                    .1
            } else {
                generic()
            };
            let _ = finish.send(Err(error));
        }

        if persist_pause
            && let Some(journal) = &session.journal
            && let Err(pause_error) = journal.queue_paused(true).await
        {
            let failure = journal_failure(session, queue, reported_journal_failure);
            let message = match failure {
                Some(failure) => format!("Session writes are blocked: {}", failure.cause),
                None => format!("cannot pause the queue: {pause_error}"),
            };
            let publication = match turn_publisher {
                Some(turn_publisher) => PendingPublication::turn_agent(
                    turn_publisher.clone(),
                    AgentEvent::Error { message },
                ),
                None => {
                    let epoch = publisher.epoch();
                    PendingPublication::agent(publisher, epoch, AgentEvent::Error { message })
                }
            };
            pending_publications.push_failure(publication);
        }

        if let Some(message) = error_event {
            let publication = match turn_publisher {
                Some(turn_publisher) => PendingPublication::turn_agent(
                    turn_publisher.clone(),
                    AgentEvent::Error { message },
                ),
                None => {
                    let epoch = publisher.epoch();
                    PendingPublication::agent(publisher, epoch, AgentEvent::Error { message })
                }
            };
            pending_publications.push_failure(publication);
        }

        let epoch = publisher.epoch();
        let transition = queue_transition(queue, watches, epoch);
        let publication = match turn_publisher {
            Some(turn_publisher) => {
                PendingPublication::turn_transition(turn_publisher.clone(), transition)
            }
            None => PendingPublication::transition(publisher, epoch, transition),
        };
        pending_publications.push_failure(publication);
    }
}

fn queue_transition(queue: &Queue, watches: &WatchHub, epoch: u64) -> SessionTransition {
    let items = queue.texts();
    let paused = queue.paused();

    watches.publish_queue(
        epoch,
        QueueSnapshot {
            items: items.clone(),
            paused,
        },
        false,
    );

    SessionTransition::QueueUpdated { items, paused }
}

async fn queue_add_journal(
    session: &Session,
    id: String,
    text: String,
) -> Result<(), SessionError> {
    if let Some(journal) = &session.journal {
        journal.queue_add(id, text).await.map_err(|error| {
            map_session_error("could not record the queued follow-up".into(), error)
        })
    } else {
        Ok(())
    }
}

/// Settle one coalesced cancel-all pause request: pause and journal members,
/// append their announcements as an immutable cursor, then complete the
/// claimed batch once with the operation's own result. Publication waits on
/// stream capacity independently.
async fn settle_pause_if_requested(
    session: &Session,
    pending_publications: &mut Publications,
    publisher: &Publisher,
    shutdown: &SessionShutdown,
) {
    let Some(batch) = shutdown.take_pending_pause() else {
        return;
    };

    let result = settle_members_for_user_pause(session, pending_publications, publisher).await;
    let receipt = match (&result, &session.journal) {
        (Err(TerminalFailure::Failed(cause)), Some(journal))
            if journal.failure() == Some(cause.as_str()) =>
        {
            Some(journal.pause_failure_receipt())
        }
        _ => None,
    };
    batch.complete_with_receipt(result, receipt);
}

async fn settle_members_for_user_pause(
    session: &Session,
    pending_publications: &mut Publications,
    publisher: &Publisher,
) -> TerminalResult {
    let Some(agents) = &session.agents else {
        return check_journal_health(session);
    };

    // Normal admissions always leave PAUSE_PUBLICATION_RESERVE free. Only
    // this actor consumes it. Until that cursor drains, the registry rejects
    // both registration and wake, and restored members start idle. Repeated
    // cancellations therefore have no new work to pause.
    if agents.registry.work_admission_paused() {
        return check_journal_health(session);
    }
    assert!(pending_publications.used() < PUBLICATION_CAPACITY);
    let paused = agents.pause_members_for_user_collecting().await;
    let (events, error) = paused.into_parts();
    let events = events.collect::<Vec<_>>();
    if events.is_empty() {
        // A concurrent final report can supersede every tentative pause.
        agents.registry.release_work_admission();
    } else {
        assert!(pending_publications.push_pause(publisher.clone(), publisher.epoch(), events));
    }

    if let Some(error) = error {
        return Err(TerminalFailure::from_error(error));
    }

    check_journal_health(session)
}

fn check_journal_health(session: &Session) -> TerminalResult {
    let Some(journal) = session.journal.as_ref() else {
        return Ok(());
    };
    let Some(failure) = journal.failure().map(str::to_owned) else {
        return Ok(());
    };
    Err(TerminalFailure::Failed(failure))
}

fn release_pause_work_gate(session: &Session) {
    if let Some(agents) = &session.agents {
        agents.registry.release_work_admission();
    }
}

/// Queue a natural process exit's display status and bounded notice.
///
/// Returns whether an exit notice was queued for the model. A status still
/// reaches the stream for an explicitly stopped process, while only natural
/// exits of the current session produce a notice.
fn queue_process_exit(
    processes: &ManagedProcesses,
    notices: &mut Vec<ProcessNotice>,
    pending: &mut Publications,
    publisher: &Publisher,
    epoch: u64,
    exit: ProcessExit,
) -> bool {
    if !processes.is_current_exit(&exit) {
        return false;
    }

    let process_id = exit.snapshot.id.clone();
    pending.push_available(PendingPublication::agent(
        publisher,
        epoch,
        AgentEvent::ProcessStatus {
            process_id: process_id.clone(),
            state: exit.snapshot.state,
            exit_code: exit.snapshot.exit_code,
        },
    ));

    if exit.requested {
        return false;
    }

    let tail = processes
        .output(&process_id)
        .map(|(text, _truncated, _total)| ProcessNotice::tail(&text))
        .unwrap_or_default();

    notices.push(ProcessNotice {
        process_id,
        command: exit.snapshot.command,
        state: exit.snapshot.state.as_str().to_owned(),
        exit_code: exit.snapshot.exit_code,
        signal: exit.snapshot.signal,
        elapsed_ms: exit.snapshot.elapsed_ms,
        total_bytes: exit.snapshot.total_bytes,
        truncated: exit.snapshot.truncated,
        output_tail: tail,
    });

    true
}

async fn wait_optional_change(receiver: &mut Option<watch::Receiver<u64>>) {
    match receiver {
        Some(receiver) => {
            if receiver.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
        None => std::future::pending::<()>().await,
    }
}

async fn wait_change(receiver: &mut watch::Receiver<u64>) {
    if receiver.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// Publish watch snapshots for domains that currently have subscribers.
fn publish_watches(
    session: &Session,
    queue: &Queue,
    watches: &WatchHub,
    epoch: u64,
    session_id: &str,
) {
    let force = watches.take_refresh();

    if watches.queue_subscribed() {
        watches.publish_queue(
            epoch,
            QueueSnapshot {
                items: queue.texts(),
                paused: queue.paused(),
            },
            force,
        );
    }
    if watches.processes_subscribed() {
        watches.publish_processes(
            epoch,
            ProcessesSnapshot {
                processes: session.processes.list(),
            },
            force,
        );
    }
    if watches.agents_subscribed() {
        let agents = session
            .agents
            .as_ref()
            .map(|state| {
                state
                    .registry
                    .snapshots()
                    .into_iter()
                    .map(|snapshot| AgentSnapshot {
                        id: snapshot.id.to_string(),
                        name: snapshot.name,
                        role: snapshot.role,
                        status: snapshot.status,
                        queued: snapshot.queued,
                        model: snapshot.model,
                        turns: snapshot.turns,
                        steps: snapshot.steps,
                        swarm: snapshot.swarm,
                    })
                    .collect()
            })
            .unwrap_or_default();

        watches.publish_agents(epoch, AgentsSnapshot { agents }, force);
    }
    if watches.tasks_subscribed() {
        let tasks = session
            .tasks
            .as_ref()
            .map(|tasks| tasks.graph().tasks().to_vec())
            .unwrap_or_default();

        watches.publish_tasks(epoch, TasksSnapshot { tasks }, force);
    }
    if watches.context_subscribed() {
        watches.publish_context(
            epoch,
            ContextSnapshot {
                session_id: Some(session_id.to_owned()),
                model: session.agent.model().to_owned(),
                route: session_has_model(session).then(|| session.selected_route().id().to_owned()),
                mode: session.mode,
                reasoning_effort: session.agent.reasoning_effort(),
                context_limit: session.agent.config().model.context_limit,
            },
            force,
        );
    }
}

/// Open one session actor and return its controller and event receiver.
pub(super) async fn open(
    options: OpenOptions,
) -> Result<(SessionHandle, SessionEvents), SessionError> {
    open_with_capacity(options, STREAM_CAPACITY).await
}

pub(super) async fn open_with_capacity(
    mut options: OpenOptions,
    capacity: usize,
) -> Result<(SessionHandle, SessionEvents), SessionError> {
    let prepared = prepare_journal(&mut options).await?;
    let mut warnings = prepared.warnings.clone();
    warnings.extend(options.settings.warnings.iter().cloned());
    warnings.extend(options.services.instructions.warnings.iter().cloned());

    let catalog = match &options.services.catalog {
        Some(catalog) => Arc::clone(catalog),
        None => {
            let roots = options.settings.skill_roots.clone();
            let discovered = tokio::task::spawn_blocking(move || SkillCatalog::discover(&roots))
                .await
                .map_err(|error| {
                    SessionError::Storage(format!(
                        "skill discovery task stopped unexpectedly: {error}"
                    ))
                })?;

            Arc::new(discovered)
        }
    };
    warnings.extend(catalog.warnings().iter().cloned());

    let (publisher, receiver) = Publisher::open(capacity);
    let shutdown = SessionShutdown::new();
    let session_cancel = shutdown.lifetime().clone();
    let base_emitter = EventEmitter::from_sink(Arc::new(publisher.clone()), session_cancel.clone());
    let mut session = compose_session(
        &options,
        &prepared,
        Some(catalog),
        publisher.clone(),
        base_emitter.clone(),
    )
    .await?;
    let discovery = RuntimeDiscovery::start(&mut session).await;

    let session_id = prepared.journal.id().to_string();
    let project_root = options.settings.root.path.clone();
    let ledger = Arc::clone(&options.services.ledger);
    let max_image_encoded_bytes = options.settings.max_image_encoded_bytes;
    let warming = Warming::new(options.settings.warming.clone());
    let idle_wake = options.capabilities.idle_wake;
    let wake_on_finish = options.settings.agents.wake_on_finish;
    let notify_on_exit = options.settings.notify_on_exit;
    let resume_restrictions = options.capabilities.resume;
    let paths = options.paths.clone();

    let (queued, queue_paused, attachments) = match prepared.loaded.as_ref() {
        Some(loaded) => (
            loaded.queued.clone(),
            loaded.queue_paused,
            loaded.attachments.clone(),
        ),
        None => (Vec::new(), false, Vec::new()),
    };
    let mut attachment_state = Attachments::new(max_image_encoded_bytes);
    attachment_state.replace_pending(attachments);

    let wake = if idle_wake == IdleWake::Automatic && wake_on_finish {
        session.agents.as_ref().map(|agents| {
            let wake = Arc::new(Notify::new());
            crate::driver::attach_idle_wake(agents, Arc::clone(&wake));
            wake
        })
    } else {
        None
    };
    let process_exits = session.processes.subscribe_exits();
    let process_changes = session.processes.subscribe_changes();
    let agent_changes = session
        .agents
        .as_ref()
        .map(|state| state.registry.subscribe_changes());
    let task_changes = session
        .tasks
        .as_ref()
        .map(|tasks| tasks.subscribe_changes());

    let mut next_turn = 0;
    let mut pending_queued = HashMap::new();
    for item in &queued {
        let id = allocate_turn_id(&mut next_turn);
        pending_queued.insert(
            item.id.clone(),
            PendingTurn {
                id,
                finish: None,
                explicit: false,
                images: Vec::new(),
            },
        );
    }

    let watches = Arc::new(WatchHub::new(publisher.epoch()));
    let (command_tx, command_rx) = mpsc::channel(COMMAND_CAPACITY);
    let warnings: Arc<[String]> = warnings.into();
    let handle = SessionHandle::new(
        command_tx,
        Arc::clone(&watches),
        Arc::clone(&warnings),
        Arc::clone(&shutdown),
        #[cfg(test)]
        &publisher,
        #[cfg(test)]
        process_exits.resubscribe(),
    );
    #[cfg(test)]
    let handle = {
        let mut handle = handle;
        handle.root_notices = session
            .agents
            .as_ref()
            .map(|state| state.registry.notices_for(&dx_core::AgentId::root()));
        handle
    };
    let events = SessionEvents::new(receiver, Arc::clone(&shutdown));
    let pause_rx = shutdown.subscribe_pause_requests();
    let mut state = ActorState {
        session,
        paths,
        project_root,
        ledger,
        queue: Queue::new(queued, queue_paused),
        attachments: attachment_state,
        warming,
        reported_journal_failure: false,
        publisher,
        pending_publications: Publications::new(),
        session_cancel,
        shutdown,
        pause_rx,
        session_id,
        idle_wake,
        wake_on_finish,
        notify_on_exit,
        process_exits,
        process_notices: Vec::new(),
        wake_pending: false,
        process_changes,
        agent_changes,
        task_changes,
        discovery,
        resume_restrictions,
        watches,
        next_turn,
        pending_queued,
        #[cfg(test)]
        admission_park: None,
        #[cfg(test)]
        automatic_admission_park: None,
        retired: None,
        terminal_failure: None,
        wake,
        command_rx,
    };
    let initial = PendingPublication::transition(
        &state.publisher,
        state.publisher.epoch(),
        SessionTransition::SessionChanged {
            session_id: state.session_id.clone(),
        },
    );
    state.pending_publications.push_available(initial);

    tokio::spawn(run_actor(state));

    Ok((handle, events))
}

async fn run_actor(mut state: ActorState) {
    loop {
        if state.session_cancel.is_cancelled() || state.command_rx.is_closed() {
            break;
        }

        // A pause request outranks queued turns, automatic wakeups and normal
        // command traffic while the lifetime is live.
        if state.shutdown.pause_pending() {
            state.settle_pause_request().await;
            continue;
        }

        if state.discovery.has_ready() && state.discovery_fits() {
            state.resolve_discovery().await;
            continue;
        }

        if !state.discovery.pending() {
            if let Some(spec) = state.take_queued_turn().await {
                state.wake_pending = false;
                state.run_turn_and_commands(spec).await;
                continue;
            }

            if state.idle_wake == IdleWake::Automatic
                && state.wake_pending
                && !state.shutdown.is_suppressed()
                && state.deliver_automatic_wake().await
            {
                continue;
            }
        }

        let event = {
            let ActorState {
                command_rx,
                watches,
                session_cancel,
                pending_publications,
                process_exits,
                process_changes,
                agent_changes,
                task_changes,
                discovery,
                wake,
                pause_rx,
                ..
            } = &mut state;
            let has_pending = !pending_publications.is_empty();
            let can_process_exit = pending_publications.has_space(1);
            let publication = async {
                pending_publications
                    .flush_front((*session_cancel).clone())
                    .await
            };
            let watches_changed = watches.notify.notified();
            let process_changed = wait_change(process_changes);
            let agent_changed = wait_optional_change(agent_changes);
            let task_changed = wait_optional_change(task_changes);
            let has_discovery = discovery.has_receivers();
            let discovery_changed = discovery.wait_ready();
            let pause_changed = pause_rx.changed();
            let shutdown = session_cancel.cancelled();
            let agent_wake = async {
                match wake.as_ref() {
                    Some(wake) if matches!(wake, _) => wake.notified().await,
                    _ => std::future::pending().await,
                }
            };

            tokio::select! {
                biased;
                () = shutdown => IdleEvent::Shutdown,
                sent = publication, if has_pending => IdleEvent::Publication(sent),
                exit = process_exits.recv(), if can_process_exit => IdleEvent::ProcessExit(exit),
                () = discovery_changed, if has_discovery => IdleEvent::Discovery,
                _ = pause_changed => IdleEvent::Pause,
                command = command_rx.recv() => IdleEvent::Command(command),
                () = watches_changed => IdleEvent::Watch,
                () = process_changed => IdleEvent::Watch,
                () = agent_changed => IdleEvent::Watch,
                () = task_changed => IdleEvent::Watch,
                () = agent_wake => IdleEvent::Wake,
            }
        };

        match event {
            IdleEvent::Command(Some(command)) => state.handle_idle_command(command).await,
            IdleEvent::Command(None) | IdleEvent::Shutdown => break,
            IdleEvent::Publication(sent) => {
                if sent {
                    if state.pending_publications.complete_front() {
                        release_pause_work_gate(&state.session);
                    }
                } else {
                    break;
                }
            }
            IdleEvent::ProcessExit(result) => state.handle_process_exit(result).await,
            IdleEvent::Discovery => {
                if state.discovery.has_ready() && state.discovery_fits() {
                    state.resolve_discovery().await;
                }
            }
            IdleEvent::Pause => state.settle_pause_request().await,
            IdleEvent::Watch => state.publish_watches_now(),
            IdleEvent::Wake => {
                #[cfg(test)]
                state.watches.wake_observed.notify_one();
                state.wake_pending = true;
            }
        }
    }

    let shutdown = Arc::clone(&state.shutdown);
    let result = state.cleanup().await;
    drop(state);
    shutdown.finish(result);
}

impl ActorState {
    async fn settle_pause_request(&mut self) {
        settle_pause_if_requested(
            &self.session,
            &mut self.pending_publications,
            &self.publisher,
            &self.shutdown,
        )
        .await;
    }

    async fn cleanup(&mut self) -> TerminalResult {
        self.shutdown.begin_shutdown();
        fail_pending_queued(&mut self.pending_queued, || SessionError::Closed);
        let pending_pause = self.shutdown.take_pending_pause();
        self.pending_publications.clear();

        // Cleanup makes a best effort through every stage and retains the first
        // meaningful failure for the shared terminal result, including a
        // previously observed retirement failure promised to terminal callers.
        let mut failure: Option<TerminalFailure> = self.terminal_failure.take();

        self.discovery.shutdown().await;
        self.warming.reset().await;
        let mcp_warnings = self.session.mcp.stop_all().await;
        if failure.is_none() && !mcp_warnings.is_empty() {
            failure = Some(TerminalFailure::Failed(format!(
                "cannot stop MCP servers: {}",
                mcp_warnings.join("; ")
            )));
        }

        // Stop the owned swarm watchdog and join its existing step before
        // detaching journal ownership or taking the final sync.
        if let Some(watchdog) = self.session.watchdog.take()
            && let Err(error) = watchdog.stop().await
            && failure.is_none()
        {
            failure = Some(TerminalFailure::Failed(format!(
                "swarm watchdog task failed: {error}"
            )));
        }

        if let Some(agents) = &self.session.agents {
            let paused = if pending_pause.is_some() {
                agents.pause_members_for_user_collecting().await
            } else {
                agents.pause_members_collecting().await
            };
            let (_, error) = paused.into_parts();
            if let Some(error) = error
                && failure.is_none()
            {
                failure = Some(TerminalFailure::from_error(error));
            }
        }

        if let Some(agents) = &self.session.agents {
            agents.registry.abandon_all();
            agents.registry.wait_for_member_loops_stopped().await;
            agents.registry.release_work_admission();
            if let Err(error) = agents.flush_task_writer().await
                && failure.is_none()
            {
                failure = Some(TerminalFailure::Failed(error.to_owned()));
            }
            let mut binding = agents
                .runtime
                .binding
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            binding.journal = None;
        }

        if let Some(error) = self.collect_retired().await
            && failure.is_none()
        {
            failure = Some(error);
        }

        self.session.processes.shutdown().await;

        if let Some(journal) = &self.session.journal {
            dx_core::metrics::flush_sink(Some(journal.metrics_sink())).await;
            journal.wait_for_pending_writes().await;
            if let Err(error) = journal.sync().await
                && failure.is_none()
            {
                failure = Some(TerminalFailure::from_error(error));
            }
        }

        self.watches.close();
        let result = match failure {
            Some(failure) => Err(failure),
            None => Ok(()),
        };
        if let Some(batch) = pending_pause {
            batch.complete(result.clone());
        }
        result
    }

    async fn collect_retired(&mut self) -> Option<TerminalFailure> {
        let failure = match self.retired.take()? {
            RetiredJournal::Failed(failure) => failure,
            RetiredJournal::Pending(task) => match task.await {
                Ok(result) => result.err()?,
                Err(error) => {
                    return Some(TerminalFailure::Failed(format!(
                        "retired journal finalizer failed: {error}"
                    )));
                }
            },
        };
        // The observer can consume the batch after the switch. Check at
        // collection, not at settlement or when the writer lock is released.
        if failure.receipt.is_some_and(|receipt| receipt.observed()) {
            return None;
        }
        Some(failure.error)
    }

    async fn retire_journal(&mut self, journal: Arc<SessionJournal>) {
        let pending = journal.has_pending_writes();
        let finalize = finalize_journal(journal, self.reported_journal_failure);
        self.retired = if pending {
            Some(RetiredJournal::Pending(tokio::spawn(finalize)))
        } else {
            // A successful switch must immediately free a quiescent writer.
            finalize.await.err().map(RetiredJournal::Failed)
        };
    }

    fn publish_watches_now(&self) {
        publish_watches(
            &self.session,
            &self.queue,
            &self.watches,
            self.publisher.epoch(),
            &self.session_id,
        );
    }

    fn discovery_fits(&self) -> bool {
        // One diagnostics cursor and at most two catalog transitions.
        self.pending_publications.has_space(3)
    }

    async fn resolve_discovery(&mut self) {
        debug_assert!(self.discovery_fits());
        let before_model = self.session.agent.model().to_owned();
        let before_supports = self.session.agent.supports_reasoning();
        let before_effort = self.session.agent.reasoning_effort();
        let epoch = self.publisher.epoch();
        let (catalog_settled, warnings) = self.discovery.apply_ready(&mut self.session);
        self.pending_publications
            .push_warnings(&self.publisher, epoch, warnings);

        if catalog_settled {
            let model = self.session.agent.model().to_owned();
            let supports = self.session.agent.supports_reasoning();
            let effort = self.session.agent.reasoning_effort();

            if model != before_model || supports != before_supports {
                self.enqueue_transition(SessionTransition::ModelChanged {
                    model,
                    supports_reasoning: supports,
                });
            }
            if effort != before_effort {
                self.enqueue_transition(SessionTransition::ReasoningEffortChanged { effort });
            }
            self.publish_watches_now();
        }
    }

    fn enqueue_queue_update(&mut self) {
        let epoch = self.publisher.epoch();
        let transition = queue_transition(&self.queue, &self.watches, epoch);
        self.pending_publications
            .push_available(PendingPublication::transition(
                &self.publisher,
                epoch,
                transition,
            ));
    }

    fn enqueue_warning(&mut self, message: String) {
        let epoch = self.publisher.epoch();
        self.pending_publications
            .push_available(PendingPublication::agent(
                &self.publisher,
                epoch,
                AgentEvent::Warning { message },
            ));
    }

    fn enqueue_transition(&mut self, transition: SessionTransition) {
        let epoch = self.publisher.epoch();
        self.pending_publications
            .push_available(PendingPublication::transition(
                &self.publisher,
                epoch,
                transition,
            ));
    }

    async fn fail_queue(
        &mut self,
        current: Option<(String, SessionError)>,
        generic: impl Fn() -> SessionError,
        persist_pause: bool,
        error_event: Option<String>,
    ) {
        QueueFailure {
            session: &self.session,
            queue: &mut self.queue,
            pending_queued: &mut self.pending_queued,
            pending_publications: &mut self.pending_publications,
            publisher: &self.publisher,
            turn_publisher: None,
            watches: &self.watches,
            reported_journal_failure: &mut self.reported_journal_failure,
        }
        .pause_and_fail(current, generic, persist_pause, error_event)
        .await;
    }

    async fn deliver_notices(&mut self, scope: NoticeScope) -> Result<bool, ()> {
        let delivery = deliver_pending(&mut self.session, &mut self.process_notices, scope).await;
        let result = delivery.result();
        self.pending_publications.push_batch(
            &self.publisher,
            self.publisher.epoch(),
            delivery.events(),
        );
        result
    }

    async fn handle_process_exit(
        &mut self,
        result: Result<ProcessExit, broadcast::error::RecvError>,
    ) {
        let Ok(exit) = result else {
            return;
        };

        let epoch = self.publisher.epoch();
        let queued = queue_process_exit(
            &self.session.processes,
            &mut self.process_notices,
            &mut self.pending_publications,
            &self.publisher,
            epoch,
            exit,
        );

        if queued
            && self.idle_wake == IdleWake::Automatic
            && self.notify_on_exit
            && !self.shutdown.is_suppressed()
        {
            #[cfg(test)]
            self.watches.wake_observed.notify_one();
            self.wake_pending = true;
        }
    }

    /// Keep a coalesced wake pending until we can deliver it. On pressure
    /// return to select so publication or shutdown can make progress.
    async fn deliver_automatic_wake(&mut self) -> bool {
        let scope = NoticeScope {
            agents: self.wake_on_finish,
            process: self.notify_on_exit,
        };
        if !self.pending_publications.reserve_turn() {
            return false;
        }
        self.wake_pending = false;

        match self.deliver_notices(scope).await {
            Ok(true) => {
                #[cfg(test)]
                self.park_before_automatic_registration_for_test().await;
                let id = allocate_turn_id(&mut self.next_turn);
                if let Some(cancel) = self.shutdown.begin_automatic_turn(id) {
                    self.run_registered_turn(
                        TurnSpec {
                            id,
                            text: String::new(),
                            images: Vec::new(),
                            source: UserMessageSource::Submitted,
                            announce: false,
                            finish: None,
                        },
                        cancel,
                    )
                    .await;
                } else {
                    // A cancellation linearized before automatic admission:
                    // the delivered notices stay in conversation for the next
                    // explicit prompt, but no paid automatic turn starts.
                    self.pending_publications.finish_turn();
                }
            }
            Ok(false) => self.pending_publications.finish_turn(),
            Err(()) => {
                self.fail_queue(None, || queued_pause_error(false), true, None)
                    .await;
                self.pending_publications.finish_turn();
            }
        }
        true
    }

    async fn handle_idle_command(&mut self, command: ActorCommand) {
        // Re-arm automatic wake only after successful qualifying explicit
        // operations: submissions, steers and queues re-arm inside their
        // handlers; a successful resume, set-mode or set-model acknowledgement
        // re-arms here (including an Ok no-op set-mode request). Rejected
        // admissions preserve the previous suppression state.
        match command {
            ActorCommand::Submit {
                prompt,
                reply: response,
            } => {
                self.submit_idle(prompt, response).await;
            }
            ActorCommand::Steer {
                text,
                reply: response,
            } => {
                self.steer_idle(text, response).await;
            }
            ActorCommand::Queue {
                text,
                reply: response,
            } => {
                self.queue_idle(text, response).await;
            }
            ActorCommand::Resume {
                id,
                reply: response,
            } => {
                let result = self.resume_session(id).await;
                if result.is_ok() {
                    self.shutdown.rearm();
                }
                reply(response, result);
            }
            ActorCommand::SetMode {
                mode,
                reply: response,
            } => {
                let result = self.set_mode(mode).await;
                if result.is_ok() {
                    self.shutdown.rearm();
                }
                reply(response, result);
            }
            ActorCommand::SetModel {
                pin,
                reply: response,
            } => {
                let result = self.set_model(pin).await;
                if result.is_ok() {
                    self.shutdown.rearm();
                }
                reply(response, result);
            }
            #[cfg(test)]
            ActorCommand::FailNextJournalWrite { reply: response } => {
                if let Some(journal) = &self.session.journal {
                    journal.fail_next_write_for_test();
                    reply(response, Ok(()));
                } else {
                    reply(
                        response,
                        Err(SessionError::InvalidInput(
                            "session has no journal to fail".into(),
                        )),
                    );
                }
            }
            #[cfg(test)]
            ActorCommand::FailJournalWriteContaining {
                text,
                reply: response,
            } => {
                if let Some(journal) = &self.session.journal {
                    journal.fail_next_write_containing_for_test(text);
                    reply(response, Ok(()));
                } else {
                    reply(
                        response,
                        Err(SessionError::InvalidInput(
                            "session has no journal to fail".into(),
                        )),
                    );
                }
            }
            #[cfg(test)]
            ActorCommand::ArmAdmissionPark {
                parked,
                release,
                reply: response,
            } => {
                let previous = self.admission_park.replace((parked, release));
                debug_assert!(previous.is_none(), "one admission park at a time");
                reply(response, Ok(()));
            }
            #[cfg(test)]
            ActorCommand::ArmAutomaticAdmissionPark {
                parked,
                release,
                reply: response,
            } => {
                let previous = self.automatic_admission_park.replace((parked, release));
                debug_assert!(previous.is_none(), "one automatic admission park at a time");
                reply(response, Ok(()));
            }
            #[cfg(test)]
            ActorCommand::HoldJournalWriteContaining {
                text,
                reply: response,
            } => {
                if let Some(journal) = &self.session.journal {
                    let hold = journal.hold_next_write_containing_for_test(text);
                    reply(response, Ok(hold));
                } else {
                    reply(
                        response,
                        Err(SessionError::InvalidInput(
                            "session has no journal to hold".into(),
                        )),
                    );
                }
            }
            #[cfg(test)]
            ActorCommand::WatchPendingWriteBarrier { reply: response } => {
                if let Some(journal) = &self.session.journal {
                    reply(response, Ok(journal.pending_write_wait_observer_for_test()));
                } else {
                    reply(
                        response,
                        Err(SessionError::InvalidInput(
                            "session has no journal to observe".into(),
                        )),
                    );
                }
            }
            #[cfg(test)]
            ActorCommand::InjectPressurePublication {
                marker,
                reply: response,
            } => {
                if !self.pending_publications.has_space(1) {
                    reply(response, Err(publication_busy()));
                } else {
                    let epoch = self.publisher.epoch();
                    self.pending_publications
                        .push_available(PendingPublication::agent(
                            &self.publisher,
                            epoch,
                            AgentEvent::Warning { message: marker },
                        ));
                    reply(response, Ok(()));
                }
            }
            #[cfg(test)]
            ActorCommand::TaskWriterForTest { reply: response } => {
                if let Some(agents) = &self.session.agents {
                    reply(response, Ok(agents.task_writer.clone()));
                } else {
                    reply(
                        response,
                        Err(SessionError::InvalidInput(
                            "session has no task writer".into(),
                        )),
                    );
                }
            }
            #[cfg(test)]
            ActorCommand::WaitForJournalIdle { reply: response } => {
                if let Some(journal) = &self.session.journal {
                    journal.wait_for_pending_writes().await;
                }
                reply(response, Ok(()));
            }
            #[cfg(test)]
            ActorCommand::SteerMemberForTest {
                agent,
                text,
                reply: response,
            } => {
                let result = if let Some(agents) = &self.session.agents {
                    use dx_tools::agent_tools::AgentSpawner as _;
                    let spawner = crate::spawner::SessionSpawner::new(Arc::clone(agents));
                    spawner
                        .steer(&dx_core::subagent::AgentId::new(agent), text)
                        .await
                        .map(|_| ())
                        .map_err(SessionError::Busy)
                } else {
                    Err(SessionError::InvalidInput(
                        "session has no child agents".into(),
                    ))
                };
                reply(response, result);
            }
            #[cfg(test)]
            ActorCommand::FailNextWatchdogStop { reply: response } => {
                if let Some(watchdog) = self.session.watchdog.as_mut() {
                    watchdog.fail_next_stop_for_test();
                    reply(response, Ok(()));
                } else {
                    reply(
                        response,
                        Err(SessionError::InvalidInput("session has no watchdog".into())),
                    );
                }
            }
            #[cfg(test)]
            ActorCommand::AbortCatalogTask { reply: response } => {
                self.discovery.abort_catalog_task_for_test();
                reply(response, Ok(()));
            }
            #[cfg(test)]
            ActorCommand::ObserveState { reply: response } => {
                let config = self.session.agent.config();
                reply(
                    response,
                    Ok(ObservedSessionState {
                        model: self.session.agent.model().to_owned(),
                        route: session_has_model(&self.session)
                            .then(|| self.session.selected_route().id().to_owned()),
                        session_mode: self.session.mode,
                        policy_mode: self.session.agent.policy().mode(),
                        reasoning_effort: self.session.agent.reasoning_effort(),
                        supports_reasoning: self.session.agent.supports_reasoning(),
                        context_limit: config.model.context_limit,
                        max_output_tokens: config.model.max_output_tokens,
                        has_pending_notice: self.session.agents.as_ref().is_some_and(|state| {
                            !state
                                .registry
                                .notices_for(&dx_core::AgentId::root())
                                .is_empty()
                        }),
                    }),
                );
            }
            #[cfg(test)]
            ActorCommand::ObserveDiagnostics { reply: response } => {
                reply(
                    response,
                    Ok(ObservedDiagnostics {
                        cancelled_by_user: self.shutdown.is_suppressed(),
                        wake_pending: self.wake_pending,
                        swarm_user_paused: self
                            .session
                            .agents
                            .as_ref()
                            .map(|state| state.swarm.user_paused()),
                        discovery_pending: self.discovery.pending(),
                        has_pending_notice: self.session.agents.as_ref().is_some_and(|state| {
                            !state
                                .registry
                                .notices_for(&dx_core::AgentId::root())
                                .is_empty()
                        }),
                    }),
                );
            }
        }
    }

    async fn submit_idle(
        &mut self,
        prompt: Prompt,
        response: oneshot::Sender<Result<TurnTicket, SessionError>>,
    ) {
        let text = prompt.text;

        if text.trim().is_empty() {
            reply(
                response,
                Err(SessionError::InvalidInput("prompt cannot be empty".into())),
            );
            return;
        }
        if !session_has_model(&self.session) {
            reply(
                response,
                Err(SessionError::InvalidInput(
                    "no model is selected: choose one with /model before sending a prompt".into(),
                )),
            );
            return;
        }

        let images = match self.attachments.select(&prompt.attachments) {
            Ok(images) => images,
            Err(message) => {
                reply(response, Err(SessionError::InvalidInput(message)));
                return;
            }
        };

        // Pending tickets own claims until commit, failure or session switch.
        if images.iter().any(|image| {
            self.pending_queued
                .values()
                .flat_map(|pending| &pending.images)
                .any(|claimed| claimed.path == image.path)
        }) {
            reply(
                response,
                Err(SessionError::InvalidInput(
                    "an image is already claimed by a queued prompt".into(),
                )),
            );
            return;
        }

        if self.discovery.pending() {
            if !self.pending_publications.has_space(1) {
                reply(response, Err(publication_busy()));
                return;
            }
            let item_id = uuid::Uuid::new_v4().to_string();
            match queue_add_journal(&self.session, item_id.clone(), text.clone()).await {
                Ok(()) => {
                    let id = allocate_turn_id(&mut self.next_turn);
                    let (finish, finished) = oneshot::channel();
                    let ticket = TurnTicket::new(id, finished);
                    self.pending_queued.insert(
                        item_id.clone(),
                        PendingTurn {
                            id,
                            finish: Some(finish),
                            explicit: true,
                            images,
                        },
                    );
                    self.queue.commit_add(QueuedInput { id: item_id, text });
                    self.shutdown.rearm();
                    let _ = response.send(Ok(ticket));
                    self.enqueue_queue_update();
                }
                Err(error) => reply(response, Err(error)),
            }
            return;
        }

        if !self.pending_publications.reserve_turn() {
            reply(response, Err(publication_busy()));
            return;
        }

        if self.deliver_notices(NoticeScope::ALL).await.is_err() {
            self.fail_queue(None, || queued_pause_error(false), true, None)
                .await;
            self.pending_publications.finish_turn();
            reply(
                response,
                Err(SessionError::Storage(
                    "could not deliver a pending notice".into(),
                )),
            );
            return;
        }
        let id = allocate_turn_id(&mut self.next_turn);
        match commit_prompt_message(
            &mut self.session,
            &text,
            images.clone(),
            None,
            UserMessageSource::Submitted,
        )
        .await
        {
            Ok(_) => {
                self.attachments.consume(&prompt.attachments);
                let (finish, finished) = oneshot::channel();
                let ticket = TurnTicket::new(id, finished);
                // Install the fresh turn token after commitment and before the
                // caller can observe admission, so an immediate cancel from
                // another task reaches this turn.
                let cancel = self.shutdown.begin_explicit_turn(id);
                let _ = response.send(Ok(ticket));
                #[cfg(test)]
                self.park_after_admission_for_test().await;
                self.run_registered_turn(
                    TurnSpec {
                        id,
                        text,
                        images,
                        source: UserMessageSource::Submitted,
                        announce: true,
                        finish: Some(finish),
                    },
                    cancel,
                )
                .await;
            }
            Err(error) => {
                self.pending_publications.finish_turn();
                reply(
                    response,
                    Err(map_session_error("cannot record prompt".into(), error)),
                );
            }
        }
    }

    async fn steer_idle(
        &mut self,
        text: String,
        response: oneshot::Sender<Result<(), SessionError>>,
    ) {
        if text.trim().is_empty() {
            reply(
                response,
                Err(SessionError::InvalidInput("prompt cannot be empty".into())),
            );
            return;
        }
        if !session_has_model(&self.session) {
            reply(
                response,
                Err(SessionError::InvalidInput(
                    "no model is selected: choose one with /model before sending a prompt".into(),
                )),
            );
            return;
        }

        if self.discovery.pending() {
            if !self.pending_publications.has_space(1) {
                reply(response, Err(publication_busy()));
                return;
            }
            let item_id = uuid::Uuid::new_v4().to_string();
            match queue_add_journal(&self.session, item_id.clone(), text.clone()).await {
                Ok(()) => {
                    let id = allocate_turn_id(&mut self.next_turn);
                    self.pending_queued.insert(
                        item_id.clone(),
                        PendingTurn {
                            id,
                            finish: None,
                            explicit: true,
                            images: Vec::new(),
                        },
                    );
                    self.queue.commit_add(QueuedInput { id: item_id, text });
                    self.shutdown.rearm();
                    let _ = response.send(Ok(()));
                    self.enqueue_queue_update();
                }
                Err(error) => reply(response, Err(error)),
            }
            return;
        }

        if !self.pending_publications.reserve_turn() {
            reply(response, Err(publication_busy()));
            return;
        }

        if self.deliver_notices(NoticeScope::ALL).await.is_err() {
            self.fail_queue(None, || queued_pause_error(false), true, None)
                .await;
            self.pending_publications.finish_turn();
            reply(
                response,
                Err(SessionError::Storage(
                    "could not deliver a pending notice".into(),
                )),
            );
            return;
        }
        let id = allocate_turn_id(&mut self.next_turn);
        match commit_prompt_message(
            &mut self.session,
            &text,
            Vec::new(),
            None,
            UserMessageSource::Submitted,
        )
        .await
        {
            Ok(_) => {
                let cancel = self.shutdown.begin_explicit_turn(id);
                let _ = response.send(Ok(()));
                #[cfg(test)]
                self.park_after_admission_for_test().await;
                self.run_registered_turn(
                    TurnSpec {
                        id,
                        text,
                        images: Vec::new(),
                        source: UserMessageSource::Submitted,
                        announce: true,
                        finish: None,
                    },
                    cancel,
                )
                .await;
            }
            Err(error) => {
                self.pending_publications.finish_turn();
                reply(
                    response,
                    Err(map_session_error("cannot record prompt".into(), error)),
                );
            }
        }
    }

    async fn queue_idle(
        &mut self,
        text: String,
        response: oneshot::Sender<Result<(), SessionError>>,
    ) {
        if text.trim().is_empty() {
            reply(
                response,
                Err(SessionError::InvalidInput(
                    "follow-up cannot be empty".into(),
                )),
            );
            return;
        }

        if !self.pending_publications.has_space(1) {
            reply(response, Err(publication_busy()));
            return;
        }

        let item_id = uuid::Uuid::new_v4().to_string();
        match queue_add_journal(&self.session, item_id.clone(), text.clone()).await {
            Ok(()) => {
                let id = allocate_turn_id(&mut self.next_turn);
                self.pending_queued.insert(
                    item_id.clone(),
                    PendingTurn {
                        id,
                        finish: None,
                        explicit: false,
                        images: Vec::new(),
                    },
                );
                self.queue.commit_add(QueuedInput { id: item_id, text });
                self.shutdown.rearm();
                let _ = response.send(Ok(()));
                self.enqueue_queue_update();
            }
            Err(error) => reply(response, Err(error)),
        }
    }

    async fn set_mode(&mut self, mode: Mode) -> Result<(), SessionError> {
        if self.session.mode == mode {
            return Ok(());
        }

        let replaces_hub = self.discovery.replaces_hub(&self.session);
        if let Some(message) = mode::switch_refusal(&self.session, mode, replaces_hub) {
            return Err(SessionError::Locked(message));
        }
        if !self
            .pending_publications
            .has_space(1 + usize::from(replaces_hub))
        {
            return Err(publication_busy());
        }

        if replaces_hub {
            let epoch = self.publisher.epoch();
            let warnings = self.discovery.retire_for_mode(&mut self.session).await;
            self.pending_publications
                .push_warnings(&self.publisher, epoch, warnings);
            if self.discovery.retirement_failed() {
                let message = crate::driver::mcp::RETIREMENT_FAILURE_WARNING.to_owned();
                self.pending_publications
                    .push_available(PendingPublication::agent(
                        &self.publisher,
                        epoch,
                        AgentEvent::Warning { message },
                    ));
                return Err(SessionError::Storage(
                    crate::driver::mcp::RETIREMENT_FAILURE_WARNING.to_owned(),
                ));
            }
        }

        if let Some(journal) = &self.session.journal
            && let Err(error) = journal
                .record_settings(None, mode, self.session.agent.reasoning_effort())
                .await
        {
            if replaces_hub {
                self.discovery
                    .restart_for_mode(&self.session, self.session.mode);
            }
            return Err(map_session_error("cannot record mode".into(), error));
        }

        self.session.agent.switch_mode(mode);
        self.session.mode = mode;
        if replaces_hub {
            self.discovery.restart_for_mode(&self.session, mode);
        }

        self.enqueue_transition(SessionTransition::ModeChanged { mode });
        self.publish_watches_now();

        Ok(())
    }

    async fn set_model(&mut self, pin: ModelPin) -> Result<(), SessionError> {
        let selection = self
            .session
            .preview_model_pin(&pin)
            .map_err(|error| SessionError::InvalidInput(format!("cannot select model: {error}")))?;
        let model = selection.model.clone();
        let effort = selection.effective_effort;
        if !self.pending_publications.has_space(3) {
            return Err(publication_busy());
        }

        if let Some(journal) = &self.session.journal {
            journal
                .record_settings_with_provider(
                    Some(model.clone()),
                    self.session.mode,
                    effort,
                    Some(pin.route.id().to_owned()),
                )
                .await
                .map_err(|error| map_session_error("cannot record model".into(), error))?;
        }

        let warning = self.session.install_model_selection(selection);

        if let Some(message) = warning {
            self.enqueue_warning(message);
        }

        self.enqueue_transition(SessionTransition::ModelChanged {
            model,
            supports_reasoning: self.session.agent.supports_reasoning(),
        });
        self.enqueue_transition(SessionTransition::ReasoningEffortChanged {
            effort: self.session.agent.reasoning_effort(),
        });
        self.publish_watches_now();

        Ok(())
    }

    async fn resume_session(&mut self, id: SessionId) -> Result<(), SessionError> {
        // Finish and release any previous retirement before targeting a
        // candidate: this both frees the predecessor's writer lock for an
        // immediate A -> B -> A switch and reports a newly discovered failure
        // once without permanently poisoning retries.
        if let Some(error) = self.collect_retired().await {
            self.terminal_failure.get_or_insert_with(|| error.clone());
            return Err(error.into_error());
        }

        let candidate = SessionJournal::open_candidate(
            &self.paths,
            &id,
            &self.project_root,
            Arc::clone(&self.ledger),
        )
        .await
        .map_err(|error| map_session_error(format!("cannot resume session {id}"), error))?;

        if let Some(message) = self.resume_restrictions.refusal(candidate.loaded()) {
            return Err(SessionError::Locked(format!(
                "cannot resume session {id}: {message}"
            )));
        }

        let policy = match resume_policy(&self.session, candidate.loaded()) {
            Ok(policy) => policy,
            Err(ResumePolicyError::Model(message)) => {
                return Err(SessionError::InvalidInput(message));
            }
            Err(ResumePolicyError::Mode(message)) => {
                return Err(SessionError::Locked(message));
            }
        };

        let mode_changes = policy.mode != self.session.mode;
        let replaces_hub = mode_changes && self.discovery.replaces_hub(&self.session);
        if mode_changes
            && let Some(message) = mode::switch_refusal(&self.session, policy.mode, replaces_hub)
        {
            return Err(SessionError::Locked(message));
        }

        let selection = self
            .session
            .preview_model_pin(&policy.pin)
            .map_err(|error| {
                SessionError::InvalidInput(format!("cannot select resumed model: {error}"))
            })?;

        let old_epoch = self.publisher.epoch();
        // Five transitions, two selection warnings, pause and interruption
        // cursors, and optionally the old hub's diagnostics.
        let required = 9 + usize::from(replaces_hub);
        if !self.pending_publications.has_space(required) {
            return Err(publication_busy());
        }

        // Validate every fallible producer-retirement boundary before changing
        // active policy, discovery, model, reasoning or warning state. A stopped
        // task writer is rejected here while the active session is untouched.
        if let Some(agents) = &self.session.agents
            && let Err(error) = agents.flush_task_writer().await
        {
            self.terminal_failure
                .get_or_insert_with(|| TerminalFailure::Failed(error.to_owned()));
            return Err(SessionError::Failed(error.to_owned()));
        }

        // Stop and join the old watchdog before candidate policy is applied.
        // Local failures restore a fresh watchdog for the still-active owner.
        let old_watchdog = self.session.watchdog.take();
        let had_watchdog = old_watchdog.is_some();
        if let Some(watchdog) = old_watchdog
            && let Err(error) = watchdog.stop().await
        {
            self.restore_watchdog(had_watchdog);
            return Err(SessionError::Failed(format!(
                "swarm watchdog task failed: {error}"
            )));
        }

        if replaces_hub {
            let warnings = self.discovery.retire_for_mode(&mut self.session).await;
            self.pending_publications
                .push_warnings(&self.publisher, old_epoch, warnings);
            if self.discovery.retirement_failed() {
                let message = crate::driver::mcp::RETIREMENT_FAILURE_WARNING.to_owned();
                self.pending_publications
                    .push_available(PendingPublication::agent(
                        &self.publisher,
                        old_epoch,
                        AgentEvent::Warning {
                            message: message.clone(),
                        },
                    ));
                self.restore_watchdog(had_watchdog);
                return Err(SessionError::Storage(message));
            }
        }

        // Quiescence is irreversible. From here on a failed switch must
        // close the owner, not restart a watchdog on an abandoned roster.
        let old_journal = self.session.journal.clone();
        self.warming.reset().await;
        let old_paused = if let Some(agents) = &self.session.agents {
            agents.pause_members_collecting().await
        } else {
            Default::default()
        };
        if let Some(agents) = &self.session.agents {
            agents.registry.abandon_all();
            agents.registry.wait_for_member_loops_stopped().await;
            if let Err(error) = agents.flush_task_writer().await {
                return Err(self.fail_after_quiescence(SessionError::Failed(error.to_owned())));
            }
        }

        // Only repair the candidate once the old producers are retired.
        let (journal, loaded) = candidate.accept().await.map_err(|error| {
            self.fail_after_quiescence(map_session_error(
                format!("cannot resume session {id}"),
                error,
            ))
        })?;

        let _ = self.session.install_model_selection(selection);
        let selection_warning = self.session.take_selection_warning();
        self.session.agent.set_mode(policy.mode);
        self.session.mode = policy.mode;
        if replaces_hub {
            self.discovery.restart_for_mode(&self.session, policy.mode);
        }
        let effort = loaded.reasoning_effort;
        self.session.agent.set_reasoning_effort(effort);
        let profile = self.session.agent.reasoning_profile().clone();
        let clamp_warning = self.session.agent.set_reasoning_profile(profile);

        let target_id = id.to_string();
        let adoption = Adoption {
            id: target_id,
            journal: Arc::new(journal),
            projection: loaded.projection,
            conversation: loaded.conversation,
            nested_audit: loaded.nested_audit,
            reasoning_history: loaded.reasoning_history,
            tasks: loaded.tasks,
            queued: loaded.queued,
            queue_paused: loaded.queue_paused,
            attachments: loaded.attachments,
            usage: loaded.usage,
            members: loaded.members,
            swarm: loaded.swarm,
            reasoning: true,
        };
        let bound = bind_prepared_session(&mut self.session, adoption).await;
        if let Some(journal) = old_journal {
            self.retire_journal(journal).await;
        }
        self.restore_watchdog(had_watchdog);
        let bound_paused = bound.paused;

        let restored_ids = bound
            .queued
            .iter()
            .map(|item| item.id.clone())
            .collect::<Vec<_>>();
        self.queue.reset(bound.queued, bound.queue_paused);
        self.attachments.replace_pending(bound.attachments);
        self.process_notices.clear();
        self.wake_pending = false;
        self.reported_journal_failure = false;
        for (_, pending) in self.pending_queued.drain() {
            if let Some(finish) = pending.finish {
                let _ = finish.send(Err(SessionError::Busy(
                    "the session changed before the queued prompt started".into(),
                )));
            }
        }
        for item_id in restored_ids {
            let id = allocate_turn_id(&mut self.next_turn);
            self.pending_queued.insert(
                item_id,
                PendingTurn {
                    id,
                    finish: None,
                    explicit: false,
                    images: Vec::new(),
                },
            );
        }
        self.session_id = bound.id;

        // Old-member announcements belong to the epoch being left.
        self.pending_publications.push_batch(
            &self.publisher,
            old_epoch,
            old_paused.events().chain(bound_paused.events()),
        );
        self.publisher.advance_epoch();
        self.enqueue_resumed_transitions(selection_warning, clamp_warning);
        self.publish_watches_now();

        Ok(())
    }

    fn fail_after_quiescence(&mut self, error: SessionError) -> SessionError {
        let failure = TerminalFailure::from_error(error);
        self.terminal_failure.get_or_insert_with(|| failure.clone());
        self.shutdown.begin_shutdown();
        failure.into_error()
    }

    fn restore_watchdog(&mut self, had_watchdog: bool) {
        if had_watchdog
            && self.session.watchdog.is_none()
            && let Some(agents) = &self.session.agents
        {
            self.session.watchdog = Some(crate::swarm_hub::spawn_watchdog(&agents.swarm));
        }
    }

    fn enqueue_resumed_transitions(
        &mut self,
        selection_warning: Option<String>,
        clamp_warning: Option<String>,
    ) {
        self.enqueue_transition(SessionTransition::SessionChanged {
            session_id: self.session_id.clone(),
        });
        self.enqueue_transition(SessionTransition::ModeChanged {
            mode: self.session.mode,
        });
        self.enqueue_transition(SessionTransition::ModelChanged {
            model: self.session.agent.model().to_owned(),
            supports_reasoning: self.session.agent.supports_reasoning(),
        });
        self.enqueue_transition(SessionTransition::ReasoningEffortChanged {
            effort: self.session.agent.reasoning_effort(),
        });

        let epoch = self.publisher.epoch();
        for message in selection_warning.into_iter().chain(clamp_warning) {
            self.pending_publications
                .push_available(PendingPublication::agent(
                    &self.publisher,
                    epoch,
                    AgentEvent::Warning { message },
                ));
        }

        self.enqueue_queue_update();

        let stopped = crate::spawner::interrupted_members(&self.session.agents);
        self.pending_publications.push_warnings(
            &self.publisher,
            epoch,
            stopped
                .into_iter()
                .map(|label| crate::spawner::interrupted_warning(&label)),
        );
    }

    async fn take_queued_turn(&mut self) -> Option<TurnSpec> {
        if self.discovery.pending() {
            return None;
        }

        let item = if self.idle_wake == IdleWake::Automatic && !self.queue.paused() {
            self.queue.next()?
        } else {
            let pending_queued = &self.pending_queued;
            self.queue.first_matching(|item| {
                pending_queued
                    .get(&item.id)
                    .is_some_and(|pending| pending.explicit)
            })?
        };

        while self.pending_publications.has_space(1) {
            match self.process_exits.try_recv() {
                Ok(exit) => {
                    let epoch = self.publisher.epoch();
                    queue_process_exit(
                        &self.session.processes,
                        &mut self.process_notices,
                        &mut self.pending_publications,
                        &self.publisher,
                        epoch,
                        exit,
                    );
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => continue,
                Err(
                    broadcast::error::TryRecvError::Empty | broadcast::error::TryRecvError::Closed,
                ) => {
                    break;
                }
            }
        }
        if !self.pending_publications.reserve_turn() {
            return None;
        }

        let (id, images) = self
            .pending_queued
            .get(&item.id)
            .map(|pending| (pending.id, pending.images.clone()))
            .unwrap_or_else(|| (allocate_turn_id(&mut self.next_turn), Vec::new()));
        let source = UserMessageSource::Queued;

        if self.deliver_notices(NoticeScope::ALL).await.is_err() {
            self.fail_queue(
                Some((
                    item.id.clone(),
                    SessionError::Storage("could not deliver a pending notice".into()),
                )),
                || queued_pause_error(false),
                true,
                None,
            )
            .await;
            self.pending_publications.finish_turn();
            return None;
        }

        match commit_prompt_message(
            &mut self.session,
            &item.text,
            images.clone(),
            Some(item.id.clone()),
            source,
        )
        .await
        {
            Ok(_) => {
                self.queue.remove(&item.id);
                let pending = self.pending_queued.remove(&item.id);
                if !images.is_empty() {
                    let ids = images
                        .iter()
                        .map(|image| image.path.display().to_string())
                        .collect::<Vec<_>>();
                    self.attachments.consume(&ids);
                }
                self.enqueue_queue_update();
                Some(TurnSpec {
                    id,
                    text: item.text,
                    images,
                    source,
                    announce: true,
                    finish: pending.and_then(|pending| pending.finish),
                })
            }
            Err(error) => {
                self.fail_queue(
                    Some((item.id.clone(), error)),
                    || queued_pause_error(false),
                    true,
                    None,
                )
                .await;
                self.pending_publications.finish_turn();
                None
            }
        }
    }

    #[cfg(test)]
    async fn park_after_admission_for_test(&mut self) {
        if let Some((parked, release)) = self.admission_park.take() {
            let _ = parked.send(());
            let _ = release.await;
        }
    }

    #[cfg(test)]
    async fn park_before_automatic_registration_for_test(&mut self) {
        if let Some((parked, release)) = self.automatic_admission_park.take() {
            let _ = parked.send(());
            let _ = release.await;
        }
    }

    async fn run_turn_and_commands(&mut self, spec: TurnSpec) {
        let cancel = self.shutdown.begin_explicit_turn(spec.id);
        self.run_registered_turn(spec, cancel).await;
    }

    async fn run_registered_turn(&mut self, spec: TurnSpec, cancel: CancellationToken) {
        let turn_id = spec.id;
        self.drive_turn_and_commands(spec, cancel).await;
        self.shutdown.finish_turn(turn_id);
    }

    async fn drive_turn_and_commands(&mut self, spec: TurnSpec, cancel: CancellationToken) {
        let ActorState {
            session,
            queue,
            warming,
            reported_journal_failure,
            publisher,
            pending_publications,
            session_cancel,
            shutdown: session_shutdown,
            pause_rx,
            watches,
            next_turn,
            pending_queued,
            process_exits,
            process_notices,
            wake_pending,
            process_changes,
            agent_changes,
            task_changes,
            notify_on_exit,
            idle_wake,
            session_id,
            command_rx,
            ..
        } = self;

        let epoch = publisher.epoch();
        let turn_publisher = publisher.turn(epoch, spec.id);
        let turn_emitter = turn_publisher
            .emitter(cancel.clone())
            .with_failure_route(session.selected_route().id());
        let run_events = turn_emitter.scoped(cancel.clone());

        let prepared = {
            let mut host = TurnContext {
                queue,
                warming,
                reported_journal_failure,
            };
            prepare_turn(session, &mut host, cancel).await
        };
        let mut prepared = match prepared {
            Ok(prepared) => prepared,
            Err(failure) => {
                if failure.queue_changed || queue.paused() {
                    QueueFailure {
                        session,
                        queue,
                        pending_queued,
                        pending_publications,
                        publisher,
                        turn_publisher: Some(&turn_publisher),
                        watches,
                        reported_journal_failure,
                    }
                    .pause_and_fail(None, || queued_pause_error(false), false, failure.event)
                    .await;
                } else if let Some(message) = failure.event {
                    pending_publications.push_turn(PendingPublication::turn_agent(
                        turn_publisher.clone(),
                        AgentEvent::Error { message },
                    ));
                }
                if let Some(finish) = spec.finish {
                    let _ = finish.send(Err(failure.error.into()));
                }
                pending_publications.finish_turn();
                return;
            }
        };

        // The turn's own user message shares its TurnId and immutable epoch.
        // A turn started by a notice already recorded that notice in the
        // conversation.
        if spec.announce {
            pending_publications.push_turn(PendingPublication::turn_agent(
                turn_publisher.clone(),
                AgentEvent::UserMessage {
                    text: spec.text,
                    source: spec.source,
                    images: spec.images,
                    delivery_id: None,
                },
            ));
        }

        let mut conversation = prepared.take_conversation();
        let turn_cancel = prepared.cancel.clone();
        let mut closed = false;
        let mut discard_pending = false;
        let outcome = {
            let run = session
                .agent
                .run(&mut conversation, &run_events, &turn_cancel);

            tokio::pin!(run);

            // Establish a publication barrier before first polling the agent:
            // records committed before the turn (including its UserMessage)
            // must reach the stream before the agent can reserve a slot for
            // TurnStarted. Lifecycle, commands, watches and exits remain live
            // while the barrier waits for stream capacity.
            while !closed && !pending_publications.is_empty() {
                if session_cancel.is_cancelled() {
                    turn_cancel.cancel();
                    pending_publications.clear();
                    discard_pending = true;
                    closed = true;
                    break;
                }
                if session_shutdown.pause_pending() {
                    settle_pause_if_requested(
                        &*session,
                        pending_publications,
                        &*publisher,
                        &*session_shutdown,
                    )
                    .await;
                    continue;
                }

                let event = {
                    let has_pending = !pending_publications.is_empty();
                    let can_process_exit = pending_publications.has_space(1);
                    let publication = async {
                        pending_publications
                            .flush_front(session_cancel.clone())
                            .await
                    };
                    let shutdown = session_cancel.cancelled();
                    let turn_stopped = turn_cancel.cancelled();
                    let pause_changed = pause_rx.changed();
                    let watches_changed = watches.notify.notified();
                    let process_changed = wait_change(process_changes);
                    let agent_changed = wait_optional_change(agent_changes);
                    let task_changed = wait_optional_change(task_changes);

                    tokio::select! {
                        biased;
                        () = shutdown => ActiveEvent::Shutdown,
                        () = turn_stopped => ActiveEvent::TurnCancelled,
                        sent = publication, if has_pending => ActiveEvent::Publication(sent),
                        exit = process_exits.recv(), if can_process_exit => ActiveEvent::ProcessExit(exit),
                        _ = pause_changed => ActiveEvent::Pause,
                        command = command_rx.recv() => ActiveEvent::Command(command),
                        () = watches_changed => ActiveEvent::Watch,
                        () = process_changed => ActiveEvent::Watch,
                        () = agent_changed => ActiveEvent::Watch,
                        () = task_changed => ActiveEvent::Watch,
                    }
                };

                match event {
                    ActiveEvent::Publication(true) => {
                        if pending_publications.complete_front() {
                            release_pause_work_gate(session);
                        }
                    }
                    ActiveEvent::Publication(false)
                    | ActiveEvent::Shutdown
                    | ActiveEvent::Command(None) => {
                        turn_cancel.cancel();
                        pending_publications.clear();
                        discard_pending = true;
                        closed = true;
                    }
                    ActiveEvent::TurnCancelled => {
                        turn_cancel.cancel();
                        closed = true;
                    }
                    ActiveEvent::Pause => {
                        settle_pause_if_requested(
                            &*session,
                            pending_publications,
                            &*publisher,
                            &*session_shutdown,
                        )
                        .await;
                    }
                    ActiveEvent::ProcessExit(result) => {
                        if let Ok(exit) = result {
                            let exit_epoch = publisher.epoch();
                            let queued = queue_process_exit(
                                &session.processes,
                                process_notices,
                                pending_publications,
                                publisher,
                                exit_epoch,
                                exit,
                            );
                            if queued && *notify_on_exit && !session_shutdown.is_suppressed() {
                                *wake_pending = true;
                            }
                        }
                    }
                    ActiveEvent::Watch => {
                        publish_watches(
                            &*session,
                            &*queue,
                            &*watches,
                            publisher.epoch(),
                            &*session_id,
                        );
                    }
                    ActiveEvent::Command(Some(command)) => {
                        ActiveTurns {
                            session: &*session,
                            shutdown: &*session_shutdown,
                            queue,
                            publisher,
                            watches,
                            next_turn,
                            pending_queued,
                            pending_publications,
                            turn_publisher: &turn_publisher,
                            idle_wake: *idle_wake,
                        }
                        .handle(command)
                        .await;
                    }
                    ActiveEvent::Finished(_) => {
                        unreachable!("the agent is not polled during the publication barrier")
                    }
                }
            }

            if turn_cancel.is_cancelled() {
                closed = true;
            }

            if closed {
                if discard_pending {
                    pending_publications.clear();
                }
                Err(dx_core::AgentError::Cancelled)
            } else {
                loop {
                    if session_cancel.is_cancelled() {
                        turn_cancel.cancel();
                        pending_publications.clear();
                        closed = true;
                        break run.as_mut().await;
                    }
                    if session_shutdown.pause_pending() {
                        settle_pause_if_requested(
                            &*session,
                            pending_publications,
                            &*publisher,
                            &*session_shutdown,
                        )
                        .await;
                        continue;
                    }

                    let event = {
                        let has_pending = !pending_publications.is_empty();
                        let can_process_exit = pending_publications.has_space(1);
                        let publication = async {
                            if has_pending {
                                pending_publications
                                    .flush_front(session_cancel.clone())
                                    .await
                            } else {
                                std::future::pending().await
                            }
                        };
                        let process_exit = async {
                            if can_process_exit {
                                process_exits.recv().await
                            } else {
                                std::future::pending().await
                            }
                        };
                        let pause_changed = async {
                            let _ = pause_rx.changed().await;
                        };
                        let watch = async {
                            tokio::select! {
                                () = watches.notify.notified() => {}
                                () = wait_change(process_changes) => {}
                                () = wait_optional_change(agent_changes) => {}
                                () = wait_optional_change(task_changes) => {}
                            }
                        };

                        select_active_step(
                            &mut run,
                            session_cancel.cancelled(),
                            publication,
                            process_exit,
                            pause_changed,
                            command_rx.recv(),
                            watch,
                        )
                        .await
                    };

                    match event {
                        ActiveEvent::Publication(true) => {
                            if pending_publications.complete_front() {
                                release_pause_work_gate(session);
                            }
                        }
                        ActiveEvent::Publication(false)
                        | ActiveEvent::Shutdown
                        | ActiveEvent::TurnCancelled
                        | ActiveEvent::Command(None) => {
                            // Continue driving the agent through its cancellation
                            // settlement instead of dropping the in-flight future.
                            turn_cancel.cancel();
                            pending_publications.clear();
                            closed = true;

                            break run.as_mut().await;
                        }
                        ActiveEvent::Finished(result) => break result,
                        ActiveEvent::Watch => {
                            publish_watches(
                                &*session,
                                &*queue,
                                &*watches,
                                publisher.epoch(),
                                &*session_id,
                            );
                        }
                        ActiveEvent::Pause => {
                            settle_pause_if_requested(
                                &*session,
                                pending_publications,
                                &*publisher,
                                &*session_shutdown,
                            )
                            .await;
                        }
                        ActiveEvent::ProcessExit(result) => {
                            if let Ok(exit) = result {
                                let exit_epoch = publisher.epoch();
                                let queued = queue_process_exit(
                                    &session.processes,
                                    process_notices,
                                    pending_publications,
                                    publisher,
                                    exit_epoch,
                                    exit,
                                );
                                if queued && *notify_on_exit && !session_shutdown.is_suppressed() {
                                    *wake_pending = true;
                                }
                            }
                        }
                        ActiveEvent::Command(Some(command)) => {
                            ActiveTurns {
                                session: &*session,
                                shutdown: &*session_shutdown,
                                queue,
                                publisher,
                                watches,
                                next_turn,
                                pending_queued,
                                pending_publications,
                                turn_publisher: &turn_publisher,
                                idle_wake: *idle_wake,
                            }
                            .handle(command)
                            .await;
                        }
                    }
                }
            }
        };
        prepared.restore_conversation(conversation);

        let settlement = prepared.settle(session, queue, warming, &outcome).await;
        let mut queue_published = false;
        let ticket_result = match settlement {
            Ok(settled) => {
                if queue.paused() {
                    QueueFailure {
                        session,
                        queue,
                        pending_queued,
                        pending_publications,
                        publisher,
                        turn_publisher: Some(&turn_publisher),
                        watches,
                        reported_journal_failure,
                    }
                    .pause_and_fail(None, || queued_pause_error(closed), false, None)
                    .await;
                    queue_published = true;
                } else {
                    for item_id in settled.late_queued_ids {
                        let id = allocate_turn_id(next_turn);
                        pending_queued.insert(
                            item_id,
                            PendingTurn {
                                id,
                                finish: None,
                                explicit: false,
                                images: Vec::new(),
                            },
                        );
                    }
                }
                match outcome {
                    Ok(turn) => Ok(turn),
                    Err(error) => Err(error.into()),
                }
            }
            Err(error) => {
                let failure = journal_failure(session, queue, reported_journal_failure);
                let message = match failure {
                    Some(failure) => format!("Session writes are blocked: {}", failure.cause),
                    None => format!("cannot settle the turn: {error}"),
                };
                QueueFailure {
                    session,
                    queue,
                    pending_queued,
                    pending_publications,
                    publisher,
                    turn_publisher: Some(&turn_publisher),
                    watches,
                    reported_journal_failure,
                }
                .pause_and_fail(None, || queued_pause_error(closed), false, Some(message))
                .await;
                queue_published = true;
                Err(error)
            }
        };

        if let Some(finish) = spec.finish {
            let _ = finish.send(ticket_result);
        }

        if !closed && !queue_published {
            let transition = queue_transition(queue, watches, epoch);
            pending_publications.push_turn(PendingPublication::turn_transition(
                turn_publisher,
                transition,
            ));
        }
        pending_publications.finish_turn();
    }
}

enum ActiveEvent {
    Publication(bool),
    Finished(Result<dx_core::agent::TurnOutcome, dx_core::AgentError>),
    ProcessExit(Result<ProcessExit, broadcast::error::RecvError>),
    Watch,
    Pause,
    Command(Option<ActorCommand>),
    Shutdown,
    TurnCancelled,
}

/// Select one active-turn step with completion priority over commands.
///
/// Kept as one function used by the actor loop so the ready/ready ordering is
/// tested on the production selector rather than a parallel implementation.
async fn select_active_step<Run, Publication, Exit, Pause, Command, Watch>(
    run: &mut std::pin::Pin<&mut Run>,
    shutdown: impl std::future::Future<Output = ()>,
    publication: Publication,
    process_exit: Exit,
    pause: Pause,
    command: Command,
    watches: Watch,
) -> ActiveEvent
where
    Run: std::future::Future<Output = Result<dx_core::agent::TurnOutcome, dx_core::AgentError>>,
    Publication: std::future::Future<Output = bool>,
    Exit: std::future::Future<Output = Result<ProcessExit, broadcast::error::RecvError>>,
    Pause: std::future::Future<Output = ()>,
    Command: std::future::Future<Output = Option<ActorCommand>>,
    Watch: std::future::Future<Output = ()>,
{
    tokio::select! {
        biased;
        () = shutdown => ActiveEvent::Shutdown,
        sent = publication => ActiveEvent::Publication(sent),
        result = run.as_mut() => ActiveEvent::Finished(result),
        exit = process_exit => ActiveEvent::ProcessExit(exit),
        () = pause => ActiveEvent::Pause,
        command = command => ActiveEvent::Command(command),
        () = watches => ActiveEvent::Watch,
    }
}

struct ActiveTurns<'a> {
    session: &'a Session,
    shutdown: &'a SessionShutdown,
    queue: &'a mut Queue,
    publisher: &'a Publisher,
    watches: &'a WatchHub,
    next_turn: &'a mut u64,
    pending_queued: &'a mut HashMap<String, PendingTurn>,
    pending_publications: &'a mut Publications,
    turn_publisher: &'a Publisher,
    idle_wake: IdleWake,
}

impl ActiveTurns<'_> {
    async fn handle(self, command: ActorCommand) {
        match command {
            ActorCommand::Submit {
                prompt,
                reply: response,
            } => {
                let text = prompt.text;
                if text.trim().is_empty() {
                    reply(
                        response,
                        Err(SessionError::InvalidInput("prompt cannot be empty".into())),
                    );
                    return;
                }

                if self.idle_wake == IdleWake::CallerDriven {
                    reply(
                        response,
                        Err(SessionError::Busy(
                            "queued prompts are not dispatched while wake is caller-driven; \
                             use queue() to store a follow-up"
                                .into(),
                        )),
                    );
                    return;
                }
                if self.queue.paused() {
                    reply(
                        response,
                        Err(SessionError::Busy(
                            "the queue is paused; resume it before submitting a queued prompt"
                                .into(),
                        )),
                    );
                    return;
                }
                let required = 1 + usize::from(!prompt.attachments.is_empty());
                if !self.pending_publications.has_space(required) {
                    reply(response, Err(publication_busy()));
                    return;
                }

                let item_id = uuid::Uuid::new_v4().to_string();
                match queue_add_journal(self.session, item_id.clone(), text.clone()).await {
                    Err(error) => reply(response, Err(error)),
                    Ok(()) => {
                        let id = allocate_turn_id(self.next_turn);
                        let (finish, finished) = oneshot::channel();
                        let ticket = TurnTicket::new(id, finished);
                        self.pending_queued.insert(
                            item_id.clone(),
                            PendingTurn {
                                id,
                                finish: Some(finish),
                                explicit: false,
                                images: Vec::new(),
                            },
                        );
                        self.queue.commit_add(QueuedInput { id: item_id, text });
                        self.shutdown.rearm();
                        // Acknowledge admission before publishing queue state.
                        let _ = response.send(Ok(ticket));
                        let epoch = self.publisher.epoch();
                        let transition = queue_transition(self.queue, self.watches, epoch);
                        self.pending_publications
                            .push_available(PendingPublication::transition(
                                self.publisher,
                                epoch,
                                transition,
                            ));
                        if !prompt.attachments.is_empty() {
                            self.pending_publications
                                .push_available(PendingPublication::turn_agent(
                                self.turn_publisher.clone(),
                                AgentEvent::Warning {
                                    message:
                                        "a prompt queued during a turn cannot carry images; the \
                                              images are back in the draft"
                                            .to_owned(),
                                },
                            ));
                        }
                    }
                }
            }
            ActorCommand::Steer {
                text,
                reply: response,
            } => {
                if text.trim().is_empty() {
                    reply(
                        response,
                        Err(SessionError::InvalidInput(
                            "steering text cannot be empty".into(),
                        )),
                    );
                    return;
                }

                self.session.agent.steer(text);
                self.shutdown.rearm();
                reply(response, Ok(()));
            }
            ActorCommand::Queue {
                text,
                reply: response,
            } => {
                if text.trim().is_empty() {
                    reply(
                        response,
                        Err(SessionError::InvalidInput(
                            "follow-up cannot be empty".into(),
                        )),
                    );
                    return;
                }

                if !self.pending_publications.has_space(1) {
                    reply(response, Err(publication_busy()));
                    return;
                }
                let item_id = uuid::Uuid::new_v4().to_string();
                match queue_add_journal(self.session, item_id.clone(), text.clone()).await {
                    Err(error) => reply(response, Err(error)),
                    Ok(()) => {
                        let id = allocate_turn_id(self.next_turn);
                        self.pending_queued.insert(
                            item_id.clone(),
                            PendingTurn {
                                id,
                                finish: None,
                                explicit: false,
                                images: Vec::new(),
                            },
                        );
                        self.queue.commit_add(QueuedInput { id: item_id, text });
                        self.shutdown.rearm();
                        let _ = response.send(Ok(()));
                        let epoch = self.publisher.epoch();
                        let transition = queue_transition(self.queue, self.watches, epoch);
                        self.pending_publications
                            .push_available(PendingPublication::transition(
                                self.publisher,
                                epoch,
                                transition,
                            ));
                    }
                }
            }
            ActorCommand::Resume {
                reply: response, ..
            } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before switching sessions".into(),
                    )),
                );
            }
            ActorCommand::SetMode {
                reply: response, ..
            } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before changing modes".into(),
                    )),
                );
            }
            ActorCommand::SetModel {
                reply: response, ..
            } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before changing models".into(),
                    )),
                );
            }
            #[cfg(test)]
            ActorCommand::FailNextJournalWrite { reply: response } => {
                if let Some(journal) = &self.session.journal {
                    journal.fail_next_write_for_test();
                    reply(response, Ok(()));
                } else {
                    reply(
                        response,
                        Err(SessionError::InvalidInput(
                            "session has no journal to fail".into(),
                        )),
                    );
                }
            }
            #[cfg(test)]
            ActorCommand::FailJournalWriteContaining {
                text,
                reply: response,
            } => {
                if let Some(journal) = &self.session.journal {
                    journal.fail_next_write_containing_for_test(text);
                    reply(response, Ok(()));
                } else {
                    reply(
                        response,
                        Err(SessionError::InvalidInput(
                            "session has no journal to fail".into(),
                        )),
                    );
                }
            }
            #[cfg(test)]
            ActorCommand::ArmAdmissionPark {
                reply: response, ..
            } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before arming admission".into(),
                    )),
                );
            }
            #[cfg(test)]
            ActorCommand::ArmAutomaticAdmissionPark {
                reply: response, ..
            } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before arming automatic admission".into(),
                    )),
                );
            }
            #[cfg(test)]
            ActorCommand::HoldJournalWriteContaining {
                text,
                reply: response,
            } => {
                if let Some(journal) = &self.session.journal {
                    let hold = journal.hold_next_write_containing_for_test(text);
                    reply(response, Ok(hold));
                } else {
                    reply(
                        response,
                        Err(SessionError::InvalidInput(
                            "session has no journal to hold".into(),
                        )),
                    );
                }
            }
            #[cfg(test)]
            ActorCommand::WatchPendingWriteBarrier { reply: response } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before observing journal writes".into(),
                    )),
                );
            }
            #[cfg(test)]
            ActorCommand::InjectPressurePublication {
                reply: response, ..
            } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before injecting publication pressure".into(),
                    )),
                );
            }
            #[cfg(test)]
            ActorCommand::TaskWriterForTest { reply: response } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before stopping the task writer".into(),
                    )),
                );
            }
            #[cfg(test)]
            ActorCommand::WaitForJournalIdle { reply: response } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before observing journal idleness".into(),
                    )),
                );
            }
            #[cfg(test)]
            ActorCommand::SteerMemberForTest {
                reply: response, ..
            } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before steering a member".into(),
                    )),
                );
            }
            #[cfg(test)]
            ActorCommand::FailNextWatchdogStop { reply: response } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before arming watchdog failure".into(),
                    )),
                );
            }
            #[cfg(test)]
            ActorCommand::ObserveState { reply: response } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before observing state".into(),
                    )),
                );
            }
            #[cfg(test)]
            ActorCommand::AbortCatalogTask { reply: response } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before aborting discovery".into(),
                    )),
                );
            }
            #[cfg(test)]
            ActorCommand::ObserveDiagnostics { reply: response } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before observing diagnostics".into(),
                    )),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ActiveEvent, ActorCommand, PUBLICATION_CAPACITY, PendingPublication, Publications,
        select_active_step,
    };
    use dx_core::agent::{TurnFinish, TurnOutcome};
    use dx_core::event::AgentEvent;
    use dx_core::policy::Mode;
    use dx_core::subagent::ChildStatus;

    use super::super::stream::{EventKind, SessionTransition};

    fn member_event(agent: &str) -> AgentEvent {
        AgentEvent::MemberState {
            agent: agent.to_owned(),
            name: None,
            status: ChildStatus::Paused,
            queued: false,
        }
    }

    #[test]
    fn paused_publication_cursors_are_immutable_bounded_and_epoch_ordered() {
        let (publisher, _receiver) = super::Publisher::open(1);
        let mut publications = Publications::new();
        let first_epoch = publisher.epoch();

        publications.push_available(PendingPublication::transition(
            &publisher,
            first_epoch,
            SessionTransition::ModeChanged { mode: Mode::Plan },
        ));
        assert!(publications.push_pause(publisher.clone(), first_epoch, vec![member_event("a1")]));
        publications.push_available(PendingPublication::transition(
            &publisher,
            first_epoch,
            SessionTransition::ModeChanged { mode: Mode::Coding },
        ));
        let second_epoch = publisher.advance_epoch();
        assert!(publications.push_pause(publisher.clone(), second_epoch, vec![member_event("a2")]));

        let mut order = Vec::new();
        for publication in &publications.items {
            match publication {
                PendingPublication::Transition { .. } => order.push(("transition", 0, Vec::new())),
                PendingPublication::Pause {
                    publisher, events, ..
                } => order.push((
                    "pause",
                    publisher.epoch(),
                    events
                        .iter()
                        .map(|event| match event {
                            AgentEvent::MemberState { agent, .. } => agent.clone(),
                            _ => unreachable!("pause cursor holds member states"),
                        })
                        .collect(),
                )),
                _ => unreachable!("test queues transitions and pauses only"),
            }
        }
        assert_eq!(
            order.len(),
            4,
            "intervening records keep their own positions"
        );
        assert_eq!(order[0].0, "transition");
        assert_eq!(order[1], ("pause", first_epoch, vec!["a1".to_owned()]));
        assert_eq!(order[2].0, "transition");
        assert_eq!(order[3], ("pause", second_epoch, vec!["a2".to_owned()]));
        assert_ne!(
            first_epoch, second_epoch,
            "separate cursors keep their own epoch"
        );

        let mut full = Publications::new();
        for index in 0..PUBLICATION_CAPACITY - 1 {
            full.push_available(PendingPublication::agent(
                &publisher,
                second_epoch,
                AgentEvent::Warning {
                    message: format!("record-{index}"),
                },
            ));
        }
        assert!(
            full.push_pause(publisher.clone(), second_epoch, vec![member_event("a3")]),
            "one reserved physical slot accepts the next pause cursor"
        );
        assert!(
            !full.push_pause(publisher.clone(), second_epoch, vec![member_event("a4")]),
            "a saturated outbox refuses another pause cursor without panicking or merging"
        );
    }

    #[tokio::test]
    async fn pause_cursors_respect_turn_reservations_and_publish_in_order() {
        let (publisher, mut receiver) = super::Publisher::open(128);
        let mut publications = Publications::new();
        let first_epoch = publisher.epoch();
        assert!(publications.reserve_turn());

        for index in 0..PUBLICATION_CAPACITY - super::PAUSE_PUBLICATION_RESERVE - 3 {
            publications.push_available(PendingPublication::agent(
                &publisher,
                first_epoch,
                AgentEvent::Warning {
                    message: format!("ordinary-{index}"),
                },
            ));
        }
        assert!(
            publications.push_pause(
                publisher.clone(),
                first_epoch,
                vec![member_event("reserved-pause")]
            ),
            "the reserved physical slot accepts one pause cursor alongside a turn reservation"
        );
        assert!(
            !publications.push_pause(
                publisher.clone(),
                first_epoch,
                vec![member_event("overflow-pause")]
            ),
            "an active turn reservation counts against the pause admission bound"
        );
        for index in 0..3 {
            publications.push_turn(PendingPublication::agent(
                &publisher,
                first_epoch,
                AgentEvent::Warning {
                    message: format!("turn-{index}"),
                },
            ));
        }
        publications.finish_turn();

        let cancel = tokio_util::sync::CancellationToken::new();
        while !publications.is_empty() {
            assert!(
                publications.flush_front(cancel.clone()).await,
                "bounded publications flush"
            );
            publications.complete_front();
        }

        let mut observed = Vec::new();
        while let Ok(record) = receiver.try_recv() {
            observed.push(record);
        }
        assert_eq!(
            observed.len(),
            (PUBLICATION_CAPACITY - super::PAUSE_PUBLICATION_RESERVE - 3) + 1 + 3,
            "every accepted publication is delivered exactly once"
        );
        let pause_index = observed
            .iter()
            .position(|record| {
                matches!(
                    &record.kind,
                    EventKind::Agent { event, .. }
                        if matches!(event.as_ref(), AgentEvent::MemberState { agent, .. } if agent == "reserved-pause")
                )
            })
            .expect("pause cursor emitted");
        assert_eq!(
            pause_index,
            PUBLICATION_CAPACITY - super::PAUSE_PUBLICATION_RESERVE - 3,
            "pause cursor stays behind all ordinary records queued before it"
        );
        assert!(observed.iter().all(|record| record.epoch == first_epoch));
        assert!(observed[..pause_index].iter().all(|record| matches!(
            &record.kind,
            EventKind::Agent { event, .. }
                if matches!(event.as_ref(), AgentEvent::Warning { message } if message.starts_with("ordinary-"))
        )));
        assert!(observed[pause_index + 1..].iter().all(|record| matches!(
            &record.kind,
            EventKind::Agent { event, .. }
                if matches!(event.as_ref(), AgentEvent::Warning { message } if message.starts_with("turn-"))
        )));
    }

    #[tokio::test]
    async fn pause_cursor_bound_counts_an_in_flight_publication_front() {
        let (publisher, mut receiver) = super::Publisher::open(1);
        let cancel = tokio_util::sync::CancellationToken::new();
        let epoch = publisher.epoch();
        assert!(
            publisher
                .publish_agent(
                    AgentEvent::Warning {
                        message: "stream-filled".to_owned(),
                    },
                    &cancel,
                )
                .await,
            "stream channel starts full"
        );
        let mut publications = Publications::new();
        assert!(publications.reserve_turn());
        publications.push_available(PendingPublication::agent(
            &publisher,
            epoch,
            AgentEvent::Warning {
                message: "ordinary-front".to_owned(),
            },
        ));
        tokio::select! {
            biased;
            _ = publications.flush_front(cancel.clone()) => {
                panic!("the full stream must keep the publication front pending")
            }
            _ = std::future::ready(()) => {}
        }
        assert!(publications.flushing.is_some());

        let mut ordinary_pushed = 0;
        while publications.has_space(1) {
            publications.push_available(PendingPublication::agent(
                &publisher,
                epoch,
                AgentEvent::Warning {
                    message: format!("ordinary-{ordinary_pushed}"),
                },
            ));
            ordinary_pushed += 1;
        }
        assert_eq!(
            ordinary_pushed + 1,
            PUBLICATION_CAPACITY - super::PAUSE_PUBLICATION_RESERVE - 3,
            "ordinary admissions leave exactly the reserved pause slot beyond the reservation"
        );
        assert!(
            publications.push_pause(
                publisher.clone(),
                epoch,
                vec![member_event("pending-front-pause")],
            ),
            "the reserved physical slot accepts one pause cursor"
        );
        assert!(
            !publications.push_pause(
                publisher.clone(),
                epoch,
                vec![member_event("pending-front-overflow")],
            ),
            "pending front and turn reservation fill the physical bound"
        );
        for index in 0..3 {
            publications.push_turn(PendingPublication::agent(
                &publisher,
                epoch,
                AgentEvent::Warning {
                    message: format!("turn-{index}"),
                },
            ));
        }
        publications.finish_turn();

        let filled = receiver.try_recv().expect("stream-filled record");
        assert!(matches!(
            filled.kind,
            EventKind::Agent { event, .. }
                if matches!(event.as_ref(), AgentEvent::Warning { message } if message == "stream-filled")
        ));
        let mut observed = Vec::new();
        while !publications.is_empty() {
            assert!(
                publications.flush_front(cancel.clone()).await,
                "pending front and queued publications flush in order"
            );
            publications.complete_front();
            observed.push(receiver.try_recv().expect("flushed record"));
        }
        assert_eq!(
            observed.len(),
            PUBLICATION_CAPACITY,
            "every accepted record, reserved pause and turn publication is delivered"
        );
        let pause_index = observed
            .iter()
            .position(|record| {
                matches!(
                    &record.kind,
                    EventKind::Agent { event, .. }
                        if matches!(
                            event.as_ref(),
                            AgentEvent::MemberState { agent, .. } if agent == "pending-front-pause"
                        )
                )
            })
            .expect("pause cursor emitted");
        assert_eq!(
            pause_index,
            PUBLICATION_CAPACITY - super::PAUSE_PUBLICATION_RESERVE - 3,
            "pause cursor follows the pending front and ordinary records"
        );
        assert!(observed.iter().all(|record| record.epoch == epoch));
    }

    #[tokio::test]
    async fn completion_beats_a_populated_command_channel() {
        let (command_tx, mut command_rx) = tokio::sync::mpsc::channel(1);
        let (reply, _reply_rx) = tokio::sync::oneshot::channel();
        command_tx
            .try_send(ActorCommand::Queue {
                text: "queued follow-up".to_owned(),
                reply,
            })
            .expect("the command channel accepts one ready command");

        let mut run = std::pin::pin!(std::future::ready(Ok::<TurnOutcome, dx_core::AgentError>(
            TurnOutcome {
                steps: 1,
                finish: TurnFinish::Stop,
            },
        )));

        let event = select_active_step(
            &mut run,
            std::future::pending::<()>(),
            std::future::pending::<bool>(),
            std::future::pending::<
                Result<super::ProcessExit, tokio::sync::broadcast::error::RecvError>,
            >(),
            std::future::pending::<()>(),
            command_rx.recv(),
            std::future::pending::<()>(),
        )
        .await;

        assert!(
            matches!(
                event,
                ActiveEvent::Finished(Ok(TurnOutcome {
                    steps: 1,
                    finish: TurnFinish::Stop,
                }))
            ),
            "a ready completion must win over a populated command channel"
        );
    }

    #[tokio::test]
    async fn multiple_pause_cursors_drain_in_epoch_order_through_publisher() {
        let (publisher, mut receiver) = super::Publisher::open(8);
        let first_epoch = publisher.epoch();
        let mut publications = Publications::new();
        publications.push_available(PendingPublication::transition(
            &publisher,
            first_epoch,
            SessionTransition::ModeChanged { mode: Mode::Plan },
        ));
        assert!(
            publications.push_pause(
                publisher.clone(),
                first_epoch,
                vec![member_event("a1"), member_event("a2")],
            ),
            "first epoch cursor accepted"
        );
        publications.push_available(PendingPublication::agent(
            &publisher,
            first_epoch,
            AgentEvent::Warning {
                message: "between".to_owned(),
            },
        ));
        let second_epoch = publisher.advance_epoch();
        assert_ne!(first_epoch, second_epoch);
        assert!(
            publications.push_pause(publisher.clone(), second_epoch, vec![member_event("a3")],),
            "second epoch cursor accepted"
        );
        publications.push_available(PendingPublication::agent(
            &publisher,
            second_epoch,
            AgentEvent::Warning {
                message: "tail".to_owned(),
            },
        ));

        let cancel = tokio_util::sync::CancellationToken::new();
        while !publications.is_empty() {
            assert!(
                publications.flush_front(cancel.clone()).await,
                "each publication drains through the real publisher"
            );
            publications.complete_front();
        }
        let mut records = Vec::new();
        while let Ok(record) = receiver.try_recv() {
            records.push(record);
        }
        assert_eq!(
            records.len(),
            6,
            "every event in every cursor delivered once"
        );
        let labels = records
            .iter()
            .map(|record| match &record.kind {
                EventKind::Transition(SessionTransition::ModeChanged { mode }) => {
                    format!("mode-{mode:?}@{}", record.epoch)
                }
                EventKind::Agent { event, .. } => match event.as_ref() {
                    AgentEvent::MemberState { agent, .. } => {
                        format!("{agent}@{}", record.epoch)
                    }
                    AgentEvent::Warning { message } => {
                        format!("{message}@{}", record.epoch)
                    }
                    other => panic!("unexpected event: {other:?}"),
                },
                other => panic!("unexpected kind: {other:?}"),
            })
            .collect::<Vec<_>>();
        assert_eq!(
            labels,
            vec![
                format!("mode-Plan@{first_epoch}"),
                format!("a1@{first_epoch}"),
                format!("a2@{first_epoch}"),
                format!("between@{first_epoch}"),
                format!("a3@{second_epoch}"),
                format!("tail@{second_epoch}"),
            ],
            "multiple cursors keep FIFO order, immutability and their own epochs"
        );
        assert!(
            records.windows(2).all(|pair| pair[0].seq < pair[1].seq),
            "delivered sequence numbers strictly increase"
        );
    }
}
