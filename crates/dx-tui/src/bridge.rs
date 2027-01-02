//! Channels connecting the TUI to the agent driver task.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, watch};

use dx_core::event::{
    AgentEvent, EventIdentity, HistoryEntry, OccurrenceId, ProcessState, SkillInvocation,
};
use dx_session::runtime::SkillDelivery;
use dx_session::runtime::requests::MemberHistoryContext;

use crate::state::ViewKey;
use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use dx_core::route;
use dx_core::subagent::ChildStatus;
use dx_core::swarm::SwarmPhase;
use dx_core::task::TaskState;

use crate::question::{PendingQuestion, TuiQuestionRouter};

pub use dx_session::swarm::SwarmCommand;

/// A credential in transit.
///
use dx_core::Secret;

/// Commands the TUI sends to the agent driver.
#[derive(Debug, Clone, PartialEq)]
pub enum TuiCommand {
    /// An ordinary coordinator submission: the typed prompt plus the stable
    /// identities of the inline images it carries, in draft order.
    Submit {
        admission: Option<u64>,
        prompt: String,
        attachments: Vec<String>,
    },
    /// Forget one pending image the draft removed, by stable identity.
    RemoveAttachment {
        id: String,
    },
    /// Deliver this text at the next safe boundary of the current turn.
    Steer(String),
    /// Queue this text as a follow-up for after a successful turn.
    Queue(String),
    /// Forget the queued follow-ups; the TUI already copied their text back
    /// into the composer.
    Dequeue,
    SaveApiKey {
        generation: u64,
        provider: &'static str,
        key: Secret,
    },
    /// Save the LiteLLM API key and, when given, its normalized gateway URL.
    ///
    /// A `None` URL keeps the gateway URL already saved.
    SaveLitellm {
        generation: u64,
        url: Option<String>,
        key: Secret,
    },
    ChatGptLogin {
        generation: u64,
    },
    ChatGptPaste {
        generation: u64,
        key: Secret,
    },
    ChatGptCancel {
        generation: u64,
    },
    /// Remove the stored API key for one provider.
    Logout {
        provider: String,
    },
    RetryCatalog,
    /// Persist how guided first-run setup was answered.
    RecordOnboarding {
        status: dx_session::onboarding::OnboardingStatus,
    },
    /// Interrupt the running turn. The members keep working: they run in their
    /// own contexts, and stopping them is Ctrl-C or `/swarm finish`.
    Cancel,
    /// Interrupt the running turn and pause every working member.
    ///
    /// Ctrl-C says stop everything: the coordinator's turn is cancelled and the
    /// members are paused with it. Esc sends [`TuiCommand::Cancel`] instead and
    /// leaves them working.
    CancelAll,
    /// Apply a model from the merged catalog. The chosen provider travels with
    /// the id because the same id can exist in both catalogs.
    SelectModel(ModelRow),
    /// Apply the model chosen during guided setup and record completion only
    /// after the runtime accepts it.
    FinishOnboardingModel(ModelRow),
    SetReasoningEffort(ReasoningEffort),
    SetMode(Mode),
    /// Attach an image from a path or clipboard bytes.
    Attach {
        path: Option<String>,
        bytes: Option<Vec<u8>>,
        media_type: Option<String>,
    },
    PasteClipboard,
    /// Start a fresh session, optionally switching mode and seeding the first
    /// prompt. A seed runs one turn through the normal queue path.
    NewSession {
        mode: Option<Mode>,
        seed: Option<String>,
    },
    ResumeSession(String),
    /// Delete one other saved session from the session picker.
    DeleteSession {
        id: String,
    },
    /// Load the cross-session prompt ring for composer recall, on demand.
    LoadHistory,
    /// Copy the active conversation into a new independent session and switch
    /// to it. Refused while a turn is running, a swarm is active, or pending
    /// input exists.
    Fork,
    /// Summarize older context in the current session without starting a turn.
    /// Cancels a running turn first; refused when no model is selected.
    Compact(String),
    /// Summarize one member's own conversation without starting a turn,
    /// cancelling its active turn first.
    CompactMember {
        focus: String,
        agent: String,
    },
    /// Cancel a pending or running manual compaction for one member.
    CancelMemberCompaction {
        agent: String,
    },
    /// Summarize this session in one turn, then continue in a new session
    /// seeded with that reply. Refused while a turn is running.
    Handoff,
    /// Answer `question` from the current context without touching it. Allowed
    /// mid-turn.
    Btw {
        id: BtwRequestId,
        question: String,
    },
    /// Abandon the matching side answer in flight.
    BtwCancel(BtwRequestId),
    /// Refresh the saved-session snapshot the TUI lists and completes from.
    ListSessions,
    /// Load a discovered skill's instructions into the target view's session
    /// or member, keeping the typed invocation beside the formatted prompt.
    /// The epoch and agent id are captured before crossing the bridge so a
    /// later view switch cannot reroute the invocation.
    ActivateSkill {
        admission: Option<u64>,
        epoch: u64,
        agent: Option<String>,
        invocation: SkillInvocation,
        delivery: SkillDelivery,
    },
    /// Refresh the TUI-only background-process snapshot.
    ProcessList,
    InspectProcess {
        request: u64,
        id: String,
    },
    /// Terminate one managed process.
    ProcessStop(String),
    /// Stop or resume one MCP server for the current session generation.
    McpAction {
        epoch: u64,
        server: String,
        generation: u64,
        action: McpAction,
    },
    /// Show one member's conversation: the driver answers with
    /// [`UiControl::MemberHistory`].
    OpenMember {
        view: ViewKey,
        open_generation: u64,
    },
    /// Read the selected subscription provider's current usage limits.
    ///
    /// Sent when the usage panel opens. The driver publishes progress and the
    /// answer on [`TuiBridge::limits_rx`], tagged with `panel_generation` so a
    /// response for a closed or replaced panel is discarded.
    UsageLimits {
        panel_generation: u64,
    },
    /// The usage panel closed: discard any limits read for this generation.
    UsageLimitsClosed {
        panel_generation: u64,
    },
    /// Load one offline usage snapshot for the open panel.
    ///
    /// The driver reads local state off its own loop and answers with
    /// [`UiControl::UsageSnapshot`], tagged with the panel generation, request
    /// generation, and scope it belongs to. A response for another panel,
    /// request, or scope is discarded.
    UsageSnapshot {
        panel_generation: u64,
        request_generation: u64,
        scope: dx_core::metrics::UsageScope,
    },
    /// Start, budget, or finish the session's swarm. The board and the status
    /// report are drawn from state the TUI already holds, so they never travel.
    Swarm(SwarmCommand),
    /// One message from the composer to a member, a group, or the whole swarm.
    MessageMember {
        target: String,
        text: String,
    },
    /// Truncate the conversation back to the ordinary user prompt with this
    /// 0-based ordinal, dropping that prompt and everything after it. Refused
    /// while a turn is running, discovery is pending, the follow-up queue is
    /// non-empty, or the ordinal is out of range.
    Rewind {
        user_index: usize,
    },
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessDetail {
    pub request: u64,
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessReply {
    Detail(ProcessDetail),
    Stop {
        id: String,
        state: Option<ProcessState>,
        error: Option<String>,
    },
}

/// One background process row for the process drawer and detail panel.
pub use dx_session::runtime::subscriptions::ProcessSnapshot as ProcessView;

pub use dx_session::runtime::requests::{
    SessionSummary, SideAnswerUpdate as BtwUpdate, SkillSummary as SkillView,
};
pub use dx_session::runtime::subscriptions::{
    AgentSnapshot as AgentView, AgentsSnapshot, AuthKind, AuthSnapshot, ChatGptLoginAttempt,
    ChatGptLoginSnapshot, ChatGptLoginUpdate, LimitStatus, LimitUnit, LimitWindow, LimitsSnapshot,
    LimitsView, McpAction, McpActions, McpLifecycle, McpServerRow, McpSnapshot, ReasoningSnapshot,
    Versioned,
};
pub trait AgentViewExt {
    fn address(&self) -> String;
    fn drawer_label(&self) -> String;
    fn status_label(&self) -> &'static str;
}
impl AgentViewExt for AgentView {
    /// The address the drawer and the composer use for this member: its public
    /// name, or its id when the spawn gave it none.
    fn address(&self) -> String {
        self.name.clone().unwrap_or_else(|| self.id.clone())
    }

    fn drawer_label(&self) -> String {
        match self.name.as_deref() {
            Some(name) if !name.is_empty() && name != self.id => format!("@{name}"),
            _ if !self.role.is_empty() => self.role.clone(),
            _ => "Subagent".to_owned(),
        }
    }

    /// The status a person reads, which distinguishes a queued turn from an idle
    /// member.
    fn status_label(&self) -> &'static str {
        if self.queued && self.status == ChildStatus::Sleeping {
            "sleeping (queued)"
        } else {
            self.status.as_str()
        }
    }
}

/// TUI-only task rows published by the driver.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TasksSnapshot {
    pub tasks: Vec<TaskView>,
}

/// One task-graph row as the dashboard shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskView {
    pub id: String,
    pub title: String,
    pub state: TaskState,
    pub blocked: bool,
    pub deps: Vec<String>,
}

/// TUI-only background-process state. Kept out of
/// [`dx_core::event::AgentEvent`] so the headless schema does not change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ProcessSnapshot {
    /// The snapshot has not been published yet.
    #[default]
    Pending,
    Loaded {
        processes: Vec<ProcessView>,
    },
}

/// TUI-only context-window state for the selected model. Kept out of
/// [`dx_core::event::AgentEvent`] so the headless schema does not change.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ContextSnapshot {
    pub limit: Option<u64>,
    pub route: Option<&'static str>,
}

pub use dx_session::runtime::{requests::CatalogModel as ModelRow, subscriptions::CatalogSnapshot};

pub trait ModelRowExt {
    fn provider_label(&self) -> Option<String>;
    fn label(&self) -> String;
    fn filter_text(&self) -> String;
}

impl ModelRowExt for ModelRow {
    /// The friendly provider label, when the row knows its route.
    fn provider_label(&self) -> Option<String> {
        self.provider
            .as_deref()
            .filter(|provider| !provider.is_empty())
            .map(provider_label)
    }

    /// The row as shown outside the picker: friendly name, slug when it adds
    /// information, and the friendly provider in brackets.
    fn label(&self) -> String {
        let display = self.display_name();
        let mut label = display.to_owned();
        if display != self.id {
            label.push_str(" (");
            label.push_str(&self.id);
            label.push(')');
        }
        if let Some(provider) = self.provider_label() {
            label.push_str(" [");
            label.push_str(&provider);
            label.push(']');
        }
        label
    }

    /// What the fuzzy filter matches against, so `/model opencode` narrows to
    /// the Go catalog and typing a friendly name finds its model.
    fn filter_text(&self) -> String {
        let mut text = self.display_name().to_owned();
        if self.display_name() != self.id {
            text.push(' ');
            text.push_str(&self.id);
        }
        if let Some(provider) = &self.provider {
            text.push(' ');
            text.push_str(provider);
            let friendly = provider_label(provider);
            if friendly != *provider {
                text.push(' ');
                text.push_str(&friendly);
            }
        }
        text
    }
}

/// The human-friendly label for a provider route, including the ChatGPT
/// subscription distinction the picker already shows.
pub(crate) fn provider_label(provider: &str) -> String {
    match provider {
        route::CHATGPT => "ChatGPT (subscription)".to_owned(),
        other => dx_core::route::display_name(other).to_owned(),
    }
}

/// The lifetime identity of one side-answer panel within a TUI run.
pub type BtwRequestId = u64;

/// TUI-only saved-session state. Published by the driver whenever the session
/// list may have changed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SessionSnapshot {
    /// The first scan has not finished yet.
    #[default]
    Pending,
    Loaded {
        sessions: Vec<SessionSummary>,
    },
}

/// TUI-only prompt ring for the composer's ↑/↓ recall.
///
/// Carries the cross-session part only; this session's own prompts come from the
/// restored transcript and from every submit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HistorySnapshot {
    pub loaded: bool,
    pub prompts: Vec<String>,
}

/// TUI-only skill state, published for one target and request generation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillsSnapshot {
    pub loaded: bool,
    /// Session epoch this catalog was computed for.
    pub epoch: u64,
    /// The agent id this catalog belongs to; `None` is the root session.
    pub target: Option<String>,
    /// Generation the request carried, so a stale reply is rejected.
    pub generation: u64,
    pub skills: Vec<SkillView>,
}

/// TUI-only project file index for `@` mention completion. The driver walks
/// the project in the background so the first frame never waits for it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectFilesSnapshot {
    pub loaded: bool,
    pub files: Vec<String>,
}

pub trait AuthSnapshotExt {
    fn for_provider(&self, provider: &str) -> AuthKind;
    fn any_connected(&self) -> bool;
    /// The canonical LiteLLM gateway URL the session last published, or the
    /// built-in default before the first snapshot arrives.
    fn effective_litellm_endpoint(&self) -> String;
    /// Whether `LITELLM_BASE_URL` overrides the saved or configured gateway.
    fn litellm_env_override(&self) -> bool;
    /// The canonical gateway URL saved in `auth.json`, when one is stored.
    fn saved_litellm_url(&self) -> Option<&str>;
}
impl AuthSnapshotExt for AuthSnapshot {
    /// The source for one provider id, resolving the names a user may type.
    ///
    /// A name no route answers to keeps showing the default route's row, which
    /// is what this panel has always done for provenance it cannot place.
    fn for_provider(&self, provider: &str) -> AuthKind {
        match route::resolve(provider) {
            Some(route::LITELLM) => self.litellm,
            Some(route::CHATGPT) => self.chatgpt,
            Some(route::OPENCODE_GO) => self.opencode_go,
            _ => self.openrouter,
        }
    }

    /// Whether any provider has a credential.
    fn any_connected(&self) -> bool {
        [
            self.openrouter,
            self.opencode_go,
            self.chatgpt,
            self.litellm,
        ]
        .into_iter()
        .any(|kind| kind != AuthKind::Missing)
    }

    fn effective_litellm_endpoint(&self) -> String {
        self.litellm_endpoint
            .clone()
            .unwrap_or_else(|| dx_litellm::DEFAULT_BASE_URL.to_owned())
    }

    fn litellm_env_override(&self) -> bool {
        self.litellm_endpoint_from_env
    }

    fn saved_litellm_url(&self) -> Option<&str> {
        self.litellm_saved_url.as_deref()
    }
}

/// The epoch of the session a driver publishes snapshots for.
///
/// The driver advances it once per `SessionChanged` it publishes, before the
/// first session-scoped snapshot for the new session. The TUI mirrors the
/// counter from the events it applies (see [`EpochGate`]), so advancing without
/// a matching event, or publishing one without an advance, leaves the two out of
/// step for the rest of the run.
#[derive(Debug, Clone, Default)]
pub struct SessionEpoch(Arc<AtomicU64>);

impl SessionEpoch {
    pub fn new() -> Self {
        Self::default()
    }

    /// Open a session-scoped channel: every value it publishes is stamped with
    /// the epoch in effect when it was computed.
    pub fn scoped<T>(&self, initial: T) -> (ScopedSender<T>, watch::Receiver<Versioned<T>>) {
        let (tx, rx) = watch::channel(Versioned::new(self.current(), initial));
        let sender = ScopedSender {
            tx,
            epoch: self.clone(),
        };

        (sender, rx)
    }

    /// Advance for a session transition about to be announced.
    pub fn advance(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    /// The epoch of the session that is current now.
    pub fn current(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// The driver end of one session-scoped watch channel.
#[derive(Debug, Clone)]
pub struct ScopedSender<T> {
    tx: watch::Sender<Versioned<T>>,
    epoch: SessionEpoch,
}

impl<T> ScopedSender<T> {
    /// Publish a value computed for the session that is current now.
    pub fn send(&self, value: T) -> Result<(), watch::error::SendError<Versioned<T>>> {
        self.tx.send(Versioned::new(self.epoch.current(), value))
    }

    /// Publish a value stamped with the epoch it was computed for, even when
    /// that session has since been left, so the consumer's gate can drop it.
    pub fn send_at(
        &self,
        epoch: u64,
        value: T,
    ) -> Result<(), watch::error::SendError<Versioned<T>>> {
        self.tx.send(Versioned::new(epoch, value))
    }
}

/// Orders session-scoped snapshots against the `SessionChanged` the TUI has
/// applied.
///
/// The event stream and the watch channels are independent, so a snapshot can
/// arrive before the event that explains it. The gate keeps the epoch of the
/// session on screen and at most one snapshot waiting for a session the TUI has
/// not switched to yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpochGate<T> {
    applied: u64,
    held: Option<Versioned<T>>,
}

impl<T> Default for EpochGate<T> {
    fn default() -> Self {
        Self {
            applied: 0,
            held: None,
        }
    }
}

impl<T> EpochGate<T> {
    pub fn new() -> Self {
        Self::default()
    }

    /// The session epoch this gate has adopted so far.
    pub(crate) fn applied(&self) -> u64 {
        self.applied
    }

    pub(crate) fn accepts(&self, epoch: u64) -> bool {
        epoch == self.applied
    }

    /// Adopt the next session once its `SessionChanged` is applied, returning
    /// the snapshot that arrived for it before the event, if any.
    pub fn advance(&mut self) -> Option<T> {
        self.applied += 1;

        match self.held.take() {
            Some(held) if held.epoch == self.applied => Some(held.value),
            // Still waiting for its own event.
            held => {
                self.held = held;

                None
            }
        }
    }

    /// What to apply for this snapshot: the value when it belongs to the
    /// session on screen, `None` otherwise. A snapshot for a session the TUI has
    /// not reached is held, replacing an older one; one from a session it has
    /// left is dropped, leaving the previous value in place.
    pub fn offer(&mut self, snapshot: Versioned<T>) -> Option<T> {
        if snapshot.epoch == self.applied {
            return Some(snapshot.value);
        }

        if snapshot.epoch > self.applied {
            let replaces = match &self.held {
                Some(held) => held.epoch <= snapshot.epoch,
                None => true,
            };

            if replaces {
                self.held = Some(snapshot);
            }
        }

        None
    }
}

/// Frontend state the driver publishes about its own session.
///
/// These are not agent events: nothing serializes them, `dx run --output
/// jsonl` never writes one, and the agent loop cannot produce one, so a screen
/// feature never touches the public event schema in `dx-core`.
#[derive(Debug, Clone, PartialEq)]
pub enum UiControl {
    /// A specific optimistic turn request never reached admission. The epoch
    /// and target identify the view whose draft may be restored.
    TurnRejected {
        admission: u64,
        epoch: u64,
        agent: Option<String>,
        message: String,
    },
    /// A managed process's most recent display rows, preformatted.
    ProcessSnapshot {
        entries: Vec<String>,
    },
    /// A saved session requested for deletion is gone; drop it from the list.
    SessionDeleted {
        id: String,
    },
    /// Display-only output from a managed process. It is never journaled or
    /// added to the model's context; the final tool result, an explicit
    /// `process_output`, and the completion notice remain authoritative.
    ProcessProgress {
        process_id: String,
        chunk: String,
        truncated: bool,
        /// `chunk` replaces the display buffer instead of appending, which lets
        /// a slow frontend recover from a dropped update.
        reset: bool,
    },
    /// The selected model, which the header shows and the picker follows.
    ModelChanged {
        model: String,
        supports_reasoning: Option<bool>,
    },
    ReasoningEffortChanged {
        effort: ReasoningEffort,
    },
    /// A skill was loaded on explicit user request. The occurrence identity
    /// matches the row a restored journal projects, and the content is the
    /// safely retained formatted prompt with its truncation metadata.
    SkillLoaded {
        invocation: SkillInvocation,
        occurrence: OccurrenceId,
        content: String,
        truncated: bool,
    },
    /// A failed MCP lifecycle action for the server row generation the caller
    /// captured. The interface warns only while that row is still current.
    McpActionFailed {
        server: String,
        generation: u64,
        message: String,
    },
    /// The session's mode, and the mode a user-initiated switch left.
    ModeChanged {
        mode: Mode,
        /// Set only for a user-initiated change. Startup, resume, and session
        /// syncs leave it unset so a frontend never draws a divider for a mode
        /// the user did not pick.
        previous: Option<Mode>,
    },
    /// An image was accepted into the composer draft.
    AttachmentAdded {
        path: String,
        media_type: String,
        width: u32,
        height: u32,
        bytes: u64,
    },
    /// The driver dropped a pending image the draft no longer holds.
    AttachmentRemoved {
        path: String,
    },
    /// The follow-up queue and whether it is paused.
    QueueUpdated {
        items: Vec<String>,
        paused: bool,
    },
    /// Input the user took back before it reached the conversation.
    PendingInputRetracted {
        steering: Vec<String>,
        follow_ups: Vec<String>,
    },
    /// A different session is on screen from here on.
    SessionChanged {
        session_id: String,
    },
    /// The restored transcript of the session just announced.
    HistoryRestored {
        entries: Vec<HistoryEntry>,
    },
    /// The transcript after a rewind: everything before the selected user
    /// prompt, plus that prompt's text so the frontend can refill the composer.
    Rewound {
        entries: Vec<HistoryEntry>,
        prompt: String,
    },
    /// One member's conversation, rebuilt from its own journal, with every
    /// usage record the same journal read carried.
    MemberHistory {
        /// The session the journal belongs to. A view opened in another session
        /// never applies an answer from the one it left.
        session_id: String,
        agent: String,
        entries: Vec<HistoryEntry>,
        /// The member's recorded usage, in journal order. A live event for a
        /// request id already in here is not counted again.
        usage: Vec<dx_core::journal::UsageRecord>,
        /// Epoch, open-request generation and snapshot boundary the reply was
        /// produced for.
        context: MemberHistoryContext,
    },
    /// A user message dispatched at a named member. It is not the session's own
    /// prompt, so it is drawn as a card instead of a user turn.
    MemberMessage {
        target: String,
        text: String,
    },
    /// The instructions a `/swarm` submitted on the user's behalf. It is not a
    /// prompt the user typed, so the transcript draws it as a card with the
    /// swarm label and the task, while the whole instruction block stays in the
    /// journal and the conversation.
    SwarmCard {
        name: String,
        task: String,
    },
    /// The whole swarm view, replacing whatever the events built: the driver
    /// publishes it on resume and on a session switch.
    SwarmSnapshot {
        name: String,
        phase: SwarmPhase,
        budget_usd: String,
        spent_usd: String,
        posts: Vec<crate::state::PostView>,
        /// The integration branch the swarm's members land on, once one exists.
        integration_branch: Option<String>,
    },
    /// One offline usage snapshot for the `/usage` panel.
    ///
    /// Tagged with the panel generation, request generation, and scope the
    /// read was for. The panel applies it only while all three still match.
    UsageSnapshot {
        panel_generation: u64,
        request_generation: u64,
        scope: dx_core::metrics::UsageScope,
        result: Result<Box<dx_core::metrics::UsageSnapshotV1>, String>,
    },
    /// The runtime saved the credentials submitted by this login attempt.
    CredentialSaved {
        generation: u64,
    },
    /// The outcome of applying the model chosen in guided setup.
    ///
    /// `selected` reports whether the runtime persisted the default; `message`
    /// carries a failure reason, or a persistence warning when the selection
    /// succeeded but completion could not be saved.
    OnboardingModelSelected {
        selected: bool,
        message: Option<String>,
    },
}

/// One message on the driver→TUI bus.
#[derive(Debug, Clone, PartialEq)]
pub enum UiEvent {
    /// A public event from the agent loop or the tools.
    Agent(AgentEvent),
    /// Frontend state only the driver knows.
    Control(UiControl),
    /// One live event stamped with the view and occurrence identity its
    /// session producer assigned.
    Scoped {
        view: ViewKey,
        identity: Option<EventIdentity>,
        event: AgentEvent,
    },
}

impl From<AgentEvent> for UiEvent {
    fn from(event: AgentEvent) -> Self {
        Self::Agent(event)
    }
}

impl From<UiControl> for UiEvent {
    fn from(control: UiControl) -> Self {
        Self::Control(control)
    }
}

/// Coalesced signals bypass both the normal action queue and event backpressure.
#[derive(Debug, Clone, Copy, Default)]
pub struct TerminalSignals {
    pub quit: bool,
    pub cancel: u64,
    pub cancel_all: u64,
}

/// Bounded sender for terminal actions; a full queue refuses rather than
/// accumulating work in memory.
#[derive(Debug, Clone)]
pub struct TuiCommandSender {
    tx: mpsc::Sender<TuiCommand>,
    refused: Arc<AtomicBool>,
    signals: Option<watch::Sender<TerminalSignals>>,
}

impl TuiCommandSender {
    pub fn send(&self, command: TuiCommand) -> Result<(), TrySendError<TuiCommand>> {
        if let Some(signals) = &self.signals
            && matches!(
                command,
                TuiCommand::Cancel | TuiCommand::CancelAll | TuiCommand::Quit
            )
        {
            if signals.is_closed() {
                return Err(TrySendError::Closed(command));
            }
            signals.send_modify(|signal| match command {
                TuiCommand::Cancel => signal.cancel = signal.cancel.wrapping_add(1),
                TuiCommand::CancelAll => signal.cancel_all = signal.cancel_all.wrapping_add(1),
                TuiCommand::Quit => signal.quit = true,
                _ => unreachable!(),
            });
            return Ok(());
        }
        match self.tx.try_send(command) {
            Ok(()) => Ok(()),
            Err(error @ TrySendError::Full(_)) => {
                self.refused.store(true, Ordering::Release);
                Err(error)
            }
            Err(error) => Err(error),
        }
    }

    pub fn take_refusal(&self) -> bool {
        self.refused.swap(false, Ordering::AcqRel)
    }
}

/// Build the bounded action channel and its receiver.
pub fn command_channel() -> (TuiCommandSender, mpsc::Receiver<TuiCommand>) {
    let (tx, rx) = mpsc::channel(64);
    (
        TuiCommandSender {
            tx,
            refused: Arc::new(AtomicBool::new(false)),
            signals: None,
        },
        rx,
    )
}

/// The TUI end of the connection plus the question router for the agent.
///
/// State arrives through two unordered mechanisms: the frontend bus
/// ([`Self::event_rx`]) and the `watch` snapshots below, which nothing orders
/// against it. The bus itself is ordered: a control message carries the stream
/// position it was published at, and the driver's forwarder delivers it after the
/// agent events that precede it and before the ones that follow, so the TUI sees
/// one order no matter which channel it was sent on. A control message is never
/// an [`AgentEvent`]: it is frontend state, and nothing serializes it. The
/// snapshots split in two:
///
/// * Session-scoped — projected from the session the driver swaps on
///   [`UiControl::SessionChanged`]: `reasoning_rx` (the selected model's levels),
///   `context_rx` (its context window and route), `process_rx` (its background
///   processes), `agents_rx` (its child agents), and `tasks_rx` (its task graph).
///   Each carries a [`Versioned`] epoch and is applied through an [`EpochGate`],
///   so a snapshot computed for a session the TUI has left is never applied.
/// * Global — process- or project-wide, unaffected by a switch: `catalog_rx`
///   (the merged provider catalog), `mcp_rx` (startup), `auth_rx` and
///   `chatgpt_login_rx` (credentials), `sessions_rx` (the saved-session list on
///   disk), `skills_rx`, `files_rx`, and `history_rx` (the cross-session prompt
///   ring). These apply on arrival, unversioned.
///
/// `btw_rx`, `limits_rx` and `process_detail_rx` are per-request answers, not
/// state snapshots. `btw_rx` and `process_detail_rx` are ordered by their
/// request ids; `limits_rx` is tagged with the panel generation that asked.
pub struct TuiBridge {
    pub command_tx: TuiCommandSender,
    pub event_rx: mpsc::Receiver<UiEvent>,
    pub question_rx: mpsc::Receiver<PendingQuestion>,
    pub question_router: Arc<TuiQuestionRouter>,
    pub catalog_rx: watch::Receiver<CatalogSnapshot>,
    pub mcp_rx: watch::Receiver<McpSnapshot>,
    pub btw_rx: watch::Receiver<Option<BtwUpdate>>,
    pub limits_rx: watch::Receiver<LimitsSnapshot>,
    pub reasoning_rx: watch::Receiver<Versioned<ReasoningSnapshot>>,
    pub auth_rx: watch::Receiver<AuthSnapshot>,
    pub chatgpt_login_rx: watch::Receiver<Option<ChatGptLoginSnapshot>>,
    pub sessions_rx: watch::Receiver<SessionSnapshot>,
    pub skills_rx: watch::Receiver<SkillsSnapshot>,
    pub files_rx: watch::Receiver<ProjectFilesSnapshot>,
    pub history_rx: watch::Receiver<HistorySnapshot>,
    pub process_rx: watch::Receiver<Versioned<ProcessSnapshot>>,
    pub process_detail_rx: mpsc::Receiver<Versioned<ProcessReply>>,
    pub agents_rx: watch::Receiver<Versioned<AgentsSnapshot>>,
    pub tasks_rx: watch::Receiver<Versioned<TasksSnapshot>>,
    pub context_rx: watch::Receiver<Versioned<ContextSnapshot>>,
}

/// Build the channels shared by the TUI and the agent task.
pub fn bridge() -> (TuiBridge, TuiEndpoints) {
    let (mut command_tx, command_rx) = command_channel();
    let (signals, signal_rx) = watch::channel(TerminalSignals::default());
    command_tx.signals = Some(signals);
    let (event_tx, event_rx) = mpsc::channel(1024);
    let (question_tx, question_rx) = mpsc::channel(8);
    let question_router = Arc::new(TuiQuestionRouter::new(question_tx));
    let (catalog_tx, catalog_rx) = watch::channel(CatalogSnapshot::Pending);
    let (mcp_tx, mcp_rx) = watch::channel(McpSnapshot::Pending);
    let (btw_tx, btw_rx) = watch::channel(None);
    let (limits_tx, limits_rx) = watch::channel(LimitsSnapshot::default());
    let session_epoch = SessionEpoch::new();
    let (reasoning_tx, reasoning_rx) = session_epoch.scoped(ReasoningSnapshot::Pending);
    let (auth_tx, auth_rx) = watch::channel(AuthSnapshot::default());
    let (chatgpt_login_tx, chatgpt_login_rx) = watch::channel::<Option<ChatGptLoginSnapshot>>(None);
    let (sessions_tx, sessions_rx) = watch::channel(SessionSnapshot::Pending);
    let (skills_tx, skills_rx) = watch::channel(SkillsSnapshot::default());
    let (files_tx, files_rx) = watch::channel(ProjectFilesSnapshot::default());
    let (history_tx, history_rx) = watch::channel(HistorySnapshot::default());
    let (process_tx, process_rx) = session_epoch.scoped(ProcessSnapshot::Pending);
    let (process_detail_tx, process_detail_rx) = mpsc::channel(64);
    let (agents_tx, agents_rx) = session_epoch.scoped(AgentsSnapshot::default());
    let (tasks_tx, tasks_rx) = session_epoch.scoped(TasksSnapshot::default());
    let (context_tx, context_rx) = session_epoch.scoped(ContextSnapshot::default());

    (
        TuiBridge {
            command_tx,
            event_rx,
            question_rx,
            question_router,
            catalog_rx,
            mcp_rx,
            btw_rx,
            limits_rx,
            reasoning_rx,
            auth_rx,
            chatgpt_login_rx,
            sessions_rx,
            skills_rx,
            files_rx,
            history_rx,
            process_rx,
            process_detail_rx,
            agents_rx,
            tasks_rx,
            context_rx,
        },
        TuiEndpoints {
            command_rx,
            signal_rx,
            event_tx,
            session_epoch,
            catalog_tx,
            mcp_tx,
            btw_tx,
            limits_tx,
            reasoning_tx,
            auth_tx,
            chatgpt_login_tx,
            sessions_tx,
            skills_tx,
            files_tx,
            history_tx,
            process_tx,
            process_detail_tx,
            agents_tx,
            tasks_tx,
            context_tx,
        },
    )
}

/// The driver-side ends of the same channels.
pub struct TuiEndpoints {
    pub signal_rx: watch::Receiver<TerminalSignals>,
    pub command_rx: mpsc::Receiver<TuiCommand>,
    pub event_tx: mpsc::Sender<UiEvent>,
    /// The epoch the session-scoped senders below stamp their values with. The
    /// driver advances it once per `SessionChanged` it publishes.
    pub session_epoch: SessionEpoch,
    pub catalog_tx: watch::Sender<CatalogSnapshot>,
    pub mcp_tx: watch::Sender<McpSnapshot>,
    pub btw_tx: watch::Sender<Option<BtwUpdate>>,
    pub limits_tx: watch::Sender<LimitsSnapshot>,
    pub reasoning_tx: ScopedSender<ReasoningSnapshot>,
    pub auth_tx: watch::Sender<AuthSnapshot>,
    pub chatgpt_login_tx: watch::Sender<Option<ChatGptLoginSnapshot>>,
    pub sessions_tx: watch::Sender<SessionSnapshot>,
    pub skills_tx: watch::Sender<SkillsSnapshot>,
    pub files_tx: watch::Sender<ProjectFilesSnapshot>,
    pub history_tx: watch::Sender<HistorySnapshot>,
    pub process_tx: ScopedSender<ProcessSnapshot>,
    pub process_detail_tx: mpsc::Sender<Versioned<ProcessReply>>,
    pub agents_tx: ScopedSender<AgentsSnapshot>,
    pub tasks_tx: ScopedSender<TasksSnapshot>,
    pub context_tx: ScopedSender<ContextSnapshot>,
}

#[cfg(test)]
mod tests {
    use super::{EpochGate, SessionEpoch, Versioned};

    #[test]
    fn full_action_queue_refuses_work_but_not_cancellation_or_quit() {
        let (terminal, endpoints) = super::bridge();
        let actions = terminal.command_tx;
        while actions.send(super::TuiCommand::ListSessions).is_ok() {}
        assert!(actions.take_refusal());
        actions.send(super::TuiCommand::Cancel).unwrap();
        actions.send(super::TuiCommand::CancelAll).unwrap();
        actions.send(super::TuiCommand::Quit).unwrap();
        assert!(!actions.take_refusal());
        let signals = endpoints.signal_rx.borrow();
        assert!(signals.quit && signals.cancel != 0 && signals.cancel_all != 0);
    }

    #[test]
    fn a_snapshot_for_the_session_on_screen_is_applied() {
        let mut gate = EpochGate::new();

        assert_eq!(gate.offer(Versioned::new(0, "first")), Some("first"));
    }

    #[test]
    fn a_snapshot_from_a_session_the_tui_has_left_is_dropped() {
        let mut gate = EpochGate::new();

        assert_eq!(
            gate.offer(Versioned::new(0, "old session")),
            Some("old session")
        );
        assert_eq!(gate.advance(), None);

        // Computed for the session before the switch, delivered after it.
        assert_eq!(gate.offer(Versioned::new(0, "stale")), None);
        // The value the gate already applied stays in place.
        assert_eq!(gate.offer(Versioned::new(1, "current")), Some("current"));
    }

    #[test]
    fn a_snapshot_for_the_next_session_waits_for_its_event() {
        let mut gate = EpochGate::new();

        // The driver republishes for the resumed session before it announces
        // the switch, so the snapshot can arrive first.
        assert_eq!(gate.offer(Versioned::new(1, "resumed")), None);
        assert_eq!(gate.advance(), Some("resumed"));
    }

    #[test]
    fn a_held_snapshot_is_replaced_by_a_newer_one() {
        let mut gate = EpochGate::new();

        assert_eq!(
            gate.offer(Versioned::new(1, "first for the next session")),
            None
        );
        assert_eq!(
            gate.offer(Versioned::new(1, "second for the next session")),
            None
        );

        assert_eq!(gate.advance(), Some("second for the next session"));
    }

    #[test]
    fn a_held_snapshot_keeps_waiting_for_an_epoch_the_tui_skipped() {
        let mut gate = EpochGate::new();

        assert_eq!(gate.offer(Versioned::new(2, "two sessions ahead")), None);
        assert_eq!(gate.advance(), None);
        assert_eq!(gate.advance(), Some("two sessions ahead"));
    }

    #[test]
    fn a_scoped_sender_stamps_the_epoch_it_publishes_for() {
        let epoch = SessionEpoch::new();
        let (tx, rx) = epoch.scoped("start");

        assert_eq!(*rx.borrow(), Versioned::new(0, "start"));

        epoch.advance();
        tx.send("next").unwrap();

        assert_eq!(*rx.borrow(), Versioned::new(1, "next"));
    }
}
