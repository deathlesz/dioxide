//! The one actor that owns a live session, its queue, and its turns.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use dx_core::Secret;
use dx_core::agent::ConversationSnapshot;
use dx_core::content::ImageInput;
use dx_core::event::{
    AgentEvent, EventEmitter, HistoryEntry, MemberFailureRecord, SkillActivation, SkillInvocation,
    UserMessageSource,
};
use dx_core::journal::UsageRecord;
use dx_core::metrics::UsageScope;
use dx_core::notice::ProcessNotice;
use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use tokio::sync::{Notify, broadcast, mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use super::discovery::RuntimeDiscovery;
use super::handle::{Prompt, SessionEvents, SessionHandle, SkillDelivery, TurnTicket};
use super::open::{
    IdleWake, OpenOptions, OpenTarget, ResumeRestrictions, SessionError, compose_session,
    map_session_error, prepare_journal,
};
use super::processes::ProgressControl;
use super::requests::{
    AttachmentInput, MemberHistory, MemberHistoryContext, ProcessDetail, ProcessOutput,
    SessionSummary, SkillCatalogSnapshot, SkillSummary, UsageSnapshotReply,
    skill_invocation_occurrence,
};
use super::shutdown::{SessionShutdown, TerminalFailure, TerminalResult};
use super::side::SideQuestions;
use super::stream::{Origin, Publisher, STREAM_CAPACITY, SessionTransition, TurnId};
use super::subscriptions::{
    AgentSnapshot, AgentsSnapshot, ChatGptLoginAttempt, ChatGptLoginSnapshot, ChatGptLoginUpdate,
    ContextSnapshot, McpAction, ProcessesSnapshot, QueueSnapshot, ReasoningSnapshot, TasksSnapshot,
    WatchHub,
};
use crate::compose::Session;
use crate::driver::mode;
use crate::driver::notices::{NoticeScope, deliver_pending};
use crate::driver::{
    Adoption, Attachments, Queue, ResumePolicyError, TurnContext, Warming, WarmingOutcome,
    bind_prepared_session, commit_prompt_message, commit_queued_skill_message,
    commit_skill_message, journal_failure, prepare_turn, resume_policy, session_has_model,
};
use crate::metrics::limits::{
    AUTH_CHANGED_REASON, LimitsController, LimitsToken, MODEL_CHANGED_REASON,
};
use crate::model_select::ModelPin;
use crate::providers::Route;
use crate::session::{PauseFailureReceipt, QueuedInput, SessionId, SessionJournal};
use crate::skills::SkillCatalog;
use crate::state::StatePaths;
use crate::usage::UsageLedger;
use dx_tools::{ManagedProcesses, ProcessExit};
use sha2::{Digest, Sha256};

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
        idle_only: bool,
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
        reply: oneshot::Sender<Result<bool, SessionError>>,
    },
    Dequeue {
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    Fork {
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    Compact {
        focus: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    CompactMember {
        focus: String,
        agent: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    CancelMemberCompaction {
        agent: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    MemberCompactionFinished,
    Handoff {
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    Rewind {
        user_index: usize,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    NewSession {
        idle_only: bool,
        mode: Option<Mode>,
        seed: Option<String>,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    RemoveAttachment {
        id: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    ActivateSkill {
        epoch: u64,
        agent: Option<String>,
        invocation: SkillInvocation,
        delivery: SkillDelivery,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    /// Put a skill message in the conversation for the next caller-submitted
    /// turn without starting an idle turn on its own.
    LoadSkill {
        invocation: SkillInvocation,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    SetReasoningEffort {
        effort: dx_core::provider::ReasoningEffort,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    StopProcess {
        id: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    Attach {
        epoch: u64,
        input: super::requests::AttachmentInput,
        reply: oneshot::Sender<Result<String, SessionError>>,
    },
    InspectProcess {
        id: String,
        reply: oneshot::Sender<Result<super::requests::ProcessDetail, SessionError>>,
    },
    ProcessOutput {
        id: String,
        reply: oneshot::Sender<Result<super::requests::ProcessOutput, SessionError>>,
    },
    SwarmView {
        reply: oneshot::Sender<Result<Option<super::requests::SwarmView>, SessionError>>,
    },
    ProcessesSnapshot {
        reply: oneshot::Sender<Result<ProcessesSnapshot, SessionError>>,
    },
    MemberHistory {
        agent: String,
        epoch: u64,
        open_generation: u64,
        reply: oneshot::Sender<Result<super::requests::MemberHistory, SessionError>>,
    },
    UsageSnapshot {
        scope: dx_core::metrics::UsageScope,
        reply: oneshot::Sender<Result<super::requests::UsageSnapshotReply, SessionError>>,
    },
    OpenUsageLimits {
        request_id: u64,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    CloseUsageLimits {
        request_id: u64,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    SaveApiKey {
        provider: &'static str,
        key: dx_core::Secret,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    SaveLitellm {
        url: Option<String>,
        key: dx_core::Secret,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    ChatGptLogin {
        generation: u64,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    ChatGptPaste {
        generation: u64,
        key: dx_core::Secret,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    ChatGptCancel {
        generation: u64,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    Logout {
        provider: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    RetryCatalog {
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    RecordOnboarding {
        status: crate::onboarding::OnboardingStatus,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    ListSessions {
        reply: oneshot::Sender<Result<Vec<super::requests::SessionSummary>, SessionError>>,
    },
    DeleteSession {
        id: SessionId,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    Skills {
        target: Option<String>,
        generation: u64,
        reply: oneshot::Sender<Result<SkillCatalogSnapshot, SessionError>>,
    },
    PromptHistory {
        reply: oneshot::Sender<Result<Vec<String>, SessionError>>,
    },
    Btw {
        id: u64,
        question: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    BtwCancel {
        id: u64,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    Swarm {
        command: crate::swarm::SwarmCommand,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    MessageMember {
        target: String,
        text: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    FinishRun {
        reply: oneshot::Sender<Result<Option<dx_core::event::SwarmSummary>, SessionError>>,
    },
    CatalogSnapshot {
        reply: oneshot::Sender<Result<super::subscriptions::CatalogSnapshot, SessionError>>,
    },
    McpSnapshot {
        reply: oneshot::Sender<Result<super::subscriptions::McpSnapshot, SessionError>>,
    },
    McpAction {
        epoch: u64,
        server: String,
        generation: u64,
        action: McpAction,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    MemberHistoryReady {
        completion: Box<MemberHistoryCompletion>,
    },
    SkillCatalogReady {
        completion: Box<SkillCatalogCompletion>,
    },
    SkillPrepared {
        completion: Box<SkillPreparedCompletion>,
    },
    QueuedSkillValidated {
        item_id: String,
        epoch: u64,
        result: Result<(), String>,
    },
    #[cfg(any(test, feature = "test-support"))]
    FailNextJournalWrite {
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    #[cfg(test)]
    SeedSteering {
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    #[cfg(test)]
    UseLoopbackGo {
        url: String,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
    #[cfg(test)]
    PressureProcessStop {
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
    HoldJournalSyncForTest {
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
    #[cfg(test)]
    ArmProgressExitPark {
        entered: oneshot::Sender<()>,
        reply: oneshot::Sender<Result<(), SessionError>>,
    },
}

// Reserve the cleanup warning and the ordered process snapshot before stopping.
async fn stop_managed_process(
    session: &Session,
    _progress_control: &ProgressControl,
    pending: &mut Publications,
    publisher: &Publisher,
    id: &str,
) -> Result<(), SessionError> {
    if !pending.has_space(2) {
        return Err(publication_busy());
    }
    let epoch = publisher.epoch();
    let result = session
        .processes
        .stop(id)
        .await
        .map_err(|error| SessionError::InvalidInput(error.to_string()));
    #[cfg(test)]
    let result = result.map(|mut snapshot| {
        if let Some(message) = _progress_control.stop_cleanup_error.lock().unwrap().take() {
            snapshot.cleanup_error = Some(message);
        }
        snapshot
    });
    if let Ok(snapshot) = &result
        && let Some(message) = &snapshot.cleanup_error
    {
        pending.push_available(PendingPublication::agent(
            publisher,
            epoch,
            AgentEvent::Warning {
                message: message.clone(),
            },
        ));
    }
    pending.push_available(PendingPublication::transition(
        publisher,
        epoch,
        SessionTransition::Processes {
            processes: session.processes.list_current(),
        },
    ));
    result.map(|_| ())
}

async fn persist_attachment(
    session: &Session,
    paths: &StatePaths,
    attachments: &Attachments,
    publisher: &Publisher,
    epoch: u64,
    input: AttachmentInput,
) -> Result<ImageInput, SessionError> {
    if epoch != publisher.epoch() {
        return Err(SessionError::Busy(
            "session changed before the image was attached".into(),
        ));
    }
    let Some(journal) = session.journal.clone() else {
        return Err(SessionError::InvalidInput(
            "attachments require a saved session".into(),
        ));
    };

    let image = store_image(
        paths.clone(),
        journal.id().clone(),
        input,
        attachments.max_encoded_bytes(),
    )
    .await?;

    journal
        .record_attachment(image.clone())
        .await
        .map_err(|error| map_session_error("could not record the attachment".into(), error))?;

    Ok(image)
}

async fn store_image(
    paths: StatePaths,
    id: SessionId,
    input: AttachmentInput,
    limit: usize,
) -> Result<ImageInput, SessionError> {
    tokio::task::spawn_blocking(move || match input {
        AttachmentInput::Path(path) => crate::images::attach_path(&paths, &id, &path, limit),
        AttachmentInput::Bytes { bytes, media_type } => {
            crate::images::attach_bytes(&paths, &id, &bytes, media_type.as_deref(), limit)
        }
    })
    .await
    .map_err(|error| SessionError::Storage(format!("attachment task failed: {error}")))?
    .map_err(SessionError::InvalidInput)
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
    skill: Option<SkillInvocation>,
    skill_truncated: bool,
    finish: Option<oneshot::Sender<Result<dx_core::agent::TurnOutcome, SessionError>>>,
}

/// A record waiting for bounded stream capacity, with the immutable epoch it
/// was committed in captured in its scoped publisher.
enum PendingPublication {
    Batch {
        publisher: Publisher,
        events: Box<dyn Iterator<Item = AgentEvent> + Send>,
    },
    Transitions {
        publisher: Publisher,
        transitions: Box<dyn Iterator<Item = SessionTransition> + Send>,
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
            Self::Transitions {
                publisher,
                transitions,
            } => {
                for transition in transitions {
                    if !publisher.publish_transition(transition, &cancel).await {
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

    fn push_transitions(
        &mut self,
        publisher: &Publisher,
        epoch: u64,
        transitions: impl Iterator<Item = SessionTransition> + Send + 'static,
    ) {
        let mut transitions = transitions.peekable();
        if transitions.peek().is_some() {
            self.push_available(PendingPublication::Transitions {
                publisher: publisher.scoped(epoch, None, Origin::Root),
                transitions: Box::new(transitions),
            });
        }
    }
}

/// A model, mode or session switch picked while a turn is running, applied at
/// its boundary so the running request keeps the configuration it started with.
#[derive(Default)]
struct Boundary {
    model: Option<ModelPin>,
    mode: Option<Mode>,
    new_session: Option<(Option<Mode>, Option<String>)>,
    mcp_actions: Vec<PendingMcpAction>,
}

struct PendingMcpAction {
    epoch: u64,
    server: String,
    generation: u64,
    action: McpAction,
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
    final_result: Option<TerminalResult>,
    wake: Option<Arc<Notify>>,
    snapshot: ConversationSnapshot,
    btw: SideQuestions,
    auth_sources: crate::AuthSources,
    auth_generation: u64,
    /// The canonical LiteLLM URL saved in `auth.json`, mirrored into every
    /// auth snapshot so a frontend can tell a saved endpoint from the active one.
    litellm_saved_url: Option<String>,
    remember_model: bool,
    limits: LimitsController,
    progress_control: ProgressControl,
    progress_task: Option<tokio::task::JoinHandle<()>>,
    pending_skill_turn: bool,
    login_attempt: Option<ChatGptLoginAttempt>,
    login_paste: Option<mpsc::Sender<Secret>>,
    login_cancel: Option<CancellationToken>,
    login_result: Option<(
        ChatGptLoginAttempt,
        oneshot::Receiver<Result<(), crate::chatgpt_auth::Error>>,
    )>,
    deferred_login: Option<(ChatGptLoginAttempt, Result<(), crate::chatgpt_auth::Error>)>,
    boundary: Boundary,
    pending_skill_preps: usize,
    superseded_skill_preps: usize,
    pending_queued_skill_validation: Option<String>,
    validated_queued_skill: Option<String>,
    deferred_skill_finishes: VecDeque<Box<SkillPreparedCompletion>>,
    deferred_ordered: VecDeque<DeferredOrderedCommand>,
    pending_compaction: Option<PendingCompaction>,
    deferred_for_compaction: VecDeque<ActorCommand>,
    completion_tx: mpsc::Sender<ActorCommand>,
    completion_rx: mpsc::Receiver<ActorCommand>,
    command_rx: mpsc::Receiver<ActorCommand>,
}

/// Only a dispatched write whose caller was cancelled can outlive a switch.
/// Keep at most one finalizer, joined before the next open or terminal result.
enum RetiredJournal {
    Pending(tokio::task::JoinHandle<Result<(), RetirementFailure>>),
    Failed(RetirementFailure),
}

/// An ordered input command held while an earlier skill preparation is
/// still running. Captured epochs let session switches reject old commands
/// instead of applying them to the replacement session.
struct DeferredOrderedCommand {
    epoch: u64,
    command: ActorCommand,
}

/// One `/compact` request waiting for the active turn to settle before it runs.
struct PendingCompaction {
    focus: String,
    reply: oneshot::Sender<Result<(), SessionError>>,
    hold: dx_core::CompactionHold,
    wake_hold: Option<dx_core::subagent::WakeHold>,
    cancel: CancellationToken,
}

fn is_ordered_command(command: &ActorCommand) -> bool {
    matches!(
        command,
        ActorCommand::Submit { .. }
            | ActorCommand::Steer { .. }
            | ActorCommand::Queue { .. }
            | ActorCommand::Dequeue { .. }
            | ActorCommand::ActivateSkill { .. }
            | ActorCommand::LoadSkill { .. }
    )
}

/// Commands whose input or wake delivery must wait for a compaction pass to end.
fn deferred_during_compaction(command: &ActorCommand) -> bool {
    matches!(
        command,
        ActorCommand::Submit { .. }
            | ActorCommand::Steer { .. }
            | ActorCommand::Queue { .. }
            | ActorCommand::Dequeue { .. }
            | ActorCommand::MessageMember { .. }
            | ActorCommand::Swarm { .. }
            | ActorCommand::ActivateSkill { .. }
            | ActorCommand::LoadSkill { .. }
            | ActorCommand::NewSession { .. }
            | ActorCommand::SkillPrepared { .. }
            | ActorCommand::QueuedSkillValidated { .. }
    )
}

/// Whether root or a member owns a compaction pass that holds new turns and notices.
fn compaction_barrier_active(session: &Session) -> bool {
    session.agent.compaction_status().is_active()
        || session
            .agents
            .as_ref()
            .is_some_and(|agents| agents.registry.compaction_active())
}

/// Commands whose input or wake delivery must wait for a compaction pass to end.
fn command_waits_for_compaction(session: &Session, command: &ActorCommand) -> bool {
    deferred_during_compaction(command) && compaction_barrier_active(session)
}

fn start_member_compaction(
    focus: String,
    session: &Session,
    completion_tx: &mpsc::Sender<ActorCommand>,
    agent: String,
    reply: oneshot::Sender<Result<(), SessionError>>,
) {
    let Some(agents) = session.agents.as_ref() else {
        let _ = reply.send(Err(SessionError::InvalidInput(format!(
            "no agent named @{agent}: this session has no child agents"
        ))));

        return;
    };
    let id = match agents.registry.resolve_one(&agent) {
        Ok(id) => id,
        Err(error) => {
            let _ = reply.send(Err(SessionError::InvalidInput(error)));

            return;
        }
    };
    let receiver = match agents.registry.compact_member_focused(&id, focus) {
        Ok(receiver) => receiver,
        Err(error) => {
            let _ = reply.send(Err(SessionError::InvalidInput(error)));

            return;
        }
    };
    let completion_tx = completion_tx.clone();
    tokio::spawn(async move {
        let result = match receiver.await {
            Ok(Ok(dx_core::CompactionOutcome::Compacted)) => Ok(()),
            Ok(Ok(dx_core::CompactionOutcome::NoSavings)) => Err(SessionError::InvalidInput(
                "Skipped compaction: checkpoint would not reduce estimated input".into(),
            )),
            Ok(Ok(dx_core::CompactionOutcome::NothingToCompact)) => {
                Err(SessionError::InvalidInput(
                    "nothing to compact: no safe compactable prefix exists outside the retained \
                     recent context"
                        .to_owned(),
                ))
            }
            Ok(Err(dx_core::AgentError::Cancelled)) => Err(SessionError::Busy(
                "compaction was cancelled; the context was kept".to_owned(),
            )),
            Ok(Err(dx_core::AgentError::Journal(message))) => Err(SessionError::Storage(message)),
            Ok(Err(error)) => Err(SessionError::InvalidInput(error.to_string())),
            Err(_) => Err(SessionError::Failed(
                "member compaction ended before reporting its result".to_owned(),
            )),
        };
        let _ = reply.send(result);
        let _ = completion_tx
            .send(ActorCommand::MemberCompactionFinished)
            .await;
    });
}

fn cancel_member_compaction(session: &Session, agent: &str) -> Result<(), SessionError> {
    let Some(agents) = session.agents.as_ref() else {
        return Err(SessionError::InvalidInput(format!(
            "no agent named @{agent}: this session has no child agents"
        )));
    };
    let id = agents
        .registry
        .resolve_one(agent)
        .map_err(SessionError::InvalidInput)?;
    if agents.registry.cancel_member_compaction(&id) {
        Ok(())
    } else {
        Err(SessionError::InvalidInput(format!(
            "@{agent} is not compacting"
        )))
    }
}

fn reject_ordered_command(command: ActorCommand, error: SessionError) {
    match command {
        ActorCommand::Submit { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        ActorCommand::Steer { reply, .. }
        | ActorCommand::Queue { reply, .. }
        | ActorCommand::Dequeue { reply, .. }
        | ActorCommand::ActivateSkill { reply, .. }
        | ActorCommand::LoadSkill { reply, .. } => {
            let _ = reply.send(Err(error));
        }
        _ => {}
    }
}

fn stale_pending_command() -> SessionError {
    SessionError::InvalidInput(
        "the session changed; this pending command belongs to an earlier session and was not applied"
            .to_owned(),
    )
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
    Login(
        ChatGptLoginAttempt,
        Result<Result<(), crate::chatgpt_auth::Error>, oneshot::error::RecvError>,
    ),
    Publication(bool),
    ProcessExit(Result<ProcessExit, broadcast::error::RecvError>),
    Watch,
    Pause,
    Wake,
    Discovery,
    WarmingDeadline,
    WarmingFinished(WarmingOutcome),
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

/// Persist a reasoning effort before installing it on the live agent.
async fn commit_reasoning_effort(
    session: &Session,
    effort: ReasoningEffort,
) -> Result<(), SessionError> {
    if let Some(journal) = &session.journal {
        journal
            .record_settings(None, session.mode, effort)
            .await
            .map_err(|error| map_session_error("cannot record reasoning effort".into(), error))?;
    }

    session.agent.set_reasoning_effort(effort);
    Ok(())
}

/// Read retained audit and reasoning from a session journal, as fork does.
async fn load_journal_history(
    paths: StatePaths,
    id: SessionId,
    operation: &str,
) -> Result<
    Option<(
        Vec<dx_core::codemode::AuditCall>,
        Vec<dx_core::event::HistoryReasoning>,
    )>,
    SessionError,
> {
    let loaded = tokio::task::spawn_blocking(move || crate::session::load_read_only(&paths, &id))
        .await
        .map_err(|error| {
            SessionError::Storage(format!("cannot read {operation} source: {error}"))
        })?;

    match loaded {
        Ok(loaded) => Ok(Some((loaded.nested_audit, loaded.reasoning_history))),
        Err(SessionError::NotFound(_)) => Ok(None),
        Err(error) => Err(SessionError::Storage(format!(
            "cannot {operation}: cannot read the session journal: {error}"
        ))),
    }
}

/// The warning text for a failed sign-in, suppressing only a typed cancel.
fn login_error_warning(error: &crate::chatgpt_auth::Error) -> Option<String> {
    if matches!(error, crate::chatgpt_auth::Error::Cancelled) {
        None
    } else {
        Some(error.to_string())
    }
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

async fn queue_add_skill_journal(
    session: &Session,
    id: String,
    text: String,
    skill: Option<SkillActivation>,
) -> Result<(), SessionError> {
    if let Some(journal) = &session.journal {
        journal
            .queue_add_skill(id, text, skill)
            .await
            .map_err(|error| {
                map_session_error("could not record the queued follow-up".into(), error)
            })
    } else {
        Ok(())
    }
}

/// One catalog skill prepared for a user activation before admission.
struct PreparedSkill {
    prompt: String,
    activation: SkillActivation,
    /// The member this activation is bound to; `None` is the root session.
    target_id: Option<dx_core::subagent::AgentId>,
}

enum PendingSkillKind {
    Enter { schedule_turn: bool },
    Steer,
    Queue,
    Member,
}

struct PendingSkill {
    epoch: u64,
    kind: PendingSkillKind,
    reply: oneshot::Sender<Result<(), SessionError>>,
}

pub(super) struct SkillPreparedCompletion {
    request: PendingSkill,
    outcome: Result<PreparedSkill, SessionError>,
}

struct PendingSkillCatalog {
    target: String,
    generation: u64,
    epoch: u64,
    reply: oneshot::Sender<Result<SkillCatalogSnapshot, SessionError>>,
}

enum SkillCatalogRead {
    Ready(Vec<SkillSummary>),
    Failed(SessionError),
}

pub(super) struct SkillCatalogCompletion {
    request: PendingSkillCatalog,
    outcome: SkillCatalogRead,
}

struct MemberHistoryReply {
    agent: String,
    epoch: u64,
    open_generation: u64,
    view_session: String,
    fallback_key: Option<String>,
    existing_fallback: Option<MemberFailureRecord>,
}

struct PendingMemberHistory {
    context: MemberHistoryReply,
    reply: oneshot::Sender<Result<MemberHistory, SessionError>>,
}

enum MemberHistoryRead {
    Ready(MemberViewParts),
    Unavailable(String),
    JoinFailed,
}

pub(super) struct MemberHistoryCompletion {
    request: PendingMemberHistory,
    outcome: MemberHistoryRead,
}

struct SkillTaskInput {
    target_id: Option<dx_core::subagent::AgentId>,
    target_label: String,
    root_skills: Option<Arc<SkillCatalog>>,
    member_catalog: Option<(
        crate::children::ChildRuntime,
        dx_core::subagent::SpawnRequest,
    )>,
    invocation: SkillInvocation,
    max_output_bytes: usize,
}

fn skill_task_input(
    session: &Session,
    target: Option<&str>,
    invocation: SkillInvocation,
) -> Result<SkillTaskInput, SessionError> {
    let max_output_bytes = session.max_output_bytes;
    match target {
        None => Ok(SkillTaskInput {
            target_id: None,
            target_label: String::new(),
            root_skills: Some(Arc::clone(&session.skills)),
            member_catalog: None,
            invocation,
            max_output_bytes,
        }),
        Some(target) => {
            let (id, request) = resolve_member_target(session, target)?;
            let agents = session.agents.as_ref().ok_or_else(|| {
                SessionError::InvalidInput(format!(
                    "no agent named @{target}: this session has no child agents"
                ))
            })?;

            Ok(SkillTaskInput {
                target_id: Some(id),
                target_label: target.to_owned(),
                root_skills: None,
                member_catalog: Some((agents.runtime.clone(), request)),
                invocation,
                max_output_bytes,
            })
        }
    }
}

fn prepare_skill_blocking(input: SkillTaskInput) -> Result<PreparedSkill, SessionError> {
    let SkillTaskInput {
        target_id,
        target_label,
        root_skills,
        member_catalog,
        invocation,
        max_output_bytes,
    } = input;
    let invocation = SkillInvocation::new(invocation.name, invocation.value);
    let name = invocation.name.clone();
    let value = invocation.value.clone();
    let member_target = target_id.is_some();
    let prepared = (|| {
        let (catalog, trusted_workspace) = match member_catalog {
            Some((runtime, request)) => {
                let resolved = crate::children::member_skill_target(&runtime, &request);

                (
                    Arc::new(crate::skills::SkillCatalog::discover(&resolved.roots)),
                    resolved.trusted_workspace,
                )
            }
            None => (
                root_skills.expect("root target carries the session catalog"),
                true,
            ),
        };
        let source = catalog.get(&name).map(|skill| skill.source);
        let document = catalog.load(&name).map_err(|error| {
            if member_target && !trusted_workspace {
                format!(
                    "skill `{name}` is not available for @{target_label}: the target workspace is not trusted ({error})"
                )
            } else if member_target {
                format!("{error} (for @{target_label})")
            } else {
                error
            }
        })?;
        let source = source.ok_or_else(|| {
            if member_target {
                format!("unknown skill `{name}` for @{target_label}")
            } else {
                format!("unknown skill `{name}`")
            }
        })?;
        let (prompt, truncated) = dx_tools::skill::format_skill(
            &document,
            dx_tools::SkillLoadSource::User,
            value.as_deref(),
            max_output_bytes,
        )?;
        let version = skill_version(source, &document);

        Ok::<_, String>((prompt, truncated, source, version))
    })()
    .map_err(SessionError::InvalidInput)?;

    let (prompt, truncated, source, version) = prepared;
    let target_activation = target_id.as_ref().map(ToString::to_string);

    Ok(PreparedSkill {
        prompt,
        activation: SkillActivation::new(
            invocation,
            truncated,
            target_activation,
            Some(source.label().to_owned()),
            Some(version),
        ),
        target_id,
    })
}

fn spawn_skill_preparation(
    input: SkillTaskInput,
    request: PendingSkill,
    completion_tx: &mpsc::Sender<ActorCommand>,
) {
    #[cfg(test)]
    let gate_name = input.invocation.name.clone();
    let completion_tx = completion_tx.clone();
    tokio::spawn(async move {
        let task = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            skill_prep_gate::wait(&gate_name);
            prepare_skill_blocking(input)
        });
        let outcome = match task.await {
            Ok(result) => result,
            Err(error) => Err(SessionError::Storage(format!("skill task failed: {error}"))),
        };
        let _ = completion_tx
            .send(ActorCommand::SkillPrepared {
                completion: Box::new(SkillPreparedCompletion { request, outcome }),
            })
            .await;
    });
}

fn start_skill_catalog_reply(
    session: &Session,
    completion_tx: &mpsc::Sender<ActorCommand>,
    epoch: u64,
    target: Option<String>,
    generation: u64,
    reply: oneshot::Sender<Result<SkillCatalogSnapshot, SessionError>>,
) {
    let Some(target) = target else {
        let _ = reply.send(Ok(SkillCatalogSnapshot {
            target: None,
            generation,
            skills: skill_summaries(&session.skills),
        }));
        return;
    };
    let (_id, spawn_request) = match resolve_member_target(session, &target) {
        Ok(resolved) => resolved,
        Err(error) => {
            let _ = reply.send(Err(error));
            return;
        }
    };
    let Some(agents) = session.agents.as_ref() else {
        let _ = reply.send(Err(SessionError::InvalidInput(format!(
            "no agent named @{target}: this session has no child agents"
        ))));
        return;
    };
    let runtime = agents.runtime.clone();
    let pending = PendingSkillCatalog {
        target,
        generation,
        epoch,
        reply,
    };
    let completion_tx = completion_tx.clone();
    tokio::spawn(async move {
        let task = tokio::task::spawn_blocking(move || {
            let resolved = crate::children::member_skill_target(&runtime, &spawn_request);
            let catalog = crate::skills::SkillCatalog::discover(&resolved.roots);
            skill_summaries(&catalog)
        });
        let outcome = match task.await {
            Ok(skills) => SkillCatalogRead::Ready(skills),
            Err(error) => SkillCatalogRead::Failed(SessionError::Storage(format!(
                "skill catalog task failed: {error}"
            ))),
        };
        let _ = completion_tx
            .send(ActorCommand::SkillCatalogReady {
                completion: Box::new(SkillCatalogCompletion {
                    request: pending,
                    outcome,
                }),
            })
            .await;
    });
}

fn complete_skill_catalog(
    session: &Session,
    publisher: &Publisher,
    completion: SkillCatalogCompletion,
) {
    let SkillCatalogCompletion { request, outcome } = completion;
    let PendingSkillCatalog {
        target,
        generation,
        epoch,
        reply,
    } = request;
    let result = if epoch != publisher.epoch() {
        Err(SessionError::Locked(
            "the session changed before this skill catalog request".into(),
        ))
    } else if let Err(error) = resolve_member_target(session, &target) {
        Err(error)
    } else {
        match outcome {
            SkillCatalogRead::Ready(skills) => Ok(SkillCatalogSnapshot {
                target: Some(target),
                generation,
                skills,
            }),
            SkillCatalogRead::Failed(error) => Err(error),
        }
    };
    let _ = reply.send(result);
}

fn spawn_member_history_read(
    session: &Session,
    paths: &StatePaths,
    completion_tx: &mpsc::Sender<ActorCommand>,
    agent: String,
    requested_epoch: u64,
    open_generation: u64,
    reply: oneshot::Sender<Result<MemberHistory, SessionError>>,
) {
    let (known, working) = member_state(session, &agent);
    let session_id = current_recorded_session(session);
    let view_session = session_id.clone().unwrap_or_default();
    let fallback_key = session_id.clone();
    let fallback = member_failure_fallback(
        session_member_runtime(session),
        fallback_key.as_deref(),
        &agent,
    );
    let existing_fallback = fallback.clone();
    let request = PendingMemberHistory {
        context: MemberHistoryReply {
            agent: agent.clone(),
            epoch: requested_epoch,
            open_generation,
            view_session,
            fallback_key,
            existing_fallback,
        },
        reply,
    };
    let paths = paths.clone();
    let target = agent;
    let blocking_session = session_id;
    let gate_generation = open_generation;
    let completion_tx = completion_tx.clone();
    tokio::spawn(async move {
        let read = tokio::task::spawn_blocking(move || {
            let result = member_transcript_parts_with_failure(
                &paths,
                blocking_session.as_deref(),
                known,
                &target,
                working,
                fallback,
            );
            member_history_read_gate(blocking_session.as_deref(), &target, gate_generation);
            result
        })
        .await;
        let outcome = match read {
            Ok(Ok(parts)) => MemberHistoryRead::Ready(parts),
            Ok(Err(message)) => MemberHistoryRead::Unavailable(message),
            Err(_) => MemberHistoryRead::JoinFailed,
        };
        let _ = completion_tx
            .send(ActorCommand::MemberHistoryReady {
                completion: Box::new(MemberHistoryCompletion { request, outcome }),
            })
            .await;
    });
}

fn member_history_failure_result(
    session: &Session,
    publisher: &Publisher,
    pending_publications: &mut Publications,
    reply: MemberHistoryReply,
) -> MemberHistory {
    let MemberHistoryReply {
        agent,
        epoch,
        open_generation,
        view_session,
        fallback_key,
        existing_fallback,
    } = reply;
    let (record, new_failure) = member_read_failure_record(
        session_member_runtime(session),
        fallback_key.as_deref(),
        &agent,
        existing_fallback,
    );
    if new_failure && pending_publications.has_space(1) {
        pending_publications.push_available(PendingPublication::agent(
            publisher,
            publisher.epoch(),
            record.event(),
        ));
    }
    let entries = vec![HistoryEntry::member_failure(record.message)];
    let boundary = dx_core::event::SnapshotBoundary::from_entries(0, &entries);

    MemberHistory {
        session_id: view_session,
        agent,
        entries,
        usage: Vec::new(),
        context: MemberHistoryContext {
            epoch,
            open_generation,
            boundary,
            root_reason: None,
        },
    }
}

fn complete_member_history(
    session: &Session,
    publisher: &Publisher,
    pending_publications: &mut Publications,
    completion: MemberHistoryCompletion,
) {
    let MemberHistoryCompletion { request, outcome } = completion;
    let PendingMemberHistory { context, reply } = request;
    if context.epoch != publisher.epoch() {
        let _ = reply.send(Err(SessionError::Locked(
            "the session changed before this member history request".into(),
        )));

        return;
    }

    let result = match outcome {
        MemberHistoryRead::Ready((entries, usage, boundary)) => {
            publisher.record_member_skill_occurrences(
                context.epoch,
                &context.agent,
                entries
                    .iter()
                    .filter(|entry| entry.role == dx_core::event::HistoryRole::Skill)
                    .map(|entry| entry.identity.occurrence),
            );
            Ok(MemberHistory {
                session_id: context.view_session,
                agent: context.agent,
                entries,
                usage,
                context: MemberHistoryContext {
                    epoch: context.epoch,
                    open_generation: context.open_generation,
                    boundary,
                    root_reason: None,
                },
            })
        }
        MemberHistoryRead::Unavailable(message) if message.starts_with("cannot show @") => Ok(
            member_history_failure_result(session, publisher, pending_publications, context),
        ),
        MemberHistoryRead::Unavailable(message) => {
            if pending_publications.has_space(1) {
                pending_publications.push_available(PendingPublication::agent(
                    publisher,
                    publisher.epoch(),
                    AgentEvent::Warning { message },
                ));
            }
            Ok(MemberHistory {
                session_id: context.view_session,
                agent: context.agent,
                entries: Vec::new(),
                usage: Vec::new(),
                context: MemberHistoryContext {
                    epoch: context.epoch,
                    open_generation: context.open_generation,
                    boundary: dx_core::event::SnapshotBoundary::default(),
                    root_reason: None,
                },
            })
        }
        MemberHistoryRead::JoinFailed => Ok(member_history_failure_result(
            session,
            publisher,
            pending_publications,
            context,
        )),
    };
    let _ = reply.send(result);
}

/// Digest the authorized target source, directory and document so delivery
/// can refuse changed content without persisting paths or bodies in metadata.
fn skill_version(
    source: crate::config::SkillSource,
    document: &dx_tools::skill::SkillDocument,
) -> String {
    let mut hasher = Sha256::new();
    let source = source.label();
    let directory = document.directory.to_string_lossy();

    for part in [source, document.name.as_str(), directory.as_ref()] {
        hasher.update((part.len() as u64).to_le_bytes());
        hasher.update(part.as_bytes());
    }

    hasher.update((document.body.len() as u64).to_le_bytes());
    hasher.update(document.body.as_bytes());

    for file in &document.files {
        let value = file.to_string_lossy();
        hasher.update((value.len() as u64).to_le_bytes());
        hasher.update(value.as_bytes());
    }

    hasher.update([u8::from(document.truncated)]);

    let hash = hasher.finalize();
    let mut hex = String::with_capacity(hash.len() * 2);
    for byte in hash {
        use std::fmt::Write as _;
        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

/// Resolve one member target id and its pinned spawn request.
///
/// Only a live member of this session may be targeted: a removed, failed or
/// unknown target is refused instead of falling back to the root catalog.
fn resolve_member_target(
    session: &Session,
    target: &str,
) -> Result<(dx_core::subagent::AgentId, dx_core::subagent::SpawnRequest), SessionError> {
    use dx_core::subagent::{AgentId, ChildStatus};

    let Some(agents) = &session.agents else {
        return Err(SessionError::InvalidInput(format!(
            "no agent named @{target}: this session has no child agents"
        )));
    };
    let exact = AgentId::new(target);
    let snapshot = agents
        .registry
        .snapshots_of(std::slice::from_ref(&exact))
        .into_iter()
        .next();

    let id = match snapshot {
        Some(snapshot) => match snapshot.status {
            ChildStatus::Removed => {
                return Err(SessionError::InvalidInput(format!(
                    "@{target} was removed; the skill was not loaded"
                )));
            }
            ChildStatus::Failed => {
                return Err(SessionError::InvalidInput(format!(
                    "@{target} failed; the skill was not loaded"
                )));
            }
            _ => exact,
        },
        None => {
            let id = agents.registry.resolve_one(target).map_err(|error| {
                SessionError::InvalidInput(format!(
                    "no agent named @{target}; the skill was not loaded ({error})"
                ))
            })?;
            let resolved = agents
                .registry
                .snapshots_of(std::slice::from_ref(&id))
                .into_iter()
                .next();
            match resolved.map(|snapshot| snapshot.status) {
                Some(ChildStatus::Removed) => {
                    return Err(SessionError::InvalidInput(format!(
                        "@{target} was removed; the skill was not loaded"
                    )));
                }
                Some(ChildStatus::Failed) => {
                    return Err(SessionError::InvalidInput(format!(
                        "@{target} failed; the skill was not loaded"
                    )));
                }
                _ => id,
            }
        }
    };

    let request = agents.registry.request(&id).ok_or_else(|| {
        SessionError::InvalidInput(format!(
            "no agent named @{target}; the skill was not loaded"
        ))
    })?;

    Ok((id, request))
}

/// Re-check one queued skill binding off-thread against the current trusted
/// catalog and on-disk document. Any change refuses delivery instead of running
/// new text, and the actor keeps polling while the read is in flight.
fn spawn_queued_skill_validation(
    session: &Session,
    completion_tx: &mpsc::Sender<ActorCommand>,
    epoch: u64,
    item_id: String,
    activation: SkillActivation,
) {
    let name = activation.invocation.name.clone();
    let target_message = activation.target.as_ref().map(|_| {
        format!(
            "skill `{name}` targets another agent and cannot run on root; the queued invocation was not run"
        )
    });
    let skills = Arc::clone(&session.skills);
    let expected_source = activation.source;
    let expected_version = activation.version;
    let completion_tx = completion_tx.clone();
    tokio::spawn(async move {
        let result = if let Some(message) = target_message {
            Err(message)
        } else {
            let lookup = name.clone();
            #[cfg(test)]
            let gate_name = lookup.clone();
            let read = tokio::task::spawn_blocking(move || {
                #[cfg(test)]
                queued_skill_validation_gate::wait(&gate_name);
                let source = skills.get(&lookup).map(|skill| skill.source);
                let document = skills.load(&lookup)?;
                let source = source.ok_or_else(|| format!("unknown skill `{lookup}`"))?;

                Ok::<_, String>((source, skill_version(source, &document)))
            })
            .await;
            let current = match read {
                Ok(result) => result,
                Err(error) => Err(format!("skill validation task failed: {error}")),
            };
            match current {
                Ok((source, version)) => {
                    if expected_source.as_deref() != Some(source.label())
                        || expected_version.as_deref() != Some(version.as_str())
                    {
                        Err(format!(
                            "skill `{name}` changed or its source is no longer authorized; the queued invocation was not run"
                        ))
                    } else {
                        Ok(())
                    }
                }
                Err(error) => Err(format!(
                    "skill `{name}` is no longer available ({error}); the queued invocation was not run"
                )),
            }
        };
        let _ = completion_tx
            .send(ActorCommand::QueuedSkillValidated {
                item_id,
                epoch,
                result,
            })
            .await;
    });
}

fn skill_summaries(catalog: &crate::skills::SkillCatalog) -> Vec<SkillSummary> {
    catalog
        .skills()
        .iter()
        .map(|skill| SkillSummary {
            name: skill.name.clone(),
            description: skill.description.clone(),
            source: skill.source.label().to_owned(),
            commit: skill.managed.as_ref().map(|managed| managed.commit.clone()),
            accepts_value: skill.accepts_value,
        })
        .collect()
}

fn stale_skill_epoch() -> SessionError {
    SessionError::InvalidInput(
        "the session changed; this skill invocation belongs to an earlier session and was not loaded"
            .to_owned(),
    )
}

/// Deliver one already prepared skill to a member through the existing wake or
/// live-steer outcomes. The registry decides idle wake versus mid-turn steer
/// under its own lock, so one activation is delivered exactly once.
async fn deliver_member_skill(
    session: &Session,
    publisher: &Publisher,
    epoch: u64,
    prepared: PreparedSkill,
) -> Result<(), SessionError> {
    if publisher.epoch() != epoch {
        return Err(stale_skill_epoch());
    }

    let PreparedSkill {
        prompt,
        activation,
        target_id,
    } = prepared;
    let Some(id) = target_id else {
        return Err(SessionError::InvalidInput(
            "a member skill activation requires a member target".to_owned(),
        ));
    };
    let Some(agents) = &session.agents else {
        return Err(SessionError::InvalidInput(format!(
            "no agent named @{id}: this session has no child agents"
        )));
    };

    match agents.swarm.unread_notice(&id) {
        Some((notice, upto)) => agents
            .registry
            .wake_board_message_skill(&id, notice, upto, prompt, activation),
        None => agents.registry.wake_skill(&id, prompt, activation),
    }
    .map_err(|error| {
        SessionError::InvalidInput(format!(
            "cannot deliver the skill to @{id}: {error}; the skill was not loaded"
        ))
    })?;
    agents.swarm.note_swarm_moved();

    Ok(())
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

/// Queue a model notice only for natural exits in the current session.
/// The progress forwarder publishes display status after final output.
fn queue_process_notice(
    processes: &ManagedProcesses,
    notices: &mut Vec<ProcessNotice>,
    exit: ProcessExit,
) -> bool {
    let process_id = exit.snapshot.id.clone();
    if exit.requested || !processes.is_current_exit(&exit) {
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

/// The context window for one member snapshot, normalized for the exact
/// model revision the snapshot names.
fn snapshot_context_limit(
    registry: &dx_core::subagent::AgentRegistry,
    snapshot: &dx_core::subagent::ChildSnapshot,
) -> Option<u64> {
    registry
        .profile(&snapshot.id)
        .filter(|profile| profile.model == snapshot.model)
        .and_then(|profile| crate::children::normalized_context_limit(&profile))
}

fn swarm_view(session: &Session) -> Option<super::requests::SwarmView> {
    let view = session.agents.as_ref()?.swarm.view()?;
    let posts = view
        .posts
        .into_iter()
        .map(|post| super::requests::SwarmPost {
            id: post.id,
            from: post.from,
            to: post.to,
            text: post.text,
            at_ms: post.at_ms,
            done: post.done,
        })
        .collect();
    let integration_branch = view.integration.and_then(|worktree| worktree.branch);
    Some(super::requests::SwarmView {
        name: view.name,
        phase: view.phase,
        budget_usd: view.budget_usd,
        spent_usd: view.spent_usd,
        posts,
        integration_branch,
    })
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
                processes: session.processes.list_current(),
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
                    .map(|snapshot| {
                        let report = state
                            .registry
                            .report(&snapshot.id)
                            .map(|report| report.render());
                        let context_limit = snapshot_context_limit(&state.registry, &snapshot);
                        AgentSnapshot {
                            id: snapshot.id.to_string(),
                            name: snapshot.name,
                            group: snapshot.group,
                            role: snapshot.role,
                            status: snapshot.status,
                            queued: snapshot.queued,
                            model: snapshot.model,
                            context_limit,
                            turns: snapshot.turns,
                            elapsed_ms: snapshot.elapsed.as_millis(),
                            steps: snapshot.steps,
                            swarm: snapshot.swarm,
                            worktree: snapshot
                                .worktree
                                .as_ref()
                                .map(|tree| tree.path.display().to_string()),
                            branch: snapshot
                                .worktree
                                .as_ref()
                                .and_then(|tree| tree.branch.clone()),
                            report,
                        }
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
            .map(|tasks| tasks.graph().rows())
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
    if watches.reasoning_subscribed() {
        watches.publish_reasoning(
            epoch,
            ReasoningSnapshot::Loaded {
                levels: session.agent.reasoning_profile().levels(),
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
    let ledger = Arc::new(UsageLedger::open(&options.paths));
    let prepared = prepare_journal(&mut options, Arc::clone(&ledger)).await?;
    let mut warnings = prepared.warnings.clone();
    warnings.extend(options.settings.warnings.iter().cloned());
    warnings.extend(options.services.instructions.warnings.iter().cloned());

    let catalog = match &options.services.catalog {
        Some(catalog) => Arc::clone(catalog),
        None => {
            let settings = options.settings.clone();
            let discovered =
                tokio::task::spawn_blocking(move || SkillCatalog::for_session(&settings))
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
    let publisher_for_btw = publisher.clone();
    let shutdown = SessionShutdown::new();
    let session_cancel = shutdown.lifetime().clone();
    let base_emitter = EventEmitter::from_sink(Arc::new(publisher.clone()), session_cancel.clone());
    let mut session = compose_session(
        &options,
        &prepared,
        Arc::clone(&ledger),
        Some(catalog),
        publisher.clone(),
        base_emitter.clone(),
    )
    .await?;
    let snapshot = ConversationSnapshot::default();
    session.agent.set_snapshot(snapshot.clone());
    let discovery = RuntimeDiscovery::start(&mut session).await;

    // Opening a resumed session in remember mode counts as an applied
    // selection, so the resumed pin becomes the TUI's remembered model once
    // the session is open.
    if options.remember_model
        && matches!(options.target, OpenTarget::Resume(_))
        && !session.agent.model().trim().is_empty()
    {
        let pin = ModelPin {
            route: session.selected_route(),
            model: session.agent.model().to_owned(),
        };
        if let Err(message) = crate::last_model::remember_async(options.paths.clone(), pin).await {
            tracing::warn!(target: "dx::runtime", "{message}");
            warnings.push(message);
        }
    }

    let session_id = prepared.journal.id().to_string();
    let project_root = options.settings.root.path.clone();
    let max_image_encoded_bytes = options.settings.max_image_encoded_bytes;
    let warming = Warming::new(options.settings.warming.clone());
    let idle_wake = options.capabilities.idle_wake;
    let wake_on_finish = options.settings.agents.wake_on_finish;
    let notify_on_exit = options.settings.notify_on_exit;
    let resume_restrictions = options.capabilities.resume;
    let paths = options.paths.clone();
    let auth_sources = options.services.auth_sources;
    let remember_model = options.remember_model;

    let (queued, queue_paused, attachments, initial_usage) = match prepared.loaded.as_ref() {
        Some(loaded) => (
            loaded.queued.clone(),
            loaded.queue_paused,
            loaded.attachments.clone(),
            loaded.usage.clone(),
        ),
        None => (Vec::new(), false, Vec::new(), Vec::new()),
    };
    let initial_attachments = attachments.clone();
    let initial_queued = queued.clone();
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
    let process_progress = session.processes.subscribe_progress();
    let process_progress_exits = session.processes.subscribe_exits();
    let progress_control = ProgressControl::default();
    let progress_task = tokio::spawn(super::processes::forward_progress(
        Arc::clone(&session.processes),
        publisher.clone(),
        session_cancel.clone(),
        process_progress,
        process_progress_exits,
        progress_control.clone(),
    ));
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

    // The saved URL is only a display copy of what the routing provider already
    // resolved; a read failure is reported alongside the other startup
    // warnings instead of being silently dropped, so a corrupted auth.json is
    // visible rather than a mystery.
    let litellm_saved_url = match crate::auth::stored_litellm_base_url(&crate::auth::path(&paths)) {
        Ok(url) => url,
        Err(error) => {
            warnings.push(error.to_string());
            None
        }
    };

    let watches = Arc::new(WatchHub::new(publisher.epoch()));
    let watches_for_btw = Arc::clone(&watches);
    let watches_for_limits = Arc::clone(&watches);
    let (command_tx, command_rx) = mpsc::channel(COMMAND_CAPACITY);
    let (completion_tx, completion_rx) = mpsc::channel(COMMAND_CAPACITY);
    let warnings: Arc<[String]> = warnings.into();
    let startup = super::handle::StartupInfo {
        session_id: session_id.clone(),
        project_root: project_root.clone(),
        model: session.agent.model().to_owned(),
        route: session.selected_route(),
        mode: session.mode,
        reasoning_effort: session.agent.reasoning_effort(),
        supports_reasoning: session.agent.supports_reasoning(),
        context_limit: session.agent.config().model.context_limit,
        usage: initial_usage.clone(),
        epoch: publisher.epoch(),
    };
    let handle = SessionHandle::new(
        command_tx,
        Arc::clone(&watches),
        Arc::clone(&warnings),
        startup,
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
        final_result: None,
        wake,
        snapshot,
        btw: SideQuestions::new(publisher_for_btw, watches_for_btw),
        auth_sources,
        auth_generation: 0,
        litellm_saved_url,
        remember_model,
        limits: LimitsController::new(watches_for_limits),
        progress_control,
        progress_task: Some(progress_task),
        pending_skill_turn: false,
        login_attempt: None,
        login_paste: None,
        login_cancel: None,
        login_result: None,
        deferred_login: None,
        boundary: Boundary::default(),
        pending_skill_preps: 0,
        superseded_skill_preps: 0,
        pending_queued_skill_validation: None,
        validated_queued_skill: None,
        deferred_skill_finishes: VecDeque::new(),
        deferred_ordered: VecDeque::new(),
        pending_compaction: None,
        deferred_for_compaction: VecDeque::new(),
        completion_tx,
        completion_rx,
        command_rx,
    };
    state.watches.seed_auth(state.auth_snapshot());
    state.enqueue_initial_publications(initial_queued, initial_attachments);

    tokio::spawn(run_actor(state));

    Ok((handle, events))
}

async fn run_actor(mut state: ActorState) {
    loop {
        if state.session_cancel.is_cancelled() || state.command_rx.is_closed() {
            break;
        }

        if !state.deferred_for_compaction.is_empty()
            && state
                .deferred_for_compaction
                .front()
                .is_some_and(|command| !command_waits_for_compaction(&state.session, command))
        {
            state.flush_compaction_deferred().await;
            continue;
        }

        while let Some(completion) = state.deferred_skill_finishes.pop_front() {
            state.handle_skill_prepared(*completion).await;
        }

        if let Some((attempt, outcome)) = state.deferred_login.take() {
            if state.pending_publications.has_space(4) {
                state.finish_login(attempt, outcome).await;
            } else {
                state.deferred_login = Some((attempt, outcome));
            }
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

        if !state.discovery.pending()
            && state.pending_skill_preps == 0
            && state.pending_queued_skill_validation.is_none()
            && state.pending_skill_turn
            && session_has_model(&state.session)
            && !compaction_barrier_active(&state.session)
            && state
                .pending_publications
                .has_space(TURN_PUBLICATION_RESERVE + 2)
        {
            state.pending_skill_turn = false;
            if state.pending_publications.reserve_turn() {
                state.run_pending_skill_turn().await;
                continue;
            }
            state.pending_skill_turn = true;
        }

        if state.pending_skill_preps == 0
            && state.pending_queued_skill_validation.is_none()
            && state.validated_queued_skill.is_none()
            && !state.deferred_ordered.is_empty()
        {
            let deferred = state
                .deferred_ordered
                .pop_front()
                .expect("deferred command checked non-empty");
            if deferred.epoch != state.publisher.epoch() {
                reject_ordered_command(deferred.command, stale_pending_command());
            } else if command_waits_for_compaction(&state.session, &deferred.command) {
                state.deferred_for_compaction.push_back(deferred.command);
            } else {
                state.handle_idle_command(deferred.command).await;
            }
            continue;
        }

        if !state.discovery.pending()
            && state.pending_skill_preps == 0
            && state.pending_queued_skill_validation.is_none()
            && !compaction_barrier_active(&state.session)
        {
            if let Some(spec) = state.take_queued_turn().await {
                state.wake_pending = false;
                state.run_turn_and_commands(spec).await;
                continue;
            }

            if state.idle_wake == IdleWake::Automatic
                && state.wake_pending
                && !state.shutdown.is_suppressed()
                && session_has_model(&state.session)
                && state.deliver_automatic_wake().await
            {
                continue;
            }
        }

        let journal_failed = state
            .session
            .journal
            .as_ref()
            .is_some_and(|journal| journal.failure().is_some());
        let warming_deadline = if !journal_failed && !state.shutdown.is_suppressed() {
            state.warming.next_deadline()
        } else {
            None
        };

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
                login_result,
                warming,
                completion_rx,
                ..
            } = &mut state;
            let has_pending = !pending_publications.is_empty();
            let has_login = login_result.is_some();
            let has_warming = warming.has_active();
            let warming_wait = warming.wait_active();
            let warming_sleep = async move {
                tokio::time::sleep_until(warming_deadline.expect("guarded by warming_deadline"))
                    .await
            };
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
            let login_finished = async {
                match login_result.as_mut() {
                    Some((attempt, receiver)) => (*attempt, receiver.await),
                    None => std::future::pending().await,
                }
            };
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
                exit = process_exits.recv() => IdleEvent::ProcessExit(exit),
                () = discovery_changed, if has_discovery => IdleEvent::Discovery,
                _ = pause_changed => IdleEvent::Pause,
                completion = completion_rx.recv() => IdleEvent::Command(completion),
                command = command_rx.recv() => IdleEvent::Command(command),
                (attempt, result) = login_finished, if has_login => IdleEvent::Login(attempt, result),
                outcome = warming_wait, if has_warming => IdleEvent::WarmingFinished(outcome),
                () = warming_sleep, if warming_deadline.is_some() => IdleEvent::WarmingDeadline,
                () = watches_changed => IdleEvent::Watch,
                () = process_changed => IdleEvent::Watch,
                () = agent_changed => IdleEvent::Watch,
                () = task_changed => IdleEvent::Watch,
                () = agent_wake => IdleEvent::Wake,
            }
        };

        match event {
            IdleEvent::Command(Some(command)) => {
                let ordering_barrier = state.pending_skill_preps > 0
                    || state.pending_queued_skill_validation.is_some()
                    || state.validated_queued_skill.is_some()
                    || !state.deferred_ordered.is_empty();
                if command_waits_for_compaction(&state.session, &command) {
                    state.deferred_for_compaction.push_back(command);
                } else if is_ordered_command(&command) && ordering_barrier {
                    state.deferred_ordered.push_back(DeferredOrderedCommand {
                        epoch: state.publisher.epoch(),
                        command,
                    });
                } else {
                    state.handle_idle_command(command).await;
                }
            }
            IdleEvent::Command(None) | IdleEvent::Shutdown => break,
            IdleEvent::Login(attempt, result) => state.receive_login_result(attempt, result).await,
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
            IdleEvent::WarmingDeadline => state.start_warming(),
            IdleEvent::WarmingFinished(outcome) => state.warming.finish_active(outcome),
            IdleEvent::Watch => state.publish_watches_now(),
            IdleEvent::Wake => {
                #[cfg(test)]
                state.watches.wake_observed.notify_one();
                state.wake_pending = true;
            }
        }
    }

    let shutdown = Arc::clone(&state.shutdown);
    let result = match state.final_result.take() {
        Some(result) => result,
        None => state.cleanup().await,
    };
    drop(state);
    shutdown.finish(result);
}

impl ActorState {
    fn restored_entries(&self) -> Vec<dx_core::event::HistoryEntry> {
        let mut entries = super::requests::history_entries_with_audit(
            &self.session.conversation,
            self.session.nested_audit.clone(),
            &self.session.reasoning_history,
        );
        if let Some(projection) = self.session.agent.projection() {
            entries.push(dx_core::event::HistoryEntry::checkpoint(projection));
        }
        entries
    }

    async fn drain_preparation(&mut self) -> Result<(), SessionError> {
        self.session
            .agent
            .drain_preparation()
            .await
            .map_err(|error| SessionError::Storage(error.to_string()))
    }

    fn enqueue_initial_publications(
        &mut self,
        queued: Vec<QueuedInput>,
        attachments: Vec<ImageInput>,
    ) {
        let epoch = self.publisher.epoch();
        self.enqueue_transition(SessionTransition::SessionChanged {
            session_id: self.session_id.clone(),
        });
        self.enqueue_swarm_snapshot();
        let entries = self.restored_entries();
        self.enqueue_transition(SessionTransition::HistoryRestored { entries });
        if !attachments.is_empty() {
            self.pending_publications.push_transitions(
                &self.publisher,
                epoch,
                attachments.into_iter().map(|image| {
                    let id = image.path.display().to_string();
                    SessionTransition::AttachmentAdded {
                        id,
                        path: image.path.display().to_string(),
                        media_type: image.media_type.clone(),
                        width: image.width,
                        height: image.height,
                        bytes: image.bytes,
                    }
                }),
            );
        }
        if !queued.is_empty() || self.queue.paused() {
            self.enqueue_queue_update();
        }
        if !self.session.processes.list_current().is_empty() {
            self.enqueue_processes();
        }
        let stopped = crate::spawner::interrupted_members(&self.session.agents);
        if !stopped.is_empty() {
            self.pending_publications.push_warnings(
                &self.publisher,
                epoch,
                stopped
                    .into_iter()
                    .map(|label| crate::spawner::interrupted_warning(&label)),
            );
        }
        self.publish_watches_now();
    }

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
        self.fail_deferred_ordered(|| SessionError::Closed);
        self.fail_compaction_work(|| SessionError::Closed);
        fail_pending_queued(&mut self.pending_queued, || SessionError::Closed);
        let pending_pause = self.shutdown.take_pending_pause();
        self.pending_publications.clear();
        self.stop_side_services().await;

        // Cleanup makes a best effort through every stage and retains the first
        // meaningful failure for the shared terminal result, including a
        // previously observed retirement failure promised to terminal callers.
        let mut failure: Option<TerminalFailure> = self.terminal_failure.take();

        self.stop_background_services(&mut failure).await;

        let paused = self
            .pause_for_teardown(pending_pause.is_some(), &mut failure)
            .await;
        self.teardown_member_runtime(&mut failure).await;
        self.quiesce_processes(&mut failure).await;

        // Lifetime cancellation lets only immediately available slots through.
        // Never skip a blocked pause and then publish a misleading summary.
        let mut count = 0;
        for event in paused {
            if !self
                .publisher
                .publish_agent(event, &self.session_cancel)
                .await
            {
                count = 0;
                break;
            }
            count += 1;
        }
        if count > 0 {
            let warning = AgentEvent::Warning {
                message: format!(
                    "paused {count} child agent{} when the run ended; their worktrees were kept",
                    if count == 1 { "" } else { "s" }
                ),
            };
            let _ = self
                .publisher
                .publish_agent(warning, &self.session_cancel)
                .await;
        }
        self.flush_and_close_session(&mut failure).await;

        let result = match failure {
            Some(failure) => Err(failure),
            None => Ok(()),
        };
        if let Some(batch) = pending_pause {
            batch.complete(result.clone());
        }
        result
    }

    /// Finish a healthy run: stop background work, publish the final member
    /// pause records and warning while the ordered stream is still open, snapshot
    /// the swarm after pausing, then begin teardown so the stream closes after
    /// the last committed record.
    async fn finish_run_gracefully(
        &mut self,
    ) -> Result<Option<dx_core::event::SwarmSummary>, SessionError> {
        if self.session_cancel.is_cancelled() {
            return Err(SessionError::Closed);
        }

        fail_pending_queued(&mut self.pending_queued, || SessionError::Closed);
        let pending_pause = self.shutdown.take_pending_pause();
        self.stop_side_services().await;
        let mut failure: Option<TerminalFailure> = self.terminal_failure.take();
        if self.discovery.refreshing_catalog() {
            tracing::warn!(target: "dx::runtime", "model catalog refresh was still pending at run completion; keeping cached limits");
        }
        self.stop_background_services(&mut failure).await;

        // Earlier committed records keep their order ahead of the final events.
        let mut published = self.flush_publications().await;

        let paused: Vec<_> = self
            .pause_for_teardown(pending_pause.is_some(), &mut failure)
            .await
            .collect();

        let summary = self
            .session
            .agents
            .as_ref()
            .and_then(|agents| agents.swarm.view())
            .map(|view| dx_core::event::SwarmSummary {
                name: view.name,
                phase: view.phase,
                budget_usd: view.budget_usd,
                spent_usd: view.spent_usd,
            });

        // Member loops may still publish their cancellation records after the
        // pause cursor is captured. Join them before queuing the final pause
        // records and warning so no producer can commit after the last record.
        self.teardown_member_runtime(&mut failure).await;

        // Process output and exit statuses come from the progress task, not
        // through the actor outbox. Stop and join that producer before the final
        // pause records so no ProcessStatus can commit after the warning.
        self.quiesce_processes(&mut failure).await;

        if !paused.is_empty() {
            let count = paused.len();
            let epoch = self.publisher.epoch();
            let queued =
                self.pending_publications
                    .push_pause(self.publisher.clone(), epoch, paused);
            if queued {
                self.pending_publications
                    .push_available(PendingPublication::agent(
                        &self.publisher,
                        epoch,
                        AgentEvent::Warning {
                            message: format!(
                                "paused {count} child agent{} when the run ended; their \
                                 worktrees were kept",
                                if count == 1 { "" } else { "s" }
                            ),
                        },
                    ));
            } else if failure.is_none() {
                failure = Some(TerminalFailure::Busy(
                    "the pause announcement could not be queued".into(),
                ));
            }
        }

        // A failed front may already have published part of its batch. Never
        // poll the completed future again or let a warning overtake it.
        published = published && self.flush_publications().await;
        self.pending_publications.clear();
        if !published && failure.is_none() {
            failure = Some(if self.session_cancel.is_cancelled() {
                TerminalFailure::Closed
            } else {
                TerminalFailure::Failed("the final records could not be published".into())
            });
        }

        self.shutdown.begin_shutdown();
        self.flush_and_close_session(&mut failure).await;

        let terminal = match failure {
            Some(failure) => Err(failure),
            None => Ok(()),
        };
        if let Some(batch) = pending_pause {
            batch.complete(terminal.clone());
        }
        let reply = match terminal.clone() {
            Ok(()) => Ok(summary),
            Err(failure) => Err(failure.into_error()),
        };
        self.final_result = Some(terminal);
        reply
    }

    async fn flush_publications(&mut self) -> bool {
        while !self.pending_publications.is_empty() {
            // The publisher tries an immediately available slot first. Lifetime
            // cancellation interrupts only a blocked reserve, including when
            // shutdown arrived during the durable member pause.
            if !self
                .pending_publications
                .flush_front(self.session_cancel.clone())
                .await
            {
                return false;
            }
            if self.pending_publications.complete_front() {
                release_pause_work_gate(&self.session);
            }
        }
        true
    }

    async fn stop_side_services(&mut self) {
        self.btw.stop().await;
        self.limits.shutdown();
        if let Some(attempt) = self.login_attempt.take() {
            if let Some(cancel) = self.login_cancel.take() {
                cancel.cancel();
            }
            self.login_paste.take();
            if let Some((_, result)) = self.login_result.take() {
                let _ = result.await;
            }
            self.publish_login(attempt, ChatGptLoginUpdate::Cancelled);
        } else {
            self.login_cancel.take();
            self.login_paste.take();
            self.login_result.take();
        }
    }

    async fn stop_background_services(&mut self, failure: &mut Option<TerminalFailure>) {
        self.discovery.shutdown().await;
        self.warming.reset().await;
        let mcp_warnings = self.session.mcp.stop_all().await;
        if failure.is_none() && !mcp_warnings.is_empty() {
            *failure = Some(TerminalFailure::Failed(format!(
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
            *failure = Some(TerminalFailure::Failed(format!(
                "swarm watchdog task failed: {error}"
            )));
        }
    }

    async fn teardown_member_runtime(&mut self, failure: &mut Option<TerminalFailure>) {
        if let Some(agents) = &self.session.agents {
            agents.registry.abandon_all();
            agents.registry.wait_for_member_loops_stopped().await;
            agents.registry.release_work_admission();
            if let Err(error) = agents.flush_task_writer().await
                && failure.is_none()
            {
                *failure = Some(TerminalFailure::Failed(error.to_owned()));
            }
            let mut binding = agents
                .runtime
                .binding
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            binding.journal = None;

            // An MCP install rebuilds this shared view from the root registry,
            // whose tools hold the spawner that owns this state. Break that
            // cycle here so cleanup releases every publisher and closes the
            // ordered stream without waiting for the consumer.
            agents
                .runtime
                .root
                .write()
                .unwrap_or_else(|poison| poison.into_inner())
                .tools = std::sync::Arc::new(dx_core::tool::ToolRegistry::new());
        }
    }

    async fn pause_for_teardown(
        &mut self,
        user_requested: bool,
        failure: &mut Option<TerminalFailure>,
    ) -> impl Iterator<Item = AgentEvent> + use<> {
        let events = if let Some(agents) = &self.session.agents {
            let paused = if user_requested {
                agents.pause_members_for_user_collecting().await
            } else {
                agents.pause_members_collecting().await
            };
            let (events, error) = paused.into_parts();
            if let Some(error) = error
                && failure.is_none()
            {
                *failure = Some(TerminalFailure::from_error(error));
            }
            Some(events)
        } else {
            None
        };
        events.into_iter().flatten()
    }

    /// Stop managed processes and join the task that publishes their progress.
    async fn quiesce_processes(&mut self, failure: &mut Option<TerminalFailure>) {
        self.session.processes.shutdown().await;
        if let Some(task) = self.progress_task.take() {
            self.progress_control.drain.cancel();
            if let Err(error) = task.await
                && !error.is_cancelled()
                && failure.is_none()
            {
                *failure = Some(TerminalFailure::Failed(format!(
                    "process progress task failed: {error}"
                )));
            }
        }
    }

    async fn flush_and_close_session(&mut self, failure: &mut Option<TerminalFailure>) {
        if let Err(error) = self.drain_preparation().await
            && failure.is_none()
        {
            *failure = Some(TerminalFailure::from_error(error));
        }
        if let Some(error) = self.collect_retired().await
            && failure.is_none()
        {
            *failure = Some(error);
        }

        if let Some(journal) = &self.session.journal {
            dx_core::metrics::flush_sink(Some(journal.metrics_sink())).await;
            journal.wait_for_pending_writes().await;
            if let Err(error) = journal.sync().await
                && failure.is_none()
            {
                *failure = Some(TerminalFailure::from_error(error));
            }
        }

        self.watches.close();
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

    fn start_warming(&mut self) {
        let emitter = self
            .publisher
            .scoped(self.publisher.epoch(), None, Origin::Root)
            .emitter(self.session_cancel.clone());
        self.warming.start(&self.session, emitter);
    }

    fn auth_snapshot(&self) -> super::subscriptions::AuthSnapshot {
        super::auth::snapshot(
            &self.auth_sources,
            self.session.litellm_base_url.clone(),
            self.session.litellm_base_url_env.is_some(),
            self.litellm_saved_url.clone(),
        )
    }

    fn publish_watches_now(&self) {
        publish_watches(
            &self.session,
            &self.queue,
            &self.watches,
            self.publisher.epoch(),
            &self.session_id,
        );
        self.watches.publish_auth(self.auth_snapshot());
        self.watches
            .publish_catalog(self.discovery.catalog_snapshot());
        self.watches.publish_mcp(self.discovery.mcp_snapshot());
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
        let (catalog_settled, warnings) =
            self.discovery.apply_ready(&mut self.session, epoch).await;
        self.pending_publications
            .push_warnings(&self.publisher, epoch, warnings.into_iter());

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
        self.watches
            .publish_catalog(self.discovery.catalog_snapshot());
        self.watches.publish_mcp(self.discovery.mcp_snapshot());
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
        self.enqueue_agent(AgentEvent::Warning { message });
    }

    fn enqueue_agent(&mut self, event: AgentEvent) {
        let epoch = self.publisher.epoch();
        self.pending_publications
            .push_available(PendingPublication::agent(&self.publisher, epoch, event));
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

        let queued = queue_process_notice(&self.session.processes, &mut self.process_notices, exit);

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
                            skill: None,
                            skill_truncated: false,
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

    async fn apply_credentials(
        &mut self,
        route: Route,
        api_key: Option<Secret>,
    ) -> Result<(), SessionError> {
        self.warming.reset().await;
        let key = api_key.as_ref().map(Secret::expose);
        if let Err(error) = self.session.set_credential(route, key) {
            return Err(SessionError::InvalidInput(format!(
                "cannot switch credentials: {error}"
            )));
        }

        self.credential_changed(route, key).await
    }

    /// Publish auth state and restart catalog discovery after a credential or
    /// endpoint change already installed on the session.
    async fn credential_changed(
        &mut self,
        route: Route,
        api_key: Option<&str>,
    ) -> Result<(), SessionError> {
        if route == Route::ChatGpt {
            return Ok(());
        }

        let environment = super::auth::environment_key(route.id()).is_some();
        let source = match (api_key.filter(|key| !key.trim().is_empty()), environment) {
            (Some(_), true) => crate::auth::AuthSource::Environment,
            (Some(_), false) => crate::auth::AuthSource::Stored,
            _ => crate::auth::AuthSource::Missing,
        };
        match route {
            Route::OpenRouter => self.auth_sources.openrouter = source,
            Route::OpencodeGo => self.auth_sources.opencode_go = source,
            Route::ChatGpt => {}
            Route::Litellm => self.auth_sources.litellm = source,
        }
        self.auth_generation = self.auth_generation.wrapping_add(1);
        self.watches.publish_auth(self.auth_snapshot());
        self.limits
            .invalidate(AUTH_CHANGED_REASON, self.session.selected_route());
        self.refresh_catalog_after_credentials().await?;

        Ok(())
    }

    async fn refresh_catalog_after_credentials(&mut self) -> Result<(), SessionError> {
        self.require_space(3)?;
        if self.session.has_credentials {
            self.discovery.seed_catalog(&mut self.session).await;
            self.enqueue_transition(SessionTransition::ModelChanged {
                model: self.session.agent.model().to_owned(),
                supports_reasoning: self.session.agent.supports_reasoning(),
            });
            self.enqueue_transition(SessionTransition::ReasoningEffortChanged {
                effort: self.session.agent.reasoning_effort(),
            });
            self.discovery.restart_catalog(&mut self.session);
        } else {
            self.discovery.publish_unauthenticated(&mut self.session);
        }
        self.publish_watches_now();

        Ok(())
    }

    async fn save_api_key_command(
        &mut self,
        provider: &'static str,
        key: Secret,
    ) -> Result<(), SessionError> {
        let Some(route) = Route::from_id(provider).filter(|route| route.stores_api_key()) else {
            return Err(SessionError::InvalidInput(
                "unsupported API-key provider".into(),
            ));
        };
        if route == Route::Litellm {
            return self.save_litellm_command(None, key).await;
        }
        self.require_space(3)?;
        let paths = self.paths.clone();
        let active =
            tokio::task::spawn_blocking(move || super::auth::save_api_key(&paths, provider, key))
                .await
                .map_err(|error| {
                    SessionError::Storage(format!("credential save task failed: {error}"))
                })?
                .map_err(SessionError::InvalidInput)?;
        self.apply_credentials(route, active).await
    }

    /// Save the LiteLLM key and optional normalized gateway URL, then install
    /// the effective endpoint and key on the live routing provider.
    ///
    /// The credential is written before the endpoint is installed, because the
    /// client needs the committed key to be built. If the install then fails,
    /// the previous slot is restored so `auth.json` and the live session never
    /// disagree.
    async fn save_litellm_command(
        &mut self,
        url: Option<String>,
        key: Secret,
    ) -> Result<(), SessionError> {
        self.require_space(3)?;
        let env_url = self.session.litellm_base_url_env.clone();
        let fallback = self.session.litellm_config_base_url.clone();
        let paths = self.paths.clone();
        let (previous, credentials) = tokio::task::spawn_blocking(move || {
            let previous = crate::auth::stored_litellm_slot(&crate::auth::path(&paths))
                .map_err(|error| error.to_string())?;
            let credentials =
                super::auth::save_litellm_key(&paths, key, url, env_url.as_deref(), &fallback)?;

            Ok::<_, String>((previous, credentials))
        })
        .await
        .map_err(|error| SessionError::Storage(format!("credential save task failed: {error}")))?
        .map_err(SessionError::InvalidInput)?;

        self.warming.reset().await;
        let key = credentials.key.as_ref().map(Secret::expose);
        if let Err(error) = self
            .session
            .set_litellm_endpoint(credentials.url.clone(), key)
        {
            let paths = self.paths.clone();
            let rollback = tokio::task::spawn_blocking(move || {
                crate::auth::restore_litellm(&crate::auth::path(&paths), &previous)
            })
            .await;

            if let Ok(Err(restore_error)) = rollback {
                tracing::warn!(target: "dx::runtime", "could not restore the saved LiteLLM credential: {restore_error}");
            }

            return Err(SessionError::InvalidInput(format!(
                "cannot install the LiteLLM endpoint: {error}"
            )));
        }
        self.litellm_saved_url = credentials.stored_url;
        self.credential_changed(Route::Litellm, key).await
    }

    async fn logout_command(&mut self, provider: String) -> Result<(), SessionError> {
        let Some(route) = crate::model_select::route(&provider) else {
            return Err(SessionError::InvalidInput(format!(
                "unknown provider `{provider}`; use `litellm`, `openrouter`, `opencode-go`, or \
                 `chatgpt`"
            )));
        };
        self.require_space(4)?;
        if route == Route::ChatGpt {
            super::auth::logout_chatgpt(&self.paths)
                .await
                .map_err(SessionError::InvalidInput)?;
            self.update_chatgpt(false).await?;
            return Ok(());
        }

        if route == Route::Litellm {
            self.warming.reset().await;
            let env_url = self.session.litellm_base_url_env.clone();
            let fallback = self.session.litellm_config_base_url.clone();
            let previous = crate::auth::stored_litellm_slot(&crate::auth::path(&self.paths))
                .map_err(|error| SessionError::InvalidInput(error.to_string()))?;
            let credentials =
                super::auth::remove_litellm_key(&self.paths, env_url.as_deref(), &fallback)
                    .await
                    .map_err(SessionError::InvalidInput)?;
            let key = credentials.key.as_ref().map(Secret::expose);
            if let Err(error) = self
                .session
                .set_litellm_endpoint(credentials.url.clone(), key)
            {
                crate::auth::restore_litellm(&crate::auth::path(&self.paths), &previous)
                    .map_err(|restore_error| {
                        SessionError::InvalidInput(format!(
                            "cannot install the LiteLLM endpoint ({error}) and could not restore                              the saved credential: {restore_error}"
                        ))
                    })?;

                return Err(SessionError::InvalidInput(format!(
                    "cannot install the LiteLLM endpoint: {error}"
                )));
            }
            self.litellm_saved_url = credentials.stored_url;
            self.credential_changed(Route::Litellm, key).await?;
            if let Some((variable, _)) = crate::auth::environment_credential(route.id())
                && self.pending_publications.has_space(1)
            {
                self.enqueue_warning(format!("{variable} is set, so the session stays connected"));
            }
            return Ok(());
        }

        let environment = super::auth::remove_api_key(&self.paths, route)
            .await
            .map_err(SessionError::InvalidInput)?;
        self.apply_credentials(route, environment).await?;
        if let Some((variable, _)) = crate::auth::environment_credential(route.id())
            && self.pending_publications.has_space(1)
        {
            self.enqueue_warning(format!("{variable} is set, so the session stays connected"));
        }

        Ok(())
    }

    async fn update_chatgpt(&mut self, connected: bool) -> Result<(), SessionError> {
        self.require_space(4)?;
        let Some(routing) = self.session.routing.clone() else {
            return Ok(());
        };
        routing
            .set_chatgpt(&crate::auth::path(&self.paths), connected)
            .map_err(|error| SessionError::InvalidInput(error.to_string()))?;
        self.session.has_credentials = routing.has_credentials();
        self.auth_sources.chatgpt = if connected {
            crate::auth::AuthSource::Stored
        } else {
            crate::auth::AuthSource::Missing
        };
        self.auth_generation = self.auth_generation.wrapping_add(1);
        self.watches.publish_auth(self.auth_snapshot());
        self.limits
            .invalidate(AUTH_CHANGED_REASON, self.session.selected_route());
        self.refresh_catalog_after_credentials().await?;
        let message = if connected {
            crate::chatgpt_auth::CONNECTED
        } else {
            crate::chatgpt_auth::SIGNED_OUT
        };
        self.enqueue_warning(message.to_owned());

        Ok(())
    }

    fn publish_login(&self, attempt: ChatGptLoginAttempt, update: ChatGptLoginUpdate) {
        self.watches.publish_chatgpt_login(
            attempt.epoch,
            Some(ChatGptLoginSnapshot { attempt, update }),
        );
    }

    /// Stop and detach the active login attempt without awaiting its task.
    ///
    /// Dropping the result receiver makes a late completion harmless, and the
    /// cancellation token stops the spawned task at its biased cancel branch.
    fn discard_login_attempt(&mut self) -> Option<ChatGptLoginAttempt> {
        let attempt = self.login_attempt.take()?;
        if let Some(cancel) = self.login_cancel.take() {
            cancel.cancel();
        }
        self.login_paste.take();
        self.login_result.take();
        Some(attempt)
    }

    fn cancel_chatgpt_login(&mut self, generation: u64) {
        let Some(attempt) = self.login_attempt else {
            return;
        };
        if attempt.generation != generation {
            return;
        }
        self.login_attempt = None;
        if let Some(cancel) = self.login_cancel.take() {
            cancel.cancel();
        }
        self.login_paste.take();
        self.login_result.take();
        self.publish_login(attempt, ChatGptLoginUpdate::Cancelled);
    }

    async fn start_chatgpt_login(&mut self, generation: u64) -> Result<(), SessionError> {
        self.require_space(4)?;
        if let Some(previous) = self.discard_login_attempt() {
            self.publish_login(previous, ChatGptLoginUpdate::Cancelled);
        }
        let attempt = ChatGptLoginAttempt {
            epoch: self.publisher.epoch(),
            generation,
        };
        self.login_attempt = Some(attempt);
        self.publish_login(attempt, ChatGptLoginUpdate::Started);
        let path = crate::auth::path(&self.paths);
        let proxy = self.session.prompt_inputs.settings.proxy.clone();
        let begun = crate::chatgpt_auth::begin(path.clone()).await;
        let begun = match begun {
            Ok(begun) => begun,
            Err(error) => {
                if self.login_attempt == Some(attempt) {
                    self.login_attempt = None;
                    self.publish_login(attempt, ChatGptLoginUpdate::Result { saved: false });
                }

                return Err(SessionError::InvalidInput(error.to_string()));
            }
        };
        if self.login_attempt != Some(attempt) {
            return Ok(());
        }
        let url = begun.url.to_string();
        let (paste, paste_rx) = mpsc::channel(1);
        let cancel = CancellationToken::new();
        let (result_tx, result_rx) = oneshot::channel();
        self.login_paste = Some(paste);
        self.login_cancel = Some(cancel.clone());
        self.login_result = Some((attempt, result_rx));
        self.publish_login(attempt, ChatGptLoginUpdate::Link(Secret::new(url)));
        tokio::spawn(async move {
            let finish = begun.finish(path, paste_rx, &proxy);
            tokio::pin!(finish);
            let result = tokio::select! {
                biased;
                () = cancel.cancelled() => Err(crate::chatgpt_auth::Error::Cancelled),
                result = &mut finish => result,
            };
            let _ = result_tx.send(result);
        });

        Ok(())
    }

    async fn receive_login_result(
        &mut self,
        attempt: ChatGptLoginAttempt,
        result: Result<Result<(), crate::chatgpt_auth::Error>, oneshot::error::RecvError>,
    ) {
        if self.login_attempt != Some(attempt) {
            return;
        }
        let outcome = match result {
            Ok(result) => result,
            Err(_) => Err(crate::chatgpt_auth::Error::Service(
                "the sign-in task stopped unexpectedly".to_owned(),
            )),
        };
        self.login_attempt = None;
        self.login_paste = None;
        self.login_cancel = None;
        self.login_result = None;
        self.publish_login(
            attempt,
            ChatGptLoginUpdate::Result {
                saved: outcome.is_ok(),
            },
        );

        if self.pending_publications.has_space(4) {
            self.finish_login(attempt, outcome).await;
        } else {
            self.deferred_login = Some((attempt, outcome));
        }
    }

    async fn finish_login(
        &mut self,
        _attempt: ChatGptLoginAttempt,
        outcome: Result<(), crate::chatgpt_auth::Error>,
    ) {
        match outcome {
            Ok(()) => {
                if let Err(error) = self.update_chatgpt(true).await {
                    self.enqueue_warning(error.to_string());
                }
            }
            Err(error) => {
                if let Some(warning) = login_error_warning(&error) {
                    self.enqueue_warning(warning);
                }
            }
        }
    }

    fn require_space(&self, slots: usize) -> Result<(), SessionError> {
        if self.pending_publications.has_space(slots) {
            Ok(())
        } else {
            Err(publication_busy())
        }
    }

    fn enqueue_processes(&mut self) {
        let epoch = self.publisher.epoch();
        let processes = self.session.processes.list_current();
        self.pending_publications
            .push_available(PendingPublication::transition(
                &self.publisher,
                epoch,
                SessionTransition::Processes { processes },
            ));
    }

    fn enqueue_attachment(&mut self, image: &ImageInput) {
        let id = image.path.display().to_string();
        self.enqueue_transition(SessionTransition::AttachmentAdded {
            id: id.clone(),
            path: id,
            media_type: image.media_type.clone(),
            width: image.width,
            height: image.height,
            bytes: image.bytes,
        });
    }

    fn current_recorded_session(&self) -> Option<String> {
        current_recorded_session(&self.session)
    }

    async fn retract_pending(&mut self) -> Result<(), SessionError> {
        self.require_space(2)?;
        if let Some(journal) = &self.session.journal
            && let Err(error) = journal.queue_retract().await
        {
            return Err(map_session_error(
                "could not retract pending input".into(),
                error,
            ));
        }

        let steering = self
            .session
            .agent
            .take_pending_steering_entries()
            .into_iter()
            .filter(|entry| !entry.text.trim().is_empty())
            .map(|entry| entry.skill.map(|skill| skill.label()).unwrap_or(entry.text))
            .collect();
        fail_pending_queued(&mut self.pending_queued, || {
            dx_core::AgentError::Cancelled.into()
        });
        self.validated_queued_skill = None;
        let follow_ups = self.queue.drain_texts();
        self.enqueue_queue_update();
        self.enqueue_transition(SessionTransition::PendingInputRetracted {
            steering,
            follow_ups,
        });
        self.shutdown.rearm();

        Ok(())
    }

    async fn remove_pending_attachment(&mut self, id: String) -> Result<(), SessionError> {
        let Ok(images) = self.attachments.select(std::slice::from_ref(&id)) else {
            return Ok(());
        };
        let Some(image) = images.into_iter().next() else {
            return Ok(());
        };
        self.require_space(2)?;

        if let Some(journal) = &self.session.journal
            && let Err(error) = journal.record_attachment_removed(id.clone()).await
        {
            return Err(map_session_error(
                "could not record the image removal".into(),
                error,
            ));
        }

        let _ = image;
        if self.attachments.remove_pending(&id) {
            self.enqueue_transition(SessionTransition::AttachmentRemoved { path: id });
        }

        Ok(())
    }

    async fn rewind_conversation(&mut self, user_index: usize) -> Result<(), SessionError> {
        if let Some(cause) = self
            .session
            .journal
            .as_ref()
            .and_then(|journal| journal.failure())
        {
            return Err(SessionError::Busy(format!(
                "Session writes are blocked: {cause}"
            )));
        }
        if let Some(message) = self.discovery.pending_message() {
            return Err(SessionError::Busy(format!("cannot rewind: {message}")));
        }
        if !self.queue.is_empty() {
            return Err(SessionError::Busy(
                "cannot rewind while follow-up messages are queued; dequeue them first".into(),
            ));
        }

        let messages = self.session.conversation.messages();
        let targets = messages
            .iter()
            .enumerate()
            .filter_map(|(index, message)| {
                crate::session::journal_read::is_ordinary_prompt(message).then_some(index)
            })
            .collect::<Vec<_>>();
        let Some(&target_index) = targets.get(user_index) else {
            return Err(SessionError::InvalidInput(format!(
                "cannot rewind: no user message at index {user_index}"
            )));
        };

        self.require_space(1)?;
        let prompt = messages[target_index].text();
        let keep_conversation = target_index;
        let keep_messages = messages[..target_index]
            .iter()
            .filter(|message| message.role != dx_core::Role::Tool)
            .count();
        let removed_attachments =
            crate::driver::rewind::dropped_attachment_paths(&messages[target_index..]);

        if let Some(journal) = &self.session.journal
            && let Err(error) = journal
                .record_rewind(
                    user_index,
                    keep_messages,
                    keep_conversation,
                    prompt.clone(),
                    removed_attachments,
                )
                .await
        {
            return Err(map_session_error("cannot rewind".into(), error));
        }

        let retained = match self.session.journal.as_ref() {
            Some(journal) => {
                load_journal_history(self.paths.clone(), journal.id().clone(), "rewind").await?
            }
            None => None,
        };

        self.btw.stop().await;
        self.warming.reset().await;
        self.snapshot.clear();
        self.session.conversation.truncate(keep_conversation);

        let projection = crate::driver::rewind::retained_projection(
            self.session.agent.projection(),
            keep_conversation,
        );
        self.session.agent.set_projection(projection);
        let (audit, reasoning) = match retained {
            Some((audit, reasoning)) => (audit, reasoning),
            None => {
                let mut audit = std::mem::take(&mut self.session.nested_audit);
                let conversation = &self.session.conversation;
                crate::driver::rewind::prune_audit(
                    &mut audit,
                    conversation
                        .messages()
                        .iter()
                        .enumerate()
                        .map(|(index, message)| (message, conversation.turn_at(index))),
                );
                let reasoning = self
                    .session
                    .reasoning_history
                    .iter()
                    .filter(|reasoning| reasoning.before_message < keep_conversation)
                    .cloned()
                    .collect();
                (audit, reasoning)
            }
        };
        self.session.nested_audit = audit;
        self.session.reasoning_history = reasoning;

        let entries = self.restored_entries();
        self.enqueue_transition(SessionTransition::Rewound { entries, prompt });
        self.publish_watches_now();

        Ok(())
    }

    async fn run_pending_skill_turn(&mut self) {
        let text = self
            .session
            .conversation
            .messages()
            .last()
            .map(|message| message.text())
            .unwrap_or_default();
        let id = allocate_turn_id(&mut self.next_turn);
        let cancel = self.shutdown.begin_explicit_turn(id);
        self.run_registered_turn(
            TurnSpec {
                id,
                text,
                images: Vec::new(),
                source: UserMessageSource::Submitted,
                announce: false,
                skill: None,
                skill_truncated: false,
                finish: None,
            },
            cancel,
        )
        .await;
    }

    fn start_skill_activation(
        &mut self,
        epoch: u64,
        agent: Option<String>,
        invocation: SkillInvocation,
        delivery: SkillDelivery,
        reply: oneshot::Sender<Result<(), SessionError>>,
    ) {
        if epoch != self.publisher.epoch() {
            let _ = reply.send(Err(stale_skill_epoch()));

            return;
        }
        match agent {
            Some(target) => {
                if delivery == SkillDelivery::FollowUp {
                    let _ = reply.send(Err(SessionError::InvalidInput(format!(
                        "follow-up queue is not supported for @{target}; press Enter to send the skill"
                    ))));

                    return;
                }
                match skill_task_input(&self.session, Some(&target), invocation) {
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                    Ok(input) => {
                        self.pending_skill_preps += 1;
                        spawn_skill_preparation(
                            input,
                            PendingSkill {
                                epoch,
                                kind: PendingSkillKind::Member,
                                reply,
                            },
                            &self.completion_tx,
                        );
                    }
                }
            }
            None => match delivery {
                SkillDelivery::Enter => {
                    self.start_activate_skill_command(invocation, true, epoch, reply);
                }
                SkillDelivery::FollowUp => {
                    self.start_queue_skill_command(invocation, epoch, reply);
                }
            },
        }
    }

    fn start_activate_skill_command(
        &mut self,
        invocation: SkillInvocation,
        schedule_turn: bool,
        epoch: u64,
        reply: oneshot::Sender<Result<(), SessionError>>,
    ) {
        if schedule_turn && !session_has_model(&self.session) {
            let _ = reply.send(Err(SessionError::InvalidInput(
                self.no_model_message("loading a skill"),
            )));

            return;
        }
        match skill_task_input(&self.session, None, invocation) {
            Err(error) => {
                let _ = reply.send(Err(error));
            }
            Ok(input) => {
                self.pending_skill_preps += 1;
                spawn_skill_preparation(
                    input,
                    PendingSkill {
                        epoch,
                        kind: PendingSkillKind::Enter { schedule_turn },
                        reply,
                    },
                    &self.completion_tx,
                );
            }
        }
    }

    fn start_queue_skill_command(
        &mut self,
        invocation: SkillInvocation,
        epoch: u64,
        reply: oneshot::Sender<Result<(), SessionError>>,
    ) {
        match skill_task_input(&self.session, None, invocation) {
            Err(error) => {
                let _ = reply.send(Err(error));
            }
            Ok(input) => {
                self.pending_skill_preps += 1;
                spawn_skill_preparation(
                    input,
                    PendingSkill {
                        epoch,
                        kind: PendingSkillKind::Queue,
                        reply,
                    },
                    &self.completion_tx,
                );
            }
        }
    }

    async fn finish_activate_skill_command(
        &mut self,
        prepared: PreparedSkill,
        schedule_turn: bool,
    ) -> Result<(), SessionError> {
        let PreparedSkill {
            prompt, activation, ..
        } = prepared;
        let name = activation.invocation.name.clone();
        let truncated = activation.truncated;
        let discovery_wait = self.discovery.pending_message().filter(|_| schedule_turn);
        let required = 1
            + usize::from(truncated)
            + usize::from(discovery_wait.is_some())
            + if schedule_turn {
                TURN_PUBLICATION_RESERVE + 2
            } else {
                0
            };
        self.require_space(required)?;

        if truncated {
            self.enqueue_warning(format!(
                "skill `{name}` was truncated to fit the output limit"
            ));
        }

        commit_skill_message(
            &mut self.session,
            &prompt,
            activation.invocation.clone(),
            truncated,
        )
        .await
        .map_err(|error| map_session_error("cannot record the skill message".into(), error))?;
        let index = self.session.conversation.len().saturating_sub(1);
        let occurrence = skill_invocation_occurrence(&self.session.conversation, index);

        self.enqueue_transition(SessionTransition::SkillLoaded {
            invocation: activation.invocation,
            occurrence,
            content: prompt,
            truncated,
        });
        if schedule_turn {
            self.pending_skill_turn = true;
            if let Some(message) = discovery_wait {
                self.enqueue_warning(message.to_owned());
            }
        }

        Ok(())
    }

    /// Add one prepared skill invocation to the ordinary follow-up queue.
    async fn finish_queue_skill_command(
        &mut self,
        prepared: PreparedSkill,
    ) -> Result<(), SessionError> {
        let PreparedSkill {
            prompt, activation, ..
        } = prepared;
        let required = 1 + usize::from(activation.truncated);
        self.require_space(required)?;

        let item_id = uuid::Uuid::new_v4().to_string();
        queue_add_skill_journal(
            &self.session,
            item_id.clone(),
            prompt.clone(),
            Some(activation.clone()),
        )
        .await?;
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
        self.queue.commit_add(QueuedInput {
            id: item_id,
            text: prompt,
            skill: Some(activation.clone()),
        });
        if activation.truncated {
            self.enqueue_warning(format!(
                "skill `{}` was truncated to fit the output limit",
                activation.invocation.name
            ));
        }
        self.shutdown.rearm();
        self.enqueue_queue_update();

        Ok(())
    }

    async fn handle_skill_prepared(&mut self, completion: SkillPreparedCompletion) {
        let SkillPreparedCompletion { request, outcome } = completion;
        let PendingSkill { epoch, kind, reply } = request;
        if epoch == self.publisher.epoch() {
            self.pending_skill_preps = self.pending_skill_preps.saturating_sub(1);
        } else {
            self.superseded_skill_preps = self.superseded_skill_preps.saturating_sub(1);
        }
        if epoch != self.publisher.epoch() {
            let _ = reply.send(Err(stale_skill_epoch()));

            return;
        }
        let result = match outcome {
            Err(error) => Err(error),
            Ok(prepared) => match kind {
                PendingSkillKind::Enter { schedule_turn } => {
                    self.finish_activate_skill_command(prepared, schedule_turn)
                        .await
                }
                PendingSkillKind::Queue => self.finish_queue_skill_command(prepared).await,
                PendingSkillKind::Steer => self.finish_queue_skill_command(prepared).await,
                PendingSkillKind::Member => {
                    deliver_member_skill(&self.session, &self.publisher, epoch, prepared).await
                }
            },
        };
        if result.is_ok() {
            self.shutdown.rearm();
        }
        let _ = reply.send(result);
    }

    async fn set_effort(&mut self, effort: ReasoningEffort) -> Result<(), SessionError> {
        self.require_space(1)?;
        commit_reasoning_effort(&self.session, effort).await?;
        self.enqueue_transition(SessionTransition::ReasoningEffortChanged { effort });
        self.publish_watches_now();
        Ok(())
    }

    fn process_detail(&self, id: &str) -> ProcessDetail {
        let text = match self.session.processes.output(id) {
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
        ProcessDetail {
            epoch: self.publisher.epoch(),
            id: id.to_owned(),
            text,
        }
    }

    fn process_output(&self, id: String) -> Result<ProcessOutput, SessionError> {
        self.session
            .processes
            .output(&id)
            .map(|(chunk, truncated, _)| ProcessOutput {
                process_id: id,
                chunk,
                truncated,
            })
            .map_err(|error| SessionError::InvalidInput(error.to_string()))
    }

    async fn usage_snapshot_reply(
        &mut self,
        scope: UsageScope,
        reply: oneshot::Sender<Result<UsageSnapshotReply, SessionError>>,
    ) {
        let scope = match scope {
            UsageScope::AllTime => UsageScope::AllTime,
            UsageScope::Session { .. } => match self.current_recorded_session() {
                Some(session_id) => UsageScope::Session { session_id },
                None => {
                    let _ = reply.send(Ok(UsageSnapshotReply {
                        scope,
                        result: Err("this session has not been recorded yet".to_owned()),
                    }));
                    return;
                }
            },
        };
        let paths = self.paths.clone();
        let reply_scope = scope.clone();
        tokio::spawn(async move {
            let loaded =
                tokio::task::spawn_blocking(move || crate::metrics::load_snapshot(&paths, scope));
            let result = match loaded.await {
                Ok(result) => result.map(Box::new),
                Err(error) => Err(format!("usage snapshot task failed: {error}")),
            };
            let _ = reply.send(Ok(UsageSnapshotReply {
                scope: reply_scope,
                result,
            }));
        });
    }

    fn open_limits(&mut self, request_id: u64) -> Result<(), SessionError> {
        let token = LimitsToken {
            epoch: self.publisher.epoch(),
            request_id,
            route: self.session.selected_route(),
            auth_generation: self.auth_generation,
        };
        self.limits.open(token, self.session.routing.clone());
        Ok(())
    }

    fn close_limits(&mut self, request_id: u64) -> Result<(), SessionError> {
        self.limits.close(request_id);
        Ok(())
    }

    fn start_member_history_reply(
        &mut self,
        agent: String,
        requested_epoch: u64,
        open_generation: u64,
        reply: oneshot::Sender<Result<MemberHistory, SessionError>>,
    ) {
        if requested_epoch != self.publisher.epoch() {
            let _ = reply.send(Err(SessionError::Locked(
                "the session changed before this member history request".into(),
            )));
            return;
        }
        spawn_member_history_read(
            &self.session,
            &self.paths,
            &self.completion_tx,
            agent,
            requested_epoch,
            open_generation,
            reply,
        );
    }

    fn list_sessions_reply(
        &self,
        reply: oneshot::Sender<Result<Vec<SessionSummary>, SessionError>>,
    ) {
        let paths = self.paths.clone();
        let root = self.project_root.clone();
        tokio::spawn(async move {
            let listed = tokio::task::spawn_blocking(move || {
                let canonical_root = std::fs::canonicalize(&root).unwrap_or(root);
                crate::session::summaries(&paths)
                    .into_iter()
                    .map(|listing| SessionSummary {
                        id: listing.id.to_string(),
                        title: listing.title,
                        last_message_at: listing.last_message_at,
                        project: listing
                            .project_root
                            .file_name()
                            .map(|name| name.to_string_lossy().into_owned())
                            .unwrap_or_else(|| listing.project_root.display().to_string()),
                        resumable: listing.project_root == canonical_root,
                    })
                    .collect::<Vec<_>>()
            })
            .await;

            let result = listed
                .map_err(|error| SessionError::Storage(format!("cannot list sessions: {error}")));
            let _ = reply.send(result);
        });
    }

    fn prompt_history_reply(&self, reply: oneshot::Sender<Result<Vec<String>, SessionError>>) {
        let paths = self.paths.clone();
        let project_root = self.project_root.clone();
        let current = self.current_recorded_session();
        tokio::spawn(async move {
            let scanned = tokio::task::spawn_blocking(move || {
                crate::history::prompt_history(&paths, &project_root, current.as_deref())
            })
            .await;
            let result = scanned.map_err(|error| {
                SessionError::Storage(format!("prompt history task failed: {error}"))
            });
            let _ = reply.send(result);
        });
    }

    async fn btw_ask(&mut self, id: u64, question: String) -> Result<(), SessionError> {
        if !session_has_model(&self.session) {
            return Err(SessionError::InvalidInput(
                self.no_model_message("asking a side question"),
            ));
        }

        super::side::ask_idle(&mut self.btw, &self.session, id, question).await;
        Ok(())
    }

    async fn btw_cancel(&mut self, id: u64) -> Result<(), SessionError> {
        self.btw.cancel(id).await;
        Ok(())
    }

    async fn new_session_command(
        &mut self,
        mode: Option<Mode>,
        seed: Option<String>,
    ) -> Result<(), SessionError> {
        let mode = mode.unwrap_or(self.session.mode);
        if mode != self.session.mode {
            let replaces_hub = self.discovery.replaces_hub(&self.session);
            if let Some(message) = mode::switch_refusal(&self.session, mode, replaces_hub) {
                return Err(SessionError::Locked(message));
            }
        }
        self.require_space(12)?;

        self.btw.stop().await;
        self.warming.reset().await;
        crate::metrics::flush_journal(self.session.journal.as_ref()).await;
        let errors = self
            .discovery
            .stop_for_session_switch(&mut self.session)
            .await;
        for warning in errors {
            self.enqueue_warning(warning);
        }

        let model = self.session.agent.model().to_owned();
        let effort = self.session.agent.reasoning_effort();
        let pin = (!model.trim().is_empty())
            .then(|| format!("{}:{model}", self.session.selected_route().id()));
        let pending = SessionJournal::pending(
            &self.paths,
            &self.project_root,
            pin,
            mode,
            effort,
            None,
            Some(Arc::clone(&self.ledger)),
        )
        .map_err(|error| SessionError::Storage(format!("cannot create a new session: {error}")))?;

        self.session.agent.set_mode(mode);
        self.session.mode = mode;
        let id = pending.id().to_string();
        self.adopt_session(Adoption {
            id,
            journal: Arc::new(pending),
            projection: None,
            conversation: dx_core::message::Conversation::new(),
            nested_audit: Vec::new(),
            reasoning_history: Vec::new(),
            tasks: Vec::new(),
            queued: Vec::new(),
            queue_paused: false,
            attachments: Vec::new(),
            usage: Vec::new(),
            members: Vec::new(),
            swarm: None,
            reasoning: false,
        })
        .await?;

        if let Some(seed) = seed {
            self.require_space(1)?;
            let item_id = uuid::Uuid::new_v4().to_string();
            queue_add_journal(&self.session, item_id.clone(), seed.clone()).await?;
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
            self.queue.commit_add(QueuedInput {
                id: item_id,
                text: seed,
                skill: None,
            });
            self.enqueue_queue_update();
        }

        Ok(())
    }

    fn fail_deferred_ordered(&mut self, error: impl Fn() -> SessionError) {
        while let Some(deferred) = self.deferred_ordered.pop_front() {
            reject_ordered_command(deferred.command, error());
        }
    }

    fn fail_compaction_work(&mut self, error: impl Fn() -> SessionError) {
        if let Some(pending) = self.pending_compaction.take() {
            let _ = pending.reply.send(Err(error()));
        }

        while let Some(command) = self.deferred_for_compaction.pop_front() {
            reject_ordered_command(command, error());
        }
    }

    fn reset_session_inputs(
        &mut self,
        queued: Vec<QueuedInput>,
        paused: bool,
        attachments: Vec<ImageInput>,
    ) {
        self.fail_deferred_ordered(stale_pending_command);
        self.fail_compaction_work(stale_pending_command);
        self.superseded_skill_preps = self
            .superseded_skill_preps
            .saturating_add(self.pending_skill_preps);
        self.pending_skill_preps = 0;
        self.pending_skill_turn = false;
        self.pending_queued_skill_validation = None;
        self.validated_queued_skill = None;
        self.process_notices.clear();
        self.wake_pending = false;
        self.reported_journal_failure = false;
        self.snapshot.clear();
        self.attachments.replace_pending(attachments);
        fail_pending_queued(&mut self.pending_queued, || {
            SessionError::Busy("the session changed before the queued prompt started".into())
        });
        for item in &queued {
            let id = allocate_turn_id(&mut self.next_turn);
            self.pending_queued.insert(
                item.id.clone(),
                PendingTurn {
                    id,
                    finish: None,
                    explicit: false,
                    images: Vec::new(),
                },
            );
        }
        self.queue.reset(queued, paused);
    }

    async fn adopt_session(&mut self, adoption: Adoption) -> Result<(), SessionError> {
        self.drain_preparation().await?;
        self.require_space(12)?;
        let old_epoch = self.publisher.epoch();
        let last_turn = adoption
            .conversation
            .message_turns()
            .iter()
            .copied()
            .max()
            .unwrap_or(0)
            .max(
                adoption
                    .reasoning_history
                    .iter()
                    .map(|block| block.occurrence.turn)
                    .max()
                    .unwrap_or(0),
            );
        self.session.agent.resume_after_turn(last_turn);
        let bound = crate::driver::bind_session(&mut self.session, adoption).await;
        let republish_reasoning = bound.reasoning;
        let bound_id = bound.id;
        let queued = bound.queued;
        let queue_paused = bound.queue_paused;
        let attachments = bound.attachments;
        let usage = bound.usage;
        let paused = bound.paused;

        self.pending_publications
            .push_batch(&self.publisher, old_epoch, paused.events());
        if let Some(attempt) = self.discard_login_attempt() {
            self.publish_login(attempt, ChatGptLoginUpdate::Cancelled);
        }
        self.reset_session_inputs(queued, queue_paused, attachments.clone());
        self.session_id = bound_id.clone();
        self.publisher.advance_epoch();
        self.watches.set_epoch(self.publisher.epoch());
        self.limits
            .invalidate("session changed", self.session.selected_route());
        let epoch = self.publisher.epoch();

        self.enqueue_transition(SessionTransition::SessionChanged {
            session_id: bound_id,
        });
        self.enqueue_swarm_snapshot();
        let entries = self.restored_entries();
        self.enqueue_transition(SessionTransition::HistoryRestored { entries });
        self.pending_publications.push_batch(
            &self.publisher,
            epoch,
            usage.into_iter().map(|record| AgentEvent::from(&record)),
        );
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
        self.pending_publications.push_transitions(
            &self.publisher,
            epoch,
            attachments.into_iter().map(|image| {
                let id = image.path.display().to_string();
                SessionTransition::AttachmentAdded {
                    id,
                    path: image.path.display().to_string(),
                    media_type: image.media_type.clone(),
                    width: image.width,
                    height: image.height,
                    bytes: image.bytes,
                }
            }),
        );
        self.enqueue_queue_update();
        self.enqueue_processes();
        let stopped = crate::spawner::interrupted_members(&self.session.agents);
        self.pending_publications.push_warnings(
            &self.publisher,
            epoch,
            stopped
                .into_iter()
                .map(|label| crate::spawner::interrupted_warning(&label)),
        );
        if republish_reasoning {
            self.publish_reasoning_forced();
        }
        self.publish_watches_now();

        Ok(())
    }

    fn has_swarm_snapshot(&self) -> bool {
        self.session
            .agents
            .as_ref()
            .and_then(|state| state.swarm.view())
            .is_some()
    }

    fn publish_reasoning_forced(&self) {
        if self.watches.reasoning_subscribed() {
            self.watches.publish_reasoning(
                self.publisher.epoch(),
                ReasoningSnapshot::Loaded {
                    levels: self.session.agent.reasoning_profile().levels(),
                },
                true,
            );
        }
    }

    fn enqueue_swarm_snapshot(&mut self) {
        if let Some(view) = swarm_view(&self.session) {
            self.enqueue_transition(SessionTransition::SwarmSnapshot { view });
        }
    }

    async fn fork_command(&mut self) -> Result<(), SessionError> {
        let Some(source_journal) = self.session.journal.clone() else {
            return Err(SessionError::InvalidInput(
                "cannot fork: this session has no journal".into(),
            ));
        };
        if let Some(cause) = source_journal.failure() {
            return Err(SessionError::Busy(format!(
                "Session writes are blocked: {cause}"
            )));
        }
        if let Some(message) =
            crate::driver::session::fork_refusal(&self.session, !self.queue.is_empty())
        {
            return Err(SessionError::InvalidInput(message));
        }
        self.require_space(12)?;
        if let Err(error) = source_journal.sync().await {
            return Err(SessionError::Storage(format!(
                "cannot fork: the session journal could not be synced: {error}"
            )));
        }
        let source_id = source_journal.id().clone();
        let source = load_journal_history(self.paths.clone(), source_id, "fork").await?;
        let (source_audit, source_reasoning) = match source {
            Some(history) => history,
            None => (
                self.session.nested_audit.clone(),
                self.session.reasoning_history.clone(),
            ),
        };
        let model = self.session.agent.model().to_owned();
        let effort = self.session.agent.reasoning_effort();
        let pin = (!model.trim().is_empty())
            .then(|| format!("{}:{model}", self.session.selected_route().id()));
        let pending = SessionJournal::pending(
            &self.paths,
            &self.project_root,
            pin,
            self.session.mode,
            effort,
            None,
            Some(Arc::clone(&self.ledger)),
        )
        .map_err(|error| SessionError::Storage(format!("cannot fork session: {error}")))?;
        let target_id = pending.id().clone();
        let source = self.session.conversation.clone();
        let projection = self.session.agent.projection();
        let paths = self.paths.clone();
        let target = target_id.clone();
        let limit = self.attachments.max_encoded_bytes();
        let prepared = tokio::task::spawn_blocking(move || {
            crate::driver::session::prepare_fork(
                &source,
                projection,
                &model,
                &source_audit,
                &source_reasoning,
                &paths,
                &target,
                limit,
            )
        })
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
        let prepared = match prepared {
            Ok(prepared) => prepared,
            Err(error) => {
                drop(pending);
                let _ = tokio::fs::remove_dir_all(self.paths.session_dir(target_id.as_str())).await;
                return Err(SessionError::Storage(format!(
                    "cannot fork session: {error}"
                )));
            }
        };
        if let Err(error) = pending.append_records_durable(prepared.records).await {
            drop(pending);
            let _ = tokio::fs::remove_dir_all(self.paths.session_dir(target_id.as_str())).await;
            return Err(SessionError::Storage(format!(
                "cannot fork session: {error}"
            )));
        }

        self.btw.stop().await;
        self.warming.reset().await;
        crate::metrics::flush_journal(self.session.journal.as_ref()).await;
        let errors = self
            .discovery
            .stop_for_session_switch(&mut self.session)
            .await;
        for warning in errors {
            self.enqueue_warning(warning);
        }
        self.session.journal = None;
        self.snapshot.clear();
        self.adopt_session(Adoption {
            id: target_id.to_string(),
            journal: Arc::new(pending),
            projection: prepared.projection,
            conversation: prepared.conversation,
            nested_audit: prepared.nested_audit,
            reasoning_history: prepared.reasoning_history,
            tasks: Vec::new(),
            queued: Vec::new(),
            queue_paused: false,
            attachments: Vec::new(),
            usage: Vec::new(),
            members: Vec::new(),
            swarm: None,
            reasoning: false,
        })
        .await?;

        Ok(())
    }

    async fn compact_context(
        &mut self,
        cancel: CancellationToken,
        focus: &str,
    ) -> Result<(), SessionError> {
        dx_core::compaction::validate_focus(
            focus,
            self.session.agent.config().model.context_limit.unwrap_or(0),
        )
        .map_err(SessionError::InvalidInput)?;
        if cancel.is_cancelled() {
            return Err(SessionError::Busy(
                "compaction was cancelled; the context was kept".into(),
            ));
        }
        if !session_has_model(&self.session) {
            return Err(SessionError::InvalidInput(
                self.no_model_message("compacting context"),
            ));
        }
        if let Some(cause) = self
            .session
            .journal
            .as_ref()
            .and_then(|journal| journal.failure())
        {
            return Err(SessionError::Busy(format!(
                "Session writes are blocked: {cause}"
            )));
        }
        if let Some(message) = self.discovery.pending_message() {
            return Err(SessionError::Busy(format!("cannot compact: {message}")));
        }

        let started = tokio::time::Instant::now();
        self.warming.stop_active().await;
        // Re-point the compactor at the current pinned route and persist billing settings.
        self.session.record_turn_route().await?;
        if cancel.is_cancelled() {
            return Err(SessionError::Busy(
                "compaction was cancelled; the context was kept".into(),
            ));
        }

        let emitter = self
            .publisher
            .scoped(self.publisher.epoch(), None, Origin::Root)
            .emitter(cancel.clone());
        let result = self
            .session
            .agent
            .compact_focused(&self.session.conversation, &emitter, &cancel, focus)
            .await;

        match result {
            Ok(dx_core::CompactionOutcome::Compacted) => {
                self.warming.record_normal_activity(started);
                Ok(())
            }
            Ok(dx_core::CompactionOutcome::NoSavings) => Err(SessionError::InvalidInput(
                "Skipped compaction: checkpoint would not reduce estimated input".into(),
            )),
            Ok(dx_core::CompactionOutcome::NothingToCompact) => Err(SessionError::InvalidInput(
                "nothing to compact: no safe compactable prefix exists outside the retained \
                 recent context"
                    .to_owned(),
            )),
            Err(dx_core::AgentError::Cancelled) => Err(SessionError::Busy(
                "compaction was cancelled; the context was kept".into(),
            )),
            Err(dx_core::AgentError::Journal(message)) => Err(SessionError::Storage(message)),
            Err(error) => Err(SessionError::InvalidInput(error.to_string())),
        }
    }

    async fn prepare_handoff(&mut self) -> Result<TurnSpec, SessionError> {
        if !session_has_model(&self.session) {
            return Err(SessionError::InvalidInput(
                self.no_model_message("handing off"),
            ));
        }
        if let Some(message) = self.discovery.pending_message() {
            return Err(SessionError::Busy(message.to_owned()));
        }
        if !self.pending_publications.reserve_turn() {
            return Err(publication_busy());
        }
        if let Err(error) = self.require_space(2) {
            self.pending_publications.finish_turn();
            return Err(error);
        }
        let id = allocate_turn_id(&mut self.next_turn);
        let text = crate::driver::handoff::HANDOFF_INSTRUCTION.to_owned();
        match commit_prompt_message(
            &mut self.session,
            &text,
            Vec::new(),
            None,
            UserMessageSource::Submitted,
        )
        .await
        {
            Ok(_) => Ok(TurnSpec {
                id,
                text,
                images: Vec::new(),
                source: UserMessageSource::Submitted,
                announce: true,
                skill: None,
                skill_truncated: false,
                finish: None,
            }),
            Err(error) => {
                self.pending_publications.finish_turn();
                Err(map_session_error("cannot record prompt".into(), error))
            }
        }
    }

    async fn run_handoff(
        &mut self,
        mut spec: TurnSpec,
        response: oneshot::Sender<Result<(), SessionError>>,
    ) {
        let epoch = self.publisher.epoch();
        let boundary = self.session.conversation.len();
        let (finish, outcome) = oneshot::channel();
        spec.finish = Some(finish);
        let cancel = self.shutdown.begin_explicit_turn(spec.id);
        reply(response, Ok(()));
        self.run_registered_turn(spec, cancel).await;
        if self.session_cancel.is_cancelled() || self.publisher.epoch() != epoch {
            return;
        }
        let result = outcome.await.unwrap_or(Err(SessionError::Closed));
        let warning = match crate::driver::handoff::handoff_seed(
            &result,
            &self.session.conversation,
            boundary,
        ) {
            Some(seed) => match self
                .new_session_command(Some(self.session.mode), Some(seed))
                .await
            {
                Ok(()) => return,
                Err(error) => error.to_string(),
            },
            None => "the handoff produced no brief; no new session was started by the handoff"
                .to_owned(),
        };
        if self.pending_publications.has_space(1) {
            self.enqueue_warning(warning);
        }
    }

    async fn swarm_command(
        &mut self,
        command: crate::swarm::SwarmCommand,
    ) -> Result<Option<TurnSpec>, SessionError> {
        use crate::swarm::SwarmCommand;
        match command {
            SwarmCommand::Start { task, budget_usd } => {
                let task = task.trim().to_owned();
                if task.is_empty() {
                    return Err(SessionError::InvalidInput(
                        "usage: /swarm [--budget <usd>] <task>".into(),
                    ));
                }
                let Some(agents) = self.session.agents.clone() else {
                    return Err(SessionError::InvalidInput(
                        "this session cannot run a swarm: child agents are disabled".into(),
                    ));
                };
                if !session_has_model(&self.session) {
                    return Err(SessionError::InvalidInput(
                        self.no_model_message("starting a swarm"),
                    ));
                }
                if let Some(message) = self.discovery.pending_message() {
                    return Err(SessionError::Busy(message.to_owned()));
                }
                self.require_space(TURN_PUBLICATION_RESERVE + 2)?;
                let (name, prompt) =
                    crate::driver::swarm::open_swarm(&agents.swarm, &task, budget_usd.as_deref())
                        .await
                        .map_err(SessionError::InvalidInput)?;
                if !self.pending_publications.reserve_turn() {
                    return Err(publication_busy());
                }
                self.enqueue_transition(SessionTransition::SwarmCard {
                    name,
                    task: crate::driver::swarm::card_task(&task),
                });
                let id = allocate_turn_id(&mut self.next_turn);
                match commit_prompt_message(
                    &mut self.session,
                    &prompt,
                    Vec::new(),
                    None,
                    UserMessageSource::Swarm,
                )
                .await
                {
                    Ok(_) => Ok(Some(TurnSpec {
                        id,
                        text: prompt,
                        images: Vec::new(),
                        source: UserMessageSource::Swarm,
                        announce: true,
                        skill: None,
                        skill_truncated: false,
                        finish: None,
                    })),
                    Err(error) => {
                        self.pending_publications.finish_turn();
                        Err(map_session_error("cannot record prompt".into(), error))
                    }
                }
            }
            SwarmCommand::Budget { usd } => {
                let Some(agents) = self.session.agents.as_ref() else {
                    return Err(SessionError::InvalidInput(
                        "this session cannot run a swarm".into(),
                    ));
                };
                let amount = dx_core::swarm::parse_usd(&usd).map_err(|error| {
                    SessionError::InvalidInput(format!("usage: /swarm budget <usd> ({error})"))
                })?;
                agents
                    .swarm
                    .raise_budget(amount)
                    .await
                    .map_err(SessionError::InvalidInput)?;
                Ok(None)
            }
            SwarmCommand::Finish => {
                let Some(agents) = self.session.agents.clone() else {
                    return Err(SessionError::InvalidInput(
                        "this session cannot run a swarm".into(),
                    ));
                };
                self.require_space(1)?;
                if agents.finish_swarm().await.is_none() {
                    return Err(SessionError::InvalidInput(
                        "no active swarm to finish".into(),
                    ));
                }
                Ok(None)
            }
            SwarmCommand::Board | SwarmCommand::Status => Ok(None),
        }
    }

    async fn message_member_command(
        &mut self,
        target: String,
        text: String,
    ) -> Result<(), SessionError> {
        let Some(agents) = self.session.agents.clone() else {
            return Err(SessionError::InvalidInput(format!(
                "no agent named @{target}: this session has no child agents"
            )));
        };
        if text.trim().is_empty() {
            return Err(SessionError::InvalidInput(format!(
                "nothing to send to @{target}"
            )));
        }
        self.require_space(4)?;
        let mut warnings = Vec::new();
        let mut delivered = false;
        match agents.swarm.active_name() {
            Some(_) if agents.swarm.addresses(&target) => {
                let post = format!("@{target} {text}");
                match agents.swarm.post(dx_core::board::USER, post, false).await {
                    Ok(posted) => {
                        delivered = true;
                        warnings.extend(posted.errors);
                    }
                    Err(error) => warnings.push(error),
                }
            }
            Some(_) => {
                warnings.push(format!(
                    "@{target} is not a member of the active swarm; the message was delivered to \
                     the child directly"
                ));
                match wake_members(&agents.registry, &target, &text) {
                    Ok((woken, reports)) => {
                        delivered = woken > 0;
                        warnings.extend(reports);
                    }
                    Err(error) => warnings.push(error),
                }
            }
            None => match wake_members(&agents.registry, &target, &text) {
                Ok((woken, reports)) => {
                    delivered = woken > 0;
                    warnings.extend(reports);
                }
                Err(error) => warnings.push(error),
            },
        }
        for warning in warnings {
            self.enqueue_warning(warning);
        }
        if delivered {
            self.enqueue_transition(SessionTransition::MemberMessage { target, text });
        }
        Ok(())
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
                ..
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
                    self.limits
                        .invalidate(MODEL_CHANGED_REASON, self.session.selected_route());
                    self.shutdown.rearm();
                }
                reply(response, result);
            }
            ActorCommand::Dequeue { reply: response } => {
                let result = self.retract_pending().await;
                reply(response, result);
            }
            ActorCommand::Fork { reply: response } => {
                let result = self.fork_command().await;
                if result.is_ok() {
                    self.shutdown.rearm();
                }
                reply(response, result);
            }
            ActorCommand::Compact {
                focus,
                reply: response,
            } => {
                let cancel = self.shutdown.begin_compaction();
                let result = self.compact_context(cancel, &focus).await;
                self.shutdown.finish_compaction();
                if result.is_ok() {
                    self.shutdown.rearm();
                }
                reply(response, result);
            }
            ActorCommand::CompactMember {
                focus,
                agent,
                reply: response,
            } => {
                start_member_compaction(focus, &self.session, &self.completion_tx, agent, response);
            }
            ActorCommand::CancelMemberCompaction {
                agent,
                reply: response,
            } => {
                reply(response, cancel_member_compaction(&self.session, &agent));
            }
            ActorCommand::MemberCompactionFinished => {
                Box::pin(self.flush_compaction_deferred()).await;
            }
            ActorCommand::Handoff { reply: response } => match self.prepare_handoff().await {
                Ok(spec) => self.run_handoff(spec, response).await,
                Err(error) => reply(response, Err(error)),
            },
            ActorCommand::Rewind {
                user_index,
                reply: response,
            } => {
                let result = self.rewind_conversation(user_index).await;
                reply(response, result);
            }
            ActorCommand::NewSession {
                mode,
                seed,
                reply: response,
                ..
            } => {
                let result = self.new_session_command(mode, seed).await;
                if result.is_ok() {
                    self.shutdown.rearm();
                }
                reply(response, result);
            }
            ActorCommand::RemoveAttachment {
                id,
                reply: response,
            } => {
                let result = self.remove_pending_attachment(id).await;
                reply(response, result);
            }
            ActorCommand::ActivateSkill {
                epoch,
                agent,
                invocation,
                delivery,
                reply: response,
            } => {
                self.start_skill_activation(epoch, agent, invocation, delivery, response);
            }
            ActorCommand::LoadSkill {
                invocation,
                reply: response,
            } => {
                let epoch = self.publisher.epoch();
                self.start_activate_skill_command(invocation, false, epoch, response);
            }
            ActorCommand::SkillPrepared { completion } => {
                self.handle_skill_prepared(*completion).await;
            }
            ActorCommand::QueuedSkillValidated {
                item_id,
                epoch,
                result,
            } => {
                if self.pending_queued_skill_validation.as_deref() == Some(item_id.as_str()) {
                    self.pending_queued_skill_validation = None;
                }
                if epoch == self.publisher.epoch() {
                    match result {
                        Ok(()) => self.validated_queued_skill = Some(item_id),
                        Err(message) => self.pause_for_queued_skill(message).await,
                    }
                }
            }
            ActorCommand::SkillCatalogReady { completion } => {
                complete_skill_catalog(&self.session, &self.publisher, *completion);
            }
            ActorCommand::MemberHistoryReady { completion } => {
                complete_member_history(
                    &self.session,
                    &self.publisher,
                    &mut self.pending_publications,
                    *completion,
                );
            }
            ActorCommand::SetReasoningEffort {
                effort,
                reply: response,
            } => {
                let result = self.set_effort(effort).await;
                reply(response, result);
            }
            ActorCommand::StopProcess {
                id,
                reply: response,
            } => {
                let result = stop_managed_process(
                    &self.session,
                    &self.progress_control,
                    &mut self.pending_publications,
                    &self.publisher,
                    &id,
                )
                .await;
                self.publish_watches_now();
                reply(response, result);
            }
            ActorCommand::Attach {
                epoch,
                input,
                reply: response,
            } => {
                let result = async {
                    self.require_space(1)?;
                    let image = persist_attachment(
                        &self.session,
                        &self.paths,
                        &self.attachments,
                        &self.publisher,
                        epoch,
                        input,
                    )
                    .await?;
                    let id = image.path.display().to_string();
                    self.enqueue_attachment(&image);
                    self.attachments.push_pending(image);
                    Ok(id)
                }
                .await;
                reply(response, result);
            }
            ActorCommand::InspectProcess {
                id,
                reply: response,
            } => {
                let detail = self.process_detail(&id);
                reply(response, Ok(detail));
            }
            ActorCommand::ProcessOutput {
                id,
                reply: response,
            } => {
                let result = self.process_output(id);
                reply(response, result);
            }
            ActorCommand::SwarmView { reply: response } => {
                reply(response, Ok(swarm_view(&self.session)));
            }
            ActorCommand::ProcessesSnapshot { reply: response } => {
                let snapshot = ProcessesSnapshot {
                    processes: self.session.processes.list_current(),
                };
                reply(response, Ok(snapshot));
            }
            ActorCommand::MemberHistory {
                agent,
                epoch,
                open_generation,
                reply: response,
            } => {
                self.start_member_history_reply(agent, epoch, open_generation, response);
            }
            ActorCommand::UsageSnapshot {
                scope,
                reply: response,
            } => {
                self.usage_snapshot_reply(scope, response).await;
            }
            ActorCommand::OpenUsageLimits {
                request_id,
                reply: response,
            } => {
                let result = self.open_limits(request_id);
                reply(response, result);
            }
            ActorCommand::CloseUsageLimits {
                request_id,
                reply: response,
            } => {
                let result = self.close_limits(request_id);
                reply(response, result);
            }
            ActorCommand::SaveApiKey {
                provider,
                key,
                reply: response,
            } => {
                let result = self.save_api_key_command(provider, key).await;
                if result.is_ok() {
                    self.shutdown.rearm();
                }
                reply(response, result);
            }
            ActorCommand::SaveLitellm {
                url,
                key,
                reply: response,
            } => {
                let result = self.save_litellm_command(url, key).await;
                if result.is_ok() {
                    self.shutdown.rearm();
                }
                reply(response, result);
            }
            ActorCommand::ChatGptLogin {
                generation,
                reply: response,
            } => {
                let result = self.start_chatgpt_login(generation).await;
                if result.is_ok() {
                    self.shutdown.rearm();
                }
                reply(response, result);
            }
            ActorCommand::ChatGptPaste {
                generation,
                key,
                reply: response,
            } => {
                if self
                    .login_attempt
                    .is_some_and(|attempt| attempt.generation == generation)
                    && let Some(paste) = &self.login_paste
                {
                    let _ = paste.try_send(key);
                }
                reply(response, Ok(()));
            }
            ActorCommand::ChatGptCancel {
                generation,
                reply: response,
            } => {
                self.cancel_chatgpt_login(generation);
                reply(response, Ok(()));
            }
            ActorCommand::Logout {
                provider,
                reply: response,
            } => {
                let result = self.logout_command(provider).await;
                reply(response, result);
            }
            ActorCommand::RetryCatalog { reply: response } => {
                if !matches!(
                    self.discovery.catalog_snapshot(),
                    super::subscriptions::CatalogSnapshot::Pending
                ) {
                    self.discovery.restart_catalog(&mut self.session);
                    self.publish_watches_now();
                }
                reply(response, Ok(()));
            }
            ActorCommand::RecordOnboarding {
                status,
                reply: response,
            } => {
                let paths = self.paths.clone();
                let result = crate::onboarding::record_async(paths, status)
                    .await
                    .map_err(SessionError::Storage);
                reply(response, result);
            }
            ActorCommand::ListSessions { reply: response } => {
                self.list_sessions_reply(response);
            }
            ActorCommand::DeleteSession {
                id,
                reply: response,
            } => {
                start_delete_session_reply(
                    self.paths.clone(),
                    self.session_id.clone(),
                    id,
                    response,
                );
            }
            ActorCommand::Skills {
                target,
                generation,
                reply: response,
            } => {
                let epoch = self.publisher.epoch();
                start_skill_catalog_reply(
                    &self.session,
                    &self.completion_tx,
                    epoch,
                    target,
                    generation,
                    response,
                );
            }
            ActorCommand::PromptHistory { reply: response } => {
                self.prompt_history_reply(response);
            }
            ActorCommand::Btw {
                id,
                question,
                reply: response,
            } => {
                let result = self.btw_ask(id, question).await;
                reply(response, result);
            }
            ActorCommand::BtwCancel {
                id,
                reply: response,
            } => {
                let result = self.btw_cancel(id).await;
                reply(response, result);
            }
            ActorCommand::Swarm {
                command,
                reply: response,
            } => match self.swarm_command(command).await {
                Ok(Some(spec)) => {
                    let cancel = self.shutdown.begin_explicit_turn(spec.id);
                    reply(response, Ok(()));
                    self.run_registered_turn(spec, cancel).await;
                }
                Ok(None) => {
                    self.shutdown.rearm();
                    reply(response, Ok(()));
                }
                Err(error) => reply(response, Err(error)),
            },
            ActorCommand::FinishRun { reply: response } => {
                let result = self.finish_run_gracefully().await;
                reply(response, result);
            }
            ActorCommand::MessageMember {
                target,
                text,
                reply: response,
            } => {
                let result = self.message_member_command(target, text).await;
                reply(response, result);
            }
            ActorCommand::CatalogSnapshot { reply: response } => {
                reply(response, Ok(self.discovery.catalog_snapshot()));
            }
            ActorCommand::McpSnapshot { reply: response } => {
                reply(response, Ok(self.discovery.mcp_snapshot()));
            }
            ActorCommand::McpAction {
                epoch,
                server,
                generation,
                action,
                reply: response,
            } => {
                let result = self
                    .mcp_action_command(epoch, server, generation, action)
                    .await;
                reply(response, result);
            }
            #[cfg(any(test, feature = "test-support"))]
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
            ActorCommand::HoldJournalSyncForTest { reply: response } => {
                if let Some(journal) = &self.session.journal {
                    reply(response, Ok(journal.hold_next_sync_for_test()));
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
            ActorCommand::ArmProgressExitPark {
                entered,
                reply: response,
            } => {
                self.progress_control.arm_progress_exit_park(entered);
                reply(response, Ok(()));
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
            ActorCommand::PressureProcessStop { reply: response } => {
                *self.progress_control.stop_cleanup_error.lock().unwrap() =
                    Some("injected process cleanup failure".into());
                while self.pending_publications.available() > 1 {
                    self.enqueue_warning("pressure".to_owned());
                }
                assert_eq!(self.pending_publications.available(), 1);
                reply(response, Ok(()));
            }
            #[cfg(test)]
            ActorCommand::SeedSteering { reply: response } => {
                self.session.agent.steer("pending");
                reply(response, Ok(()));
            }
            #[cfg(test)]
            ActorCommand::UseLoopbackGo {
                url,
                reply: response,
            } => {
                self.session.routing = Some(Arc::new(
                    crate::providers::RoutingProvider::for_loopback_opencode_go(url, "test-key"),
                ));
                self.session
                    .select_model("opencode-go:vendor/model-a")
                    .unwrap();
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

    /// The actionable error for an action that needs a selected model.
    ///
    /// A prompt without credentials or without a model must name the next
    /// step: `/login` when no provider credential is configured, and `/model`
    /// for the missing selection itself.
    fn no_model_message(&self, action: &str) -> String {
        if self.session.has_credentials {
            format!("no model is selected: choose one with /model before {action}")
        } else {
            format!(
                "no model is selected and no provider credentials are configured: sign in with \
                 /login and choose a model with /model before {action}"
            )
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
                    self.no_model_message("sending a prompt"),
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
            if !self.pending_publications.has_space(2) {
                reply(response, Err(publication_busy()));
                return;
            }
            let message = self
                .discovery
                .pending_message()
                .unwrap_or_default()
                .to_owned();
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
                    self.queue.commit_add(QueuedInput {
                        id: item_id,
                        text,
                        skill: None,
                    });
                    self.shutdown.rearm();
                    let _ = response.send(Ok(ticket));
                    self.enqueue_warning(message);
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
                        skill: None,
                        skill_truncated: false,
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
                    self.no_model_message("sending a prompt"),
                )),
            );
            return;
        }

        if self.discovery.pending() {
            if !self.pending_publications.has_space(2) {
                reply(response, Err(publication_busy()));
                return;
            }
            let message = self
                .discovery
                .pending_message()
                .unwrap_or_default()
                .to_owned();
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
                    self.queue.commit_add(QueuedInput {
                        id: item_id,
                        text,
                        skill: None,
                    });
                    self.shutdown.rearm();
                    let _ = response.send(Ok(()));
                    self.enqueue_warning(message);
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
                        skill: None,
                        skill_truncated: false,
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
                self.queue.commit_add(QueuedInput {
                    id: item_id,
                    text,
                    skill: None,
                });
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

    async fn set_model(&mut self, pin: ModelPin) -> Result<bool, SessionError> {
        let selection = self
            .session
            .preview_model_pin(&pin)
            .map_err(|error| SessionError::InvalidInput(format!("cannot select model: {error}")))?;
        let model = selection.model.clone();
        let effort = selection.effective_effort;
        if !self.pending_publications.has_space(4) {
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
        let remembered = self.remember_selected_model(&pin).await;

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

        Ok(remembered)
    }

    /// Persist the applied selection as the TUI's remembered model, reporting
    /// a write failure as a warning rather than failing the selection.
    ///
    /// The write is awaited so selections are ordered and a fast shutdown
    /// cannot drop the last one. A failure reaches the user the same way a
    /// startup resume's failure does, instead of only the log file.
    async fn remember_selected_model(&mut self, pin: &ModelPin) -> bool {
        if !self.remember_model {
            return false;
        }

        let paths = self.paths.clone();
        let pin = pin.clone();

        if let Err(message) = crate::last_model::remember_async(paths, pin).await {
            tracing::warn!(target: "dx::runtime", "{message}");
            if self.pending_publications.has_space(1) {
                self.enqueue_warning(message);
            }
            return false;
        }

        true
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
        let has_mcp_control = self.discovery.has_control_state();
        let replaces_hub =
            (mode_changes || has_mcp_control) && self.discovery.replaces_hub(&self.session);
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
        // SessionChanged, restored swarm snapshot, restored history, usage,
        // mode, model, reasoning, attachments, queue and interruption warnings,
        // plus the pause and selection warnings and optionally the old hub's
        // diagnostics.
        let restored_swarm = self.has_swarm_snapshot();
        let required = 13 + usize::from(replaces_hub) + usize::from(restored_swarm);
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
        self.drain_preparation().await?;
        let old_journal = self.session.journal.clone();
        self.btw.stop().await;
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

        let model_changed = self.session.selected_route() != policy.pin.route
            || self.session.agent.model() != policy.pin.model;
        let _ = self.session.install_model_selection(selection);
        self.remember_selected_model(&policy.pin).await;
        let selection_warning = self.session.take_selection_warning();
        self.session.agent.set_mode(policy.mode);
        self.session.mode = policy.mode;
        self.discovery.clear_mcp_overrides(&mut self.session).await;
        if replaces_hub {
            self.discovery.restart_for_mode(&self.session, policy.mode);
        }
        let effort = loaded.reasoning_effort;
        self.session.agent.set_reasoning_effort(effort);
        let profile = self.session.agent.reasoning_profile().clone();
        let _ = self.session.agent.set_reasoning_profile(profile);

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
        let republish_reasoning = bound.reasoning;
        if let Some(journal) = old_journal {
            self.retire_journal(journal).await;
        }
        self.restore_watchdog(had_watchdog);
        let bound_paused = bound.paused;

        let restored_attachments = bound.attachments.clone();
        let restored_usage = bound.usage;
        self.reset_session_inputs(bound.queued, bound.queue_paused, bound.attachments);
        self.session_id = bound.id;

        // Old-member announcements belong to the epoch being left.
        self.pending_publications.push_batch(
            &self.publisher,
            old_epoch,
            old_paused.events().chain(bound_paused.events()),
        );
        self.publisher.advance_epoch();
        self.watches.set_epoch(self.publisher.epoch());
        self.limits.invalidate(
            if model_changed {
                MODEL_CHANGED_REASON
            } else {
                "session changed"
            },
            self.session.selected_route(),
        );
        self.enqueue_resumed_transitions(selection_warning, restored_usage, restored_attachments);
        if republish_reasoning {
            self.publish_reasoning_forced();
        }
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
        usage: Vec<UsageRecord>,
        attachments: Vec<ImageInput>,
    ) {
        let epoch = self.publisher.epoch();
        self.enqueue_transition(SessionTransition::SessionChanged {
            session_id: self.session_id.clone(),
        });
        self.enqueue_swarm_snapshot();
        let entries = self.restored_entries();
        self.enqueue_transition(SessionTransition::HistoryRestored { entries });
        if !usage.is_empty() {
            self.pending_publications.push_batch(
                &self.publisher,
                epoch,
                usage.into_iter().map(|record| AgentEvent::from(&record)),
            );
        }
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
        self.pending_publications.push_transitions(
            &self.publisher,
            epoch,
            attachments.into_iter().map(|image| {
                let id = image.path.display().to_string();
                SessionTransition::AttachmentAdded {
                    id,
                    path: image.path.display().to_string(),
                    media_type: image.media_type.clone(),
                    width: image.width,
                    height: image.height,
                    bytes: image.bytes,
                }
            }),
        );
        if let Some(message) = selection_warning {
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

    async fn pause_for_queued_skill(&mut self, message: String) {
        if !self.pending_publications.has_space(2) {
            return;
        }
        self.queue.pause();
        if let Some(journal) = &self.session.journal
            && let Err(error) = journal.queue_paused(true).await
        {
            self.fail_queue(
                None,
                || queued_pause_error(false),
                false,
                Some(format!("cannot pause the queue: {error}")),
            )
            .await;
            return;
        }
        fail_pending_queued(&mut self.pending_queued, || queued_pause_error(false));
        self.enqueue_warning(message);
        self.enqueue_queue_update();
    }

    async fn take_queued_turn(&mut self) -> Option<TurnSpec> {
        if self.discovery.pending() || !session_has_model(&self.session) {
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

        if let Some(activation) = item.skill.as_ref() {
            if !self.pending_publications.has_space(2) {
                return None;
            }
            if self.validated_queued_skill.take().as_deref() != Some(item.id.as_str()) {
                self.pending_queued_skill_validation = Some(item.id.clone());
                spawn_queued_skill_validation(
                    &self.session,
                    &self.completion_tx,
                    self.publisher.epoch(),
                    item.id.clone(),
                    activation.clone(),
                );
                return None;
            }
        } else {
            self.validated_queued_skill = None;
        }

        loop {
            match self.process_exits.try_recv() {
                Ok(exit) => {
                    queue_process_notice(&self.session.processes, &mut self.process_notices, exit);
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

        let committed = match item.skill.as_ref() {
            Some(activation) => {
                commit_queued_skill_message(
                    &mut self.session,
                    &item.text,
                    images.clone(),
                    item.id.clone(),
                    source,
                    activation,
                )
                .await
            }
            None => {
                commit_prompt_message(
                    &mut self.session,
                    &item.text,
                    images.clone(),
                    Some(item.id.clone()),
                    source,
                )
                .await
            }
        };

        match committed {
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
                    skill: item
                        .skill
                        .as_ref()
                        .map(|activation| activation.invocation.clone()),
                    skill_truncated: item
                        .skill
                        .as_ref()
                        .is_some_and(|activation| activation.truncated),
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
        if let Err(error) = self.apply_boundary().await
            && self.pending_publications.has_space(1)
        {
            self.enqueue_warning(error.to_string());
        }
        self.shutdown.finish_turn(turn_id);
        self.run_pending_compaction().await;
    }

    /// Run a `/compact` that arrived while a turn was active after that turn settled.
    async fn run_pending_compaction(&mut self) {
        if let Some(pending) = self.pending_compaction.take() {
            let result = self.compact_context(pending.cancel, &pending.focus).await;
            self.shutdown.finish_compaction();
            if result.is_ok() {
                self.shutdown.rearm();
            }
            drop(pending.hold);
            drop(pending.wake_hold);
            let _ = pending.reply.send(result);
        }
    }

    async fn flush_compaction_deferred(&mut self) {
        while let Some(command) = self.deferred_for_compaction.front() {
            if command_waits_for_compaction(&self.session, command) {
                break;
            }
            let Some(command) = self.deferred_for_compaction.pop_front() else {
                break;
            };
            let ordering_barrier = self.pending_skill_preps > 0
                || self.pending_queued_skill_validation.is_some()
                || self.validated_queued_skill.is_some()
                || !self.deferred_ordered.is_empty();
            if is_ordered_command(&command) && ordering_barrier {
                self.deferred_ordered.push_back(DeferredOrderedCommand {
                    epoch: self.publisher.epoch(),
                    command,
                });
            } else {
                self.handle_idle_command(command).await;
            }
        }
    }

    async fn mcp_action_command(
        &mut self,
        epoch: u64,
        server: String,
        generation: u64,
        action: McpAction,
    ) -> Result<(), SessionError> {
        let current = self.publisher.epoch();
        self.discovery
            .validate_mcp_action(&server, generation, action, epoch, current)?;

        match action {
            McpAction::Stop => {
                let new_generation =
                    self.discovery
                        .mark_stopping(&self.session, &server, generation)?;
                let draining = self.session.mcp.stop(&server);
                let warnings = self.session.publish_mcp_tools().collect::<Vec<_>>();
                if draining.is_none() {
                    self.discovery.finish_stop_without_drain(
                        &self.session,
                        &server,
                        new_generation,
                    );
                }
                self.discovery
                    .launch_stop(&server, epoch, new_generation, draining);
                self.discovery.refresh_mcp_snapshot(&self.session);
                self.watches.publish_mcp(self.discovery.mcp_snapshot());
                if !warnings.is_empty() {
                    if self.pending_publications.has_space(1) {
                        self.pending_publications.push_warnings(
                            &self.publisher,
                            epoch,
                            warnings.into_iter(),
                        );
                    } else {
                        tracing::warn!(
                            target: "dx::mcp",
                            "MCP warning omitted while the publication outbox is full"
                        );
                    }
                }
            }
            McpAction::Resume => {
                let new_generation =
                    self.discovery
                        .mark_resuming(&self.session, &server, generation)?;
                let result =
                    self.discovery
                        .launch_resume(&self.session, &server, new_generation, epoch);
                if let Err(error) = &result {
                    let message = format!("could not resume MCP server `{server}`: {error}");
                    self.discovery.fail_resume_launch(
                        &self.session,
                        &server,
                        new_generation,
                        message,
                    );
                }
                self.watches.publish_mcp(self.discovery.mcp_snapshot());
                result?;
            }
        }
        Ok(())
    }

    async fn apply_pending_mcp_action(&mut self, pending: PendingMcpAction) {
        let epoch = self.publisher.epoch();
        if pending.epoch != epoch {
            return;
        }

        match pending.action {
            McpAction::Stop => {
                if !self
                    .discovery
                    .is_stopping_pending(&pending.server, pending.generation)
                {
                    return;
                }
                let draining = self.session.mcp.stop(&pending.server);
                let warnings = self.session.publish_mcp_tools().collect::<Vec<_>>();
                if draining.is_none() {
                    self.discovery.finish_stop_without_drain(
                        &self.session,
                        &pending.server,
                        pending.generation,
                    );
                }
                self.discovery
                    .launch_stop(&pending.server, epoch, pending.generation, draining);
                self.discovery.refresh_mcp_snapshot(&self.session);
                if !warnings.is_empty() {
                    if self.pending_publications.has_space(1) {
                        self.pending_publications.push_warnings(
                            &self.publisher,
                            epoch,
                            warnings.into_iter(),
                        );
                    } else {
                        tracing::warn!(
                            target: "dx::mcp",
                            "MCP warning omitted while the publication outbox is full"
                        );
                    }
                }
                self.watches.publish_mcp(self.discovery.mcp_snapshot());
            }
            McpAction::Resume => {
                if !self
                    .discovery
                    .is_resuming_pending(&pending.server, pending.generation)
                {
                    return;
                }
                if let Err(error) = self.discovery.launch_resume(
                    &self.session,
                    &pending.server,
                    pending.generation,
                    epoch,
                ) {
                    let message =
                        format!("could not resume MCP server `{}`: {error}", pending.server);
                    self.discovery.fail_resume_launch(
                        &self.session,
                        &pending.server,
                        pending.generation,
                        message.clone(),
                    );
                    if self.pending_publications.has_space(1) {
                        self.enqueue_warning(message);
                    }
                }
                self.watches.publish_mcp(self.discovery.mcp_snapshot());
            }
        }
    }

    async fn apply_boundary(&mut self) -> Result<(), SessionError> {
        if let Some(pin) = self.boundary.model.take() {
            self.warming.reset().await;
            match self.set_model(pin).await {
                Ok(_) => self
                    .limits
                    .invalidate(MODEL_CHANGED_REASON, self.session.selected_route()),
                Err(error) if self.pending_publications.has_space(1) => {
                    self.enqueue_warning(error.to_string())
                }
                Err(error) => return Err(error),
            }
        }
        if let Some(mode) = self.boundary.mode.take() {
            self.warming.reset().await;
            let result = self.set_mode(mode).await;
            if let Err(error) = result
                && self.pending_publications.has_space(1)
            {
                self.enqueue_warning(error.to_string());
            }
        }
        if let Some((mode, seed)) = self.boundary.new_session.take() {
            self.new_session_command(mode, seed).await?;
        }
        let actions = std::mem::take(&mut self.boundary.mcp_actions);
        for pending in actions {
            self.apply_pending_mcp_action(pending).await;
        }
        Ok(())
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
            attachments,
            paths,
            project_root,
            btw,
            limits,
            progress_control,
            auth_generation,
            discovery,
            boundary,
            completion_tx,
            completion_rx,
            pending_skill_preps,
            superseded_skill_preps,
            pending_queued_skill_validation,
            validated_queued_skill,
            deferred_skill_finishes,
            deferred_ordered,
            pending_compaction,
            deferred_for_compaction,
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
                    skill: spec.skill.clone(),
                    skill_truncated: spec.skill_truncated,
                },
            ));
        }

        {
            let mut active = ActiveTurns {
                session: &*session,
                shutdown: &*session_shutdown,
                queue,
                attachments,
                paths,
                project_root,
                btw,
                limits,
                progress_control,
                auth_generation: *auth_generation,
                discovery,
                boundary,
                reported_journal_failure,
                publisher,
                watches,
                next_turn,
                pending_queued,
                pending_publications,
                turn_publisher: &turn_publisher,
                session_id: &*session_id,
                idle_wake: *idle_wake,
                completion_tx: &*completion_tx,
                pending_skill_preps: &mut *pending_skill_preps,
                superseded_skill_preps: &mut *superseded_skill_preps,
                pending_queued_skill_validation: &mut *pending_queued_skill_validation,
                validated_queued_skill: &mut *validated_queued_skill,
                deferred_skill_finishes: &mut *deferred_skill_finishes,
                deferred_ordered: &mut *deferred_ordered,
                pending_compaction: &mut *pending_compaction,
                deferred_for_compaction: &mut *deferred_for_compaction,
            };
            active.flush_deferred().await;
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
                        exit = process_exits.recv() => ActiveEvent::ProcessExit(exit),
                        _ = pause_changed => ActiveEvent::Pause,
                        command = command_rx.recv() => ActiveEvent::Command(command),
                        completion = completion_rx.recv() => ActiveEvent::Command(completion),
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
                            let queued =
                                queue_process_notice(&session.processes, process_notices, exit);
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
                            attachments,
                            paths,
                            project_root,
                            btw,
                            limits,
                            progress_control,
                            auth_generation: *auth_generation,
                            discovery,
                            boundary,
                            reported_journal_failure,
                            publisher,
                            watches,
                            next_turn,
                            pending_queued,
                            pending_publications,
                            turn_publisher: &turn_publisher,
                            session_id: &*session_id,
                            idle_wake: *idle_wake,
                            completion_tx: &*completion_tx,
                            pending_skill_preps: &mut *pending_skill_preps,
                            superseded_skill_preps: &mut *superseded_skill_preps,
                            pending_queued_skill_validation: &mut *pending_queued_skill_validation,
                            validated_queued_skill: &mut *validated_queued_skill,
                            deferred_skill_finishes: &mut *deferred_skill_finishes,
                            deferred_ordered: &mut *deferred_ordered,
                            pending_compaction: &mut *pending_compaction,
                            deferred_for_compaction: &mut *deferred_for_compaction,
                        }
                        .handle(command)
                        .await;
                    }
                    ActiveEvent::Finished(_) | ActiveEvent::CompactionIdle => {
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
                        let publication = async {
                            if has_pending {
                                pending_publications
                                    .flush_front(session_cancel.clone())
                                    .await
                            } else {
                                std::future::pending().await
                            }
                        };
                        let process_exit = process_exits.recv();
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

                        let commands = async {
                            tokio::select! {
                                biased;
                                completion = completion_rx.recv() => completion,
                                command = command_rx.recv() => command,
                            }
                        };
                        let compaction_status = session.agent.compaction_status();
                        let waiting_for_compaction =
                            compaction_status.is_active() && !deferred_for_compaction.is_empty();
                        let compaction = async {
                            if waiting_for_compaction {
                                compaction_status.wait_idle().await;
                            } else {
                                std::future::pending::<()>().await
                            }
                        };

                        select_active_step(
                            &mut run,
                            session_cancel.cancelled(),
                            publication,
                            process_exit,
                            pause_changed,
                            commands,
                            watch,
                            compaction,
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
                            if deferred_for_compaction.front().is_some_and(|command| {
                                !command_waits_for_compaction(&*session, command)
                            }) {
                                ActiveTurns {
                                    session: &*session,
                                    shutdown: &*session_shutdown,
                                    queue,
                                    attachments,
                                    paths,
                                    project_root,
                                    btw,
                                    limits,
                                    progress_control,
                                    auth_generation: *auth_generation,
                                    discovery,
                                    boundary,
                                    reported_journal_failure,
                                    publisher,
                                    watches,
                                    next_turn,
                                    pending_queued,
                                    pending_publications,
                                    turn_publisher: &turn_publisher,
                                    session_id: &*session_id,
                                    idle_wake: *idle_wake,
                                    completion_tx: &*completion_tx,
                                    pending_skill_preps: &mut *pending_skill_preps,
                                    superseded_skill_preps: &mut *superseded_skill_preps,
                                    pending_queued_skill_validation:
                                        &mut *pending_queued_skill_validation,
                                    validated_queued_skill: &mut *validated_queued_skill,
                                    deferred_skill_finishes: &mut *deferred_skill_finishes,
                                    deferred_ordered: &mut *deferred_ordered,
                                    pending_compaction: &mut *pending_compaction,
                                    deferred_for_compaction: &mut *deferred_for_compaction,
                                }
                                .flush_compaction_deferred()
                                .await;
                            }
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
                                let queued =
                                    queue_process_notice(&session.processes, process_notices, exit);
                                if queued && *notify_on_exit && !session_shutdown.is_suppressed() {
                                    *wake_pending = true;
                                }
                            }
                        }
                        ActiveEvent::CompactionIdle => {
                            ActiveTurns {
                                session: &*session,
                                shutdown: &*session_shutdown,
                                queue,
                                attachments,
                                paths,
                                project_root,
                                btw,
                                limits,
                                progress_control,
                                auth_generation: *auth_generation,
                                discovery,
                                boundary,
                                reported_journal_failure,
                                publisher,
                                watches,
                                next_turn,
                                pending_queued,
                                pending_publications,
                                turn_publisher: &turn_publisher,
                                session_id: &*session_id,
                                idle_wake: *idle_wake,
                                completion_tx: &*completion_tx,
                                pending_skill_preps: &mut *pending_skill_preps,
                                superseded_skill_preps: &mut *superseded_skill_preps,
                                pending_queued_skill_validation:
                                    &mut *pending_queued_skill_validation,
                                validated_queued_skill: &mut *validated_queued_skill,
                                deferred_skill_finishes: &mut *deferred_skill_finishes,
                                deferred_ordered: &mut *deferred_ordered,
                                pending_compaction: &mut *pending_compaction,
                                deferred_for_compaction: &mut *deferred_for_compaction,
                            }
                            .flush_compaction_deferred()
                            .await;
                        }
                        ActiveEvent::Command(Some(command)) => {
                            ActiveTurns {
                                session: &*session,
                                shutdown: &*session_shutdown,
                                queue,
                                attachments,
                                paths,
                                project_root,
                                btw,
                                limits,
                                progress_control,
                                auth_generation: *auth_generation,
                                discovery,
                                boundary,
                                reported_journal_failure,
                                publisher,
                                watches,
                                next_turn,
                                pending_queued,
                                pending_publications,
                                turn_publisher: &turn_publisher,
                                session_id: &*session_id,
                                idle_wake: *idle_wake,
                                completion_tx: &*completion_tx,
                                pending_skill_preps: &mut *pending_skill_preps,
                                superseded_skill_preps: &mut *superseded_skill_preps,
                                pending_queued_skill_validation:
                                    &mut *pending_queued_skill_validation,
                                validated_queued_skill: &mut *validated_queued_skill,
                                deferred_skill_finishes: &mut *deferred_skill_finishes,
                                deferred_ordered: &mut *deferred_ordered,
                                pending_compaction: &mut *pending_compaction,
                                deferred_for_compaction: &mut *deferred_for_compaction,
                            }
                            .handle(command)
                            .await;
                        }
                    }
                }
            }
        };
        prepared.restore_conversation(conversation);
        let cancelled = matches!(&outcome, Err(dx_core::AgentError::Cancelled));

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

        if cancelled
            && session_shutdown.is_suppressed()
            && !session_cancel.is_cancelled()
            && let Some(message) = interrupt_warning(session)
        {
            let event = PendingPublication::turn_agent(
                turn_publisher.clone(),
                AgentEvent::Warning { message },
            );
            if pending_publications.turn_reserved > 0 {
                pending_publications.push_turn(event);
            } else if pending_publications.has_space(1) {
                pending_publications.push_available(event);
            }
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

/// Say what an interrupt left running so Esc does not read as stopping children.
fn interrupt_warning(session: &Session) -> Option<String> {
    let state = session.agents.as_ref()?;
    let members = state.swarm.working_member_count();
    let children = state.registry.working().saturating_sub(members);

    match (members, children) {
        (0, 0) => None,
        (0, children) => Some(format!(
            "{children} child agent{} still working · ctrl-c stops {} too",
            if children == 1 { "" } else { "s" },
            if children == 1 { "it" } else { "them" }
        )),
        (members, _) => Some(format!(
            "{members} member{} still working · ctrl-c stops them too · /swarm finish ends the swarm",
            if members == 1 { "" } else { "s" }
        )),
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
    CompactionIdle,
}

/// Select one active-turn step with completion priority over commands.
///
/// Kept as one function used by the actor loop so the ready/ready ordering is
/// tested on the production selector rather than a parallel implementation.
#[allow(clippy::too_many_arguments)]
async fn select_active_step<Run, Publication, Exit, Pause, Command, Watch, Compaction>(
    run: &mut std::pin::Pin<&mut Run>,
    shutdown: impl std::future::Future<Output = ()>,
    publication: Publication,
    process_exit: Exit,
    pause: Pause,
    command: Command,
    watches: Watch,
    compaction: Compaction,
) -> ActiveEvent
where
    Run: std::future::Future<Output = Result<dx_core::agent::TurnOutcome, dx_core::AgentError>>,
    Publication: std::future::Future<Output = bool>,
    Exit: std::future::Future<Output = Result<ProcessExit, broadcast::error::RecvError>>,
    Pause: std::future::Future<Output = ()>,
    Command: std::future::Future<Output = Option<ActorCommand>>,
    Watch: std::future::Future<Output = ()>,
    Compaction: std::future::Future<Output = ()>,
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
        () = compaction => ActiveEvent::CompactionIdle,
    }
}

struct ActiveTurns<'a> {
    session: &'a Session,
    shutdown: &'a SessionShutdown,
    queue: &'a mut Queue,
    attachments: &'a mut Attachments,
    paths: &'a StatePaths,
    project_root: &'a PathBuf,
    btw: &'a mut SideQuestions,
    limits: &'a LimitsController,
    progress_control: &'a ProgressControl,
    auth_generation: u64,
    discovery: &'a RuntimeDiscovery,
    boundary: &'a mut Boundary,
    reported_journal_failure: &'a mut bool,
    publisher: &'a Publisher,
    watches: &'a WatchHub,
    next_turn: &'a mut u64,
    pending_queued: &'a mut HashMap<String, PendingTurn>,
    pending_publications: &'a mut Publications,
    turn_publisher: &'a Publisher,
    session_id: &'a str,
    idle_wake: IdleWake,
    completion_tx: &'a mpsc::Sender<ActorCommand>,
    pending_skill_preps: &'a mut usize,
    superseded_skill_preps: &'a mut usize,
    pending_queued_skill_validation: &'a mut Option<String>,
    validated_queued_skill: &'a mut Option<String>,
    deferred_skill_finishes: &'a mut VecDeque<Box<SkillPreparedCompletion>>,
    deferred_ordered: &'a mut VecDeque<DeferredOrderedCommand>,
    pending_compaction: &'a mut Option<PendingCompaction>,
    deferred_for_compaction: &'a mut VecDeque<ActorCommand>,
}

impl ActiveTurns<'_> {
    fn require_space(&self, slots: usize) -> Result<(), SessionError> {
        if self.pending_publications.has_space(slots) {
            Ok(())
        } else {
            Err(publication_busy())
        }
    }

    fn mcp_action(
        &mut self,
        epoch: u64,
        server: String,
        generation: u64,
        action: McpAction,
    ) -> Result<(), SessionError> {
        let current = self.publisher.epoch();
        self.discovery
            .validate_mcp_action(&server, generation, action, epoch, current)?;
        let new_generation = match action {
            McpAction::Stop => self
                .discovery
                .mark_stopping(self.session, &server, generation)?,
            McpAction::Resume => self
                .discovery
                .mark_resuming(self.session, &server, generation)?,
        };
        self.boundary.mcp_actions.push(PendingMcpAction {
            epoch,
            server,
            generation: new_generation,
            action,
        });
        self.watches.publish_mcp(self.discovery.mcp_snapshot());
        Ok(())
    }

    fn enqueue_transition(&mut self, transition: SessionTransition) {
        let epoch = self.publisher.epoch();
        self.pending_publications
            .push_available(PendingPublication::transition(
                self.publisher,
                epoch,
                transition,
            ));
    }

    fn enqueue_agent(&mut self, event: AgentEvent) {
        let epoch = self.publisher.epoch();
        self.pending_publications
            .push_available(PendingPublication::agent(self.publisher, epoch, event));
    }

    fn enqueue_warning(&mut self, message: String) {
        self.enqueue_agent(AgentEvent::Warning { message });
    }

    fn enqueue_queue_update(&mut self) {
        let epoch = self.publisher.epoch();
        let transition = queue_transition(self.queue, self.watches, epoch);
        self.pending_publications
            .push_available(PendingPublication::transition(
                self.publisher,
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
            session: self.session,
            queue: self.queue,
            pending_queued: self.pending_queued,
            pending_publications: self.pending_publications,
            publisher: self.publisher,
            turn_publisher: Some(self.turn_publisher),
            watches: self.watches,
            reported_journal_failure: self.reported_journal_failure,
        }
        .pause_and_fail(current, generic, persist_pause, error_event)
        .await;
    }

    async fn pause_for_queued_skill(&mut self, message: String) {
        if !self.pending_publications.has_space(2) {
            return;
        }
        self.queue.pause();
        if let Some(journal) = &self.session.journal
            && let Err(error) = journal.queue_paused(true).await
        {
            self.fail_queue(
                None,
                || queued_pause_error(false),
                false,
                Some(format!("cannot pause the queue: {error}")),
            )
            .await;
            return;
        }
        fail_pending_queued(self.pending_queued, || queued_pause_error(false));
        self.enqueue_warning(message);
        self.enqueue_queue_update();
    }

    fn enqueue_attachment(&mut self, image: &ImageInput) {
        let id = image.path.display().to_string();
        self.enqueue_transition(SessionTransition::AttachmentAdded {
            id: id.clone(),
            path: id,
            media_type: image.media_type.clone(),
            width: image.width,
            height: image.height,
            bytes: image.bytes,
        });
    }

    fn start_skill_activation(
        &mut self,
        epoch: u64,
        agent: Option<String>,
        invocation: SkillInvocation,
        delivery: SkillDelivery,
        reply: oneshot::Sender<Result<(), SessionError>>,
    ) {
        if epoch != self.publisher.epoch() {
            let _ = reply.send(Err(stale_skill_epoch()));

            return;
        }
        match agent {
            Some(target) => {
                if delivery == SkillDelivery::FollowUp {
                    let _ = reply.send(Err(SessionError::InvalidInput(format!(
                        "follow-up queue is not supported for @{target}; press Enter to send the skill"
                    ))));

                    return;
                }
                match skill_task_input(self.session, Some(&target), invocation) {
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                    Ok(input) => {
                        *self.pending_skill_preps += 1;
                        spawn_skill_preparation(
                            input,
                            PendingSkill {
                                epoch,
                                kind: PendingSkillKind::Member,
                                reply,
                            },
                            self.completion_tx,
                        );
                    }
                }
            }
            None => match delivery {
                SkillDelivery::Enter => match skill_task_input(self.session, None, invocation) {
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                    Ok(input) => {
                        *self.pending_skill_preps += 1;
                        spawn_skill_preparation(
                            input,
                            PendingSkill {
                                epoch,
                                kind: PendingSkillKind::Steer,
                                reply,
                            },
                            self.completion_tx,
                        );
                    }
                },
                SkillDelivery::FollowUp => match skill_task_input(self.session, None, invocation) {
                    Err(error) => {
                        let _ = reply.send(Err(error));
                    }
                    Ok(input) => {
                        *self.pending_skill_preps += 1;
                        spawn_skill_preparation(
                            input,
                            PendingSkill {
                                epoch,
                                kind: PendingSkillKind::Queue,
                                reply,
                            },
                            self.completion_tx,
                        );
                    }
                },
            },
        }
    }

    fn finish_steer_skill_command(&mut self, prepared: PreparedSkill) -> Result<(), SessionError> {
        let PreparedSkill {
            prompt, activation, ..
        } = prepared;
        self.require_space(1 + usize::from(activation.truncated))?;

        self.session.agent.steer_skill(prompt, activation.clone());
        if activation.truncated {
            self.enqueue_warning(format!(
                "skill `{}` was truncated to fit the output limit",
                activation.invocation.name
            ));
        }
        self.shutdown.rearm();

        Ok(())
    }

    async fn finish_queue_skill_command(
        &mut self,
        prepared: PreparedSkill,
    ) -> Result<(), SessionError> {
        let PreparedSkill {
            prompt, activation, ..
        } = prepared;
        self.require_space(1 + usize::from(activation.truncated))?;

        let item_id = uuid::Uuid::new_v4().to_string();
        queue_add_skill_journal(
            self.session,
            item_id.clone(),
            prompt.clone(),
            Some(activation.clone()),
        )
        .await?;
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
        self.queue.commit_add(QueuedInput {
            id: item_id,
            text: prompt,
            skill: Some(activation.clone()),
        });
        if activation.truncated {
            self.enqueue_warning(format!(
                "skill `{}` was truncated to fit the output limit",
                activation.invocation.name
            ));
        }
        self.shutdown.rearm();
        self.enqueue_queue_update();

        Ok(())
    }

    async fn handle_skill_prepared(&mut self, completion: SkillPreparedCompletion) {
        let SkillPreparedCompletion { request, outcome } = completion;
        let PendingSkill { epoch, kind, reply } = request;
        let current_epoch = epoch == self.publisher.epoch();
        if matches!(kind, PendingSkillKind::Enter { .. }) {
            if !current_epoch {
                *self.superseded_skill_preps = self.superseded_skill_preps.saturating_sub(1);
                let _ = reply.send(Err(stale_skill_epoch()));
            } else {
                self.deferred_skill_finishes
                    .push_back(Box::new(SkillPreparedCompletion {
                        request: PendingSkill { epoch, kind, reply },
                        outcome,
                    }));
            }

            return;
        }
        if current_epoch {
            *self.pending_skill_preps = self.pending_skill_preps.saturating_sub(1);
        } else {
            *self.superseded_skill_preps = self.superseded_skill_preps.saturating_sub(1);
        }
        if !current_epoch {
            let _ = reply.send(Err(stale_skill_epoch()));

            return;
        }
        let result = match outcome {
            Err(error) => Err(error),
            Ok(prepared) => match kind {
                PendingSkillKind::Steer => self.finish_steer_skill_command(prepared),
                PendingSkillKind::Queue => self.finish_queue_skill_command(prepared).await,
                PendingSkillKind::Member => {
                    deliver_member_skill(self.session, self.publisher, epoch, prepared).await
                }
                PendingSkillKind::Enter { .. } => unreachable!("handled above"),
            },
        };
        if result.is_ok() {
            self.shutdown.rearm();
        }
        let _ = reply.send(result);
    }

    fn ordered_input_blocked(&self) -> bool {
        *self.pending_skill_preps > 0
            || self.pending_queued_skill_validation.is_some()
            || self.validated_queued_skill.is_some()
    }

    async fn handle(&mut self, command: ActorCommand) {
        if command_waits_for_compaction(self.session, &command) {
            self.deferred_for_compaction.push_back(command);
            return;
        }
        if is_ordered_command(&command)
            && (self.ordered_input_blocked() || !self.deferred_ordered.is_empty())
        {
            self.deferred_ordered.push_back(DeferredOrderedCommand {
                epoch: self.publisher.epoch(),
                command,
            });
        } else {
            self.handle_ready(command).await;
        }
        self.flush_deferred().await;
    }

    async fn flush_compaction_deferred(&mut self) {
        while let Some(command) = self.deferred_for_compaction.front() {
            if command_waits_for_compaction(self.session, command) {
                break;
            }
            let Some(command) = self.deferred_for_compaction.pop_front() else {
                break;
            };
            self.handle(command).await;
        }
    }

    async fn flush_deferred(&mut self) {
        while !self.ordered_input_blocked() {
            let Some(deferred) = self.deferred_ordered.pop_front() else {
                break;
            };
            if deferred.epoch != self.publisher.epoch() {
                reject_ordered_command(deferred.command, stale_pending_command());
                continue;
            }
            self.handle_ready(deferred.command).await;
        }
    }

    async fn handle_ready(&mut self, command: ActorCommand) {
        match command {
            ActorCommand::FinishRun { reply: response } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the run after the current turn finishes".into(),
                    )),
                );
            }

            ActorCommand::Submit {
                prompt,
                reply: response,
                idle_only,
            } => {
                if idle_only {
                    reply(
                        response,
                        Err(SessionError::Busy("send images when idle".into())),
                    );
                    return;
                }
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
                        self.queue.commit_add(QueuedInput {
                            id: item_id,
                            text,
                            skill: None,
                        });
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
                        self.queue.commit_add(QueuedInput {
                            id: item_id,
                            text,
                            skill: None,
                        });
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
                let result = self.require_space(1).map(|()| {
                    self.enqueue_warning(
                        "finish the current turn before switching sessions".to_owned(),
                    );
                });
                reply(response, result);
            }
            ActorCommand::SetMode {
                mode,
                reply: response,
            } => {
                let result = self.require_space(1).map(|()| {
                    self.boundary.mode = Some(mode);
                    self.session.agent.request_mode(mode);
                });
                reply(response, result);
            }
            ActorCommand::SetModel {
                pin,
                reply: response,
            } => {
                let result = self.require_space(2).map(|()| {
                    self.limits
                        .invalidate(MODEL_CHANGED_REASON, self.session.selected_route());
                    let label = format!("{}:{}", pin.route.id(), pin.model);
                    self.enqueue_warning(format!(
                        "model `{label}` will be applied at the next turn boundary"
                    ));
                    self.boundary.model = Some(pin);

                    false
                });
                reply(response, result);
            }
            ActorCommand::Dequeue { reply: response } => {
                if let Err(error) = self.require_space(2) {
                    reply(response, Err(error));
                    return;
                }
                if let Some(journal) = &self.session.journal
                    && let Err(error) = journal.queue_retract().await
                {
                    reply(
                        response,
                        Err(map_session_error(
                            "could not retract pending input".into(),
                            error,
                        )),
                    );
                    return;
                }
                let steering = self
                    .session
                    .agent
                    .take_pending_steering_entries()
                    .into_iter()
                    .filter(|entry| !entry.text.trim().is_empty())
                    .map(|entry| entry.skill.map(|skill| skill.label()).unwrap_or(entry.text))
                    .collect();
                fail_pending_queued(self.pending_queued, || {
                    dx_core::AgentError::Cancelled.into()
                });
                let follow_ups = self.queue.drain_texts();
                self.enqueue_queue_update();
                self.enqueue_transition(SessionTransition::PendingInputRetracted {
                    steering,
                    follow_ups,
                });
                self.shutdown.rearm();
                reply(response, Ok(()));
            }
            ActorCommand::Fork { reply: response } => {
                let result = self.require_space(1).map(|()| {
                    self.enqueue_warning("finish the current turn before forking".to_owned());
                });
                reply(response, result);
            }
            ActorCommand::Compact {
                focus,
                reply: response,
            } => {
                if let Err(message) = dx_core::compaction::validate_focus(
                    &focus,
                    self.session.agent.config().model.context_limit.unwrap_or(0),
                ) {
                    reply(response, Err(SessionError::InvalidInput(message)));
                } else if self.pending_compaction.is_some() {
                    reply(
                        response,
                        Err(SessionError::Busy("a compaction is already pending".into())),
                    );
                } else {
                    // Use the same root-turn cancellation as an explicit Cancel.
                    let cancel = self.shutdown.begin_compaction_after_cancel();
                    let hold = self.session.agent.compaction_status().hold();
                    let wake_hold = self
                        .session
                        .agents
                        .as_ref()
                        .map(|agents| agents.registry.hold_wakes());
                    *self.pending_compaction = Some(PendingCompaction {
                        focus,
                        reply: response,
                        hold,
                        wake_hold,
                        cancel,
                    });
                }
            }
            ActorCommand::CompactMember {
                focus,
                agent,
                reply: response,
            } => {
                start_member_compaction(focus, self.session, self.completion_tx, agent, response);
            }
            ActorCommand::CancelMemberCompaction {
                agent,
                reply: response,
            } => {
                reply(response, cancel_member_compaction(self.session, &agent));
            }
            ActorCommand::MemberCompactionFinished => {
                Box::pin(self.flush_compaction_deferred()).await;
            }
            ActorCommand::Handoff { reply: response } => {
                let result = self.require_space(1).map(|()| {
                    self.enqueue_warning("finish the current turn before handing off".to_owned());
                });
                reply(response, result);
            }
            ActorCommand::Rewind {
                reply: response, ..
            } => {
                let result = self.require_space(1).map(|()| {
                    self.enqueue_warning("finish the current turn before rewinding".to_owned());
                });
                reply(response, result);
            }
            ActorCommand::NewSession {
                mode,
                seed,
                reply: response,
                idle_only,
            } => {
                if idle_only {
                    reply(
                        response,
                        Err(SessionError::Busy(
                            "wait for the current turn to finish before resetting".into(),
                        )),
                    );
                    return;
                }
                let result = self.require_space(2).map(|()| {
                    self.boundary.new_session = Some((mode, seed));
                    self.enqueue_warning("the new session starts at the turn boundary".to_owned());
                });
                reply(response, result);
            }
            ActorCommand::RemoveAttachment {
                id,
                reply: response,
            } => {
                let result = async {
                    let Ok(images) = self.attachments.select(std::slice::from_ref(&id)) else {
                        return Ok(());
                    };
                    let Some(_image) = images.into_iter().next() else {
                        return Ok(());
                    };
                    self.require_space(2)?;
                    if let Some(journal) = &self.session.journal
                        && let Err(error) = journal.record_attachment_removed(id.clone()).await
                    {
                        return Err(map_session_error(
                            "could not record the image removal".into(),
                            error,
                        ));
                    }
                    if self.attachments.remove_pending(&id) {
                        self.enqueue_transition(SessionTransition::AttachmentRemoved { path: id });
                    }
                    Ok(())
                }
                .await;
                reply(response, result);
            }
            ActorCommand::ActivateSkill {
                epoch,
                agent,
                invocation,
                delivery,
                reply: response,
            } => {
                self.start_skill_activation(epoch, agent, invocation, delivery, response);
            }
            ActorCommand::LoadSkill {
                reply: response, ..
            } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before loading a skill".to_owned(),
                    )),
                );
            }
            ActorCommand::SkillPrepared { completion } => {
                self.handle_skill_prepared(*completion).await;
            }
            ActorCommand::QueuedSkillValidated {
                item_id,
                epoch,
                result,
            } => {
                if self.pending_queued_skill_validation.as_deref() == Some(item_id.as_str()) {
                    *self.pending_queued_skill_validation = None;
                }
                if epoch == self.publisher.epoch() {
                    match result {
                        Ok(()) => *self.validated_queued_skill = Some(item_id),
                        Err(message) => self.pause_for_queued_skill(message).await,
                    }
                }
            }
            ActorCommand::SkillCatalogReady { completion } => {
                complete_skill_catalog(self.session, self.publisher, *completion);
            }
            ActorCommand::MemberHistoryReady { completion } => {
                complete_member_history(
                    self.session,
                    self.publisher,
                    self.pending_publications,
                    *completion,
                );
            }
            ActorCommand::SetReasoningEffort {
                effort,
                reply: response,
            } => {
                let result = if let Err(error) = self.require_space(1) {
                    Err(error)
                } else {
                    match commit_reasoning_effort(self.session, effort).await {
                        Ok(()) => {
                            self.enqueue_transition(SessionTransition::ReasoningEffortChanged {
                                effort,
                            });
                            publish_watches(
                                self.session,
                                self.queue,
                                self.watches,
                                self.publisher.epoch(),
                                self.session_id,
                            );
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                };
                reply(response, result);
            }
            ActorCommand::StopProcess {
                id,
                reply: response,
            } => {
                let result = stop_managed_process(
                    self.session,
                    self.progress_control,
                    self.pending_publications,
                    self.publisher,
                    &id,
                )
                .await;

                reply(response, result);
            }
            ActorCommand::Attach {
                epoch,
                input,
                reply: response,
            } => {
                let result = async {
                    self.require_space(1)?;
                    let image = persist_attachment(
                        self.session,
                        self.paths,
                        self.attachments,
                        self.publisher,
                        epoch,
                        input,
                    )
                    .await?;
                    let id = image.path.display().to_string();
                    self.enqueue_attachment(&image);
                    self.attachments.push_pending(image);
                    Ok(id)
                }
                .await;
                reply(response, result);
            }
            ActorCommand::InspectProcess {
                id,
                reply: response,
            } => {
                let text = match self.session.processes.output(&id) {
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
                reply(
                    response,
                    Ok(ProcessDetail {
                        epoch: self.publisher.epoch(),
                        id,
                        text,
                    }),
                );
            }
            ActorCommand::ProcessOutput {
                id,
                reply: response,
            } => {
                let result = self
                    .session
                    .processes
                    .output(&id)
                    .map(|(chunk, truncated, _)| ProcessOutput {
                        process_id: id,
                        chunk,
                        truncated,
                    })
                    .map_err(|error| SessionError::InvalidInput(error.to_string()));
                reply(response, result);
            }
            ActorCommand::SwarmView { reply: response } => {
                reply(response, Ok(swarm_view(self.session)));
            }
            ActorCommand::ProcessesSnapshot { reply: response } => {
                reply(
                    response,
                    Ok(ProcessesSnapshot {
                        processes: self.session.processes.list_current(),
                    }),
                );
            }
            ActorCommand::MemberHistory {
                agent,
                epoch: requested_epoch,
                open_generation,
                reply: response,
            } => {
                if requested_epoch != self.publisher.epoch() {
                    reply(
                        response,
                        Err(SessionError::Locked(
                            "the session changed before this member history request".into(),
                        )),
                    );
                    return;
                }
                spawn_member_history_read(
                    self.session,
                    self.paths,
                    self.completion_tx,
                    agent,
                    requested_epoch,
                    open_generation,
                    response,
                );
            }
            ActorCommand::UsageSnapshot {
                scope,
                reply: response,
            } => {
                let scope = match scope {
                    UsageScope::AllTime => UsageScope::AllTime,
                    UsageScope::Session { .. } => {
                        let current = self
                            .session
                            .current_session
                            .lock()
                            .map(|id| id.clone())
                            .unwrap_or_else(|poison| poison.into_inner().clone())
                            .or_else(|| {
                                self.session
                                    .journal
                                    .as_ref()
                                    .map(|journal| journal.id().to_string())
                            });
                        match current {
                            Some(session_id) => UsageScope::Session { session_id },
                            None => {
                                let _ =
                                    response.send(Ok(UsageSnapshotReply {
                                        scope,
                                        result: Err(
                                            "this session has not been recorded yet".to_owned()
                                        ),
                                    }));
                                return;
                            }
                        }
                    }
                };
                let paths = self.paths.clone();
                let reply_scope = scope.clone();
                tokio::spawn(async move {
                    let loaded = tokio::task::spawn_blocking(move || {
                        crate::metrics::load_snapshot(&paths, scope)
                    });
                    let result = match loaded.await {
                        Ok(result) => result.map(Box::new),
                        Err(error) => Err(format!("usage snapshot task failed: {error}")),
                    };
                    let _ = response.send(Ok(UsageSnapshotReply {
                        scope: reply_scope,
                        result,
                    }));
                });
            }
            ActorCommand::OpenUsageLimits {
                request_id,
                reply: response,
            } => {
                self.limits.open(
                    LimitsToken {
                        epoch: self.publisher.epoch(),
                        request_id,
                        route: self.session.selected_route(),
                        auth_generation: self.auth_generation,
                    },
                    self.session.routing.clone(),
                );
                reply(response, Ok(()));
            }
            ActorCommand::CloseUsageLimits {
                request_id,
                reply: response,
            } => {
                self.limits.close(request_id);
                reply(response, Ok(()));
            }
            ActorCommand::SaveApiKey {
                reply: response, ..
            }
            | ActorCommand::SaveLitellm {
                reply: response, ..
            } => reply(
                response,
                Err(SessionError::Busy(
                    "finish the current turn before logging in/out".to_owned(),
                )),
            ),
            ActorCommand::ChatGptLogin {
                reply: response, ..
            }
            | ActorCommand::Logout {
                reply: response, ..
            } => {
                let result = self.require_space(1).map(|()| {
                    self.enqueue_warning(
                        "finish the current turn before logging in/out".to_owned(),
                    );
                });
                reply(response, result);
            }
            ActorCommand::RetryCatalog { reply: response } => {
                reply(response, Err(SessionError::Busy("active turn".into())))
            }
            ActorCommand::RecordOnboarding {
                status,
                reply: response,
            } => {
                let result = crate::onboarding::record_async((*self.paths).clone(), status)
                    .await
                    .map_err(SessionError::Storage);
                reply(response, result);
            }
            ActorCommand::ChatGptPaste {
                reply: response, ..
            }
            | ActorCommand::ChatGptCancel {
                reply: response, ..
            } => {
                reply(response, Ok(()));
            }
            ActorCommand::DeleteSession {
                id,
                reply: response,
            } => {
                start_delete_session_reply(
                    self.paths.clone(),
                    self.session_id.to_owned(),
                    id,
                    response,
                );
            }
            ActorCommand::ListSessions { reply: response } => {
                let paths = self.paths.clone();
                let root = self.project_root.clone();
                tokio::spawn(async move {
                    let listed = tokio::task::spawn_blocking(move || {
                        let canonical_root = std::fs::canonicalize(&root).unwrap_or(root);
                        crate::session::summaries(&paths)
                            .into_iter()
                            .map(|listing| SessionSummary {
                                id: listing.id.to_string(),
                                title: listing.title,
                                last_message_at: listing.last_message_at,
                                project: listing
                                    .project_root
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| listing.project_root.display().to_string()),
                                resumable: listing.project_root == canonical_root,
                            })
                            .collect::<Vec<_>>()
                    })
                    .await;
                    let result = listed.map_err(|error| {
                        SessionError::Storage(format!("cannot list sessions: {error}"))
                    });
                    let _ = response.send(result);
                });
            }
            ActorCommand::Skills {
                target,
                generation,
                reply: response,
            } => {
                let epoch = self.publisher.epoch();
                start_skill_catalog_reply(
                    self.session,
                    self.completion_tx,
                    epoch,
                    target,
                    generation,
                    response,
                );
            }
            ActorCommand::PromptHistory { reply: response } => {
                let paths = self.paths.clone();
                let project_root = self.project_root.clone();
                let current = self
                    .session
                    .current_session
                    .lock()
                    .map(|id| id.clone())
                    .unwrap_or_else(|poison| poison.into_inner().clone())
                    .or_else(|| {
                        self.session
                            .journal
                            .as_ref()
                            .map(|journal| journal.id().to_string())
                    });
                tokio::spawn(async move {
                    let scanned = tokio::task::spawn_blocking(move || {
                        crate::history::prompt_history(&paths, &project_root, current.as_deref())
                    })
                    .await;
                    let result = scanned.map_err(|error| {
                        SessionError::Storage(format!("prompt history task failed: {error}"))
                    });
                    let _ = response.send(result);
                });
            }
            ActorCommand::Btw {
                id,
                question,
                reply: response,
            } => {
                super::side::ask_during_turn(self.btw, self.session, id, question).await;
                reply(response, Ok(()));
            }
            ActorCommand::BtwCancel {
                id,
                reply: response,
            } => {
                self.btw.cancel(id).await;
                reply(response, Ok(()));
            }
            ActorCommand::Swarm {
                command,
                reply: response,
            } => {
                use crate::swarm::SwarmCommand;
                let result = match command {
                    SwarmCommand::Finish => match self.session.agents.clone() {
                        Some(agents) => {
                            if self.require_space(1).is_err() {
                                Err(publication_busy())
                            } else if agents.finish_swarm().await.is_none() {
                                Err(SessionError::InvalidInput(
                                    "no active swarm to finish".into(),
                                ))
                            } else {
                                Ok(())
                            }
                        }
                        None => Err(SessionError::InvalidInput(
                            "this session cannot run a swarm".into(),
                        )),
                    },
                    SwarmCommand::Start { .. }
                    | SwarmCommand::Budget { .. }
                    | SwarmCommand::Board
                    | SwarmCommand::Status => self.require_space(1).map(|()| {
                        self.enqueue_warning(
                            "finish the current turn before changing the swarm".to_owned(),
                        );
                    }),
                };
                reply(response, result);
            }
            ActorCommand::MessageMember {
                target,
                text,
                reply: response,
            } => {
                let result = async {
                    let Some(agents) = self.session.agents.clone() else {
                        return Err(SessionError::InvalidInput(format!(
                            "no agent named @{target}: this session has no child agents"
                        )));
                    };
                    if text.trim().is_empty() {
                        return Err(SessionError::InvalidInput(format!(
                            "nothing to send to @{target}"
                        )));
                    }
                    self.require_space(4)?;
                    let mut warnings = Vec::new();
                    let mut delivered = false;
                    match agents.swarm.active_name() {
                        Some(_) if agents.swarm.addresses(&target) => {
                            let post = format!("@{target} {text}");
                            match agents.swarm.post(dx_core::board::USER, post, false).await {
                                Ok(posted) => {
                                    delivered = true;
                                    warnings.extend(posted.errors);
                                }
                                Err(error) => warnings.push(error),
                            }
                        }
                        Some(_) => {
                            warnings.push(format!(
                                "@{target} is not a member of the active swarm; the message was \
                                 delivered to the child directly"
                            ));
                            match wake_members(&agents.registry, &target, &text) {
                                Ok((woken, reports)) => {
                                    delivered = woken > 0;
                                    warnings.extend(reports);
                                }
                                Err(error) => warnings.push(error),
                            }
                        }
                        None => match wake_members(&agents.registry, &target, &text) {
                            Ok((woken, reports)) => {
                                delivered = woken > 0;
                                warnings.extend(reports);
                            }
                            Err(error) => warnings.push(error),
                        },
                    }
                    for warning in warnings {
                        self.enqueue_warning(warning);
                    }
                    if delivered {
                        self.enqueue_transition(SessionTransition::MemberMessage { target, text });
                    }
                    Ok(())
                }
                .await;
                reply(response, result);
            }
            ActorCommand::CatalogSnapshot { reply: response } => {
                reply(response, Ok(self.discovery.catalog_snapshot()));
            }
            ActorCommand::McpSnapshot { reply: response } => {
                reply(response, Ok(self.discovery.mcp_snapshot()));
            }
            ActorCommand::McpAction {
                epoch,
                server,
                generation,
                action,
                reply: response,
            } => {
                let result = self.mcp_action(epoch, server, generation, action);
                reply(response, result);
            }
            #[cfg(any(test, feature = "test-support"))]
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
            ActorCommand::ArmProgressExitPark {
                reply: response, ..
            } => {
                reply(
                    response,
                    Err(SessionError::Busy(
                        "finish the current turn before arming process progress".into(),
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
            ActorCommand::HoldJournalSyncForTest { reply: response } => {
                if let Some(journal) = &self.session.journal {
                    reply(response, Ok(journal.hold_next_sync_for_test()));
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
            ActorCommand::PressureProcessStop { reply: response } => {
                *self.progress_control.stop_cleanup_error.lock().unwrap() =
                    Some("injected process cleanup failure".into());
                while self.pending_publications.available() > 1 {
                    self.enqueue_warning("pressure".to_owned());
                }
                assert_eq!(self.pending_publications.available(), 1);
                reply(response, Ok(()));
            }
            #[cfg(test)]
            ActorCommand::SeedSteering { reply: response }
            | ActorCommand::UseLoopbackGo {
                reply: response, ..
            } => reply(response, Err(SessionError::Busy("active turn".into()))),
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

fn start_delete_session_reply(
    paths: StatePaths,
    current: String,
    id: SessionId,
    reply: oneshot::Sender<Result<(), SessionError>>,
) {
    tokio::spawn(async move {
        let result = if id.as_str() == current {
            Err(SessionError::Active(id.to_string()))
        } else {
            tokio::task::spawn_blocking(move || crate::manage::delete_session(&paths, &id))
                .await
                .unwrap_or_else(|error| {
                    Err(SessionError::Storage(format!(
                        "delete session task failed: {error}"
                    )))
                })
        };
        let _ = reply.send(result);
    });
}

fn current_recorded_session(session: &Session) -> Option<String> {
    session
        .current_session
        .lock()
        .map(|id| id.clone())
        .unwrap_or_else(|poison| poison.into_inner().clone())
        .or_else(|| {
            session
                .journal
                .as_ref()
                .map(|journal| journal.id().to_string())
        })
}

/// Whether the session knows `agent`, and whether it is inside a turn.
fn member_state(session: &Session, agent: &str) -> (bool, bool) {
    let Some(member) = session.agents.as_ref().and_then(|state| {
        state
            .registry
            .snapshots_of(&[])
            .into_iter()
            .find(|snapshot| snapshot.id.to_string() == agent)
    }) else {
        return (false, false);
    };

    (
        true,
        member.status == dx_core::subagent::ChildStatus::Working,
    )
}

#[cfg(test)]
type MemberViewCapture = (Vec<HistoryEntry>, Vec<UsageRecord>);
type MemberViewParts = (
    Vec<HistoryEntry>,
    Vec<UsageRecord>,
    dx_core::event::SnapshotBoundary,
);

#[cfg(test)]
fn member_transcript(
    paths: &StatePaths,
    session_id: Option<&str>,
    known: bool,
    agent: &str,
    working: bool,
) -> Result<MemberViewCapture, String> {
    member_transcript_with_failure(paths, session_id, known, agent, working, None)
}

#[cfg(test)]
fn member_transcript_with_failure(
    paths: &StatePaths,
    session_id: Option<&str>,
    known: bool,
    agent: &str,
    working: bool,
    fallback: Option<MemberFailureRecord>,
) -> Result<MemberViewCapture, String> {
    let (entries, usage, _boundary) =
        member_transcript_parts_with_failure(paths, session_id, known, agent, working, fallback)?;

    Ok((entries, usage))
}

#[cfg(test)]
pub(crate) mod skill_prep_gate {
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    struct Gate {
        name: String,
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    static GATES: OnceLock<Mutex<Vec<Arc<Gate>>>> = OnceLock::new();

    /// Park the next skill preparation whose skill has this name. Names in
    /// tests are unique per case so parallel tests cannot hold each other.
    pub(crate) fn arm(name: &str) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let gate = Arc::new(Gate {
            name: name.to_owned(),
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(release_rx),
        });
        GATES
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(gate);

        (entered_rx, release_tx)
    }

    pub(super) fn wait(name: &str) {
        let gate = {
            let mut guard = GATES
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let position = guard.iter().position(|gate| gate.name == name);
            position.map(|position| guard.remove(position))
        };
        let Some(gate) = gate else {
            return;
        };
        if let Some(entered) = gate
            .entered
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
        {
            let _ = entered.send(());
        }
        let _ = gate
            .release
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .recv_timeout(Duration::from_secs(30));
    }
}

#[cfg(test)]
pub(crate) mod queued_skill_validation_gate {
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    struct Gate {
        name: String,
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    static GATES: OnceLock<Mutex<Vec<Arc<Gate>>>> = OnceLock::new();

    /// Park the next queued-skill validation whose skill has this name. Names
    /// in tests are unique per case so parallel tests cannot hold each other.
    pub(crate) fn arm(name: &str) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let gate = Arc::new(Gate {
            name: name.to_owned(),
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(release_rx),
        });
        GATES
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(gate);

        (entered_rx, release_tx)
    }

    pub(super) fn wait(name: &str) {
        let gate = {
            let mut guard = GATES
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let position = guard.iter().position(|gate| gate.name == name);
            position.map(|position| guard.remove(position))
        };
        let Some(gate) = gate else {
            return;
        };
        if let Some(entered) = gate
            .entered
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
        {
            let _ = entered.send(());
        }
        let _ = gate
            .release
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .recv_timeout(Duration::from_secs(30));
    }
}

#[cfg(test)]
pub(crate) mod member_history_gate {
    use std::sync::{Arc, Mutex, OnceLock};

    struct Gate {
        session: Option<String>,
        agent: String,
        generation: u64,
        entered: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    static GATES: OnceLock<Mutex<Vec<Arc<Gate>>>> = OnceLock::new();

    pub(crate) fn arm(
        session: Option<String>,
        agent: &str,
        generation: u64,
    ) -> (std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>) {
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let gate = Arc::new(Gate {
            session,
            agent: agent.to_owned(),
            generation,
            entered: Mutex::new(Some(entered_tx)),
            release: Mutex::new(release_rx),
        });
        GATES
            .get_or_init(|| Mutex::new(Vec::new()))
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push(gate);

        (entered_rx, release_tx)
    }

    pub(super) fn wait(session: Option<&str>, agent: &str, generation: u64) {
        let gate = {
            let mut guard = GATES
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let position = guard.iter().position(|gate| {
                gate.session.as_deref() == session
                    && gate.agent == agent
                    && gate.generation == generation
            });
            position.map(|position| guard.remove(position))
        };
        let Some(gate) = gate else {
            return;
        };
        if let Some(entered) = gate
            .entered
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
        {
            let _ = entered.send(());
        }
        let _ = gate
            .release
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .recv();
    }
}

#[cfg(test)]
fn member_history_read_gate(session: Option<&str>, agent: &str, generation: u64) {
    member_history_gate::wait(session, agent, generation);
}

#[cfg(not(test))]
fn member_history_read_gate(_session: Option<&str>, _agent: &str, _generation: u64) {}

fn member_transcript_parts_with_failure(
    paths: &StatePaths,
    session_id: Option<&str>,
    known: bool,
    agent: &str,
    working: bool,
    fallback: Option<MemberFailureRecord>,
) -> Result<MemberViewParts, String> {
    if !known {
        return Err(format!("@{agent} is not a member of this session"));
    }

    let Some(session_id) = session_id else {
        return match fallback {
            Some(failure) => {
                let entries = vec![HistoryEntry::member_failure(
                    crate::children::bounded_failure_diagnostic(&failure.message),
                )];
                let boundary = dx_core::event::SnapshotBoundary::from_entries(0, &entries);

                Ok((entries, Vec::new(), boundary))
            }
            None => Err(format!(
                "@{agent} has no journal: this session was never recorded"
            )),
        };
    };

    let view = match crate::child_journal::ChildJournal::load_view(
        &paths.session_dir(session_id),
        agent,
        working,
    ) {
        Ok(view) => view,
        Err(error) => {
            if let Some(failure) = fallback {
                let entries = vec![HistoryEntry::member_failure(
                    crate::children::bounded_failure_diagnostic(&failure.message),
                )];
                let boundary = dx_core::event::SnapshotBoundary::from_entries(0, &entries);

                return Ok((entries, Vec::new(), boundary));
            }

            return Err(format!("cannot show @{agent}: {error}"));
        }
    };
    let records = view.records;
    let failure = view.failure.or(fallback);
    let failure_message =
        failure.map(|failure| crate::children::bounded_failure_diagnostic(&failure.message));
    let mut entries = super::requests::member_history_entries(
        &view.conversation,
        view.nested_audit,
        &view.reasoning_history,
        failure_message.as_deref(),
    );
    if let Some(projection) = view.projection {
        entries.insert(
            entries.len() - usize::from(failure_message.is_some()),
            dx_core::event::HistoryEntry::checkpoint(projection),
        );
    }
    let boundary = dx_core::event::SnapshotBoundary::from_entries(records, &entries);

    Ok((entries, view.usage, boundary))
}

/// The child runtime that owns a session's member fallback records.
fn session_member_runtime(session: &Session) -> Option<&crate::children::ChildRuntime> {
    session.agents.as_ref().map(|agents| &agents.runtime)
}

/// The session-scoped fallback failure for one member, when no child journal
/// carries a durable failure record.
fn member_failure_fallback(
    runtime: Option<&crate::children::ChildRuntime>,
    session_id: Option<&str>,
    agent: &str,
) -> Option<MemberFailureRecord> {
    runtime?.member_failure(session_id.unwrap_or(""), agent)
}

/// Turn a member-journal read error into the safe terminal failure carried to
/// both the member view and the root, reusing an existing fallback when present.
///
/// Returns the record and whether this call created it. A fallback already
/// stored beside a successful journal write keeps the original detail and
/// prevents a second root failure line when that journal later becomes
/// unreadable.
fn member_read_failure_record(
    runtime: Option<&crate::children::ChildRuntime>,
    session_id: Option<&str>,
    agent: &str,
    existing: Option<MemberFailureRecord>,
) -> (MemberFailureRecord, bool) {
    if let Some(record) = existing {
        return (record, false);
    }

    let record = MemberFailureRecord {
        agent: agent.to_owned(),
        turn: 0,
        message: crate::children::bounded_failure_diagnostic(&format!(
            "cannot show @{agent}: the member journal could not be read"
        )),
        position: 0,
        launch: false,
    };

    if let Some(runtime) = runtime {
        let session = session_id.unwrap_or("");
        // Atomic check-and-store: a concurrent real member failure stored
        // while the history read was failing wins over the generic read error
        // without being overwritten or producing a duplicate root reason.
        if runtime.store_member_failure_if_absent(session, record.clone()) {
            return (record, true);
        }

        return match runtime.member_failure(session, agent) {
            Some(real) => (real, false),
            // The entry was pruned by another session between the failed
            // insert and this read; never publish a duplicate root failure.
            None => (record, false),
        };
    }

    (record, true)
}

fn wake_members(
    registry: &dx_core::subagent::AgentRegistry,
    target: &str,
    text: &str,
) -> Result<(usize, Vec<String>), String> {
    let ids = match registry.resolve(target) {
        Ok(ids) if !ids.is_empty() => ids,
        Ok(_) => return Err(format!("no agent named @{target}")),
        Err(error) => return Err(error),
    };
    let mut failures = Vec::new();
    let mut reports = Vec::new();
    let mut woken = 0;

    for id in &ids {
        match registry.wake(id, text.to_owned()) {
            Ok(outcome) => {
                woken += 1;
                reports.push(wake_report(registry, id, outcome));
            }
            Err(error) => failures.push(error),
        }
    }

    if woken == 0 && !failures.is_empty() {
        return Err(failures.join("; "));
    }
    reports.extend(failures);

    Ok((woken, reports))
}

fn wake_report(
    registry: &dx_core::subagent::AgentRegistry,
    id: &dx_core::subagent::AgentId,
    outcome: dx_core::subagent::WakeOutcome,
) -> String {
    let label = registry
        .snapshots_of(std::slice::from_ref(id))
        .first()
        .and_then(|snapshot| snapshot.name.clone())
        .unwrap_or_else(|| id.to_string());

    match outcome {
        dx_core::subagent::WakeOutcome::Started => {
            format!("@{label} is working on your message")
        }
        dx_core::subagent::WakeOutcome::Queued => {
            format!("@{label} is queued; it starts when a slot frees")
        }
        dx_core::subagent::WakeOutcome::Steered => format!(
            "@{label} is working; your message reaches it at its next step, or as its next \
             turn's input if this one is finishing"
        ),
        dx_core::subagent::WakeOutcome::Buffered => {
            format!("@{label} is working; your message becomes its next turn's input")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ActiveEvent, ActorCommand, PUBLICATION_CAPACITY, PendingPublication, Publications,
        select_active_step,
    };

    #[test]
    fn login_error_warning_suppresses_only_typed_cancellation() {
        use crate::chatgpt_auth::Error;

        assert_eq!(super::login_error_warning(&Error::Cancelled), None);
        for error in [
            Error::Denied,
            Error::Deadline,
            Error::Reconnect,
            Error::Identity,
            Error::Terminal,
            Error::Service("offline".to_owned()),
        ] {
            assert!(
                super::login_error_warning(&error).is_some(),
                "a real sign-in failure was suppressed: {error}"
            );
        }
    }
    use dx_core::AgentJournal;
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

    struct RecordingMembers {
        turns: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl dx_core::subagent::MemberLauncher for RecordingMembers {
        fn launch(
            &self,
            request: dx_core::subagent::SpawnRequest,
            mut handle: dx_core::subagent::MemberHandle,
        ) {
            let turns = std::sync::Arc::clone(&self.turns);

            tokio::spawn(async move {
                while let Some(command) = handle.commands.recv().await {
                    let dx_core::subagent::MemberCommand::Turn { input, .. } = command else {
                        continue;
                    };

                    turns
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .push(format!("{}: {input}", request.id));
                }
            });
        }
    }

    fn spawn_request(id: &str, name: Option<&str>) -> dx_core::subagent::SpawnRequest {
        dx_core::subagent::SpawnRequest {
            id: dx_core::subagent::AgentId::new(id),
            name: name.map(str::to_owned),
            group: None,
            swarm: None,
            brief: None,
            role: "general".to_owned(),
            prompt: "work".to_owned(),
            system_prompt: None,
            isolation: dx_core::subagent::Isolation::Shared,
            tools: None,
            profile: dx_core::subagent::ChildProfile {
                route: None,
                model: "vendor/model".to_owned(),
                context_limit: 8_192,
                max_output_tokens: Some(1_024),
                supports_images: None,
                supports_reasoning: None,
                supports_parallel_tool_calls: None,
                reasoning_effort: dx_core::provider::ReasoningEffort::Default,
                reasoning_profile: dx_core::provider::ReasoningProfile::unknown(),
            },
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            worktree: None,
        }
    }

    fn agent_report(id: &str) -> dx_core::subagent::AgentReport {
        dx_core::subagent::AgentReport {
            agent: dx_core::subagent::AgentId::new(id),
            role: "general".to_owned(),
            status: ChildStatus::Sleeping,
            summary: "done".to_owned(),
            steps: 1,
            usage: dx_core::usage::Usage::default(),
            worktree: None,
            elapsed_ms: 1,
        }
    }

    #[tokio::test]
    async fn a_message_without_a_swarm_wakes_the_member_it_names() {
        let registry = dx_core::subagent::AgentRegistry::new(Default::default());
        let turns = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        registry.set_launcher(std::sync::Arc::new(RecordingMembers {
            turns: std::sync::Arc::clone(&turns),
        }));
        registry
            .register(spawn_request("a1", Some("parser")))
            .expect("a member");
        registry.end_turn(agent_report("a1"), &dx_core::subagent::AgentId::root());

        let (woken, reports) =
            super::wake_members(&registry, "parser", "check the loader").expect("wake accepted");

        assert_eq!(woken, 1);
        assert!(
            reports
                .iter()
                .any(|message| message.contains("@parser is working on your message")),
            "{reports:?}"
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let woken = turns
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .contains(&"a1: check the loader".to_owned());

                if woken {
                    return;
                }

                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the member was woken with the message");
    }

    #[tokio::test]
    async fn an_unknown_address_wakes_nobody_and_draws_no_card() {
        let registry = dx_core::subagent::AgentRegistry::new(Default::default());
        let turns = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        registry.set_launcher(std::sync::Arc::new(RecordingMembers {
            turns: std::sync::Arc::clone(&turns),
        }));
        registry
            .register(spawn_request("a1", Some("parser")))
            .expect("a member");

        let error = super::wake_members(&registry, "nobody", "look here")
            .expect_err("unknown address is refused");

        assert!(
            turns
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .is_empty(),
            "nobody was woken"
        );
        assert!(error.contains("no agent named `nobody`"), "{error}");
    }

    #[tokio::test]
    async fn a_partial_wake_reports_the_failed_member_and_delivers_the_rest() {
        let registry = dx_core::subagent::AgentRegistry::new(Default::default());
        let turns = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        registry.set_launcher(std::sync::Arc::new(RecordingMembers {
            turns: std::sync::Arc::clone(&turns),
        }));

        for (id, name) in [("a1", "parser"), ("a2", "verifier")] {
            let mut member = spawn_request(id, Some(name));

            member.group = Some("crew".to_owned());
            registry.register(member).expect("a member");
            registry.end_turn(agent_report(id), &dx_core::subagent::AgentId::root());
        }

        let mut failed = agent_report("a1");

        failed.status = ChildStatus::Failed;
        registry.end_turn(failed, &dx_core::subagent::AgentId::root());

        let (woken, reports) =
            super::wake_members(&registry, "crew", "status").expect("partial wake accepted");

        assert_eq!(woken, 1);
        assert!(
            reports
                .iter()
                .any(|message| message.contains("failed; it cannot be woken")),
            "the failed member was not reported: {reports:?}"
        );
        assert!(
            reports
                .iter()
                .any(|message| message.contains("@verifier is working on your message")),
            "the successful recipient was not reported: {reports:?}"
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let delivered = turns
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .iter()
                    .any(|turn| turn == "a2: status");

                if delivered {
                    return;
                }

                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the live member took the message");
    }

    fn member_view_paths(temp: &tempfile::TempDir) -> crate::state::StatePaths {
        crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        }
    }

    #[tokio::test]
    async fn a_member_view_rebuilds_the_conversation_the_member_journaled() {
        let temp = tempfile::tempdir().unwrap();
        let paths = member_view_paths(&temp);
        let dir = paths.session_dir("session-1");
        std::fs::create_dir_all(&dir).unwrap();
        let journal = crate::child_journal::ChildJournal::new(&dir, "session-1", "a2", None);

        journal
            .record_message(&dx_core::message::Message::user_text("check the parser"))
            .await
            .unwrap();
        journal
            .record_message(&dx_core::message::Message::new(
                dx_core::Role::Assistant,
                vec![dx_core::Content::text("the parser is clean")],
            ))
            .await
            .unwrap();
        journal
            .record_message(&dx_core::message::Message::delivered_user_text(
                "also check the lexer",
            ))
            .await
            .unwrap();
        journal
            .record_usage(&dx_core::journal::UsageRecord {
                request_id: "member-1".to_owned(),
                model: "test/model".to_owned(),
                agent: "a2".to_owned(),
                kind: "turn".to_owned(),
                usage: dx_core::usage::Usage {
                    input_tokens: Some(120),
                    output_tokens: Some(8),
                    cost_usd: Some("0.20".to_owned()),
                    ..dx_core::usage::Usage::default()
                },
            })
            .await
            .unwrap();

        let (entries, usage) =
            super::member_transcript(&paths, Some("session-1"), true, "a2", false).unwrap();

        let texts: Vec<_> = entries.iter().map(|entry| entry.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "check the parser",
                "the parser is clean",
                "also check the lexer"
            ],
            "{entries:?}"
        );
        assert_eq!(
            entries[2].role,
            dx_core::event::HistoryRole::Message,
            "a delivered message was rebuilt as input the member typed: {entries:?}"
        );
        assert_eq!(usage.len(), 1, "{usage:?}");
        assert_eq!(usage[0].request_id, "member-1");
        assert_eq!(usage[0].usage.cost_usd.as_deref(), Some("0.20"));

        let (entries, usage) =
            super::member_transcript(&paths, Some("session-1"), true, "a9", false).unwrap();

        assert!(entries.is_empty());
        assert!(usage.is_empty());
    }

    #[tokio::test]
    async fn a_member_view_rebuilds_every_reasoning_block_from_its_journal() {
        let temp = tempfile::tempdir().unwrap();
        let paths = member_view_paths(&temp);
        let dir = paths.session_dir("session-1");
        std::fs::create_dir_all(&dir).unwrap();
        let journal = crate::child_journal::ChildJournal::new(&dir, "session-1", "a2", None);

        journal
            .record_message(&dx_core::message::Message::user_text("check the parser"))
            .await
            .unwrap();
        journal
            .record_reasoning(&dx_core::ReasoningRecord {
                text: "first thought".to_owned(),
                block: 0,
            })
            .await
            .unwrap();
        journal
            .record_message(&dx_core::message::Message::assistant(vec![
                dx_core::Content::text("first answer"),
            ]))
            .await
            .unwrap();
        journal
            .record_reasoning(&dx_core::ReasoningRecord {
                text: "second thought".to_owned(),
                block: 0,
            })
            .await
            .unwrap();
        journal
            .record_message(&dx_core::message::Message::assistant(vec![
                dx_core::Content::text("second answer"),
            ]))
            .await
            .unwrap();

        let (entries, _usage) =
            super::member_transcript(&paths, Some("session-1"), true, "a2", false).unwrap();
        let rows: Vec<_> = entries
            .iter()
            .map(|entry| (entry.role, entry.text.as_str()))
            .collect();

        assert_eq!(
            rows,
            vec![
                (dx_core::event::HistoryRole::User, "check the parser"),
                (dx_core::event::HistoryRole::Reasoning, "first thought"),
                (dx_core::event::HistoryRole::Assistant, "first answer"),
                (dx_core::event::HistoryRole::Reasoning, "second thought"),
                (dx_core::event::HistoryRole::Assistant, "second answer"),
            ],
            "a member view lost reasoning for earlier messages: {entries:?}"
        );
    }

    #[tokio::test]
    async fn a_member_view_reports_why_it_has_nothing_to_show() {
        use std::io::Write as _;

        let temp = tempfile::tempdir().unwrap();
        let paths = member_view_paths(&temp);
        let dir = paths.session_dir("session-1");
        std::fs::create_dir_all(&dir).unwrap();
        let journal = crate::child_journal::ChildJournal::new(&dir, "session-1", "a2", None);

        journal
            .record_message(&dx_core::message::Message::user_text("check the parser"))
            .await
            .unwrap();

        let (entries, usage) =
            super::member_transcript(&paths, Some("session-1"), true, "a2", false).unwrap();

        assert_eq!(entries.len(), 1);
        assert!(usage.is_empty());

        let (entries, _) =
            super::member_transcript(&paths, Some("session-1"), true, "a1", false).unwrap();

        assert!(entries.is_empty());
        assert_eq!(
            super::member_transcript(&paths, Some("session-1"), false, "a9", false).unwrap_err(),
            "@a9 is not a member of this session"
        );
        assert_eq!(
            super::member_transcript(&paths, None, true, "a2", false).unwrap_err(),
            "@a2 has no journal: this session was never recorded"
        );

        let path = crate::child_journal::ChildJournal::path_for(&dir, "a2");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"not a record\n")
            .unwrap();

        let error =
            super::member_transcript(&paths, Some("session-1"), true, "a2", false).unwrap_err();
        assert!(error.starts_with("cannot show @a2: "), "{error}");
    }

    #[tokio::test]
    async fn a_member_inside_a_turn_answers_its_view_with_a_running_call() {
        let temp = tempfile::tempdir().unwrap();
        let paths = member_view_paths(&temp);
        let dir = paths.session_dir("session-1");
        std::fs::create_dir_all(&dir).unwrap();
        let journal = crate::child_journal::ChildJournal::new(&dir, "session-1", "a2", None);
        let call = dx_core::tool::ToolCall::new(
            "call-1",
            "bash",
            serde_json::json!({ "command": "cargo test" }),
        );

        journal
            .record_message(&dx_core::message::Message::assistant(vec![
                dx_core::Content::ToolCall(call.clone()),
            ]))
            .await
            .unwrap();
        journal.record_dispatch(&call).await.unwrap();

        let (entries, _) =
            super::member_transcript(&paths, Some("session-1"), true, "a2", true).unwrap();
        assert!(
            entries
                .iter()
                .any(|entry| entry.running && entry.call_id.as_deref() == Some("call-1")),
            "a working member's unanswered call is not running: {entries:?}"
        );

        let (idle, _) =
            super::member_transcript(&paths, Some("session-1"), true, "a2", false).unwrap();
        assert!(idle.iter().all(|entry| !entry.running), "{idle:?}");
        assert!(
            idle.iter().any(|entry| entry.text.contains("interrupted")),
            "an idle member's unanswered call does not say it was interrupted: {idle:?}"
        );
    }
    #[tokio::test]
    async fn member_history_failure_projection_and_fallback() {
        use std::io::Write as _;

        let temp = tempfile::tempdir().unwrap();
        let paths = member_view_paths(&temp);
        let dir = paths.session_dir("session-1");
        std::fs::create_dir_all(&dir).unwrap();
        let journal = crate::child_journal::ChildJournal::new(&dir, "session-1", "a2", None);
        let failure = dx_core::event::MemberFailureRecord {
            agent: "a2".to_owned(),
            turn: 1,
            message: "provider request timed out".to_owned(),
            position: 4,
            launch: false,
        };

        journal
            .record_message(&dx_core::message::Message::user_text("check the parser"))
            .await
            .unwrap();
        journal.record_member_failure(&failure).await.unwrap();

        let (entries, _) =
            super::member_transcript(&paths, Some("session-1"), true, "a2", false).unwrap();
        assert_eq!(entries.len(), 2, "{entries:?}");
        assert_eq!(entries[1].role, dx_core::event::HistoryRole::Error);
        assert_eq!(entries[1].text, "provider request timed out");

        // A member with no child journal uses the session fallback when the
        // history read runs.
        let (fallback_entries, _) = super::member_transcript_with_failure(
            &paths,
            Some("session-1"),
            true,
            "a9",
            false,
            Some(failure.clone()),
        )
        .unwrap();
        assert!(
            matches!(
                fallback_entries.as_slice(),
                [entry]
                    if entry.role == dx_core::event::HistoryRole::Error
                        && entry.text == "provider request timed out"
            ),
            "{fallback_entries:?}"
        );

        // A corrupt journal plus a recorded fallback replays the fallback
        // detail instead of the parse error, with no raw journal bytes.
        let broken = crate::child_journal::ChildJournal::new(&dir, "session-1", "a3", None);
        broken
            .record_message(&dx_core::message::Message::user_text("check"))
            .await
            .unwrap();
        let path = crate::child_journal::ChildJournal::path_for(&dir, "a3");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"RAW-JOURNAL-BYTES\n")
            .unwrap();
        let (recovered, _) = super::member_transcript_with_failure(
            &paths,
            Some("session-1"),
            true,
            "a3",
            false,
            Some(failure),
        )
        .unwrap();
        assert!(
            matches!(
                recovered.as_slice(),
                [entry]
                    if entry.role == dx_core::event::HistoryRole::Error
                        && entry.text == "provider request timed out"
            ),
            "{recovered:?}"
        );
    }
    #[tokio::test]
    async fn member_read_failure_stores_fallback_without_raw_bytes() {
        use std::io::Write as _;

        let temp = tempfile::tempdir().unwrap();
        let paths = member_view_paths(&temp);
        let dir = paths.session_dir("session-1");
        let child = dir.join("agents").join("a2");
        std::fs::create_dir_all(&child).unwrap();
        let journal = child.join("journal.jsonl");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&journal)
            .unwrap();
        file.write_all(b"RAW-JOURNAL-BYTES\n").unwrap();

        let error = super::member_transcript(&paths, Some("session-1"), true, "a2", false)
            .expect_err("a corrupt journal cannot be read");
        assert!(error.starts_with("cannot show @a2: "), "{error}");

        let runtime = crate::children::tests::runtime_at(
            &temp.path().join("runtime"),
            dx_core::tool::ToolRegistry::new(),
        );
        let (record, new_failure) =
            super::member_read_failure_record(Some(&runtime), Some("session-1"), "a2", None);
        assert!(
            new_failure,
            "a fresh read failure publishes one root reason"
        );
        assert_eq!(
            record.message,
            "cannot show @a2: the member journal could not be read"
        );
        assert!(!record.message.contains("RAW-JOURNAL-BYTES"));
        assert_eq!(
            runtime
                .member_failure("session-1", "a2")
                .expect("fallback stored")
                .message,
            record.message
        );

        let fallback = runtime.member_failure("session-1", "a2");
        let (entries, _) = super::member_transcript_with_failure(
            &paths,
            Some("session-1"),
            true,
            "a2",
            false,
            fallback.clone(),
        )
        .expect("the stored fallback survives the unreadable journal");
        assert!(
            matches!(
                entries.as_slice(),
                [entry]
                    if entry.role == dx_core::event::HistoryRole::Error
                        && entry.text == "cannot show @a2: the member journal could not be read"
            ),
            "{entries:?}"
        );

        let (record_again, new_again) =
            super::member_read_failure_record(Some(&runtime), Some("session-1"), "a2", fallback);
        assert!(
            !new_again,
            "an existing fallback never publishes a duplicate root failure"
        );
        assert_eq!(record_again.message, record.message);

        // A concurrent member failure stored while the read was failing must
        // win over the generic read error: no overwrite and no new root line.
        let real = dx_core::event::MemberFailureRecord {
            agent: "a5".to_owned(),
            turn: 3,
            message: "provider returned HTTP 503".to_owned(),
            position: 7,
            launch: false,
        };
        runtime.store_member_failure("session-1", real.clone());
        let (raced, new_raced) =
            super::member_read_failure_record(Some(&runtime), Some("session-1"), "a5", None);
        assert!(
            !new_raced,
            "a concurrent real fallback is not a new failure"
        );
        assert_eq!(raced, real);
        assert_eq!(
            runtime.member_failure("session-1", "a5"),
            Some(real.clone()),
            "the real fallback was overwritten by the read error"
        );

        // Atomic check-and-store semantics: absent inserts once, present
        // preserves the existing real record and reports false.
        let generic = dx_core::event::MemberFailureRecord {
            agent: "a5".to_owned(),
            turn: 0,
            message: "cannot show @a5: the member journal could not be read".to_owned(),
            position: 0,
            launch: false,
        };
        assert!(
            !runtime.store_member_failure_if_absent("session-1", generic.clone()),
            "an existing real fallback must not be replaced"
        );
        assert_eq!(runtime.member_failure("session-1", "a5"), Some(real));

        let fresh = dx_core::event::MemberFailureRecord {
            agent: "a7".to_owned(),
            turn: 0,
            message: "cannot show @a7: the member journal could not be read".to_owned(),
            position: 0,
            launch: false,
        };
        assert!(runtime.store_member_failure_if_absent("session-1", fresh.clone()));
        assert_eq!(
            runtime.member_failure("session-1", "a7"),
            Some(fresh.clone())
        );
        assert!(
            !runtime.store_member_failure_if_absent("session-1", fresh),
            "a second insert never overwrites the stored fallback"
        );

        // Non-UTF journal bytes still produce only the safe bounded diagnostic.
        let invalid_paths = crate::state::StatePaths {
            root: paths.root.clone(),
            sessions: paths.root.join("sessions-invalid"),
            usage: paths.root.join("usage-invalid"),
        };
        let invalid_dir = invalid_paths.session_dir("session-1");
        let invalid_child = invalid_dir.join("agents").join("a2");
        std::fs::create_dir_all(&invalid_child).unwrap();
        std::fs::write(
            invalid_child.join("journal.jsonl"),
            [0xff, 0xfe, 0x00, b'\n'],
        )
        .unwrap();
        let error = super::member_transcript(&invalid_paths, Some("session-1"), true, "a2", false)
            .expect_err("non-UTF journal bytes are unreadable");
        assert!(error.starts_with("cannot show @a2: "), "{error}");
        let (record, new_failure) =
            super::member_read_failure_record(Some(&runtime), Some("session-1"), "a6", None);
        assert!(new_failure);
        assert_eq!(
            record.message,
            "cannot show @a6: the member journal could not be read"
        );
    }

    #[tokio::test]
    async fn stale_member_model_snapshot_publishes_no_limit() {
        let registry = dx_core::subagent::AgentRegistry::new(Default::default());
        let turns = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

        registry.set_launcher(std::sync::Arc::new(RecordingMembers { turns }));
        let mut request = spawn_request("a1", Some("worker"));

        request.profile.model = "vendor/model-a".to_owned();
        request.profile.context_limit = 400_000;
        registry.register(request).expect("member");
        registry.end_turn(agent_report("a1"), &dx_core::subagent::AgentId::root());

        let id = dx_core::subagent::AgentId::new("a1");
        let snapshot = registry.snapshots().pop().expect("member snapshot");
        assert_eq!(snapshot.model, "vendor/model-a");
        assert_eq!(
            super::snapshot_context_limit(&registry, &snapshot),
            Some(400_000)
        );

        // Changing the member's profile moves the limit with the new model.
        let mut profile = registry.profile(&id).expect("profile");
        profile.model = "vendor/model-b".to_owned();
        profile.context_limit = 200_000;
        registry.set_profile(&id, profile).expect("profile updates");
        let current = registry.snapshots().pop().expect("member snapshot");
        assert_eq!(current.model, "vendor/model-b");
        assert_eq!(
            super::snapshot_context_limit(&registry, &current),
            Some(200_000)
        );

        // A snapshot still naming the previous model must not borrow the
        // current profile's window, even though it names the same member.
        let mut stale = current.clone();
        stale.model = "vendor/model-a".to_owned();
        assert_eq!(super::snapshot_context_limit(&registry, &stale), None);
    }
}
