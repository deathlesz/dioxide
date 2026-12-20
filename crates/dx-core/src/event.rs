use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::TurnFinishReason;
use crate::content::ImageInput;
use crate::subagent::ChildStatus;
use crate::swarm::SwarmPhase;
use crate::task::TaskState;
use crate::tool::ToolStatus;

/// Where a user message came from. Derived from the driver's intake path, not
/// from the model: a submitted prompt, an in-turn steer, or a queued follow-up.
/// Child reports are injected directly into the conversation and announce
/// themselves with [`AgentEvent::AgentNoticeDelivered`], not as user input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserMessageSource {
    Submitted,
    Steered,
    Queued,
    /// A message another agent or the user addressed to a member, delivered
    /// into its conversation. A frontend draws it as a received block, not as a
    /// turn the member's own user typed.
    Delivered,
    /// Instructions dx wrote for the conversation, not text the user typed: the
    /// message a `/swarm` starts a coordinator with. A frontend draws it as a
    /// card of its own instead of echoing it as the user's own line.
    Swarm,
}

/// Role of one restored transcript entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HistoryRole {
    User,
    Assistant,
    /// Display-only provider reasoning restored from the journal ahead of the
    /// message or turn it preceded.
    Reasoning,
    Tool,
    Info,
    /// A message another agent or the user delivered to a member, which a
    /// frontend draws as a received block rather than a user prompt.
    Message,
}

/// Lifecycle of a managed background process, as published on
/// [`AgentEvent::ProcessStatus`].
///
/// The process manager in `dx-tools` owns the transitions; the enum lives
/// here so a frontend can match a state instead of a string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessState {
    Running,
    Exited,
    Signalled,
    Failed,
}

impl ProcessState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Exited => "exited",
            Self::Signalled => "signalled",
            Self::Failed => "failed",
        }
    }
}

/// One entry from an existing session, rendered by a frontend on resume.
///
/// This travels on a frontend's own bus and is never serialized: the journal
/// stores messages, tool results, and display-only reasoning, not this
/// rendering of them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub nested_audit: Vec<crate::codemode::AuditCall>,
    pub role: HistoryRole,
    pub text: String,
    /// Images that belonged to this message, in their original order.
    pub images: Vec<ImageInput>,
    pub tool: Option<String>,
    pub arguments: Option<serde_json::Value>,
    pub status: Option<ToolStatus>,
    pub truncated: bool,
    /// The call this row answers, when it answers one. A member view carries it
    /// so the result that arrives later completes the restored row instead of
    /// adding a second card for the same call.
    pub call_id: Option<String>,
    /// A call the journal dispatched and never answered. The member view draws
    /// it as running rather than as an unknown outcome.
    pub running: bool,
    /// Identity of the delivery that produced a received message, when the
    /// journal recorded one. It lets the view merge the live event for the
    /// same delivery without matching on its text.
    pub delivery_id: Option<String>,
}

/// One display-only reasoning block restored from a journal, placed before the
/// conversation message at `before_message`.
///
/// It is display state only: the stored reasoning never becomes a conversation
/// message and is never sent back to a provider.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryReasoning {
    /// Number of conversation messages that precede this reasoning block.
    pub before_message: usize,
    pub text: String,
}

/// Why a usage record was written.
///
/// The journal keeps the kind as an open-ended word, so a replay converts
/// instead of reinterpreting: [`UsageKind::parse`] never fails, and a word this
/// build does not name survives a serialize/deserialize round trip unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum UsageKind {
    /// The session's own turn.
    Turn,
    /// A side question asked with `/btw`.
    Btw,
    /// The summarizer's own request.
    Compaction,
    /// A transient session-warming keep-alive request.
    Warming,
    /// A purpose this build does not name.
    Other(UnnamedKind),
}

/// A kind word this build does not name.
///
/// Its field is private and there is no constructor, so [`UsageKind::parse`] and
/// [`InputKind::parse`] are the only way to obtain one. That is what keeps every
/// kind round-tripping through its word: a word this build names can never be
/// wrapped in an unnamed kind, so decoding a serialized kind always returns the
/// value it was encoded from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnnamedKind(String);

impl UnnamedKind {
    /// The word, as written.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl UsageKind {
    /// Read a kind word, keeping one this build does not name.
    pub fn parse(value: &str) -> Self {
        match value {
            "turn" => Self::Turn,
            "btw" => Self::Btw,
            "compaction" => Self::Compaction,
            "warming" => Self::Warming,
            other => Self::Other(UnnamedKind(other.to_owned())),
        }
    }

    /// The word written for this kind.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Turn => "turn",
            Self::Btw => "btw",
            Self::Compaction => "compaction",
            Self::Warming => "warming",
            Self::Other(value) => value.as_str(),
        }
    }
}

impl From<String> for UsageKind {
    fn from(value: String) -> Self {
        Self::parse(&value)
    }
}

impl From<UsageKind> for String {
    fn from(kind: UsageKind) -> Self {
        kind.as_str().to_owned()
    }
}

/// An absent kind decodes to the empty word, exactly as the untyped field did.
impl Default for UsageKind {
    fn default() -> Self {
        Self::parse("")
    }
}

/// What a frontend has to answer before a turn can continue.
///
/// Like [`UsageKind`], a word this build does not name is kept rather than
/// dropped, so the public schema stays additive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "String", into = "String")]
pub enum InputKind {
    /// A structured question from `ask_user_question`.
    Question,
    /// A kind this build does not name.
    Other(UnnamedKind),
}

impl InputKind {
    /// Read a kind word, keeping one this build does not name.
    pub fn parse(value: &str) -> Self {
        match value {
            "question" => Self::Question,
            other => Self::Other(UnnamedKind(other.to_owned())),
        }
    }

    /// The word written for this kind.
    pub fn as_str(&self) -> &str {
        match self {
            Self::Question => "question",
            Self::Other(value) => value.as_str(),
        }
    }
}

impl From<String> for InputKind {
    fn from(value: String) -> Self {
        Self::parse(&value)
    }
}

impl From<InputKind> for String {
    fn from(kind: InputKind) -> Self {
        kind.as_str().to_owned()
    }
}

/// Everything the agent loop and the tools publish about a turn.
///
/// These variants are the public, versioned JSONL schema the headless renderers
/// write, so keep tag and field names stable and additive. Frontend-only state —
/// queue, pending images, restored transcript, and display progress — travels on the
/// frontend's own bus type instead, so adding a screen feature never changes
/// this schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    TurnStarted {
        turn: u64,
    },
    ModelStarted {
        model: String,
        step: u32,
    },
    /// Display-only reasoning text from the provider. It is journaled as its
    /// own display-only record for transcript replay, but never inserted into
    /// the conversation or sent back to a provider.
    ReasoningDelta {
        text: String,
    },
    TextDelta {
        text: String,
    },
    TextCompleted {
        text: String,
    },
    ToolCallStarted {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<String>,
        tool: String,
        arguments: serde_json::Value,
    },
    /// Display-only output captured while a tool is still running. It is never
    /// journaled; the final `ToolResult` remains authoritative.
    ToolProgress {
        call_id: String,
        chunk: String,
        truncated: bool,
    },
    ToolResult {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_call_id: Option<String>,
        /// Bounded nested arguments, so a member view can recover a missed start.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        nested_arguments: Option<serde_json::Value>,
        tool: String,
        status: ToolStatus,
        content: String,
        truncated: bool,
        /// The managed process this result started, when the tool launched one.
        /// A frontend can bind later display-only progress to the same card.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        process_id: Option<String>,
        /// Images the tool returned, stored in session-owned storage. A frontend
        /// renders them under the card; the model sees them through the request
        /// the transport builds.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageInput>,
    },
    /// A user-authored message that entered the conversation. Emitted after the
    /// journal append so every frontend can echo it exactly once.
    UserMessage {
        text: String,
        source: UserMessageSource,
        /// Identity of the delivery that produced this message, when another
        /// agent or the user delivered it. A view uses it to recognize the
        /// journal record it already has instead of matching the text.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery_id: Option<String>,
        /// Images submitted with this message. A frontend uses them to render
        /// the transcript block.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ImageInput>,
    },
    /// A child agent started. The dashboard counts it from here.
    AgentSpawned {
        agent: String,
        role: String,
        isolation: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<String>,
    },
    /// One event produced by a child agent, wrapped so a frontend can attribute
    /// it without the root transcript absorbing the child's output.
    AgentEvent {
        agent: String,
        event: Box<AgentEvent>,
    },
    /// A child agent stopped, with the report its parent received.
    AgentFinished {
        agent: String,
        role: String,
        status: ChildStatus,
        summary: String,
        steps: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        worktree: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        elapsed_ms: u64,
    },
    /// A member's lifecycle state changed.
    ///
    /// Display only: the report of the turn that caused the change travels as
    /// [`AgentEvent::AgentFinished`], and this only says what the member is
    /// doing now.
    MemberState {
        agent: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        status: ChildStatus,
        /// Waiting for a concurrency slot.
        #[serde(default)]
        queued: bool,
    },
    /// A member was removed. Its journal, worktree, and branch stay on disk.
    MemberRemoved {
        agent: String,
    },
    /// A member's model changed for its next turn.
    MemberModel {
        agent: String,
        model: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_effort: Option<String>,
    },
    /// A completion notice entered the parent's conversation.
    AgentNoticeDelivered {
        agent: String,
    },
    /// A background-process notice entered the conversation.
    ProcessNoticeDelivered {
        process_id: String,
    },
    /// The task graph changed. Emitted after the journal append.
    TaskChanged {
        id: String,
        title: String,
        state: TaskState,
        blocked: bool,
    },
    ProcessStarted {
        process_id: String,
        command: String,
    },
    ProcessStatus {
        process_id: String,
        state: ProcessState,
        exit_code: Option<i32>,
    },
    UsageRecorded {
        #[serde(default)]
        request_id: String,
        model: String,
        #[serde(default)]
        agent: String,
        #[serde(default)]
        kind: UsageKind,
        input_tokens: Option<u64>,
        output_tokens: Option<u64>,
        cost_usd: Option<String>,
        generation_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_write_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_tokens: Option<u64>,
    },
    Warning {
        message: String,
    },
    CompactionStarted {
        estimated_tokens: u64,
        context_limit: u64,
    },
    CompactionFinished {
        covered_messages: usize,
        summary_chars: usize,
    },
    PlanPresented {
        plan: String,
    },
    TurnFinished {
        turn: u64,
        reason: TurnFinishReason,
    },
    Error {
        message: String,
    },
    InputRequired {
        kind: InputKind,
        detail: String,
    },
    /// A swarm board post. Emitted after the journal append, so a resumed
    /// session and a live one see the same posts in the same order.
    BoardPosted {
        swarm: String,
        id: u64,
        /// When the board numbered the post, in unix milliseconds.
        at_ms: u64,
        from: String,
        to: Vec<String>,
        text: String,
        done: bool,
    },
    SwarmStarted {
        name: String,
        budget_usd: String,
    },
    /// The coordinator marked the swarm done; members may still be working.
    SwarmDone {
        name: String,
    },
    SwarmFinished {
        name: String,
        spent_usd: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        integration_branch: Option<String>,
    },
    SwarmBudget {
        name: String,
        budget_usd: String,
        spent_usd: String,
        exhausted: bool,
    },
    /// A headless run ended, written once and last.
    ///
    /// Only a run that opened a swarm writes it: a plain `dx run` is unchanged,
    /// so a consumer reads the reason here instead of inferring it from the exit
    /// code, and the swarm's figures travel with it.
    RunFinished {
        /// `done`, `quiescent`, `budget_exhausted`, `input_required`,
        /// `interrupted`, or `failed`.
        stop_reason: String,
        swarm: SwarmSummary,
    },
}

/// Where a headless run's swarm stood when the run ended, as published on
/// [`AgentEvent::RunFinished`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmSummary {
    pub name: String,
    pub phase: SwarmPhase,
    pub budget_usd: String,
    pub spent_usd: String,
}

/// An event with the position it holds in its run's stream.
///
/// Delivery order is sequence order: a consumer that reads this stream sees
/// `seq` strictly increase, so a number is never published after a larger one.
/// Numbers are not necessarily contiguous — [`EventEmitter::next_seq`] reserves
/// a position for a message carried on another channel — but every gap belongs
/// to a message that was handed out, never to one that overtook its neighbour.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SequencedEvent {
    pub seq: u64,
    pub event: AgentEvent,
}

pub type ProviderFailureSender =
    mpsc::UnboundedSender<(u64, &'static str, crate::error::ProviderFailure)>;

/// Where a producer publishes one event.
///
/// Publication is awaitable so a bounded transport can make producers wait for
/// capacity instead of dropping or blocking a runtime worker. `failure` is the
/// provider failure paired with an error event; it travels beside the event and
/// is never serialized into [`AgentEvent`]. Returning `false` means cancellation
/// interrupted the wait or the receiver went away.
#[async_trait]
pub trait EventSink: Send + Sync {
    async fn publish(
        &self,
        event: AgentEvent,
        failure: Option<(&'static str, crate::error::ProviderFailure)>,
        cancel: &CancellationToken,
    ) -> bool;

    /// Publish a session-wide notification without member event nesting.
    ///
    /// Accounting notifications such as swarm budget changes and exhaustion
    /// board posts belong at the top of the session stream even when they are
    /// raised by a member. A nested sink overrides this to bypass its wrapper.
    async fn publish_notification(&self, event: AgentEvent, cancel: &CancellationToken) -> bool {
        self.publish(event, None, cancel).await
    }
}

/// The queue one legacy run's events are published to, and the counter that
/// numbers them.
///
/// Both live behind one lock so taking a position and enqueuing the message are
/// a single step; taken separately, two producers could enqueue out of order and
/// a consumer relying on `seq` would be wrong.
#[derive(Debug)]
struct Stream {
    sender: mpsc::UnboundedSender<SequencedEvent>,
    next_seq: u64,
}

/// A legacy unbounded sink over [`Stream`].
///
/// It exists so a caller holding an [`EventEmitter`] can still wrap its output
/// without going through a relay channel. New application transports implement
/// [`EventSink`] directly with bounded capacity.
#[derive(Debug)]
struct LegacySink {
    stream: Arc<Mutex<Stream>>,
}

#[async_trait]
impl EventSink for LegacySink {
    async fn publish(
        &self,
        event: AgentEvent,
        _failure: Option<(&'static str, crate::error::ProviderFailure)>,
        _cancel: &CancellationToken,
    ) -> bool {
        let mut stream = self
            .stream
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let seq = stream.next_seq;
        stream.next_seq += 1;

        stream.sender.send(SequencedEvent { seq, event }).is_ok()
    }
}

/// One record delivered by [`BoundedEventSink`].
///
/// Failure metadata is kept beside its event for direct engine tests and is
/// never part of the serialized [`AgentEvent`].
#[derive(Debug, Clone, PartialEq)]
pub struct BoundedEvent {
    pub seq: u64,
    pub event: AgentEvent,
    pub failure: Option<(&'static str, crate::error::ProviderFailure)>,
}

/// A bounded sink for direct engine tests.
///
/// Production sessions use the application publisher; this is the core-only
/// equivalent that keeps capacity and sequence assignment together so tests can
/// exercise real backpressure and cancellation without a frontend.
#[derive(Debug)]
pub struct BoundedEventSink {
    sender: mpsc::Sender<BoundedEvent>,
    next_seq: Mutex<u64>,
}

impl BoundedEventSink {
    /// Create a bounded sink and its receiver.
    ///
    /// # Panics
    ///
    /// Panics when `capacity` is zero, like [`mpsc::channel`].
    pub fn new(capacity: usize) -> (Arc<Self>, mpsc::Receiver<BoundedEvent>) {
        let (sender, receiver) = mpsc::channel(capacity);

        (
            Arc::new(Self {
                sender,
                next_seq: Mutex::new(1),
            }),
            receiver,
        )
    }

    /// Build an emitter scoped to `cancel` over this sink.
    pub fn emitter(self: &Arc<Self>, cancel: CancellationToken) -> EventEmitter {
        EventEmitter::from_sink(Arc::clone(self) as Arc<dyn EventSink>, cancel)
    }
}

#[async_trait]
impl EventSink for BoundedEventSink {
    async fn publish(
        &self,
        event: AgentEvent,
        failure: Option<(&'static str, crate::error::ProviderFailure)>,
        cancel: &CancellationToken,
    ) -> bool {
        let permit = tokio::select! {
            biased;
            () = cancel.cancelled() => return false,
            permit = self.sender.reserve() => match permit {
                Ok(permit) => permit,
                Err(_) => return false,
            },
        };

        let mut next = self
            .next_seq
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let seq = *next;
        *next += 1;

        permit.send(BoundedEvent {
            seq,
            event,
            failure,
        });
        true
    }
}

/// Producer side of the event stream.
///
/// Cloning shares the stream's counter and queue, so a reporter handed to a
/// running tool publishes into the same ordered sequence.
///
/// The legacy [`EventEmitter::channel`] constructor is unbounded and remains
/// only for unmigrated consumers; new publication uses [`EventEmitter::from_sink`]
/// with an awaiting [`EventSink`]. No unbounded queue is placed in front of a
/// bounded sink.
#[derive(Clone)]
pub struct EventEmitter {
    backend: Backend,
    cancel: CancellationToken,
    failure_route: Option<&'static str>,
}

#[derive(Clone)]
enum Backend {
    Sink(Arc<dyn EventSink>),
    Legacy {
        stream: Arc<Mutex<Stream>>,
        provider_failures: Option<ProviderFailureSender>,
    },
}

impl std::fmt::Debug for EventEmitter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventEmitter")
            .field("sink", &self.is_scoped_sink())
            .field("cancelled", &self.cancel.is_cancelled())
            .finish_non_exhaustive()
    }
}

impl EventEmitter {
    /// Legacy unbounded channel constructor.
    ///
    /// Kept for consumers not yet migrated to the bounded publisher; its sender
    /// is synchronous apart from the async method signature and it supports
    /// [`EventEmitter::next_seq`] for a stamped side channel.
    pub fn channel() -> (Self, mpsc::UnboundedReceiver<SequencedEvent>) {
        let (sender, receiver) = mpsc::unbounded_channel();

        (
            Self {
                backend: Backend::Legacy {
                    stream: Arc::new(Mutex::new(Stream {
                        sender,
                        next_seq: 1,
                    })),
                    provider_failures: None,
                },
                cancel: CancellationToken::new(),
                failure_route: None,
            },
            receiver,
        )
    }

    /// Build an emitter over a bounded or application sink, scoped to `cancel`.
    pub fn from_sink(sink: Arc<dyn EventSink>, cancel: CancellationToken) -> Self {
        Self {
            backend: Backend::Sink(sink),
            cancel,
            failure_route: None,
        }
    }

    /// A copy of this emitter with its own cancellation scope.
    ///
    /// The sink and failure route stay shared; cancellation interrupts a wait
    /// for capacity in this scope without affecting another producer.
    pub fn scoped(&self, cancel: CancellationToken) -> Self {
        let mut emitter = self.clone();
        emitter.cancel = cancel;
        emitter
    }

    /// Attach the route named in provider-failure metadata for this scope.
    pub fn with_failure_route(&self, route: &'static str) -> Self {
        let mut emitter = self.clone();
        emitter.failure_route = Some(route);
        emitter
    }

    /// The sink this emitter publishes through.
    ///
    /// A legacy emitter yields a thin adapter over the same stream so wrapping
    /// publication does not need an intermediate unbounded channel.
    pub fn sink(&self) -> Arc<dyn EventSink> {
        match &self.backend {
            Backend::Sink(sink) => Arc::clone(sink),
            Backend::Legacy { stream, .. } => Arc::new(LegacySink {
                stream: Arc::clone(stream),
            }),
        }
    }

    /// Whether this emitter uses a scoped awaiting sink.
    fn is_scoped_sink(&self) -> bool {
        matches!(self.backend, Backend::Sink(_))
    }

    /// Allocate the next position in a legacy run's stream without publishing
    /// an event.
    ///
    /// Only the legacy channel supports this; a bounded publisher assigns a
    /// number together with the committed event so cancellation cannot strand
    /// one.
    pub fn next_seq(&self) -> u64 {
        match &self.backend {
            Backend::Legacy { stream, .. } => {
                let mut stream = stream.lock().unwrap_or_else(|poison| poison.into_inner());
                let seq = stream.next_seq;
                stream.next_seq += 1;
                seq
            }
            Backend::Sink(_) => {
                panic!("next_seq is only available on the legacy event channel")
            }
        }
    }

    /// Send an event. Returns `false` when the consumer has gone away or
    /// cancellation interrupted a blocked publication.
    pub async fn send(&self, event: AgentEvent) -> bool {
        match &self.backend {
            Backend::Sink(sink) => sink.publish(event, None, &self.cancel).await,
            Backend::Legacy { stream, .. } => {
                let mut stream = stream.lock().unwrap_or_else(|poison| poison.into_inner());
                let seq = stream.next_seq;
                stream.next_seq += 1;

                stream.sender.send(SequencedEvent { seq, event }).is_ok()
            }
        }
    }

    /// Send a session-wide notification, bypassing member event nesting.
    ///
    /// The emitter's cancellation scope still applies: a full stream cannot
    /// hold a notification past cancellation. Member sinks publish this event
    /// at the top of the session stream while their own events stay nested.
    pub async fn send_notification(&self, event: AgentEvent) -> bool {
        match &self.backend {
            Backend::Sink(sink) => sink.publish_notification(event, &self.cancel).await,
            Backend::Legacy { stream, .. } => {
                let mut stream = stream.lock().unwrap_or_else(|poison| poison.into_inner());
                let seq = stream.next_seq;
                stream.next_seq += 1;

                stream.sender.send(SequencedEvent { seq, event }).is_ok()
            }
        }
    }

    /// A turn-local observer receives typed metadata before its matching error
    /// event. The event itself stays identical for headless and serialized readers.
    ///
    /// This side channel belongs to the legacy unbounded stream; a scoped sink
    /// receives the same route metadata on the error publication itself.
    pub fn with_provider_failures(
        &self,
        sender: ProviderFailureSender,
        route: &'static str,
    ) -> Self {
        let mut emitter = self.clone();
        emitter.failure_route = Some(route);

        if let Backend::Legacy {
            provider_failures, ..
        } = &mut emitter.backend
        {
            *provider_failures = Some(sender);
        }

        emitter
    }

    pub(crate) async fn send_turn_error(&self, error: &crate::AgentError) {
        let category = match error {
            crate::AgentError::Provider(error) => error.category(),
            _ => None,
        };

        match &self.backend {
            Backend::Sink(sink) => {
                let failure = self.failure_route.zip(category);
                let event = AgentEvent::Error {
                    message: error.to_string(),
                };

                let _ = sink.publish(event, failure, &self.cancel).await;
            }
            Backend::Legacy {
                stream,
                provider_failures,
            } => {
                // The failure travels on its own channel and is matched to the
                // event by its number, so both are published under the one lock
                // that numbers it.
                let mut stream = stream.lock().unwrap_or_else(|poison| poison.into_inner());
                let seq = stream.next_seq;
                stream.next_seq += 1;

                if let (Some(category), Some(sender), Some(route)) =
                    (category, provider_failures.as_ref(), self.failure_route)
                {
                    let _ = sender.send((seq, route, category));
                }

                let _ = stream.sender.send(SequencedEvent {
                    seq,
                    event: AgentEvent::Error {
                        message: error.to_string(),
                    },
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::task::Poll;

    use futures_util::poll;

    use crate::AgentError;
    use crate::error::{ProviderError, ProviderFailure};

    const PRODUCERS: usize = 8;
    const PER_PRODUCER: usize = 250;
    const ROUNDS: usize = 20;

    fn event(index: usize) -> AgentEvent {
        AgentEvent::Warning {
            message: format!("event-{index}"),
        }
    }

    #[test]
    fn concurrent_producers_deliver_events_in_sequence_order() {
        for round in 0..ROUNDS {
            let (emitter, mut receiver) = EventEmitter::channel();
            let barrier = Arc::new(Barrier::new(PRODUCERS));

            let producers: Vec<_> = (0..PRODUCERS)
                .map(|producer| {
                    let emitter = emitter.clone();
                    let barrier = Arc::clone(&barrier);

                    std::thread::spawn(move || {
                        let runtime = tokio::runtime::Builder::new_current_thread()
                            .build()
                            .expect("test runtime");

                        barrier.wait();

                        for index in 0..PER_PRODUCER {
                            runtime.block_on(emitter.send(AgentEvent::Warning {
                                message: format!("{producer}:{index}"),
                            }));
                        }
                    })
                })
                .collect();

            for producer in producers {
                producer.join().expect("producer thread");
            }

            let mut expected = 1;

            while let Ok(event) = receiver.try_recv() {
                assert_eq!(
                    event.seq, expected,
                    "round {round}: producer delivered {} after {expected}",
                    event.seq
                );
                expected += 1;
            }

            assert_eq!(
                expected,
                (PRODUCERS * PER_PRODUCER + 1) as u64,
                "round {round}: every event reached the consumer"
            );
        }
    }

    #[tokio::test]
    async fn bounded_publication_stalled_producer_resumes_in_order() {
        let (sink, mut receiver) = BoundedEventSink::new(1);
        let emitter = sink.emitter(CancellationToken::new());

        assert!(emitter.send(event(1)).await, "first event takes the slot");

        let mut second = Box::pin(emitter.send(event(2)));
        assert!(matches!(poll!(second.as_mut()), Poll::Pending));

        let first = receiver.recv().await.expect("first record");
        assert_eq!(first.seq, 1);
        assert_eq!(first.event, event(1));

        assert!(matches!(poll!(second.as_mut()), Poll::Ready(true)));

        let second = receiver.recv().await.expect("second record");
        assert_eq!(second.seq, 2);
        assert_eq!(second.event, event(2));

        assert!(emitter.send(event(3)).await);
        let third = receiver.recv().await.expect("third record");
        assert_eq!(third.seq, 3);
        assert_eq!(third.event, event(3));
    }

    #[tokio::test]
    async fn bounded_publication_cancellation_interrupts_blocked_reserve_without_gap() {
        let (sink, mut receiver) = BoundedEventSink::new(1);
        let emitter = sink.emitter(CancellationToken::new());

        assert!(emitter.send(event(1)).await);

        let cancel = CancellationToken::new();
        let mut blocked = Box::pin(sink.publish(
            event(2),
            Some(("route", ProviderFailure::QuotaExhausted)),
            &cancel,
        ));
        assert!(matches!(poll!(blocked.as_mut()), Poll::Pending));

        cancel.cancel();
        assert!(matches!(poll!(blocked.as_mut()), Poll::Ready(false)));

        let first = receiver.recv().await.expect("first record");
        assert_eq!(first.seq, 1);

        assert!(emitter.send(event(3)).await);
        let second = receiver.recv().await.expect("second record");
        assert_eq!(
            second.seq, 2,
            "cancelled reserve must not consume a sequence number"
        );
        assert_eq!(second.event, event(3));
    }

    #[tokio::test]
    async fn bounded_publication_dropped_receiver_releases_all_senders() {
        let (sink, receiver) = BoundedEventSink::new(1);
        let first = sink.emitter(CancellationToken::new());
        let second = sink.emitter(CancellationToken::new());

        assert!(first.send(event(1)).await);

        let cancel = CancellationToken::new();
        let mut blocked = Box::pin(second.send(event(2)));
        assert!(matches!(poll!(blocked.as_mut()), Poll::Pending));

        drop(receiver);

        assert!(matches!(poll!(blocked.as_mut()), Poll::Ready(false)));
        assert!(!first.send(event(3)).await);
        assert!(!second.send(event(4)).await);
        assert!(!sink.publish(event(5), None, &cancel).await);
    }

    #[tokio::test]
    async fn bounded_publication_concurrent_failure_and_tool_progress_retain_identities() {
        let (sink, mut receiver) = BoundedEventSink::new(1);
        let failures = sink
            .emitter(CancellationToken::new())
            .with_failure_route("test-route");
        let progress = sink.emitter(CancellationToken::new());
        let categories = [
            ProviderFailure::QuotaExhausted,
            ProviderFailure::CreditsExhausted,
            ProviderFailure::PolicyBlocked,
            ProviderFailure::ContextOverflow,
        ];

        let error_task = tokio::spawn(async move {
            for index in 0..8_usize {
                let error = AgentError::Provider(
                    ProviderError::Other(format!("failure-{index}"))
                        .classified(Some(categories[index % categories.len()])),
                );

                failures.send_turn_error(&error).await;
            }
        });
        let progress_task = tokio::spawn(async move {
            for index in 0..8_usize {
                assert!(
                    progress
                        .send(AgentEvent::ToolProgress {
                            call_id: "call-1".to_owned(),
                            chunk: format!("chunk-{index}"),
                            truncated: false,
                        })
                        .await
                );
            }
        });

        let mut seen_errors = 0;
        let mut seen_progress = 0;
        let mut expected_seq = 1;

        for _ in 0..16 {
            let record = receiver.recv().await.expect("record");
            assert_eq!(record.seq, expected_seq);
            expected_seq += 1;

            match record.event {
                AgentEvent::Error { message } => {
                    let failure = record.failure.expect("failure metadata beside its error");
                    assert_eq!(failure.0, "test-route");
                    let index = message
                        .strip_prefix("failure-")
                        .and_then(|value| value.parse::<usize>().ok())
                        .expect("failure identity");
                    assert_eq!(failure.1, categories[index % categories.len()]);
                    seen_errors += 1;
                }
                AgentEvent::ToolProgress { chunk, .. } => {
                    assert!(
                        record.failure.is_none(),
                        "progress carries no failure metadata"
                    );
                    assert!(chunk.starts_with("chunk-"), "{chunk}");
                    seen_progress += 1;
                }
                other => panic!("unexpected event {other:?}"),
            }
        }

        error_task.await.expect("failure producer");
        progress_task.await.expect("progress producer");
        assert_eq!(seen_errors, 8);
        assert_eq!(seen_progress, 8);
        assert_eq!(expected_seq, 17);
    }
}
