use std::collections::{BTreeMap, HashSet, VecDeque};
mod codemode_broker;

use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use tokio::time::Instant;

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::Instrument;

use crate::compaction::{
    CompactionAccounting, CompactionError, CompactionOutput, CompactionStatus, ContextCompactor,
};
use crate::content::Content;
use crate::context::{
    ContextBudget, Projection, estimate_messages, estimate_projected_with_tools, estimate_tokens,
    estimate_tools,
};
use crate::continuation::Continuation;
use crate::error::{AgentError, ProviderError};
use crate::event::{AgentEvent, EventEmitter, PendingSteer, SkillActivation};
use crate::journal::{AgentJournal, CompactionRecord, ModelAttempt, NullJournal, UsageRecord};
use crate::message::{Conversation, Message};
use crate::metrics::{
    MeasurementContext, MeasurementV1, MetricsSink, Purpose, RequestTracker, ToolMeasurement,
    json_byte_len, unix_seconds,
};
use crate::notice::Notice;
use crate::policy::{Decision, Mode, Policy};
use crate::prompt::{compose_system, conditional_tools_section};
use crate::provider::{
    CachePolicy, FinishReason, Provider, ProviderEvent, ProviderRequest, ReasoningEffort,
    ReasoningProfile,
};
use crate::subagent::{AgentId, AgentRegistry};
use crate::tool::{
    Availability, Tool, ToolCall, ToolContext, ToolError, ToolRegistry, ToolResult, ToolSpec,
    ToolStatus,
};
use crate::tool_search::{self, Activation, SearchScope};
use crate::usage::Usage;

/// The base system prompt the agent sends.
///
/// A root session carries one prompt per mode and follows the committed policy;
/// a child carries a fixed prompt because its identity and role must survive any
/// later mode change.
#[derive(Debug, Clone)]
pub enum SystemPrompts {
    Fixed(String),
    ByMode { coding: String, plan: String },
}

/// The selected model together with every limit and capability that must move
/// with it.
///
/// The compaction percentage is already resolved for this model by the caller;
/// the configuration it was resolved from stays outside the agent. Replacing
/// the whole profile is what stops one model's window, budget, capabilities, or
/// threshold from surviving a switch to another model.
#[derive(Debug, Clone)]
pub struct AgentModelProfile {
    pub model: String,
    pub context_limit: Option<u64>,
    pub max_output_tokens: Option<u32>,
    pub compaction_threshold_percent: Option<u8>,
    pub supports_images: Option<bool>,
    pub supports_reasoning: Option<bool>,
    pub supports_parallel_tool_calls: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub keep_recent_tokens: u64,
    pub background_compaction: bool,
    pub model: AgentModelProfile,
    pub system_prompts: SystemPrompts,
    /// Per-turn model step limit. `None` means a turn is unbounded and only
    /// ends through a finish reason, input, a mode change, cancellation, or an
    /// error.
    pub max_steps: Option<u32>,
    pub agent_id: String,
    /// Unique per run; keeps request IDs distinct across resumed sessions.
    pub request_namespace: String,
    /// The conversation this agent is recording into.
    ///
    /// Providers that need a stable per-conversation identifier on the wire use
    /// this; an empty string means the session has not been allocated yet.
    pub session_id: String,
    /// The local session whose journal and metrics sidecar own this agent's
    /// records. For a child this is the root session, never the wire id.
    pub owning_session_id: String,
    /// One guidance line per conditional tool, keyed by tool name.
    ///
    /// Conditional tools are not in the static `<tools>` section, so the
    /// request that offers one appends the guidance here. A missing entry falls
    /// back to the first sentence of the tool's spec description.
    pub conditional_guidance: Arc<BTreeMap<String, String>>,
}

impl AgentConfig {
    pub fn new(model: impl Into<String>, system: impl Into<String>) -> Self {
        Self {
            keep_recent_tokens: crate::context::COMPACTION_KEEP_RECENT_TOKENS,
            background_compaction: false,
            model: AgentModelProfile {
                model: model.into(),
                context_limit: None,
                max_output_tokens: None,
                compaction_threshold_percent: None,
                supports_images: None,
                supports_reasoning: None,
                supports_parallel_tool_calls: None,
            },
            system_prompts: SystemPrompts::Fixed(system.into()),
            max_steps: None,
            agent_id: "root".to_owned(),
            request_namespace: "run".to_owned(),
            session_id: String::new(),
            owning_session_id: String::new(),
            conditional_guidance: Arc::new(BTreeMap::new()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnFinish {
    Stop,
    Length,
    MaxSteps,
    InputRequired,
    PlanPresented,
    ModeChanged,
}

impl TurnFinish {
    pub fn label(self) -> &'static str {
        TurnFinishReason::from(self).as_str()
    }
}

/// Why a turn ended, as published on [`AgentEvent::TurnFinished`].
///
/// [`TurnFinish`] covers the way a turn ends on its own; a turn can also end
/// cancelled or in error, which only the event reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnFinishReason {
    Stop,
    Length,
    MaxSteps,
    InputRequired,
    PlanPresented,
    ModeChanged,
    /// The turn was cancelled before it finished.
    Cancelled,
    /// The turn was stopped at a step boundary, after the step it was in and
    /// before its next request. This is a deliberate stop, not a failure.
    Stopped,
    /// The turn ended with an error.
    Error,
}

impl TurnFinishReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
            Self::MaxSteps => "max_steps",
            Self::InputRequired => "input_required",
            Self::PlanPresented => "plan_presented",
            Self::ModeChanged => "mode_changed",
            Self::Cancelled => "cancelled",
            Self::Stopped => "stopped",
            Self::Error => "error",
        }
    }
}

impl From<TurnFinish> for TurnFinishReason {
    fn from(finish: TurnFinish) -> Self {
        match finish {
            TurnFinish::Stop => Self::Stop,
            TurnFinish::Length => Self::Length,
            TurnFinish::MaxSteps => Self::MaxSteps,
            TurnFinish::InputRequired => Self::InputRequired,
            TurnFinish::PlanPresented => Self::PlanPresented,
            TurnFinish::ModeChanged => Self::ModeChanged,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnOutcome {
    pub steps: u32,
    pub finish: TurnFinish,
}

/// Outcome of an explicit, forced compaction request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompactionOutcome {
    /// Older messages were summarized and a projection was committed.
    Compacted,
    /// No safe compactable prefix existed; nothing changed.
    NothingToCompact,
    /// A checkpoint would not reduce estimated input.
    NoSavings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModeRequest {
    None,
    Coding,
    Plan,
}

impl ModeRequest {
    fn from_raw(value: u8) -> Self {
        match value {
            1 => Self::Coding,
            2 => Self::Plan,
            _ => Self::None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct UsageBaseline {
    /// Number of raw conversation messages covered by the measured request.
    message_index: usize,
    tokens: u64,
    prefix_tokens: u64,
}

/// One model step: what its stream produced and how it ended.
struct StepOutput {
    text: String,
    calls: Vec<ToolCall>,
    continuation: Option<Continuation>,
    finish: FinishReason,
    /// Provider-reported context size, the baseline for the next estimate.
    context_tokens: Option<u64>,
}

/// What dispatching one assistant message's tool calls decided about the turn.
///
/// A batch can produce more than one closing condition — a plan presented
/// before a call that then needs user input, a cancel whose remaining markers
/// also failed to journal — so the variants are ranked by the precedence the
/// turn applies: the journal failure wins over a cancel, which wins over a
/// presented plan, which wins over a mode change, which wins over a steer,
/// which wins over an input request.
#[derive(Debug)]
enum BatchOutcome {
    /// Every call finished; the turn asks the model again.
    Continue,
    /// A steer is waiting; it is delivered before the next model step.
    Steered,
    /// A call needed a user answer, so the turn waits for the next prompt.
    InputRequired,
    /// `present_plan` produced a plan, which ends the turn.
    PlanPresented { plan: Option<String> },
    /// The user changed the mode, so the batch stops at a call boundary.
    ModeChanged,
    /// The user cancelled the turn.
    Cancelled,
    /// The journal failed, so the turn ends in error once the batch is closed.
    Journal(AgentError),
}

impl BatchOutcome {
    /// Keep whichever of two closing conditions the turn reports first.
    fn escalate(self, other: Self) -> Self {
        if other.precedence() > self.precedence() {
            other
        } else {
            self
        }
    }

    /// The order the turn applies when a batch qualifies for several outcomes.
    fn precedence(&self) -> u8 {
        match self {
            Self::Continue => 0,
            Self::InputRequired => 1,
            Self::Steered => 2,
            Self::ModeChanged => 3,
            Self::PlanPresented { .. } => 4,
            Self::Cancelled => 5,
            Self::Journal(_) => 6,
        }
    }
}

/// One closed batch: every call of the assistant message is answered.
struct BatchDispatch {
    results: Vec<ToolResult>,
    outcome: BatchOutcome,
}

/// Why a batch stopped before its remaining calls.
#[derive(Clone, Copy)]
enum BatchStop {
    /// The user cancelled the turn while a call was running.
    Cancelled,
    /// The user changed the mode before a call started.
    ModeBeforeCall,
    /// The user changed the mode after the current call finished.
    ModeAfterCall,
}

impl BatchStop {
    fn outcome(self) -> BatchOutcome {
        match self {
            Self::Cancelled => BatchOutcome::Cancelled,
            Self::ModeBeforeCall | Self::ModeAfterCall => BatchOutcome::ModeChanged,
        }
    }

    fn reason(self) -> &'static str {
        match self {
            Self::Cancelled => "not executed: the turn was cancelled",
            Self::ModeBeforeCall => {
                "not executed: the user changed the mode before this call started"
            }
            Self::ModeAfterCall => {
                "not executed: the user changed the mode after the current call finished"
            }
        }
    }
}

/// Whether a compaction pass was triggered automatically or requested explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompactionMode<'a> {
    Automatic,
    Manual(&'a str),
}

type CompactionResult = Result<(CompactionOutput, usize), AgentError>;

// Owned by one agent. Changing the route, session, projection or request settings invalidates it.
struct Preparation {
    /// Only the suffix from `covered` onward, so a speculative snapshot never
    /// copies an already summarized prefix.
    snapshot: Arc<Vec<Message>>,
    covered: usize,
    end: usize,
    replace: usize,
    started: std::time::Instant,
    task: tokio::task::JoinHandle<CompactionResult>,
    cancel: Option<tokio_util::sync::DropGuard>,
    compactor: Arc<dyn ContextCompactor>,
}

/// Key for a no-savings skip. It names the conversation and its revision
/// instead of retaining a copy of every message.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SkippedCompaction {
    conversation: u64,
    revision: u64,
    focus: String,
}

/// One compaction pass: the model that summarizes, the slice of the conversation
/// it summarizes, and how its requests are identified.
struct CompactionJob<'a> {
    config: &'a AgentConfig,
    compactor: &'a dyn ContextCompactor,
    /// Messages starting at absolute index `base`.
    messages: &'a [Message],
    base: usize,
    previous: Option<&'a Projection>,
    covered: usize,
    replace: usize,
    focus: &'a str,
    request_prefix: &'a str,
    limit: u64,
    accounting: &'a dyn CompactionAccounting,
    cancel: &'a CancellationToken,
}

#[allow(clippy::too_many_arguments)]
fn render_projection(
    history: &[Message],
    previous: Option<&Projection>,
    tool_tokens: u64,
    system_tokens: u64,
    covered: usize,
    replace: usize,
    read_through: usize,
    summary: &str,
    elapsed_ms: u64,
    limit: u64,
    reserve: u64,
) -> (Projection, u64, u64) {
    let estimate = |projection: Option<&Projection>| {
        estimate_projected_with_tools(history, projection, tool_tokens, system_tokens)
    };
    let before = estimate(previous);
    let cut_index = covered + replace;
    let mut projection = Projection {
        summary: summary.to_owned(),
        covered_messages: cut_index,
        checkpoint: Some(crate::context::Checkpoint {
            before,
            after: 0,
            replaced: replace,
            read: read_through.saturating_sub(covered),
            retained: history.len().saturating_sub(cut_index),
            user_positions: Vec::new(),
            summary_chars: summary.chars().count(),
            elapsed_ms,
        }),
    };
    let base = estimate(Some(&projection));
    let available = limit.saturating_sub(reserve);
    let mut room = (available / 4).min(20_000).min(
        before
            .min(available)
            .saturating_sub(base.saturating_add(32)),
    );
    let meta = projection.checkpoint.as_mut().expect("new checkpoint");
    for (i, message) in history[..cut_index.min(history.len())]
        .iter()
        .enumerate()
        .rev()
    {
        if let Some(user) = crate::context::historical_user(message) {
            let size = crate::context::estimate_message(&user);
            if size <= room {
                meta.user_positions.push(i);
                room -= size;
            }
        }
    }
    meta.user_positions.reverse();
    let after = estimate(Some(&projection));
    projection
        .checkpoint
        .as_mut()
        .expect("new checkpoint")
        .after = after;
    (projection, before, after)
}

/// Journals the compaction work as it runs.
///
/// A summarize request is a billable model request, so its attempt and the usage
/// it reports are recorded through the same journal hooks a turn uses, before
/// the projection exists. A failed or cancelled compaction then still leaves the
/// billable attempts behind, and none of them is repeated.
struct JournalCompactionAccounting<'a> {
    journal: &'a dyn AgentJournal,
    events: &'a EventEmitter,
    measurement: MeasurementContext,
    turn: Option<u64>,
}

#[async_trait]
impl<'a> CompactionAccounting for JournalCompactionAccounting<'a> {
    async fn record_attempt(
        &self,
        attempt: &ModelAttempt,
    ) -> Result<(), crate::journal::JournalError> {
        self.journal.record_model_attempt(attempt).await?;

        // The attempt is durable before the request it accounts for can be
        // billed, the same barrier a turn's model request crosses.
        self.journal.sync().await
    }

    async fn record_usage(&self, usage: &UsageRecord) -> Result<(), crate::journal::JournalError> {
        let notifications = self.journal.record_usage(usage).await?;

        for event in notifications {
            self.events.send_notification(event).await;
        }

        self.events.send(AgentEvent::from(usage)).await;

        Ok(())
    }

    fn request_metrics(&self, attempt: &ModelAttempt) -> Option<Arc<RequestTracker>> {
        Some(self.measurement.start_request(
            attempt.request_id.clone(),
            attempt.model.clone(),
            Purpose::Compaction,
            self.turn,
            None,
        ))
    }
}

/// Drives one conversation turn: request, stream, gate, dispatch, repeat.
///
/// The loop never retries a tool call. A call that already has a recorded result
/// is refused, and a call interrupted mid-flight is reported as indeterminate,
/// so a crash, cancellation, or resumed turn cannot repeat a side effect.
pub struct Agent {
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    activation: Mutex<Activation>,
    policy: Policy,
    config: AgentConfig,
    context: ToolContext,
    turns: AtomicU64,
    /// Turn number of the turn in flight, or zero between turns.
    active_turn: AtomicU64,
    /// Reasoning blocks committed in the turn in flight, including whitespace
    /// blocks that are dropped from the journal but keep later block ids stable.
    reasoning_blocks: AtomicU64,
    /// Model steps taken by the turn in flight or by the one that just ended.
    ///
    /// An interrupted turn reports no [`TurnOutcome`], so this is the only place
    /// a runtime can read how much work the cancel cut off.
    steps: AtomicU32,
    compactions: AtomicU64,
    preparation: Mutex<Option<Preparation>>,
    /// Cancelled preparation tasks kept only so their accounting settles and
    /// shutdown can collect errors without the turn path awaiting them.
    settling: Mutex<Vec<tokio::task::JoinHandle<CompactionResult>>>,
    preparation_error: Mutex<Option<String>>,
    skipped: Mutex<Option<SkippedCompaction>>,
    journal: Arc<dyn AgentJournal>,
    metrics_sink: Option<Arc<dyn MetricsSink>>,
    compactor: Option<Arc<dyn ContextCompactor>>,
    compaction_status: Arc<CompactionStatus>,
    wake_registry: Option<AgentRegistry>,
    projection: Mutex<Option<Projection>>,
    /// Provider-reported request size for the newest assistant message.
    usage_baseline: Mutex<Option<UsageBaseline>>,
    steering: Steering,
    requested_mode: AtomicU8,
    mode_requested: tokio::sync::Notify,
    codemode_runner: Option<Arc<dyn crate::codemode::Runner>>,
    /// Hard wall for one script, including slot waiting and nested calls.
    ///
    /// Shell work is the reason this is longer than a model step: a nested
    /// `bash` may legitimately run for minutes, and the value is configuration,
    /// not a security boundary.
    codemode_timeout: std::time::Duration,
    /// A real switch waiting to be announced in the next request built.
    mode_change: Mutex<Option<(Mode, Mode)>>,
    warned_unknown_images: AtomicBool,
    reasoning_effort: Mutex<ReasoningEffort>,
    /// The levels the selected model offers and their provider values.
    reasoning_profile: ReasoningProfile,
    /// Ends the turn in flight at its next step boundary.
    ///
    /// Set by a runtime that has to stop a member without cutting off the tool
    /// it is running: the tool finishes and records its result, and the turn
    /// stops before the next model request. Read at every step boundary.
    soft_stop: Mutex<Option<CancellationToken>>,
    /// What the running turn has sent, readable while it owns the conversation.
    ///
    /// A side question asked mid-turn needs the messages the turn is using, but
    /// the turn borrows the conversation exclusively. The turn publishes a copy
    /// per step instead, which is what makes `/btw` answerable while streaming.
    snapshot: Option<ConversationSnapshot>,
}

/// One message a running turn takes at its next step boundary.
///
/// It carries text that always runs and at most one board notice, exactly like a
/// member's buffered input: a wake that arrives as the turn ends is moved back
/// into the inbox, and the notice must stay droppable without taking the text
/// with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SteerInput {
    pub(crate) text: String,
    /// The newest board post this message carries, when it carries a notice.
    pub(crate) notice: Option<(u64, String)>,
    /// The text was delivered to a member by another agent or the user, not
    /// typed into the conversation it is reaching.
    pub(crate) delivered: bool,
    /// The prepared skill this message carries, when the user explicitly
    /// activated one.
    pub(crate) skill: Option<SkillActivation>,
}

impl SteerInput {
    /// The messages the turn receives: the board notice, then the text.
    ///
    /// A blank steer is only a wake-up signal used to interrupt a turn, so it
    /// carries no user message and is not one. The notice and the text stay
    /// apart because a notice followed by steer text in one message parses as
    /// neither: the envelope rejects anything after its closing tag, so the
    /// display would fall back to the raw escaped XML.
    #[cfg(test)]
    pub(crate) fn messages(&self) -> Vec<String> {
        let mut messages = Vec::with_capacity(2);

        if let Some((_, notice)) = &self.notice {
            messages.push(notice.clone());
        }

        if !self.text.trim().is_empty() {
            messages.push(self.text.clone());
        }

        messages
    }

    /// The newest board post this message carries.
    pub(crate) fn notice_upto(&self) -> Option<u64> {
        self.notice.as_ref().map(|(upto, _)| *upto)
    }

    /// Flatten this input into the messages it delivers, preserving skill
    /// metadata on the text message only.
    pub(crate) fn pending_steers(self) -> Vec<PendingSteer> {
        let mut entries = Vec::with_capacity(2);

        if let Some((_, notice)) = self.notice {
            entries.push(PendingSteer {
                text: notice,
                skill: None,
            });
        }

        if !self.text.trim().is_empty() {
            entries.push(PendingSteer {
                text: self.text,
                skill: self.skill,
            });
        }

        entries
    }
}

/// The input queue of a running turn.
///
/// The root's `Ctrl-Q` steering and a member's mid-turn wake share this queue:
/// [`Agent::run`] drains it after the current step's tool calls and before the
/// next request, so a message reaches the model without interrupting a tool.
/// Cloning shares the queue, which is how a runtime hands a member's live turn
/// more input through [`Agent::steering_handle`].
#[derive(Debug, Clone, Default)]
pub struct Steering {
    queue: Arc<Mutex<VecDeque<SteerInput>>>,
    /// The newest board post a delivered mid-turn notice carried.
    ///
    /// A member's persisted read cursor moves when its turn ends, so this
    /// watermark is what keeps a post the running turn already holds out of a
    /// second notice rendered while that turn is still working.
    delivered_board: Arc<AtomicU64>,
}

impl Steering {
    /// Hand the running turn a message at its next step boundary.
    pub(crate) fn push(&self, text: impl Into<String>) {
        let text = text.into();

        // An empty steer is only a wake-up signal used to interrupt a turn; it
        // carries no user message and must not appear in the transcript.
        if text.trim().is_empty() {
            return;
        }

        self.enqueue(SteerInput {
            text,
            notice: None,
            delivered: false,
            skill: None,
        });
    }

    /// Hand the running turn a message delivered to it by another agent or the
    /// user, which is how a member receives one mid-turn.
    pub(crate) fn push_delivered(&self, text: impl Into<String>) {
        let text = text.into();

        if text.trim().is_empty() {
            return;
        }

        self.enqueue(SteerInput {
            text,
            notice: None,
            delivered: true,
            skill: None,
        });
    }

    /// Hand the running turn one prepared skill message at its next step
    /// boundary. The prompt is authoritative; the activation is the typed
    /// invocation and its admission binding.
    pub(crate) fn push_skill(&self, text: impl Into<String>, skill: SkillActivation) {
        self.push_skill_with(None, text, false, skill);
    }

    /// Hand the running turn one prepared skill message together with an
    /// optional board notice and delivery marker, as a member wake can carry.
    pub(crate) fn push_skill_with(
        &self,
        notice: Option<(u64, String)>,
        text: impl Into<String>,
        delivered: bool,
        skill: SkillActivation,
    ) {
        let text = text.into();

        if text.trim().is_empty() {
            return;
        }

        let mut queue = self.queue();

        if let Some((upto, _)) = &notice {
            drop_notices_upto_locked(&mut queue, *upto);
        }

        queue.push_back(SteerInput {
            text,
            notice,
            delivered,
            skill: Some(skill),
        });
    }

    /// Hand the running turn a board notice it has not been given yet.
    pub(crate) fn push_board(&self, notice: String, upto: u64) {
        let mut queue = self.queue();

        // The newest notice is rendered from the same read cursor, so it already
        // carries every post an earlier undelivered notice does — whether that
        // earlier notice stood alone or rode with steer text. Replacing it keeps
        // the same post from appearing twice in one request while preserving
        // every steer message in arrival order.
        drop_notices_upto_locked(&mut queue, upto);
        queue.push_back(SteerInput {
            text: String::new(),
            notice: Some((upto, notice)),
            delivered: false,
            skill: None,
        });
    }

    /// Hand the running turn a board notice followed by a message that always
    /// runs, which is how a steer to a working member carries the posts it owes.
    pub(crate) fn push_board_message(&self, notice: String, upto: u64, message: String) {
        let mut queue = self.queue();

        drop_notices_upto_locked(&mut queue, upto);
        queue.push_back(SteerInput {
            text: message,
            notice: Some((upto, notice)),
            delivered: false,
            skill: None,
        });
    }

    /// The delivered counterpart of [`Self::push_board_message`].
    pub(crate) fn push_delivered_board_message(&self, notice: String, upto: u64, message: String) {
        let mut queue = self.queue();

        drop_notices_upto_locked(&mut queue, upto);
        queue.push_back(SteerInput {
            text: message,
            notice: Some((upto, notice)),
            delivered: true,
            skill: None,
        });
    }

    fn enqueue(&self, input: SteerInput) {
        self.queue().push_back(input);
    }

    fn queue(&self) -> std::sync::MutexGuard<'_, VecDeque<SteerInput>> {
        self.queue
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn has_pending(&self) -> bool {
        !self.queue().is_empty()
    }

    pub(crate) fn drain(&self) -> Vec<SteerInput> {
        self.queue().drain(..).collect()
    }

    fn pop_front(&self) -> Option<SteerInput> {
        self.queue().pop_front()
    }

    fn push_front(&self, input: SteerInput) {
        self.queue().push_front(input);
    }

    /// Drop the queued notices that carry no post newer than `upto`.
    ///
    /// A member that reads the board itself mid-turn has already been shown
    /// those posts, so handing its queued notice over at the step boundary
    /// would show them a second time in the same turn. A steer message that
    /// rode with the notice still runs.
    pub(crate) fn drop_notices_upto(&self, upto: u64) {
        let mut queue = self.queue();

        drop_notices_upto_locked(&mut queue, upto);
    }

    /// The newest board post a delivered mid-turn notice carried.
    pub(crate) fn delivered_board(&self) -> u64 {
        self.delivered_board.load(Ordering::SeqCst)
    }

    /// Record that the running turn was handed the notice carrying `upto`.
    pub(crate) fn mark_delivered_board(&self, upto: u64) {
        self.delivered_board.fetch_max(upto, Ordering::SeqCst);
    }
}

/// Strip queued board notices no newer than `upto`, dropping notice-only entries
/// while keeping every steer message intact.
fn drop_notices_upto_locked(queue: &mut VecDeque<SteerInput>, upto: u64) {
    queue.retain_mut(|input| {
        if input.notice_upto().is_some_and(|queued| queued <= upto) {
            input.notice = None;
        }

        input.notice.is_some() || !input.text.trim().is_empty()
    });
}

/// The messages the running turn has sent, readable while it owns the
/// conversation.
///
/// Cloning shares the cell, so a resumed session keeps publishing into the same
/// one. `publish` is called once per model step, at dispatch, and `read` clones
/// the `Arc` rather than the messages.
#[derive(Clone, Default)]
pub struct ConversationSnapshot(Arc<Mutex<Option<Arc<PublishedSnapshot>>>>);

/// What a turn published for its current step.
///
/// The projection travels with the messages: a compaction between the publish
/// and a side question must not pair a newer summary with an older message
/// list.
struct PublishedSnapshot {
    messages: Arc<Vec<Message>>,
    projection: Option<Projection>,
}

impl ConversationSnapshot {
    /// Replace the published messages with what the turn is about to send.
    ///
    /// The turn publishes the very list its request carries, so a model step
    /// builds the projection once and a side question costs no copy.
    pub fn publish(&self, messages: Arc<Vec<Message>>, projection: Option<Projection>) {
        *self.0.lock().unwrap_or_else(|poison| poison.into_inner()) =
            Some(Arc::new(PublishedSnapshot {
                messages,
                projection,
            }));
    }

    /// Forget what a previous turn published.
    ///
    /// Called when a turn starts, so a new conversation never answers a side
    /// question from the conversation it replaced.
    pub fn clear(&self) {
        *self.0.lock().unwrap_or_else(|poison| poison.into_inner()) = None;
    }

    /// The newest published messages, or `None` before the turn's first step.
    pub fn read(&self) -> Option<Arc<Vec<Message>>> {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .map(|published| Arc::clone(&published.messages))
    }

    /// The messages and the projection summary they were built with.
    fn published(&self) -> Option<(Arc<Vec<Message>>, Option<Projection>)> {
        self.0
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .map(|published| {
                (
                    Arc::clone(&published.messages),
                    published.projection.clone(),
                )
            })
    }
}

impl Agent {
    /// Stage the required inputs and any optional startup wiring.
    ///
    /// A value not staged this way starts with its default: a null journal, no
    /// compactor, projection, or codemode runner, the default codemode wall,
    /// and default reasoning. Live reconfiguration still goes through the
    /// setters on the built agent.
    pub fn builder(
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        policy: Policy,
        config: AgentConfig,
        context: ToolContext,
    ) -> AgentBuilder {
        AgentBuilder {
            provider,
            tools,
            policy,
            config,
            context,
            codemode_runner: None,
            codemode_timeout: crate::codemode::DEFAULT_TIMEOUT,
            journal: Arc::new(NullJournal),
            metrics_sink: None,
            compactor: None,
            compaction_status: Arc::new(CompactionStatus::new()),
            wake_registry: None,
            projection: None,
            reasoning: (ReasoningEffort::Default, ReasoningProfile::unknown()),
        }
    }

    pub fn new(
        provider: Arc<dyn Provider>,
        tools: Arc<ToolRegistry>,
        policy: Policy,
        config: AgentConfig,
        context: ToolContext,
    ) -> Self {
        Self::builder(provider, tools, policy, config, context).build()
    }

    /// Arm (or disarm) the turn's step-boundary stop.
    ///
    /// A runtime sets this before `run` for the turn it is about to start; the
    /// token is observed between steps, never inside a tool.
    pub fn set_soft_stop(&self, stop: Option<CancellationToken>) {
        *self
            .soft_stop
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = stop;
    }

    /// The model steps the turn in flight — or the turn that just ended — ran.
    ///
    /// Read after a turn ended in error: an outcome only exists for a turn that
    /// finished, and the step count is what tells a reader how much work the
    /// interruption cut off.
    pub fn steps_taken(&self) -> u32 {
        self.steps.load(Ordering::Relaxed)
    }

    /// Whether the turn was asked to stop before its next step.
    fn soft_stopped(&self) -> bool {
        self.soft_stop
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }

    /// Publish what the running turn sends into `snapshot`, so a side question
    /// can read it while the turn owns the conversation.
    pub fn set_snapshot(&mut self, snapshot: ConversationSnapshot) {
        self.snapshot = Some(snapshot);
    }

    /// The provider this agent was built with.
    ///
    /// A side question streams from the same provider outside the agent loop,
    /// which owns the conversation and journals every message.
    pub fn provider(&self) -> Arc<dyn Provider> {
        Arc::clone(&self.provider)
    }

    /// A no-tool request carrying `conversation` plus `question`.
    ///
    /// Side questions never carry tools, so they cannot mutate anything in
    /// either mode and need no policy gate. They also never consume the pending
    /// mode-change notice: that belongs to the next real turn.
    pub fn side_request(&self, conversation: &Conversation, question: &str) -> ProviderRequest {
        let projection = self.projection();
        let mut messages =
            Arc::unwrap_or_clone(Self::request_messages(conversation, projection.as_ref()));

        messages.push(side_question(question));

        let system = compose_system(
            self.system_prompt(),
            None,
            "",
            projection.as_ref().map(Projection::prompt).as_deref(),
        );

        self.build_side_request(system, messages)
    }

    /// The same request, built from what a running turn last published.
    ///
    /// `None` before the turn has sent its first request: there is nothing to
    /// answer from yet.
    pub fn side_request_snapshot(&self, question: &str) -> Option<ProviderRequest> {
        let (published, projection) = self.snapshot.as_ref()?.published()?;
        let mut messages = Arc::unwrap_or_clone(published);

        messages.push(side_question(question));

        let system = compose_system(
            self.system_prompt(),
            None,
            "",
            projection.as_ref().map(Projection::prompt).as_deref(),
        );

        Some(self.build_side_request(system, messages))
    }

    fn build_side_request(&self, system: String, messages: Vec<Message>) -> ProviderRequest {
        let reasoning = self.reasoning_profile.clamp(self.reasoning_effort());

        ProviderRequest {
            model: self.config.model.model.clone(),
            system,
            // A side answer is a derived request even on the route that produced
            // the state, so the opaque payload never travels with it.
            messages: Arc::new(
                messages
                    .into_iter()
                    .filter_map(Message::without_continuation)
                    .collect::<Vec<_>>(),
            ),
            tools: Vec::new(),
            supports_parallel_tool_calls: self.config.model.supports_parallel_tool_calls,
            max_output_tokens: self.config.model.max_output_tokens,
            reasoning,
            reasoning_value: self.reasoning_profile.provider_value(reasoning),
            session_id: Some(self.config.session_id.clone()).filter(|id| !id.is_empty()),
            cache_policy: CachePolicy::Default,
            measurement: None,
            automatic_retries: true,
        }
    }

    /// Build a transient keep-alive request that matches the active session's
    /// prompt prefix byte-for-byte (system prompt, conditional tools, offered
    /// tool schemas, projected conversation messages, continuation state,
    /// reasoning, and session id), with one trailing user message appended.
    ///
    /// Unlike `request_system`, any pending mode-change notice is peeked rather
    /// than consumed so the next real turn still delivers it.
    pub fn warming_request(&self, conversation: &Conversation, prompt: &str) -> ProviderRequest {
        let caller = AgentId::new(self.config.agent_id.clone());
        let projection = self.projection();
        let mut messages =
            Arc::unwrap_or_clone(Self::request_messages(conversation, projection.as_ref()));

        messages.push(Message::user_text(prompt));

        let notice = self
            .peek_mode_change()
            .and_then(|(previous, mode)| crate::policy::mode_change_section(previous, mode));
        let (tools, conditional) = self.offered_tools(&caller);
        let system = compose_system(
            self.system_prompt(),
            notice.as_deref(),
            &conditional,
            projection.as_ref().map(Projection::prompt).as_deref(),
        );
        let reasoning = self.reasoning_profile.clamp(self.reasoning_effort());

        ProviderRequest {
            model: self.config.model.model.clone(),
            system,
            messages: Arc::new(messages),
            tools,
            supports_parallel_tool_calls: self.config.model.supports_parallel_tool_calls,
            max_output_tokens: self.config.model.max_output_tokens,
            reasoning,
            reasoning_value: self.reasoning_profile.provider_value(reasoning),
            session_id: Some(self.config.session_id.clone()).filter(|id| !id.is_empty()),
            cache_policy: CachePolicy::Default,
            measurement: None,
            automatic_retries: true,
        }
    }

    pub fn config(&self) -> &AgentConfig {
        &self.config
    }

    /// The active base system prompt, selected from the committed policy mode.
    pub fn system_prompt(&self) -> &str {
        match &self.config.system_prompts {
            SystemPrompts::Fixed(system) => system,
            SystemPrompts::ByMode { coding, plan } => match self.policy.mode() {
                Mode::Coding => coding,
                Mode::Plan => plan,
            },
        }
    }

    /// The tool names in the live registry, in sorted order.
    ///
    /// This is the registry's contents, not what the next request offers: a
    /// conditional tool is present here while its condition is false. Exposed
    /// for tests and diagnostics that have to prove a configured tool was
    /// withheld rather than merely unused.
    pub fn tool_names(&self) -> Vec<&str> {
        self.tools.names()
    }

    /// Replace the tool registry at a turn boundary.
    ///
    /// The driver calls this while no turn is running, before the first
    /// request, when discovery settled after the session was built. Replacing
    /// mid-turn would change the advertised tool list under a request that is
    /// already in flight.
    pub fn set_tools(&mut self, tools: Arc<ToolRegistry>) {
        self.invalidate_checkpoint();
        self.tools = tools;
        self.reset_discovery();
    }

    fn reset_discovery(&mut self) {
        self.activation = Mutex::default();
    }

    pub fn policy(&self) -> Policy {
        self.policy
    }

    /// The tool context this agent dispatches with.
    ///
    /// Exposed so a caller can verify what a child inherited — the sandbox, the
    /// limits, and any environment additions — without rebuilding it.
    pub fn tool_context(&self) -> &ToolContext {
        &self.context
    }

    pub fn set_journal(&mut self, journal: Arc<dyn AgentJournal>) {
        self.invalidate_checkpoint();
        self.journal = journal;
    }

    /// Replace the local measurement sink at a session or turn boundary.
    pub fn set_metrics_sink(&mut self, sink: Option<Arc<dyn MetricsSink>>) {
        self.metrics_sink = sink;
    }

    /// Set the local session whose journal and metrics own this agent's records.
    pub fn set_owning_session_id(&mut self, session_id: impl Into<String>) {
        self.invalidate_checkpoint();
        self.config.owning_session_id = session_id.into();
    }

    /// The owning identity and optional sink used to start measurement records.
    ///
    /// The owning session is carried explicitly rather than inferred from the
    /// provider wire session id, which for a child is `<root>-<agent>`.
    pub fn measurement_context(&self) -> MeasurementContext {
        let session = self.config.owning_session_id.clone();
        let root = (!session.is_empty()).then(|| session.clone());

        MeasurementContext::new(
            self.metrics_sink.clone(),
            session,
            root,
            self.config.agent_id.clone(),
        )
    }

    fn current_turn(&self) -> Option<u64> {
        let turn = self.turns.load(Ordering::Relaxed);

        (turn > 0).then_some(turn)
    }

    /// Resume turn numbering after the last turn a restored journal recorded.
    ///
    /// A resumed conversation must not reuse occurrence identity from the
    /// turns it continues from, so the next turn follows the highest recorded.
    pub fn resume_after_turn(&self, last_turn: u64) {
        self.turns.fetch_max(last_turn, Ordering::Relaxed);
    }

    /// Replace the provider used for the next request.
    ///
    /// The agent keeps no provider state beyond the handle, so a credential
    /// change never needs a rebuild of the running agent.
    pub fn set_provider(&mut self, provider: Arc<dyn Provider>) {
        self.invalidate_checkpoint();
        self.provider = provider;
    }

    pub fn set_compactor(&mut self, compactor: Arc<dyn ContextCompactor>) {
        self.invalidate_checkpoint();
        self.compactor = Some(compactor);
    }

    /// Shared state reporting whether this agent is running a compaction pass.
    pub fn compaction_status(&self) -> Arc<CompactionStatus> {
        Arc::clone(&self.compaction_status)
    }

    /// Whether a compaction pass is in flight for this agent.
    pub fn is_compacting(&self) -> bool {
        self.compaction_status.is_active()
    }

    pub fn set_projection(&self, projection: Option<Projection>) {
        self.invalidate_checkpoint();
        *self
            .projection
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = projection;
        self.clear_usage_baseline();
    }

    pub fn projection(&self) -> Option<Projection> {
        self.projection
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// Compact older history immediately, ignoring the automatic threshold.
    ///
    /// Emits the same [`AgentEvent::CompactionStarted`] and
    /// [`AgentEvent::CompactionFinished`] events as an automatic pass and syncs
    /// the journal before reporting success.
    pub async fn compact_now(
        &self,
        conversation: &Conversation,
        events: &EventEmitter,
        cancel: &CancellationToken,
    ) -> Result<CompactionOutcome, AgentError> {
        self.compact_focused(conversation, events, cancel, "").await
    }

    pub async fn compact_focused(
        &self,
        conversation: &Conversation,
        events: &EventEmitter,
        cancel: &CancellationToken,
        focus: &str,
    ) -> Result<CompactionOutcome, AgentError> {
        let caller = AgentId::new(self.config.agent_id.clone());
        let (tool_specs, conditional) = self.offered_tools(&caller);
        let system_for_estimate = format!("{}{}", self.system_prompt(), conditional);
        let tool_tokens = estimate_tools(&tool_specs);
        let system_tokens = estimate_tokens(&system_for_estimate);

        self.compact_with(
            conversation,
            tool_tokens,
            system_tokens,
            events,
            cancel,
            CompactionMode::Manual(focus.trim()),
        )
        .await
    }

    /// Replace the model profile: name, limits, capabilities, and the
    /// compaction percentage already resolved for that model.
    ///
    /// The whole value is replaced so nothing from a previous model survives a
    /// switch. A model that does not advertise reasoning drops a non-default
    /// effort back to `default`; the returned message explains the reset so the
    /// frontend can surface it.
    pub fn set_model_profile(&mut self, profile: AgentModelProfile) -> Option<String> {
        self.invalidate_checkpoint();
        self.config.model = profile;
        self.warned_unknown_images.store(false, Ordering::Relaxed);
        self.clear_usage_baseline();

        if self.config.model.supports_reasoning == Some(false)
            && self.reasoning_effort() != ReasoningEffort::Default
        {
            self.set_reasoning_effort(ReasoningEffort::Default);

            return Some(format!(
                "model `{}` does not advertise reasoning; reasoning effort was reset to default",
                self.config.model.model
            ));
        }

        None
    }

    pub fn model(&self) -> &str {
        &self.config.model.model
    }

    /// Point the agent at a different conversation.
    ///
    /// Providers that require a per-conversation identifier on the wire read it
    /// from every request, so a session switch must update it here.
    pub fn set_session_id(&mut self, session_id: impl Into<String>) {
        self.invalidate_checkpoint();
        self.config.session_id = session_id.into();
        self.reset_discovery();
        self.clear_usage_baseline();
    }

    /// Point request identities at a different session.
    ///
    /// Local request records keep their own namespace so a switch to another
    /// session cannot reuse ids that already named requests in this process.
    pub fn set_request_namespace(&mut self, namespace: impl Into<String>) {
        self.invalidate_checkpoint();
        self.config.request_namespace = namespace.into();
    }

    pub fn supports_reasoning(&self) -> Option<bool> {
        self.config.model.supports_reasoning
    }

    pub fn reasoning_effort(&self) -> ReasoningEffort {
        *self
            .reasoning_effort
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// Install the selected model's reasoning levels.
    ///
    /// A current effort the new model does not offer is clamped, so switching
    /// models never leaves an unsupported level selected. The returned message
    /// reports that clamp so the frontend can surface it.
    pub fn set_reasoning_profile(&mut self, profile: ReasoningProfile) -> Option<String> {
        self.invalidate_checkpoint();
        self.reasoning_profile = profile;

        let requested = self.reasoning_effort();
        let effective = self.reasoning_profile.clamp(requested);

        if effective == requested {
            return None;
        }

        self.set_reasoning_effort(effective);

        Some(format!(
            "model `{}` does not offer reasoning level `{}`; using `{}`",
            self.config.model.model,
            requested.label(),
            effective.label()
        ))
    }

    pub fn reasoning_profile(&self) -> &ReasoningProfile {
        &self.reasoning_profile
    }

    pub fn set_reasoning_effort(&self, effort: ReasoningEffort) {
        self.invalidate_checkpoint();
        *self
            .reasoning_effort
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = effort;
    }

    /// Apply the user's mode only at a turn boundary.
    ///
    /// This is the sync path used at startup and after resume: it changes the
    /// gate and the prompt but does not announce the change, because the
    /// conversation has no earlier mode to correct.
    pub fn set_mode(&mut self, mode: Mode) {
        self.invalidate_checkpoint();
        if self.policy.mode() != mode {
            self.reset_discovery();
        }
        self.policy.set_mode(mode);
        self.context.mode = mode;
        self.requested_mode.store(0, Ordering::SeqCst);
    }

    /// Replace both mode prompts at a turn boundary.
    ///
    /// The active prompt is derived from the committed policy mode, so a
    /// replacement takes effect for the next request without copying it into a
    /// cache. It is used when a deferred discovery step rebuilds the prompts
    /// from a wider tool list.
    pub fn set_system_prompts(&mut self, coding: String, plan: String) {
        self.invalidate_checkpoint();
        self.config.system_prompts = SystemPrompts::ByMode { coding, plan };
    }

    /// Apply a user-initiated switch and announce it in the next request.
    ///
    /// The notice names both modes so the model never has to read the live mode
    /// from an older message. It is consumed when the next request is built,
    /// even if that request fails; the mode section itself stays authoritative.
    pub fn switch_mode(&mut self, mode: Mode) {
        let previous = self.policy.mode();

        self.set_mode(mode);

        if previous == mode {
            return;
        }

        *self
            .mode_change
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some((previous, mode));
    }

    fn peek_mode_change(&self) -> Option<(Mode, Mode)> {
        *self
            .mode_change
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn take_mode_change(&self) -> Option<(Mode, Mode)> {
        self.mode_change
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take()
    }

    /// Take one request-boundary snapshot for the schemas, tool guidance, and
    /// context estimate. Visibility has no effect on known-name dispatch.
    fn offered_tools(&self, caller: &AgentId) -> (Vec<ToolSpec>, String) {
        let lazy = self.tools.lazy_mcp();
        let active = self
            .activation
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut specs = Vec::new();
        let mut lines = String::new();
        let mut searchable = false;
        let mut search = None;

        for (name, tool) in self.tools.iter() {
            let availability = tool.availability(caller);
            if matches!(availability, Availability::Unavailable(_)) {
                continue;
            }

            if name == crate::codemode::NAME && !self.codemode_available(caller) {
                continue;
            }

            if name == tool_search::NAME {
                if lazy && self.policy.mode_denial(tool).is_none() {
                    search = Some((specs.len(), tool.spec()));
                }
                continue;
            }

            let deferred = lazy && tool.schema_deferred();
            if deferred {
                if self.policy.mode_denial(tool).is_some() {
                    continue;
                }

                searchable = true;
                if !active.contains(name) {
                    continue;
                }
            }

            let spec = tool.spec();
            if !deferred && availability == Availability::Offered {
                self.add_tool_guidance(&spec, &mut lines);
            }

            specs.push(spec);
        }

        if searchable && let Some((index, spec)) = search {
            self.add_tool_guidance(&spec, &mut lines);
            specs.insert(index, spec);
        }

        (specs, conditional_tools_section(&lines))
    }

    fn add_tool_guidance(&self, spec: &ToolSpec, lines: &mut String) {
        let fallback;
        let guidance = match self.config.conditional_guidance.get(&spec.name) {
            Some(guidance) => guidance.as_str(),
            None => {
                fallback = first_sentence(&spec.description);
                fallback.as_str()
            }
        };

        lines.push_str("\n- `");
        lines.push_str(&spec.name);
        lines.push_str("`: ");
        lines.push_str(guidance);
    }

    fn searchable_tools<'a>(&'a self, caller: &'a AgentId) -> impl Iterator<Item = &'a dyn Tool> {
        let lazy = self.tools.lazy_mcp();
        self.tools.iter().filter_map(move |(_, tool)| {
            (lazy
                && tool.schema_deferred()
                && !matches!(tool.availability(caller), Availability::Unavailable(_))
                && self.policy.mode_denial(tool).is_none())
            .then_some(tool)
        })
    }

    fn search_scope(&self, caller: &AgentId) -> Option<SearchScope> {
        SearchScope::new(self.searchable_tools(caller).map(Tool::spec))
    }

    /// Ask the running turn to stop dispatching at the next safe boundary.
    pub fn request_mode(&self, mode: Mode) {
        self.requested_mode.store(
            match mode {
                Mode::Coding => 1,
                Mode::Plan => 2,
            },
            Ordering::SeqCst,
        );
        self.mode_requested.notify_one();
    }

    pub fn has_pending_mode_request(&self) -> bool {
        self.requested_mode() != ModeRequest::None
    }

    pub fn steer(&self, text: impl Into<String>) {
        self.steering.push(text);
    }

    /// Queue one prepared skill for the running turn's next step boundary.
    pub fn steer_skill(&self, text: impl Into<String>, skill: SkillActivation) {
        self.steering.push_skill(text, skill);
    }

    /// A handle that hands this agent's running turn more input at its next
    /// step boundary.
    ///
    /// A member runtime shares it with the registry, which is how a wake that
    /// arrives mid-turn reaches the turn instead of waiting for the next one.
    pub fn steering_handle(&self) -> Steering {
        self.steering.clone()
    }

    /// The newest board post a delivered mid-turn notice carried.
    ///
    /// A member runtime moves its read cursor up to this when the turn ends, so
    /// a post the running turn was handed is not delivered again later.
    pub fn delivered_board(&self) -> u64 {
        self.steering.delivered_board()
    }

    /// Whether a mid-turn steer is waiting to be delivered.
    pub fn has_pending_steering(&self) -> bool {
        self.steering.has_pending()
    }

    fn has_steering(&self) -> bool {
        self.has_pending_steering()
    }

    fn take_steering(&self) -> Vec<SteerInput> {
        self.steering.drain()
    }

    /// Drain steering that arrived after the turn reached its final boundary.
    /// The driver turns these into follow-up prompts rather than losing them.
    pub fn take_pending_steering(&self) -> Vec<String> {
        self.take_pending_steering_entries()
            .into_iter()
            .map(|entry| entry.text)
            .collect()
    }

    /// Drain late steering with its skill metadata intact.
    pub fn take_pending_steering_entries(&self) -> Vec<PendingSteer> {
        self.take_steering()
            .into_iter()
            .flat_map(SteerInput::pending_steers)
            .collect()
    }

    /// Commit a notice without publishing it. A session actor uses this
    /// boundary to acknowledge admission before announcing committed notices.
    pub async fn record_notice(
        &self,
        notice: &Notice,
        conversation: &mut Conversation,
    ) -> Result<(), AgentError> {
        let text = notice.render();
        let message = Message::user_text(text);

        self.journal
            .record_message(&message)
            .await
            .map_err(|error| AgentError::Journal(error.0))?;
        conversation.push_at_turn(message, self.active_turn.load(Ordering::Relaxed));

        Ok(())
    }

    fn requested_mode(&self) -> ModeRequest {
        ModeRequest::from_raw(self.requested_mode.load(Ordering::SeqCst))
    }

    pub async fn run(
        &self,
        conversation: &mut Conversation,
        events: &EventEmitter,
        cancel: &CancellationToken,
    ) -> Result<TurnOutcome, AgentError> {
        // What a previous turn published belongs to the conversation being
        // replaced. A new turn renews it only when its own first request is
        // dispatched.
        if let Some(snapshot) = &self.snapshot {
            snapshot.clear();
        }

        let turn = self.turns.fetch_add(1, Ordering::Relaxed) + 1;

        self.active_turn.store(turn, Ordering::Relaxed);
        self.reasoning_blocks.store(0, Ordering::Relaxed);
        self.journal.begin_turn(turn);
        self.steps.store(0, Ordering::Relaxed);

        events.send(AgentEvent::TurnStarted { turn }).await;

        let started = Instant::now();
        let namespace = self.config.request_namespace.as_str();
        tracing::info!(namespace, turn, "turn started");

        let outcome = self.run_inner(conversation, events, cancel, turn).await;
        let outcome = self.settle_turn(outcome).await;
        let reason = match &outcome {
            Ok(outcome) => TurnFinishReason::from(outcome.finish),
            Err(AgentError::Cancelled) => TurnFinishReason::Cancelled,
            // A soft stop is a deliberate pause, not a failure the user should
            // read as an error: it is announced by its own reason.
            Err(AgentError::Stopped) => TurnFinishReason::Stopped,
            Err(error) => {
                events.send_turn_error(error).await;
                TurnFinishReason::Error
            }
        };

        tracing::info!(
            namespace,
            turn,
            reason = reason.as_str(),
            elapsed_ms = started.elapsed().as_millis(),
            "turn finished"
        );
        events.send(AgentEvent::TurnFinished { turn, reason }).await;
        self.journal.end_turn(turn);
        self.active_turn.store(0, Ordering::Relaxed);
        if self.config.background_compaction
            && matches!(&outcome,Ok(result) if result.finish == TurnFinish::Stop)
            && !cancel.is_cancelled()
        {
            self.prepare_checkpoint(conversation, events).await;
        }
        outcome
    }

    /// Make the turn's records durable before it is reported finished.
    ///
    /// The step boundary covers every step but the last, whose records — the
    /// final assistant message and its usage — are still only in the page
    /// cache. A cancelled or failed turn flushes here too, so what it managed to
    /// record stays readable after a crash.
    async fn settle_turn(
        &self,
        outcome: Result<TurnOutcome, AgentError>,
    ) -> Result<TurnOutcome, AgentError> {
        let result = match self.journal.sync().await {
            Ok(()) => outcome,
            // A turn whose records cannot be flushed never happened: report the
            // failure instead of work a crash could erase. A journal failure
            // outranks a cancellation or provider error from the same turn.
            Err(sync) => match outcome {
                Ok(_) => Err(AgentError::Journal(sync.0)),
                Err(error) => Err(AgentError::Journal(format!(
                    "{}; the turn had already ended with {}",
                    sync.0,
                    error.diagnostic()
                ))),
            },
        };

        crate::metrics::flush_sink(self.metrics_sink.clone()).await;

        result
    }

    async fn run_inner(
        &self,
        conversation: &mut Conversation,
        events: &EventEmitter,
        cancel: &CancellationToken,
        turn: u64,
    ) -> Result<TurnOutcome, AgentError> {
        let caller = AgentId::new(self.config.agent_id.clone());
        // Projections hide history from the provider, not from the ID check.
        let mut known_ids: HashSet<_> = conversation
            .messages()
            .iter()
            .flat_map(|message| {
                message
                    .tool_calls()
                    .map(|call| call.id.clone())
                    .chain(message.results().map(|result| result.call_id.clone()))
            })
            .collect();
        let mut step = 0;
        let mut overflow_recoveries = 0_u32;

        loop {
            if self
                .config
                .max_steps
                .is_some_and(|limit| step >= limit.max(1))
            {
                break;
            }

            // A soft stop ends the turn here and nowhere else: the step that
            // just ran is complete, its tool finished and was recorded, and no
            // request is billed for the next one.
            if self.soft_stopped() {
                return Err(AgentError::Stopped);
            }

            if self.requested_mode() != ModeRequest::None {
                return Ok(TurnOutcome {
                    steps: step,
                    finish: TurnFinish::ModeChanged,
                });
            }

            if self.has_steering() {
                self.deliver_steering(conversation, events).await?;
            }

            // The offered set and its prompt section are decided at each request
            // boundary: a tool whose condition became true during the previous
            // step joins this request instead of the next turn.
            let (tool_specs, conditional) = self.offered_tools(&caller);
            let system_for_estimate = format!("{}{}", self.system_prompt(), conditional);
            let system_estimate_tokens = estimate_tokens(&system_for_estimate);
            let tool_estimate_tokens = estimate_tools(&tool_specs);

            if self.should_compact(conversation, tool_estimate_tokens, system_estimate_tokens) {
                let started = Instant::now();
                let namespace = self.config.request_namespace.as_str();
                tracing::info!(namespace, turn, step, "compaction started");
                let result = self
                    .compact(
                        conversation,
                        tool_estimate_tokens,
                        system_estimate_tokens,
                        events,
                        cancel,
                    )
                    .await;
                let elapsed_ms = started.elapsed().as_millis();
                match &result {
                    Err(error) if !matches!(error, AgentError::Cancelled | AgentError::Stopped) => {
                        tracing::warn!(
                            namespace,
                            turn,
                            step,
                            elapsed_ms,
                            category = error.diagnostic(),
                            "compaction failed"
                        );
                    }
                    _ => tracing::info!(
                        namespace,
                        turn,
                        step,
                        elapsed_ms,
                        completed = result.is_ok(),
                        "compaction finished"
                    ),
                }
                result?;
            }

            // The budget a request carries starts from the model profile. A
            // provider overflow that compaction cannot fix lowers it for a
            // bounded retry, so a request rejected by `input + max_tokens >
            // window` still has a chance to run.
            let mut request_output_tokens = self.config.model.max_output_tokens;
            let mode_change = self
                .take_mode_change()
                .and_then(|(previous, mode)| crate::policy::mode_change_section(previous, mode));
            let (step_output, span, elapsed_ms) = loop {
                let projection = self.projection();
                let messages = Self::request_messages(conversation, projection.as_ref());

                self.check_image_support(&messages, events).await?;

                step += 1;

                self.steps.store(step, Ordering::Relaxed);

                let request_id = format!("{}-{}-{}", self.config.request_namespace, turn, step);
                let attempt = ModelAttempt {
                    request_id: request_id.clone(),
                    model: self.config.model.model.clone(),
                    agent: self.config.agent_id.clone(),
                    step,
                    max_output_tokens: request_output_tokens,
                    message_count: messages.len(),
                };

                self.journal
                    .record_model_attempt(&attempt)
                    .await
                    .map_err(|error| AgentError::Journal(error.0))?;

                // The step boundary: everything the previous step recorded, and
                // this attempt, is durable before the request can be billed.
                self.journal
                    .sync()
                    .await
                    .map_err(|error| AgentError::Journal(error.0))?;

                // Capture the same projection used to build these messages, so
                // a later compaction cannot pair a new summary with this older
                // list. The request below sends this very allocation.
                if let Some(snapshot) = &self.snapshot {
                    snapshot.publish(Arc::clone(&messages), projection.clone());
                }

                events
                    .send(AgentEvent::ModelStarted {
                        model: self.config.model.model.clone(),
                        step,
                    })
                    .await;

                let summary = projection.as_ref().map(Projection::prompt);
                let system = if mode_change.is_none() && summary.is_none() {
                    system_for_estimate.clone()
                } else {
                    compose_system(
                        self.system_prompt(),
                        mode_change.as_deref(),
                        &conditional,
                        summary.as_deref(),
                    )
                };
                let reasoning = self.reasoning_profile.clamp(self.reasoning_effort());
                let tracker = self.measurement_context().start_request(
                    request_id.clone(),
                    self.config.model.model.clone(),
                    Purpose::Turn,
                    Some(turn),
                    None,
                );
                let request = ProviderRequest {
                    model: self.config.model.model.clone(),
                    system,
                    messages,
                    tools: tool_specs.clone(),
                    supports_parallel_tool_calls: self.config.model.supports_parallel_tool_calls,
                    max_output_tokens: request_output_tokens,
                    reasoning,
                    reasoning_value: self.reasoning_profile.provider_value(reasoning),
                    session_id: Some(self.config.session_id.clone()).filter(|id| !id.is_empty()),
                    cache_policy: CachePolicy::Default,
                    measurement: Some(Arc::clone(&tracker)),
                    automatic_retries: true,
                };

                let started = Instant::now();
                let step_span = tracing::warn_span!("step", %request_id);
                tracing::debug!(parent: &step_span, messages = attempt.message_count, tools = request.tools.len(), "model request started");
                let result = self
                    .stream_step(request, &request_id, events, cancel, &tracker)
                    .instrument(step_span.clone())
                    .await;
                let elapsed_ms = started.elapsed().as_millis();

                match result {
                    Ok(output) => break (output, step_span, elapsed_ms),
                    Err(error) => {
                        if !matches!(error, AgentError::Cancelled | AgentError::Stopped) {
                            tracing::warn!(
                                parent: &step_span,
                                elapsed_ms,
                                status = error.upstream_status(),
                                category = error.diagnostic(),
                                "model request failed"
                            );
                        }

                        let overflow = matches!(
                            &error,
                            AgentError::Provider(provider) if provider.is_context_overflow()
                        );
                        let can_retry = overflow
                            && overflow_recoveries < MAX_CONTEXT_OVERFLOW_RECOVERIES
                            && self
                                .config
                                .max_steps
                                .is_none_or(|limit| step < limit.max(1))
                            && !cancel.is_cancelled();

                        if !can_retry {
                            if overflow {
                                return Err(AgentError::ContextOverflow(format!(
                                    "the provider rejected the request because it exceeded the model \
                                     context window ({error})"
                                )));
                            }

                            return Err(error);
                        }

                        overflow_recoveries += 1;
                        self.recover_context_overflow(
                            conversation,
                            tool_estimate_tokens,
                            system_estimate_tokens,
                            events,
                            cancel,
                            &mut request_output_tokens,
                            &error,
                        )
                        .await?;
                    }
                }
            };
            let StepOutput {
                text,
                calls,
                continuation,
                finish,
                context_tokens,
            } = step_output;

            if let Some(message) = invalid_batch(&calls, &finish, &mut known_ids) {
                tracing::warn!(parent: &span, elapsed_ms, category = "invalid_tool_batch", "model request failed");
                return Err(AgentError::Provider(ProviderError::MalformedStream(
                    message,
                )));
            }

            tracing::debug!(parent: &span, elapsed_ms, calls = calls.len(), "model request completed");

            if !text.is_empty() || !calls.is_empty() || continuation.is_some() {
                let mut content = Vec::new();

                if !text.is_empty() {
                    content.push(Content::text(text.clone()));
                }

                content.extend(calls.iter().cloned().map(Content::ToolCall));
                // A signature can ride a text part the model left empty, so the
                // response is recorded even when it has nothing else to show.
                content.extend(continuation.clone().map(Content::Continuation));
                let message = Message::assistant(content);

                self.journal
                    .record_message(&message)
                    .await
                    .map_err(|error| AgentError::Journal(error.0))?;
                conversation.push_at_turn(message, self.active_turn.load(Ordering::Relaxed));

                if !text.is_empty() {
                    events
                        .send(AgentEvent::TextCompleted { text: text.clone() })
                        .await;
                }
            }

            if let Some(tokens) = context_tokens {
                let prefix_tokens = tool_estimate_tokens.saturating_add(system_estimate_tokens);
                self.set_usage_baseline(conversation.len(), tokens, prefix_tokens);
            }

            if calls.is_empty() {
                if let Some(tag) = fabricated_markup(&text) {
                    events
                        .send(AgentEvent::Warning {
                            message: format!(
                                "the model wrote a `<{tag}>` block as text instead of calling a tool; \
                                 nothing was dispatched"
                            ),
                        })
                        .await;
                }

                if self.has_steering() {
                    self.deliver_steering(conversation, events).await?;

                    continue;
                }

                if self.requested_mode() != ModeRequest::None {
                    return Ok(TurnOutcome {
                        steps: step,
                        finish: TurnFinish::ModeChanged,
                    });
                }

                let turn_finish = match finish {
                    FinishReason::Length => TurnFinish::Length,
                    _ => TurnFinish::Stop,
                };

                return Ok(TurnOutcome {
                    steps: step,
                    finish: turn_finish,
                });
            }

            let batch = self
                .dispatch_batch(&calls, events, cancel)
                .instrument(span)
                .await;

            if let Some(finish) = self.close_batch(batch, conversation, events).await? {
                return Ok(TurnOutcome {
                    steps: step,
                    finish,
                });
            }
        }

        Ok(TurnOutcome {
            steps: step,
            finish: TurnFinish::MaxSteps,
        })
    }

    /// Dispatch one assistant message's tool calls and report what the batch
    /// decided about the turn.
    ///
    /// Every call either runs or is answered with an in-memory marker, and the
    /// batch is complete before the caller acts on the outcome: a provider
    /// rejects the next request when a tool call has no result. A dispatch
    /// intent is journaled before its call starts, and a call cancelled while
    /// running is indeterminate and never replayed.
    async fn dispatch_batch(
        &self,
        calls: &[ToolCall],
        events: &EventEmitter,
        cancel: &CancellationToken,
    ) -> BatchDispatch {
        let caller = AgentId::new(self.config.agent_id.clone());
        let mut results: Vec<ToolResult> = Vec::with_capacity(calls.len());
        let mut outcome = BatchOutcome::Continue;

        for (index, call) in calls.iter().enumerate() {
            if self.requested_mode() != ModeRequest::None {
                outcome = self
                    .stop_batch(
                        outcome,
                        BatchStop::ModeBeforeCall,
                        &calls[index..],
                        &mut results,
                        events,
                    )
                    .await;

                break;
            }

            events
                .send(AgentEvent::ToolCallStarted {
                    call_id: call.id.as_str().to_owned(),
                    tool: call.name.clone(),
                    arguments: call.arguments.clone(),
                    parent_call_id: None,
                })
                .await;

            let mut search_scope = None;
            let authorized = self.authorize_tool(call, &caller).and_then(|tool| {
                if call.name == tool_search::NAME {
                    search_scope = self.search_scope(&caller);
                    if search_scope.is_none() {
                        return Err(
                            "no eligible deferred tools are available for search".to_owned()
                        );
                    }
                }
                if call.name == crate::codemode::NAME && !self.codemode_available(&caller) {
                    return Err(
                        "no eligible codemode tools are available; use direct tool calls"
                            .to_owned(),
                    );
                }
                Ok(tool)
            });
            let tool = match authorized {
                Ok(tool) => tool,
                Err(reason) => {
                    tracing::warn!(index, "tool dispatch denied");
                    self.record_tool_observation(
                        call,
                        None,
                        false,
                        crate::metrics::Outcome::Denied,
                        None,
                        None,
                        None,
                        None,
                    );
                    let result = ToolResult::denied(call, reason);
                    if let Err(error) = self
                        .journal_result(result, None, &calls[index + 1..], &mut results, events)
                        .await
                    {
                        outcome = outcome.escalate(BatchOutcome::Journal(error));
                        break;
                    }
                    continue;
                }
            };

            if let Err(error) = self.sync_intent(call).await {
                // Neither this call nor the rest of the batch started.
                for unreached in &calls[index..] {
                    self.record_tool_observation(
                        unreached,
                        None,
                        false,
                        crate::metrics::Outcome::NotExecuted,
                        None,
                        None,
                        None,
                        None,
                    );
                }
                answer_unreached(&calls[index..], &mut results, journal_failed());
                outcome = outcome.escalate(BatchOutcome::Journal(error));
                break;
            }

            // Registry entries can come from external servers.
            let name = tool.metadata().filter(|meta| meta.log_name).map_or_else(
                || {
                    if crate::mcp_name::is_mcp_name(&call.name) {
                        "mcp"
                    } else {
                        "other"
                    }
                },
                |meta| meta.name,
            );
            let started = Instant::now();
            let started_wall = unix_seconds();
            tracing::debug!(index, tool = name, "tool dispatch started");

            let invocation = if call.name == crate::codemode::NAME {
                // The broker itself observes cancellation and mode changes.
                // Selecting cancellation outside it would drop its audit cleanup.
                match self.run_codemode(call, events, cancel).await {
                    Ok(result) => Invocation::plain(result),
                    Err(error) => {
                        let elapsed_ms =
                            u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);

                        self.record_tool_observation(
                            call,
                            None,
                            true,
                            crate::metrics::Outcome::Unresolved,
                            Some(elapsed_ms),
                            Some(started_wall),
                            None,
                            None,
                        );
                        for unreached in &calls[index + 1..] {
                            self.record_tool_observation(
                                unreached,
                                None,
                                false,
                                crate::metrics::Outcome::NotExecuted,
                                None,
                                None,
                                None,
                                None,
                            );
                        }
                        results.push(ToolResult::new(
                            call,
                            ToolStatus::Error,
                            journal_failed(),
                            false,
                        ));
                        answer_unreached(&calls[index + 1..], &mut results, journal_failed());
                        outcome = outcome.escalate(BatchOutcome::Journal(error));
                        break;
                    }
                }
            } else {
                let mut context = self.tool_context_for(call, events, None);
                context.search_scope = search_scope.clone();
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => Invocation::plain(ToolResult::new(
                        call, ToolStatus::Indeterminate,
                        "cancelled while running; the outcome is unknown and the call will not be replayed", false,
                    )),
                    invocation = invoke_tool(tool.as_ref(), call, &context) => invocation,
                }
            };
            let Invocation {
                result,
                process_id,
                metadata: selected,
            } = invocation;

            let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
            let metric_outcome = tool_metric_outcome(result.status);
            let has_tool_output = matches!(
                result.status,
                ToolStatus::Ok | ToolStatus::Error | ToolStatus::InputRequired
            );
            let result_bytes = has_tool_output.then_some(result.content.len() as u64);
            let truncated = has_tool_output.then_some(result.truncated);
            if result.status == ToolStatus::Indeterminate {
                tracing::info!(
                    index,
                    tool = name,
                    elapsed_ms,
                    "tool dispatch cancelled; outcome unknown"
                );
            } else if result.status == ToolStatus::Error {
                tracing::warn!(index, tool = name, status = ?result.status, elapsed_ms, "tool dispatch failed");
            } else {
                tracing::debug!(index, tool = name, status = ?result.status, elapsed_ms, "tool dispatch finished");
            }

            if result.status == ToolStatus::InputRequired {
                outcome = outcome.escalate(BatchOutcome::InputRequired);
            }

            // Only a call cancelled while running is indeterminate, so its
            // status is how the batch learns that the turn was cancelled.
            let cancelled = result.status == ToolStatus::Indeterminate;

            if cancelled {
                outcome = outcome.escalate(BatchOutcome::Cancelled);
            }

            if result.status == ToolStatus::Ok && call.name == "present_plan" {
                let plan = call
                    .arguments
                    .get("plan")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
                outcome = outcome.escalate(BatchOutcome::PlanPresented { plan });
            }

            if let Err(error) = self
                .journal_result(
                    result,
                    process_id,
                    &calls[index + 1..],
                    &mut results,
                    events,
                )
                .await
            {
                self.record_tool_observation(
                    call,
                    None,
                    true,
                    crate::metrics::Outcome::Unresolved,
                    Some(elapsed_ms),
                    Some(started_wall),
                    None,
                    None,
                );
                outcome = outcome.escalate(BatchOutcome::Journal(error));

                break;
            }

            self.record_tool_observation(
                call,
                None,
                true,
                metric_outcome,
                Some(elapsed_ms),
                Some(started_wall),
                result_bytes,
                truncated,
            );

            if let (Some(scope), Some(selected)) = (search_scope, selected) {
                let mut activation = self
                    .activation
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                scope.apply(&mut activation, &selected);
            }

            if cancelled {
                outcome = self
                    .stop_batch(
                        outcome,
                        BatchStop::Cancelled,
                        &calls[index + 1..],
                        &mut results,
                        events,
                    )
                    .await;

                break;
            }

            if self.requested_mode() != ModeRequest::None {
                outcome = self
                    .stop_batch(
                        outcome,
                        BatchStop::ModeAfterCall,
                        &calls[index + 1..],
                        &mut results,
                        events,
                    )
                    .await;

                break;
            }
        }

        // A steer never cancels a call. It is delivered only after every call in
        // this assistant message has finished, immediately before the next
        // model request, and it never displaces a terminal outcome.
        if self.has_steering() {
            outcome = outcome.escalate(BatchOutcome::Steered);
        }

        BatchDispatch { results, outcome }
    }

    fn authorize_tool(
        &self,
        call: &ToolCall,
        caller: &AgentId,
    ) -> Result<Arc<dyn crate::tool::Tool>, String> {
        let tool = self
            .tools
            .get(&call.name)
            .ok_or_else(|| format!("unknown tool `{}`", call.name))?;
        match self.policy.evaluate(tool.as_ref(), call, caller) {
            Decision::Allow => Ok(tool),
            Decision::Deny { reason } => Err(reason),
        }
    }

    async fn sync_intent(&self, call: &ToolCall) -> Result<(), AgentError> {
        self.journal
            .record_dispatch(call)
            .await
            .map_err(|error| AgentError::Journal(error.0))?;

        // The intent must survive a crash before any side effect can start.
        self.journal
            .sync()
            .await
            .map_err(|error| AgentError::Journal(error.0))
    }

    /// Stop the batch at a boundary and answer every call it never reached.
    async fn stop_batch(
        &self,
        outcome: BatchOutcome,
        stop: BatchStop,
        unreached: &[ToolCall],
        results: &mut Vec<ToolResult>,
        events: &EventEmitter,
    ) -> BatchOutcome {
        let outcome = outcome.escalate(stop.outcome());

        match self
            .mark_not_executed(unreached, stop.reason(), results, events)
            .await
        {
            Some(error) => outcome.escalate(BatchOutcome::Journal(error)),
            None => outcome,
        }
    }

    /// Journal one result and announce it.
    ///
    /// A journal failure keeps the result the batch already knows in memory,
    /// answers the calls it never reached, and returns the error for the caller
    /// to report once the batch is closed.
    async fn journal_result(
        &self,
        result: ToolResult,
        process_id: Option<String>,
        unreached: &[ToolCall],
        results: &mut Vec<ToolResult>,
        events: &EventEmitter,
    ) -> Result<(), AgentError> {
        if let Err(error) = self.journal.record_tool_result(&result).await {
            for call in unreached {
                self.record_tool_observation(
                    call,
                    None,
                    false,
                    crate::metrics::Outcome::NotExecuted,
                    None,
                    None,
                    None,
                    None,
                );
            }
            results.push(result);
            answer_unreached(unreached, results, journal_failed());

            return Err(AgentError::Journal(error.0));
        }

        events.send(tool_result_event(&result, process_id)).await;
        results.push(result);

        Ok(())
    }

    /// Close a dispatched batch and report the turn finish it decided.
    ///
    /// The results reach the conversation before anything else happens, so an
    /// error or a cancelled turn never leaves a call unanswered.
    async fn close_batch(
        &self,
        batch: BatchDispatch,
        conversation: &mut Conversation,
        events: &EventEmitter,
    ) -> Result<Option<TurnFinish>, AgentError> {
        let BatchDispatch { results, outcome } = batch;

        if !results.is_empty() {
            conversation.push_at_turn(
                Message::tool_results(results),
                self.active_turn.load(Ordering::Relaxed),
            );
        }

        match outcome {
            BatchOutcome::Continue => Ok(None),
            BatchOutcome::Steered => {
                self.deliver_steering(conversation, events).await?;

                Ok(None)
            }
            BatchOutcome::InputRequired => Ok(Some(TurnFinish::InputRequired)),
            BatchOutcome::PlanPresented { plan } => {
                if let Some(plan) = plan {
                    events.send(AgentEvent::PlanPresented { plan }).await;
                }

                Ok(Some(TurnFinish::PlanPresented))
            }
            BatchOutcome::ModeChanged => {
                if self.has_steering() {
                    self.deliver_steering(conversation, events).await?;
                }

                Ok(Some(TurnFinish::ModeChanged))
            }
            BatchOutcome::Cancelled => Err(AgentError::Cancelled),
            // Reported only once the batch is closed: a provider rejects the
            // next request when a tool call has no result.
            BatchOutcome::Journal(error) => Err(error),
        }
    }

    /// Journal accumulated display-only reasoning at a content boundary.
    ///
    /// Whitespace-only text renders nothing and is dropped; every other block
    /// is stored verbatim so a replay keeps the first character.
    async fn persist_reasoning(&self, text: &str) -> Result<(), crate::journal::JournalError> {
        if text.is_empty() {
            return Ok(());
        }

        // A whitespace-only block renders nothing and is dropped from replay,
        // but it still consumes its block ordinal so a later block matches the
        // live stream that saw the dropped block.
        let block = self.reasoning_blocks.fetch_add(1, Ordering::Relaxed) + 1;

        if text.trim().is_empty() {
            return Ok(());
        }

        self.journal
            .record_reasoning(&crate::journal::ReasoningRecord {
                text: text.to_owned(),
                block,
            })
            .await
    }

    /// Keep partial reasoning on a failed or cancelled stream without
    /// replacing the error that ended it.
    async fn persist_reasoning_best_effort(&self, text: &str) {
        if let Err(error) = self.persist_reasoning(text).await {
            tracing::warn!(%error, "could not journal display-only reasoning");
        }
    }

    /// Stream one model response into its text, tool calls, and continuation.
    ///
    /// One usage row is journaled per request, even when the provider reports
    /// none. Display-only reasoning is journaled at content boundaries so a
    /// restored transcript shows it in place; it never enters the conversation.
    /// A stream that ends without a finish reason is an incomplete response,
    /// never a retry.
    async fn stream_step(
        &self,
        request: ProviderRequest,
        request_id: &str,
        events: &EventEmitter,
        cancel: &CancellationToken,
        tracker: &Arc<RequestTracker>,
    ) -> Result<StepOutput, AgentError> {
        let mut stream = self.provider.stream(request);
        let mut text = String::new();
        let mut reasoning = String::new();
        let mut calls: Vec<ToolCall> = Vec::new();
        let mut continuation: Option<Continuation> = None;
        let mut finish: Option<FinishReason> = None;

        let mut usage_seen = false;
        let mut context_tokens = None;
        let mut last_usage: Option<Usage> = None;

        loop {
            let next = tokio::select! {
                () = cancel.cancelled() => {
                    self.persist_reasoning_best_effort(&reasoning).await;
                    tracker.finish(crate::metrics::Outcome::Cancelled, last_usage.as_ref());

                    return Err(AgentError::Cancelled);
                }
                next = stream.next() => next,
            };

            let Some(item) = next else {
                break;
            };

            match item {
                Err(error) => {
                    let outcome = if matches!(error.unclassified(), ProviderError::Cancelled) {
                        crate::metrics::Outcome::Cancelled
                    } else {
                        crate::metrics::Outcome::Error
                    };

                    self.persist_reasoning_best_effort(&reasoning).await;
                    tracker.finish(outcome, last_usage.as_ref());

                    return Err(error.into());
                }
                Ok(ProviderEvent::ReasoningDelta(delta)) => {
                    tracker.observe_delta(&delta);
                    events
                        .send(AgentEvent::ReasoningDelta {
                            text: delta.clone(),
                        })
                        .await;
                    reasoning.push_str(&delta);
                }
                Ok(ProviderEvent::Warning(message)) => {
                    events.send(AgentEvent::Warning { message }).await;
                }
                Ok(ProviderEvent::TextDelta(delta)) => {
                    // Content is starting, so the reasoning that preceded it is
                    // complete. Journal it before the text event so a view that
                    // opens mid-answer finds it in the journal.
                    if !reasoning.is_empty() {
                        let completed = std::mem::take(&mut reasoning);

                        if let Err(error) = self.persist_reasoning(&completed).await {
                            tracker.finish(crate::metrics::Outcome::Error, last_usage.as_ref());

                            return Err(AgentError::Journal(error.0));
                        }
                    } else {
                        reasoning.clear();
                    }

                    tracker.observe_delta(&delta);
                    events
                        .send(AgentEvent::TextDelta {
                            text: delta.clone(),
                        })
                        .await;
                    text.push_str(&delta);
                }
                Ok(ProviderEvent::ToolCallComplete(call)) => calls.push(call),
                Ok(ProviderEvent::Continuation(next)) => {
                    if continuation.is_some() {
                        self.persist_reasoning_best_effort(&reasoning).await;
                        tracker.finish(crate::metrics::Outcome::Error, last_usage.as_ref());

                        return Err(AgentError::Provider(ProviderError::MalformedStream(
                            "the provider sent more than one continuation for one response"
                                .to_owned(),
                        )));
                    }

                    continuation = Some(next);
                }
                Ok(ProviderEvent::Usage(usage)) => {
                    usage_seen = true;
                    context_tokens = usage.context_tokens();
                    last_usage = Some(usage.clone());
                    let record = UsageRecord {
                        request_id: request_id.to_owned(),
                        model: self.config.model.model.clone(),
                        agent: self.config.agent_id.clone(),
                        kind: "turn".to_owned(),
                        usage,
                    };

                    let notifications = match self.journal.record_usage(&record).await {
                        Ok(notifications) => notifications,
                        Err(error) => {
                            self.persist_reasoning_best_effort(&reasoning).await;
                            tracker.finish(crate::metrics::Outcome::Error, last_usage.as_ref());

                            return Err(AgentError::Journal(error.0));
                        }
                    };

                    for event in notifications {
                        events.send_notification(event).await;
                    }

                    events.send(AgentEvent::from(&record)).await;
                }
                Ok(ProviderEvent::Finished(reason)) => finish = Some(reason),
            }
        }

        if !usage_seen {
            let record = UsageRecord {
                request_id: request_id.to_owned(),
                model: self.config.model.model.clone(),
                agent: self.config.agent_id.clone(),
                kind: "turn".to_owned(),
                usage: crate::usage::Usage::default(),
            };

            let notifications = match self.journal.record_usage(&record).await {
                Ok(notifications) => notifications,
                Err(error) => {
                    self.persist_reasoning_best_effort(&reasoning).await;
                    tracker.finish(crate::metrics::Outcome::Error, last_usage.as_ref());

                    return Err(AgentError::Journal(error.0));
                }
            };

            for event in notifications {
                events.send_notification(event).await;
            }

            events.send(AgentEvent::from(&record)).await;
        }

        let Some(finish) = finish else {
            let message = "the provider stream ended without a finish reason; the response is \
                           incomplete";

            self.persist_reasoning_best_effort(&reasoning).await;
            tracker.finish(crate::metrics::Outcome::Error, last_usage.as_ref());

            return Err(AgentError::Provider(ProviderError::IncompleteStream(
                message.to_owned(),
            )));
        };

        if let Err(error) = self.persist_reasoning(&reasoning).await {
            tracker.finish(crate::metrics::Outcome::Error, last_usage.as_ref());

            return Err(AgentError::Journal(error.0));
        }

        tracker.finish(crate::metrics::Outcome::Ok, last_usage.as_ref());

        Ok(StepOutput {
            text,
            calls,
            continuation,
            finish,
            context_tokens,
        })
    }

    async fn deliver_steering(
        &self,
        conversation: &mut Conversation,
        events: &EventEmitter,
    ) -> Result<(), AgentError> {
        while let Some(mut input) = self.steering.pop_front() {
            if let Some((upto, notice)) = input.notice.clone() {
                let message = Message::user_text(notice.clone());

                if let Err(error) = self.journal.record_message(&message).await {
                    self.steering.push_front(input);

                    return Err(AgentError::Journal(error.0));
                }

                conversation.push_at_turn(message, self.active_turn.load(Ordering::Relaxed));
                events
                    .send(AgentEvent::UserMessage {
                        text: notice,
                        source: crate::event::UserMessageSource::Steered,
                        delivery_id: None,
                        images: Vec::new(),
                        skill: None,
                        skill_truncated: false,
                    })
                    .await;

                // The notice is journaled, so it must not be delivered again.
                self.steering.mark_delivered_board(upto);
                input.notice = None;
            }

            if !input.text.trim().is_empty() {
                let delivered = input.delivered;
                let delivery_id = delivered.then(crate::message::new_delivery_id);
                let skill = input.skill.clone();
                let mut message = match delivered {
                    true => Message::delivered_user_text_with_id(
                        input.text.clone(),
                        delivery_id.clone(),
                    ),
                    false => Message::user_text(input.text.clone()),
                };
                if let Some(skill) = &skill {
                    message =
                        message.with_skill_invocation(skill.invocation.clone(), skill.truncated);
                }

                if let Err(error) = self.journal.record_message(&message).await {
                    self.steering.push_front(input);

                    return Err(AgentError::Journal(error.0));
                }

                conversation.push_at_turn(message, self.active_turn.load(Ordering::Relaxed));
                events
                    .send(AgentEvent::UserMessage {
                        text: input.text,
                        source: match delivered {
                            true => crate::event::UserMessageSource::Delivered,
                            false => crate::event::UserMessageSource::Steered,
                        },
                        delivery_id,
                        images: Vec::new(),
                        skill: skill.as_ref().map(|skill| skill.invocation.clone()),
                        skill_truncated: skill.as_ref().is_some_and(|skill| skill.truncated),
                    })
                    .await;
            }
        }

        Ok(())
    }

    /// The agent's live model settings, for tools that start child agents.
    fn spawn_context(&self) -> crate::SpawnContext {
        crate::SpawnContext {
            model: self.config.model.model.clone(),
            context_limit: self.config.model.context_limit,
            max_output_tokens: self.config.model.max_output_tokens,
            reasoning_effort: self.reasoning_effort(),
            supports_images: self.config.model.supports_images,
            supports_reasoning: self.config.model.supports_reasoning,
            supports_parallel_tool_calls: self.config.model.supports_parallel_tool_calls,
            reasoning_profile: self.reasoning_profile.clone(),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn record_tool_observation(
        &self,
        call: &ToolCall,
        parent: Option<&crate::CallId>,
        dispatched: bool,
        outcome: crate::metrics::Outcome,
        elapsed_ms: Option<u64>,
        timestamp: Option<u64>,
        result_bytes: Option<u64>,
        truncated: Option<bool>,
    ) {
        let context = self.measurement_context();

        if !context.has_sink() {
            return;
        }

        let measurement = ToolMeasurement {
            envelope: context.envelope(self.current_turn(), outcome, timestamp, elapsed_ms),
            call_id: call.id.as_str().to_owned(),
            parent_call_id: parent.map(|parent| parent.as_str().to_owned()),
            name: call.name.clone(),
            dispatched,
            arguments_bytes: json_byte_len(&call.arguments),
            result_bytes,
            truncated,
        };

        context.record(MeasurementV1::Tool(measurement));
    }

    /// Clone the run context with a reporter scoped to this call.
    ///
    /// The reporter forwards lossy UTF-8 chunks to `ToolProgress` until the
    /// output budget is spent, then stops; the final tool result is still the
    /// only thing the journal or the conversation sees. `output_cap` lowers both
    /// the tool's result budget and the reporter's, so a codemode script never
    /// sees more than its nested result can carry or the card more than the
    /// script can receive.
    fn tool_context_for(
        &self,
        call: &ToolCall,
        events: &EventEmitter,
        output_cap: Option<usize>,
    ) -> ToolContext {
        let mut context = self.context.clone();

        // The copy a tool sees carries the agent's live mode and model settings.
        // `spawn_agents` reads them from here, so a child starts with what the
        // parent has now rather than what it had at construction.
        context.mode = self.policy.mode();
        context.spawn = self.spawn_context();
        context.agent = AgentId::new(self.config.agent_id.clone());

        let call_id = call.id.as_str().to_owned();
        let limit = output_cap
            .map(|cap| cap.min(self.context.max_output_bytes))
            .unwrap_or(self.context.max_output_bytes);
        context.max_output_bytes = limit;
        // stdout and stderr report concurrently, so a per-reporter async gate
        // serializes their deliveries while the decoder and byte budget share
        // one short synchronous update: a split character is held until its
        // tail, and the combined chunks never exceed the limit.
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        let state = Arc::new(std::sync::Mutex::new((
            crate::tool::Utf8Stream::new(),
            0_usize,
        )));
        let events = events.clone();

        context.progress = Some(crate::tool::ProgressReporter::new(move |bytes: Vec<u8>| {
            let gate = Arc::clone(&gate);
            let state = Arc::clone(&state);
            let events = events.clone();
            let call_id = call_id.clone();

            async move {
                if bytes.is_empty() {
                    return;
                }

                let _gate = gate.lock().await;
                let piece = {
                    let mut state = state.lock().unwrap_or_else(|poison| poison.into_inner());
                    let (stream, sent) = &mut *state;

                    if *sent >= limit {
                        None
                    } else {
                        let text = stream.push(&bytes);

                        if text.is_empty() {
                            None
                        } else {
                            let clipped = text.len() > limit - *sent;
                            let mut take = text.len().min(limit - *sent);

                            while take > 0 && !text.is_char_boundary(take) {
                                take -= 1;
                            }

                            let chunk = text[..take].to_owned();

                            *sent += take;

                            if clipped {
                                *sent = limit;
                            }

                            // The event that reaches the budget announces that
                            // later chunks are dropped; the frontend keeps what
                            // it already rendered.
                            Some((chunk, *sent >= limit))
                        }
                    }
                };

                if let Some((chunk, truncated)) = piece {
                    let _ = events
                        .send(AgentEvent::ToolProgress {
                            call_id,
                            chunk,
                            truncated,
                        })
                        .await;
                }
            }
        }));

        context
    }

    /// Record a result for calls the turn never started.
    ///
    /// A failure to journal one marker must not leave the batch unanswered, so
    /// the marker is still pushed in memory and the first error is returned for
    /// the caller to report once the batch is closed.
    async fn mark_not_executed(
        &self,
        calls: &[ToolCall],
        reason: &str,
        results: &mut Vec<ToolResult>,
        events: &EventEmitter,
    ) -> Option<AgentError> {
        let mut failure = None;

        for call in calls {
            self.record_tool_observation(
                call,
                None,
                false,
                crate::metrics::Outcome::NotExecuted,
                None,
                None,
                None,
                None,
            );
            let result = ToolResult::not_executed(call, reason);

            if let Err(error) = self.journal.record_tool_result(&result).await {
                failure.get_or_insert(AgentError::Journal(error.0));
            }

            events.send(tool_result_event(&result, None)).await;
            results.push(result);
        }

        failure
    }

    fn set_usage_baseline(&self, message_index: usize, tokens: u64, prefix_tokens: u64) {
        *self
            .usage_baseline
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = Some(UsageBaseline {
            message_index,
            tokens,
            prefix_tokens,
        });
    }

    fn clear_usage_baseline(&self) {
        *self
            .usage_baseline
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = None;
    }

    /// Estimated context size of the next request, given the already-priced
    /// tool list and system prompt it will actually send.
    fn estimated_context_tokens(
        &self,
        conversation: &Conversation,
        tool_tokens: u64,
        system_tokens: u64,
    ) -> u64 {
        let projection = self.projection();
        let baseline = *self
            .usage_baseline
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        if let Some(baseline) = baseline {
            let covered = projection
                .as_ref()
                .map(|projection| projection.covered_messages)
                .unwrap_or(0);
            let messages = conversation.messages();

            if baseline.message_index >= covered && baseline.message_index <= messages.len() {
                let prefix = tool_tokens.saturating_add(system_tokens);
                // A new user exchange can turn previously live tool output into excerpts.
                let (old, new) = match &projection {
                    Some(p)
                        if p.checkpoint.is_some()
                            && messages[baseline.message_index..]
                                .iter()
                                .any(|m| m.role == crate::message::Role::User) =>
                    {
                        (
                            estimate_messages(&p.messages(&messages[..baseline.message_index])),
                            estimate_messages(&p.messages(messages)),
                        )
                    }
                    _ => (0, estimate_messages(&messages[baseline.message_index..])),
                };

                return baseline
                    .tokens
                    .saturating_add(prefix.saturating_sub(baseline.prefix_tokens))
                    .saturating_sub(baseline.prefix_tokens.saturating_sub(prefix))
                    .saturating_add(new.saturating_sub(old))
                    .saturating_sub(old.saturating_sub(new));
            }
        }

        estimate_projected_with_tools(
            conversation.messages(),
            projection.as_ref(),
            tool_tokens,
            system_tokens,
        )
    }

    /// The output budget every request asks for, in tokens.
    ///
    /// `None` means the request caps no output, so the compaction trigger keeps
    /// only its fixed reserve.
    /// Discard in-memory work before replacing the request route or credentials.
    pub fn invalidate_checkpoint(&self) {
        // Cancel now but keep the handle until we can drain accounting errors.
        if let Some(candidate) = self
            .preparation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_mut()
        {
            candidate.cancel.take();
        }
        self.skipped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
    }

    async fn reap_finished_preparations(&self) -> Option<AgentError> {
        let finished: Vec<_> = {
            let mut settling = self.settling.lock().unwrap_or_else(|e| e.into_inner());
            let mut finished = Vec::new();
            let mut running = Vec::new();
            for task in settling.drain(..) {
                if task.is_finished() {
                    finished.push(task);
                } else {
                    running.push(task);
                }
            }
            *settling = running;
            finished
        };
        let mut error = None;
        for task in finished {
            match task.await {
                Ok(Err(found @ AgentError::Journal(_))) if error.is_none() => error = Some(found),
                Ok(Err(AgentError::Journal(_))) | Ok(_) | Err(_) => {}
            }
        }
        error
    }

    /// Close the originating journal only after a cancelled attempt has settled.
    pub async fn drain_preparation(&self) -> Result<(), AgentError> {
        let mut error = None;
        let pending = self
            .preparation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(candidate) = pending {
            drop(candidate.cancel);
            match candidate.task.await {
                Ok(Err(found @ AgentError::Journal(_))) => error = Some(found),
                Ok(_) => {}
                Err(join) => error = Some(AgentError::Journal(join.to_string())),
            }
        }
        let settling: Vec<_> = self
            .settling
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect();
        for task in settling {
            match task.await {
                Ok(Err(found @ AgentError::Journal(_))) if error.is_none() => error = Some(found),
                Ok(_) => {}
                Err(join) if error.is_none() => error = Some(AgentError::Journal(join.to_string())),
                Err(_) => {}
            }
        }
        if let Some(message) = self
            .preparation_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
            && error.is_none()
        {
            error = Some(AgentError::Journal(message));
        }
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn retention_budget(&self, limit: u64) -> ContextBudget {
        let mut budget = ContextBudget::new(limit, self.output_budget());
        let available = limit.saturating_sub(budget.reserve_tokens);
        budget.keep_recent_tokens = self
            .config
            .keep_recent_tokens
            .min(budget.keep_recent_tokens.max(available / 2));
        budget
    }

    async fn prepare_checkpoint(&self, conversation: &Conversation, events: &EventEmitter) {
        if let Some(AgentError::Journal(message)) = self.reap_finished_preparations().await {
            *self
                .preparation_error
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = Some(message);
        }
        let (Some(limit), Some(compactor)) =
            (self.config.model.context_limit, self.compactor.as_ref())
        else {
            return;
        };
        if !self
            .settling
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
        {
            return;
        }
        let mut slot = self.preparation.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() {
            return;
        }
        let budget = self.retention_budget(limit);
        let previous = self.projection();
        let covered = previous.as_ref().map_or(0, |p| p.covered_messages);
        let messages = conversation.messages();
        let Some(remaining) = messages.get(covered..) else {
            return;
        };
        let Some(cut) = budget.cut_point(remaining) else {
            return;
        };
        let replace = covered + cut.cut;
        // A prefix checkpoint cannot inherit a summary that has already read
        // beyond the prefix. The foreground pass rebuilds from originals; a
        // background snapshot keeps only the suffix, so skip this case.
        if previous
            .as_ref()
            .is_some_and(|projection| projection.read_through() > replace)
        {
            return;
        }
        let (tools, conditional) = self.offered_tools(&AgentId::new(self.config.agent_id.clone()));
        let tool_tokens = estimate_tools(&tools);
        let system_tokens = estimate_tokens(&format!("{}{}", self.system_prompt(), conditional));
        let used = self.estimated_context_tokens(conversation, tool_tokens, system_tokens);
        let percent = self.config.model.compaction_threshold_percent;
        if budget.should_compact_at(used, percent)
            || !budget.should_compact_at(used.saturating_mul(10) / 9, percent)
        {
            return;
        }
        let before = estimate_projected_with_tools(messages, previous.as_ref(), 0, 0);
        if before <= estimate_messages(&messages[replace..]).saturating_add(32) {
            return;
        }
        let end = messages.len();
        let snapshot = Arc::new(messages[covered..].to_vec());
        let input = Arc::clone(&snapshot);
        let config = self.config.clone();
        let frozen = compactor.freeze().unwrap_or_else(|| Arc::clone(compactor));
        let frozen_for_job = Arc::clone(&frozen);
        let journal = Arc::clone(&self.journal);
        let measurement = self.measurement_context();
        let events = events.clone();
        let cancel = CancellationToken::new();
        let guard = cancel.clone().drop_guard();
        let sequence = self.compactions.fetch_add(1, Ordering::Relaxed);
        let request_prefix = format!("{}-compaction-{sequence}", config.request_namespace);
        let task = tokio::spawn(async move {
            let accounting = JournalCompactionAccounting {
                journal: journal.as_ref(),
                events: &events,
                measurement,
                turn: None,
            };
            Self::summarize_compaction(CompactionJob {
                config: &config,
                compactor: frozen_for_job.as_ref(),
                messages: &input,
                base: covered,
                previous: previous.as_ref(),
                covered,
                replace,
                focus: "",
                request_prefix: &request_prefix,
                limit,
                accounting: &accounting,
                cancel: &cancel,
            })
            .await
        });
        *slot = Some(Preparation {
            snapshot,
            covered,
            end,
            replace,
            started: std::time::Instant::now(),
            task,
            cancel: Some(guard),
            compactor: frozen,
        });
    }

    fn output_budget(&self) -> Option<u64> {
        self.config.model.max_output_tokens.map(u64::from)
    }

    fn should_compact(
        &self,
        conversation: &Conversation,
        tool_tokens: u64,
        system_tokens: u64,
    ) -> bool {
        let Some(limit) = self.config.model.context_limit else {
            return false;
        };

        ContextBudget::new(limit, self.output_budget()).should_compact_at(
            self.estimated_context_tokens(conversation, tool_tokens, system_tokens),
            self.config.model.compaction_threshold_percent,
        )
    }

    async fn compact(
        &self,
        conversation: &Conversation,
        tool_tokens: u64,
        system_tokens: u64,
        events: &EventEmitter,
        cancel: &CancellationToken,
    ) -> Result<(), AgentError> {
        self.compact_with(
            conversation,
            tool_tokens,
            system_tokens,
            events,
            cancel,
            CompactionMode::Automatic,
        )
        .await
        .map(|_| ())
    }

    #[allow(clippy::too_many_arguments)]
    async fn compact_with(
        &self,
        conversation: &Conversation,
        tool_tokens: u64,
        system_tokens: u64,
        events: &EventEmitter,
        cancel: &CancellationToken,
        mode: CompactionMode<'_>,
    ) -> Result<CompactionOutcome, AgentError> {
        let Some(limit) = self.config.model.context_limit else {
            return match mode {
                CompactionMode::Automatic => Ok(CompactionOutcome::NothingToCompact),
                CompactionMode::Manual(_) => Err(AgentError::Compaction(
                    "the selected model has no known context window; no content was compacted"
                        .to_owned(),
                )),
            };
        };
        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        if let Some(AgentError::Journal(message)) = self.reap_finished_preparations().await {
            return Err(AgentError::Journal(message));
        }
        if let Some(message) = self
            .preparation_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            return Err(AgentError::Journal(message));
        }
        if let CompactionMode::Manual(focus) = mode {
            crate::compaction::validate_focus(focus, limit).map_err(AgentError::Compaction)?;
        }
        let previous = self.projection();
        let Some(compactor) = &self.compactor else {
            let error = AgentError::Compaction(match mode {
                CompactionMode::Automatic => {
                    "the estimated context reached its limit, but automatic compaction is not \
                     configured; no content was dropped"
                        .to_owned()
                }
                CompactionMode::Manual(_) => {
                    "compaction is not configured; no content was dropped".to_owned()
                }
            });

            return match mode {
                CompactionMode::Automatic => {
                    self.keep_projection_after_failure(previous.as_ref(), error, events)
                        .await?;
                    Ok(CompactionOutcome::NothingToCompact)
                }
                CompactionMode::Manual(_) => Err(error),
            };
        };

        let estimated = self.estimated_context_tokens(conversation, tool_tokens, system_tokens);
        let covered = previous
            .as_ref()
            .map(|projection| projection.covered_messages)
            .unwrap_or(0);
        let remaining = conversation.messages().get(covered..).unwrap_or_default();
        let budget = self.retention_budget(limit);
        let mut replace = budget.cut_point(remaining).map_or(0, |cut| cut.cut);
        if matches!(mode, CompactionMode::Manual(_))
            && let Some(last) = remaining.iter().rposition(crate::context::completed)
        {
            replace = replace.max(
                crate::context::compaction_cut(&remaining[..=last], 0).map_or(0, |cut| cut.cut),
            );
        }
        let focus = match mode {
            CompactionMode::Manual(text) => text,
            CompactionMode::Automatic => "",
        };
        let pending = self
            .preparation
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        let mut prepared = None;
        let mut started = std::time::Instant::now();
        if let Some(candidate) = pending {
            let history = conversation.messages();
            let ready = candidate.cancel.is_some()
                && mode == CompactionMode::Automatic
                && candidate.compactor.is_current()
                && candidate.covered == covered
                && candidate.replace > covered
                && candidate.end <= history.len()
                && history[candidate.covered..candidate.end].as_ref()
                    == candidate.snapshot.as_slice();
            if candidate.task.is_finished() {
                drop(candidate.cancel);
                match candidate.task.await {
                    Ok(Ok((output, read))) if ready && !output.summary.trim().is_empty() => {
                        let replace_relative = candidate.replace - covered;
                        let (_, before, after) = render_projection(
                            history,
                            previous.as_ref(),
                            tool_tokens,
                            system_tokens,
                            covered,
                            replace_relative,
                            read,
                            &output.summary,
                            candidate.started.elapsed().as_millis() as u64,
                            limit,
                            budget.reserve_tokens,
                        );
                        if after < before && after < limit.saturating_sub(budget.reserve_tokens) {
                            replace = replace_relative;
                            started = candidate.started;
                            prepared = Some((output, read));
                        }
                    }
                    Ok(Err(error @ AgentError::Journal(_))) => return Err(error),
                    _ => {}
                }
            } else {
                // Foreground work never waits on cancelled preparation. Keep
                // ownership so accounting can settle and shutdown can join it.
                drop(candidate.cancel);
                self.settling
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(candidate.task);
            }
        }
        let skipped_key = SkippedCompaction {
            conversation: conversation.identity(),
            revision: conversation.revision(),
            focus: focus.to_owned(),
        };
        if self
            .skipped
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            == Some(&skipped_key)
        {
            return Ok(CompactionOutcome::NoSavings);
        }
        if replace == 0 {
            // Nothing safe to summarize: the retention budget already covers the
            // whole remainder. That is not a failure, so the turn continues and
            // the provider bounds the request. Treating it as one would end a
            // small-window session's turn before its first request, because the
            // static system and tool estimate alone can reach the trigger.
            //
            // A configured percentage crossing this early without a cut is
            // expected, so only the reserve crossing reports it: warning about
            // nothing a user can act on would repeat on every early turn.
            if mode == CompactionMode::Automatic && budget.should_compact(estimated) {
                events
                    .send(AgentEvent::Warning {
                        message:
                            "there is no safe compactable prefix: the recent context already fills \
                                  the retention budget; continuing without compaction"
                                .to_owned(),
                    })
                    .await;
            }

            return Ok(CompactionOutcome::NothingToCompact);
        };
        let cut_index = covered + replace;
        let _compaction = self.compaction_status.hold();
        let _wake_hold = self.wake_registry.as_ref().map(AgentRegistry::hold_wakes);

        events
            .send(AgentEvent::CompactionStarted {
                estimated_tokens: estimated,
                context_limit: limit,
            })
            .await;

        let sequence = self.compactions.fetch_add(1, Ordering::Relaxed);
        let request_prefix = format!("{}-compaction-{sequence}", self.config.request_namespace);
        let accounting = JournalCompactionAccounting {
            journal: self.journal.as_ref(),
            events,
            measurement: self.measurement_context(),
            turn: match mode {
                CompactionMode::Automatic => self.current_turn(),
                CompactionMode::Manual(_) => None,
            },
        };
        let result = if let Some(prepared) = prepared {
            Ok(prepared)
        } else {
            Self::summarize_compaction(CompactionJob {
                config: &self.config,
                compactor: compactor.as_ref(),
                messages: conversation.messages(),
                base: 0,
                previous: previous.as_ref(),
                covered,
                replace: cut_index,
                focus,
                request_prefix: &request_prefix,
                limit,
                accounting: &accounting,
                cancel,
            })
            .await
        };
        let (output, read_through) = match result {
            Ok(output) => output,
            Err(error) => {
                return match mode {
                    CompactionMode::Automatic => {
                        self.keep_projection_after_failure(previous.as_ref(), error, events)
                            .await?;
                        Ok(CompactionOutcome::NothingToCompact)
                    }
                    CompactionMode::Manual(_) => Err(error),
                };
            }
        };
        let limits = crate::compaction::CompactionLimits {
            instructions: "",
            context_limit: limit,
            max_output_tokens: self.config.model.max_output_tokens,
        };
        let (summary, capped) = crate::compaction::cap_summary(output.summary, limits);
        let truncated = output.truncated || capped;

        if truncated {
            events
                .send(AgentEvent::Warning {
                    message: "the context summary was truncated to fit the context window"
                        .to_owned(),
                })
                .await;
        }

        let output = CompactionOutput {
            summary,
            chunks: output.chunks,
            truncated,
        };

        if cancel.is_cancelled() {
            return Err(AgentError::Cancelled);
        }
        if output.summary.trim().is_empty() {
            return Err(AgentError::Compaction("empty summary; context kept".into()));
        }
        let history = conversation.messages();
        let (projection, before, after) = render_projection(
            history,
            previous.as_ref(),
            tool_tokens,
            system_tokens,
            covered,
            replace,
            read_through,
            &output.summary,
            started.elapsed().as_millis() as u64,
            limit,
            budget.reserve_tokens,
        );
        if after >= before {
            *self.skipped.lock().unwrap_or_else(|e| e.into_inner()) = Some(skipped_key);
            events
                .send(AgentEvent::CompactionFailed {
                    message: "Skipped compaction: checkpoint would not reduce estimated input"
                        .into(),
                })
                .await;
            return Ok(CompactionOutcome::NoSavings);
        }
        let checkpoint = projection.checkpoint.clone();
        self.journal
            .record_compaction(&CompactionRecord {
                checkpoint: checkpoint.clone(),
                summary: output.summary.clone(),
                covered_messages: cut_index,
                model: self.config.model.model.clone(),
                chunks: output.chunks,
            })
            .await
            .map_err(|error| AgentError::Journal(error.0))?;

        if matches!(mode, CompactionMode::Manual(_)) {
            self.journal
                .sync()
                .await
                .map_err(|error| AgentError::Journal(error.0))?;
            crate::metrics::flush_sink(self.metrics_sink.clone()).await;
        }

        self.set_projection(Some(projection));

        events
            .send(AgentEvent::CompactionFinished {
                checkpoint,
                covered_messages: cut_index,
                summary_chars: output.summary.chars().count(),
                summary: output.summary,
                estimated_tokens: self.estimated_context_tokens(
                    conversation,
                    tool_tokens,
                    system_tokens,
                ),
            })
            .await;

        Ok(CompactionOutcome::Compacted)
    }

    /// Prepare one bounded retry after the provider rejected a request for
    /// exceeding the context window.
    ///
    /// The first choice is to force compaction, even when the local estimate is
    /// below the ordinary trigger: the provider saw a larger request than the
    /// estimate did. When no safe cut changes the projection (or compaction
    /// fails), the fallback halves the request's output budget, which can fit
    /// a request rejected only because `input + max_tokens` exceeded the
    /// window. `Ok(())` means a retry is ready; `Err` is the clear final error
    /// or a cancellation/journal failure that must stop the turn.
    #[allow(clippy::too_many_arguments)]
    async fn recover_context_overflow(
        &self,
        conversation: &Conversation,
        tool_tokens: u64,
        system_tokens: u64,
        events: &EventEmitter,
        cancel: &CancellationToken,
        request_output_tokens: &mut Option<u32>,
        provider_error: &AgentError,
    ) -> Result<(), AgentError> {
        let before = self.projection();
        let mut compaction_failure = None;

        match self
            .compact(conversation, tool_tokens, system_tokens, events, cancel)
            .await
        {
            Ok(()) => {}
            Err(AgentError::Cancelled) => return Err(AgentError::Cancelled),
            Err(AgentError::Stopped) => return Err(AgentError::Stopped),
            Err(error @ AgentError::Journal(_)) => return Err(error),
            Err(failure) => compaction_failure = Some(failure),
        }

        if self.projection() != before {
            events
                .send(AgentEvent::Warning {
                    message: format!(
                        "the provider rejected the request for context length ({provider_error}); \
                         compacted older context and retrying"
                    ),
                })
                .await;

            return Ok(());
        }

        let reduced =
            request_output_tokens.and_then(|current| (current > 1).then(|| (current / 2).max(1)));

        if let Some(tokens) = reduced {
            *request_output_tokens = Some(tokens);

            let message = match &compaction_failure {
                Some(failure) => format!(
                    "the provider rejected the request for context length ({provider_error}); \
                     compaction could not preserve room ({failure}); retrying with a reduced \
                     output budget of {tokens} tokens"
                ),
                None => format!(
                    "the provider rejected the request for context length ({provider_error}); no \
                     safe compactable prefix reduced it; retrying with a reduced output budget of \
                     {tokens} tokens"
                ),
            };

            events.send(AgentEvent::Warning { message }).await;

            return Ok(());
        }

        let detail = match compaction_failure {
            Some(failure) => format!("{provider_error}; compaction also failed: {failure}"),
            None => format!(
                "{provider_error}; no safe compactable prefix or smaller output budget remained"
            ),
        };

        Err(AgentError::ContextOverflow(format!(
            "the model context window was exceeded and automatic recovery could not fit the \
             request ({detail})"
        )))
    }

    /// A failed compaction is fatal only when there is no older summary to use.
    async fn keep_projection_after_failure(
        &self,
        previous: Option<&Projection>,
        error: AgentError,
        events: &EventEmitter,
    ) -> Result<(), AgentError> {
        // A cancel or journal failure is never a compaction failure to recover
        // from: the turn stops even when an earlier projection exists.
        if previous.is_none() || matches!(error, AgentError::Cancelled | AgentError::Journal(_)) {
            return Err(error);
        }

        events
            .send(AgentEvent::CompactionFailed {
                message: format!("{error}; keeping the existing summary projection and continuing"),
            })
            .await;

        Ok(())
    }

    async fn summarize_compaction(
        job: CompactionJob<'_>,
    ) -> Result<(CompactionOutput, usize), AgentError> {
        let CompactionJob {
            config,
            compactor,
            messages,
            base,
            previous,
            covered,
            replace,
            focus,
            request_prefix,
            limit,
            accounting,
            cancel,
        } = job;
        // A prefix checkpoint must not inherit a summary that has already seen
        // past the prefix: that would present later conclusions as earlier
        // facts and can keep rewound content alive. Rebuild from the original
        // messages instead.
        let (previous, covered, base) =
            if previous.is_some_and(|projection| projection.read_through() > replace) {
                if base != 0 {
                    return Err(AgentError::Compaction(
                        "a prefix checkpoint cannot be rebuilt from a suffix snapshot".to_owned(),
                    ));
                }
                (None, 0, 0)
            } else {
                (previous, covered, base)
            };
        let total = base + messages.len();
        let prefix_start = covered.saturating_sub(base);
        let replace_at = replace.saturating_sub(base);
        let mut input: Vec<_> = previous
            .map(summary_message)
            .into_iter()
            .chain(
                messages[prefix_start..replace_at]
                    .iter()
                    .cloned()
                    .filter_map(Message::without_continuation),
            )
            .collect();
        let prefix_len = input.len();
        input.extend(
            messages[replace_at..]
                .iter()
                .cloned()
                .filter_map(Message::without_continuation),
        );
        let mut read = total;
        loop {
            debug_assert!(covered <= replace && replace <= read && read <= total);
            let mut instructions =
                crate::context::checkpoint_label(replace, read - replace, total - replace);
            if !focus.is_empty() {
                instructions.push_str("\nUser focus for this checkpoint only: ");
                instructions.push_str(focus);
            }
            let limits = crate::compaction::CompactionLimits {
                instructions: &instructions,
                context_limit: limit,
                max_output_tokens: config.model.max_output_tokens,
            };
            let overlap = read > replace && prefix_len < input.len();
            if overlap && !compactor.fits(&input, limits) {
                input.truncate(prefix_len);
                read = replace;
                continue;
            }
            let id = format!(
                "{request_prefix}-{}",
                if overlap { "full" } else { "history" }
            );
            return match compactor
                .summarize(
                    &input,
                    &config.model.model,
                    &config.agent_id,
                    &id,
                    limits,
                    accounting,
                    cancel,
                )
                .await
            {
                Ok(output) => Ok((output, read)),
                Err(CompactionError::Overflow) if overlap => {
                    input.truncate(prefix_len);
                    read = replace;
                    continue;
                }
                Err(CompactionError::Cancelled) => Err(AgentError::Cancelled),
                Err(CompactionError::Journal(error)) => Err(AgentError::Journal(error.0)),
                Err(error) => Err(AgentError::Compaction(format!(
                    "{error}; the original context was retained"
                ))),
            };
        }
    }

    /// Selected historical requests followed by the uncovered conversation.
    ///
    /// The summary rides the system prompt instead (see [`compose_system`]), so a
    /// provider never sees it as a message and the projection the turn publishes
    /// for a side question is the same one the request sends.
    fn request_messages(
        conversation: &Conversation,
        projection: Option<&Projection>,
    ) -> Arc<Vec<Message>> {
        let messages = conversation.messages();

        match projection {
            Some(projection) => Arc::new(projection.messages(messages)),
            None => Arc::new(messages.to_vec()),
        }
    }

    async fn check_image_support(
        &self,
        messages: &[Message],
        events: &EventEmitter,
    ) -> Result<(), AgentError> {
        if !messages.iter().any(Message::carries_images) {
            return Ok(());
        }

        match self.config.model.supports_images {
            Some(false) => Err(AgentError::Provider(ProviderError::UnsupportedModel(
                format!(
                    "model `{}` does not accept image input; remove the attachment or choose an \
                     image-capable model",
                    self.config.model.model
                ),
            ))),
            None if !self.warned_unknown_images.swap(true, Ordering::Relaxed) => {
                events
                    .send(AgentEvent::Warning {
                        message: format!(
                            "image capability for `{}` is unknown; attempting the request",
                            self.config.model.model
                        ),
                    })
                    .await;

                Ok(())
            }
            _ => Ok(()),
        }
    }
}

/// Stages the initial wiring for an [`Agent`].
///
/// The builder owns every value that cannot change without constructing a new
/// agent; state that a runtime reconfigures later stays on the setters. Fields
/// stay private so the construction recipe is the only way to assemble one.
pub struct AgentBuilder {
    provider: Arc<dyn Provider>,
    tools: Arc<ToolRegistry>,
    policy: Policy,
    config: AgentConfig,
    context: ToolContext,
    codemode_runner: Option<Arc<dyn crate::codemode::Runner>>,
    codemode_timeout: std::time::Duration,
    journal: Arc<dyn AgentJournal>,
    metrics_sink: Option<Arc<dyn MetricsSink>>,
    compactor: Option<Arc<dyn ContextCompactor>>,
    compaction_status: Arc<CompactionStatus>,
    wake_registry: Option<AgentRegistry>,
    projection: Option<Projection>,
    reasoning: (ReasoningEffort, ReasoningProfile),
}

impl AgentBuilder {
    /// Install the codemode runner and its wall deadline as one pair.
    pub fn codemode(
        mut self,
        runner: Arc<dyn crate::codemode::Runner>,
        timeout: std::time::Duration,
    ) -> Self {
        self.codemode_runner = Some(runner);
        self.codemode_timeout = timeout;
        self
    }

    /// Install the conversation journal; `None` keeps the null journal.
    pub fn journal(mut self, journal: Option<Arc<dyn AgentJournal>>) -> Self {
        if let Some(journal) = journal {
            self.journal = journal;
        }
        self
    }

    /// Install the local measurement sink; `None` records nothing.
    pub fn metrics_sink(mut self, sink: Option<Arc<dyn MetricsSink>>) -> Self {
        self.metrics_sink = sink;
        self
    }

    /// Install the compactor used at step boundaries.
    pub fn compactor(mut self, compactor: Arc<dyn ContextCompactor>) -> Self {
        self.compactor = Some(compactor);
        self
    }

    /// Share the compaction lifecycle status with the session runtime.
    pub fn compaction_status(mut self, status: Arc<CompactionStatus>) -> Self {
        self.compaction_status = status;
        self
    }

    /// Hold member wakes while this agent compacts.
    pub fn wake_registry(mut self, registry: AgentRegistry) -> Self {
        self.wake_registry = Some(registry);
        self
    }

    /// Restore the summary projection that belongs with the initial conversation.
    pub fn projection(mut self, projection: Option<Projection>) -> Self {
        self.projection = projection;
        self
    }

    /// Stage the requested effort and the selected model's levels.
    ///
    /// Build clamps the effort through the profile once, before the first turn,
    /// so the live value never disagrees with what the request sends.
    pub fn reasoning(mut self, effort: ReasoningEffort, profile: ReasoningProfile) -> Self {
        self.reasoning = (effort, profile);
        self
    }

    /// Create the agent with fresh counters, steering, and mode state.
    pub fn build(self) -> Agent {
        let (requested_effort, reasoning_profile) = self.reasoning;
        let effort = reasoning_profile.clamp(requested_effort);

        Agent {
            provider: self.provider,
            tools: self.tools,
            activation: Mutex::default(),
            policy: self.policy,
            config: self.config,
            context: self.context,
            turns: AtomicU64::new(0),
            active_turn: AtomicU64::new(0),
            reasoning_blocks: AtomicU64::new(0),
            steps: AtomicU32::new(0),
            compactions: AtomicU64::new(0),
            preparation: Mutex::default(),
            settling: Mutex::default(),
            preparation_error: Mutex::default(),
            skipped: Mutex::default(),
            journal: self.journal,
            metrics_sink: self.metrics_sink,
            compactor: self.compactor,
            compaction_status: self.compaction_status,
            wake_registry: self.wake_registry,
            projection: Mutex::new(self.projection),
            usage_baseline: Mutex::new(None),
            steering: Steering::default(),
            requested_mode: AtomicU8::new(0),
            mode_requested: tokio::sync::Notify::new(),
            codemode_runner: self.codemode_runner,
            codemode_timeout: self.codemode_timeout,
            mode_change: Mutex::new(None),
            warned_unknown_images: AtomicBool::new(false),
            reasoning_effort: Mutex::new(effort),
            reasoning_profile,
            soft_stop: Mutex::new(None),
            snapshot: None,
        }
    }
}

/// Validate a complete tool-call batch before it becomes conversation state.
fn invalid_batch(
    calls: &[ToolCall],
    finish: &FinishReason,
    known_ids: &mut HashSet<crate::CallId>,
) -> Option<String> {
    match finish {
        FinishReason::ToolCalls if calls.is_empty() => {
            return Some("the provider finished with tool_calls but sent no tool calls".to_owned());
        }
        FinishReason::ToolCalls => {}
        _ if calls.is_empty() => return None,
        _ => {
            return Some(
                "the provider finished a tool-call batch with a non-tool finish reason".to_owned(),
            );
        }
    }

    let mut seen = HashSet::with_capacity(calls.len());

    for call in calls {
        if !seen.insert(call.id.as_str()) {
            return Some(format!(
                "the provider repeated tool call id `{}` in one batch",
                call.id
            ));
        }
        if known_ids.contains(&call.id) {
            return Some(format!(
                "the provider reused tool call id `{}` from the conversation",
                call.id
            ));
        }
    }

    known_ids.extend(calls.iter().map(|call| call.id.clone()));
    None
}

/// Most times one turn re-prepares a request after the provider rejected it for
/// exceeding the context window. Each retry must follow a compaction or a
/// reduced output budget; once spent, the turn fails with a clear error.
const MAX_CONTEXT_OVERFLOW_RECOVERIES: u32 = 2;

/// The tag of a whole reply made of fabricated tool markup, if any.
///
/// Some models answer with the literal `<tool_result>…</tool_result>` block
/// they wished a tool had produced. The text is kept and shown, but a
/// frontend is told it was mistaken for a result. A mention inside a longer
/// answer does not match.
fn fabricated_markup(text: &str) -> Option<&'static str> {
    let trimmed = text.trim();

    for tag in ["tool_result", "tool_call", "function_call"] {
        let open = format!("<{tag}");
        let Some(rest) = trimmed.strip_prefix(open.as_str()) else {
            continue;
        };

        if !rest.starts_with('>') && !rest.starts_with(char::is_whitespace) {
            continue;
        }

        let Some(attributes_end) = rest.find('>') else {
            continue;
        };

        if rest[..attributes_end].contains('<') {
            continue;
        }

        let close = format!("</{tag}>");

        if trimmed.ends_with(close.as_str()) {
            return Some(tag);
        }
    }

    None
}

struct Invocation {
    result: ToolResult,
    process_id: Option<String>,
    metadata: Option<serde_json::Value>,
}

impl Invocation {
    fn plain(result: ToolResult) -> Self {
        Self {
            result,
            process_id: None,
            metadata: None,
        }
    }
}

async fn invoke_tool(
    tool: &dyn crate::tool::Tool,
    call: &ToolCall,
    context: &ToolContext,
) -> Invocation {
    let limit = context.max_output_bytes;

    match tool.execute(call, context).await {
        Ok(output) => {
            let process_id = output
                .metadata
                .as_ref()
                .and_then(|metadata| metadata.get("process_id"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            // The boundary every tool result crosses: a tool that ignores its
            // context cap, or an error message that grew from filesystem text,
            // cannot push an unbounded result into the journal or transcript.
            let (content, clipped) = crate::tool::truncate_output(output.content, limit);

            Invocation {
                process_id,
                metadata: output.metadata,
                result: ToolResult::new(call, ToolStatus::Ok, content, output.truncated || clipped)
                    .with_images(output.images)
                    .with_facts(output.facts),
            }
        }
        Err(ToolError::InputRequired(message)) => {
            let (message, clipped) = crate::tool::truncate_output(message, limit);

            Invocation::plain(ToolResult::new(
                call,
                ToolStatus::InputRequired,
                message,
                clipped,
            ))
        }
        Err(error) => {
            let (message, clipped) = crate::tool::truncate_output(error.to_string(), limit);

            Invocation::plain(ToolResult::new(call, ToolStatus::Error, message, clipped))
        }
    }
}

fn tool_metric_outcome(status: ToolStatus) -> crate::metrics::Outcome {
    match status {
        ToolStatus::Ok => crate::metrics::Outcome::Ok,
        ToolStatus::Error => crate::metrics::Outcome::Error,
        ToolStatus::Denied => crate::metrics::Outcome::Denied,
        ToolStatus::Indeterminate => crate::metrics::Outcome::Cancelled,
        ToolStatus::NotExecuted => crate::metrics::Outcome::NotExecuted,
        ToolStatus::InputRequired => crate::metrics::Outcome::Other,
    }
}

fn tool_result_event(result: &ToolResult, process_id: Option<String>) -> AgentEvent {
    AgentEvent::ToolResult {
        nested_arguments: None,
        call_id: result.call_id.as_str().to_owned(),
        parent_call_id: None,
        tool: result.name.clone(),
        status: result.status,
        content: result.content.clone(),
        truncated: result.truncated,
        process_id,
        images: result.images.clone(),
        facts: result.facts.clone(),
    }
}

/// Why a call in a batch that a journal failure cut short never started.
fn journal_failed() -> &'static str {
    "not executed: the journal failed before this call started"
}

/// Answer every call a batch never reached.
///
/// The assistant message carrying all the calls is already in the conversation,
/// so each one needs a result or the next request is rejected. These markers are
/// not journaled: the journal is what failed.
fn answer_unreached(calls: &[ToolCall], results: &mut Vec<ToolResult>, reason: &str) {
    for call in calls {
        results.push(ToolResult::not_executed(call, reason));
    }
}

fn summary_message(projection: &Projection) -> Message {
    Message::system_text(format!(
        "Previous conversation summary:\n{}",
        projection.prompt()
    ))
}

/// What a side question adds in front of the question itself.
///
/// A side request keeps the main system prompt, which tells the model to
/// inspect files, and carries no tools. A model that is not told that writes
/// its tool-call markup out as prose instead of answering, so the framing says
/// the reply is tool-less and must be a direct answer from the conversation.
const SIDE_QUESTION_PREAMBLE: &str = concat!(
    "A side question about the conversation so far, separate from the main task.\n",
    "No tools are available for this reply: do not call a tool and do not write ",
    "out tool-call markup of any kind.\n",
    "Answer directly in prose from what the conversation already contains, and ",
    "say briefly if the answer needs information it does not contain.",
);

/// The user message a side request ends with: the framing, then the question.
fn side_question(question: &str) -> Message {
    Message::user_text(format!("{SIDE_QUESTION_PREAMBLE}\n\n{question}"))
}

/// The first sentence of a tool description, used as guidance when the config
/// carries no entry for a conditional tool.
fn first_sentence(description: &str) -> String {
    let description = description.trim();

    match description.find(". ") {
        Some(cut) => description[..=cut].to_owned(),
        None => description.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use serde_json::json;
    use tokio_util::sync::CancellationToken;

    use super::*;
    use crate::event::{BoundedEvent, BoundedEventSink, EventEmitter};
    use crate::journal::JournalError;
    use crate::provider::{ModelInfo, ProviderStream};
    use crate::tool::{Tool, ToolEffect, ToolOutput, ToolSpec};

    fn bounded_channel() -> (EventEmitter, tokio::sync::mpsc::Receiver<BoundedEvent>) {
        let (sink, receiver) = BoundedEventSink::new(64);

        (sink.emitter(CancellationToken::new()), receiver)
    }

    /// A journal whose barrier the tools and the provider can see.
    #[derive(Default)]
    struct BarrierJournal {
        ops: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl AgentJournal for BarrierJournal {
        async fn record_message(&self, _message: &Message) -> Result<(), JournalError> {
            self.push("message");

            Ok(())
        }

        async fn record_model_attempt(&self, _attempt: &ModelAttempt) -> Result<(), JournalError> {
            self.push("attempt");

            Ok(())
        }

        async fn record_dispatch(&self, call: &ToolCall) -> Result<(), JournalError> {
            self.push(&format!("dispatch:{}", call.id.as_str()));

            Ok(())
        }

        async fn record_tool_result(&self, _result: &ToolResult) -> Result<(), JournalError> {
            self.push("result");

            Ok(())
        }

        async fn record_usage(
            &self,
            _usage: &UsageRecord,
        ) -> Result<Vec<AgentEvent>, JournalError> {
            self.push("usage");

            Ok(Vec::new())
        }

        async fn record_compaction(
            &self,
            _projection: &CompactionRecord,
        ) -> Result<(), JournalError> {
            Ok(())
        }

        async fn sync(&self) -> Result<(), JournalError> {
            self.push("sync");

            Ok(())
        }
    }

    impl BarrierJournal {
        fn push(&self, op: &str) {
            self.ops.lock().unwrap().push(op.to_owned());
        }
    }

    /// A journal that fails one message write and keeps the rest.
    #[derive(Default)]
    struct FailingMessageJournal {
        fail_at: Mutex<Option<usize>>,
        messages: Mutex<Vec<Message>>,
    }

    #[async_trait]
    impl AgentJournal for FailingMessageJournal {
        async fn record_message(&self, message: &Message) -> Result<(), JournalError> {
            let mut messages = self.messages.lock().unwrap();

            if *self.fail_at.lock().unwrap() == Some(messages.len()) {
                return Err(JournalError::new("message write failed"));
            }

            messages.push(message.clone());

            Ok(())
        }

        async fn record_model_attempt(&self, _attempt: &ModelAttempt) -> Result<(), JournalError> {
            Ok(())
        }

        async fn record_dispatch(&self, _call: &ToolCall) -> Result<(), JournalError> {
            Ok(())
        }

        async fn record_tool_result(&self, _result: &ToolResult) -> Result<(), JournalError> {
            Ok(())
        }

        async fn record_usage(
            &self,
            _usage: &UsageRecord,
        ) -> Result<Vec<AgentEvent>, JournalError> {
            Ok(Vec::new())
        }

        async fn record_compaction(
            &self,
            _projection: &CompactionRecord,
        ) -> Result<(), JournalError> {
            Ok(())
        }

        async fn sync(&self) -> Result<(), JournalError> {
            Ok(())
        }
    }

    /// A provider that notes the moment its request is dispatched.
    struct WatchingProvider {
        steps: Mutex<VecDeque<Vec<Result<ProviderEvent, ProviderError>>>>,
        ops: Arc<Mutex<Vec<String>>>,
    }

    impl WatchingProvider {
        fn new(
            steps: Vec<Vec<Result<ProviderEvent, ProviderError>>>,
            ops: Arc<Mutex<Vec<String>>>,
        ) -> Self {
            Self {
                steps: Mutex::new(steps.into()),
                ops,
            }
        }
    }

    #[async_trait]
    impl Provider for WatchingProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            self.ops.lock().unwrap().push("request".to_owned());

            let step = self.steps.lock().unwrap().pop_front().unwrap_or_default();

            Box::pin(futures_util::stream::iter(step))
        }
    }

    /// A tool that reports what the journal held when it started running.
    struct WatchingTool {
        ops: Arc<Mutex<Vec<String>>>,
        ran: Arc<Mutex<Option<Vec<String>>>>,
    }

    #[async_trait]
    impl Tool for WatchingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "inspect".to_owned(),
                description: "reads the journal".to_owned(),
                parameters: json!({ "type": "object" }),
            }
        }

        fn effect(&self) -> ToolEffect {
            ToolEffect::ReadOnly
        }

        async fn execute(
            &self,
            _call: &ToolCall,
            _ctx: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            // What the journal held at the moment the call started.
            *self.ran.lock().unwrap() = Some(self.ops.lock().unwrap().clone());
            self.ops.lock().unwrap().push("execute".to_owned());

            Ok(ToolOutput::text("inspected"))
        }
    }

    /// A read-only file target codemode can compose.
    struct TargetTool;

    #[async_trait]
    impl Tool for TargetTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "read_file".to_owned(),
                description: "reads a file".to_owned(),
                parameters: json!({ "type": "object" }),
            }
        }

        fn effect(&self) -> ToolEffect {
            ToolEffect::ReadOnly
        }

        async fn execute(
            &self,
            _call: &ToolCall,
            _ctx: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("read"))
        }
    }

    /// A runner that never launches: the offered-tools tests only need the host
    /// to have a runner, not a worker.
    struct NoopRunner;

    #[async_trait]
    impl crate::codemode::Runner for NoopRunner {
        async fn start(
            &self,
            _deadline: tokio::time::Instant,
        ) -> Result<Box<dyn crate::codemode::Worker>, String> {
            Err("no worker".to_owned())
        }
    }

    struct LoggingTool {
        name: &'static str,
        metadata: Option<&'static crate::tool::ToolMetadata>,
    }

    #[async_trait]
    impl Tool for LoggingTool {
        fn metadata(&self) -> Option<&'static crate::tool::ToolMetadata> {
            self.metadata
        }

        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.to_owned(),
                description: "logged tool".to_owned(),
                parameters: json!({ "type": "object" }),
            }
        }

        fn effect(&self) -> ToolEffect {
            ToolEffect::ReadOnly
        }

        async fn execute(
            &self,
            _call: &ToolCall,
            _context: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            Ok(ToolOutput::text("ok"))
        }
    }

    static LOGGED_TOOL: crate::tool::ToolMetadata = crate::tool::ToolMetadata {
        name: "logged",
        label: "Logged",
        action: None,
        guidance: None,
        log_name: true,
    };

    static HIDDEN_TOOL: crate::tool::ToolMetadata = crate::tool::ToolMetadata {
        name: "hidden",
        label: "Hidden",
        action: None,
        guidance: None,
        log_name: false,
    };

    #[derive(Clone, Default)]
    struct DispatchLog {
        tools: Arc<Mutex<Vec<String>>>,
    }

    impl tracing::Subscriber for DispatchLog {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, event: &tracing::Event<'_>) {
            struct ToolField(Option<String>);

            impl tracing::field::Visit for ToolField {
                fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
                    if field.name() == "tool" {
                        self.0 = Some(value.to_owned());
                    }
                }

                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "tool" {
                        self.0 = Some(format!("{value:?}").trim_matches('"').to_owned());
                    }
                }
            }

            let mut field = ToolField(None);
            event.record(&mut field);

            if let Some(tool) = field.0 {
                self.tools.lock().unwrap().push(tool);
            }
        }

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    #[tokio::test]
    async fn dispatch_logs_metadata_names_and_filters_hidden_or_external_tools() {
        let call = |id: &str, name: &str| ToolCall::new(id, name, json!({}));
        let provider = WatchingProvider::new(
            vec![
                vec![
                    Ok(ProviderEvent::ToolCallComplete(call("c1", "logged"))),
                    Ok(ProviderEvent::ToolCallComplete(call("c2", "hidden"))),
                    Ok(ProviderEvent::ToolCallComplete(call(
                        "c3",
                        "mcp__server__remote",
                    ))),
                    Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
                ],
                vec![
                    Ok(ProviderEvent::TextDelta("done".to_owned())),
                    Ok(ProviderEvent::Finished(FinishReason::Stop)),
                ],
            ],
            Arc::new(Mutex::new(Vec::new())),
        );
        let mut registry = ToolRegistry::new();

        registry.register(LoggingTool {
            name: "logged",
            metadata: Some(&LOGGED_TOOL),
        });
        registry.register(LoggingTool {
            name: "hidden",
            metadata: Some(&HIDDEN_TOOL),
        });
        registry.register(LoggingTool {
            name: "mcp__server__remote",
            metadata: None,
        });

        let agent = Agent::new(
            Arc::new(provider),
            Arc::new(registry),
            Policy::new(Mode::Coding),
            AgentConfig::new("test/model", "system"),
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );
        let logs = DispatchLog::default();
        let _guard = tracing::subscriber::set_default(logs.clone());
        let (emitter, _events) = bounded_channel();
        let mut conversation = Conversation::new();

        conversation.push_user_text("go");

        agent
            .run(&mut conversation, &emitter, &CancellationToken::new())
            .await
            .expect("turn");

        assert_eq!(
            logs.tools.lock().unwrap().as_slice(),
            ["logged", "logged", "other", "other", "mcp", "mcp"]
        );
    }

    fn agent_with(tools: ToolRegistry) -> Agent {
        Agent::builder(
            Arc::new(WatchingProvider::new(
                Vec::new(),
                Arc::new(Mutex::new(Vec::new())),
            )),
            Arc::new(tools),
            Policy::new(Mode::Coding),
            AgentConfig::new("test/model", "system"),
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        )
        .codemode(Arc::new(NoopRunner), crate::codemode::DEFAULT_TIMEOUT)
        .build()
    }

    /// Codemode is offered only when the request has something to compose, and
    /// its guidance travels with that request instead of the static prompt.
    #[test]
    fn codemode_is_offered_only_with_an_eligible_target() {
        let mut tools = ToolRegistry::new();
        tools.register(crate::codemode::Codemode);

        let (specs, conditional) = agent_with(tools).offered_tools(&AgentId::root());

        assert!(
            specs.iter().all(|spec| spec.name != crate::codemode::NAME),
            "codemode has no target to compose: {specs:?}"
        );
        assert!(
            !conditional.contains(crate::codemode::NAME),
            "{conditional}"
        );
    }

    #[test]
    fn codemode_is_offered_with_a_file_target() {
        let mut tools = ToolRegistry::new();
        tools.register(crate::codemode::Codemode);
        tools.register(TargetTool);

        let (specs, conditional) = agent_with(tools).offered_tools(&AgentId::root());

        assert!(
            specs.iter().any(|spec| spec.name == crate::codemode::NAME),
            "an eligible target offers codemode: {specs:?}"
        );
        assert!(
            conditional.contains("- `codemode`:"),
            "the request guidance names codemode: {conditional}"
        );
    }

    /// The no-replay contract: the dispatch intent is on the disk before the
    /// call can have a side effect, and every other record of the step waits for
    /// its own boundary instead of paying a barrier each.
    #[tokio::test]
    async fn a_dispatch_intent_is_durable_before_its_tool_runs() {
        let ops = Arc::new(Mutex::new(Vec::new()));
        let ran = Arc::new(Mutex::new(None));
        let call = ToolCall::new("call-1", "inspect", json!({}));
        let provider = WatchingProvider::new(
            vec![
                vec![
                    Ok(ProviderEvent::ToolCallComplete(call.clone())),
                    Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
                ],
                vec![
                    Ok(ProviderEvent::TextDelta("done".to_owned())),
                    Ok(ProviderEvent::Finished(FinishReason::Stop)),
                ],
            ],
            Arc::clone(&ops),
        );
        let journal = Arc::new(BarrierJournal {
            ops: Arc::clone(&ops),
        });
        let mut registry = ToolRegistry::new();

        registry.register_arc(Arc::new(WatchingTool {
            ops: Arc::clone(&ops),
            ran: Arc::clone(&ran),
        }));

        let mut agent = Agent::new(
            Arc::new(provider),
            Arc::new(registry),
            Policy::new(Mode::Coding),
            AgentConfig::new("test/model", "system"),
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );

        agent.set_journal(Arc::clone(&journal) as Arc<dyn AgentJournal>);

        let (emitter, _events) = bounded_channel();
        let mut conversation = Conversation::new();

        conversation.push_user_text("go");

        agent
            .run(&mut conversation, &emitter, &CancellationToken::new())
            .await
            .expect("turn");

        let started_with = ran.lock().unwrap().clone().expect("the tool ran");

        assert_eq!(
            started_with,
            vec![
                "attempt",
                "sync",
                "request",
                "usage",
                "message",
                "dispatch:call-1",
                "sync"
            ],
            "the intent and its barrier land before the tool starts"
        );
        assert_eq!(
            ops.lock().unwrap().as_slice(),
            [
                "attempt",
                "sync",
                "request",
                "usage",
                "message",
                "dispatch:call-1",
                "sync",
                "execute",
                "result",
                "attempt",
                "sync",
                "request",
                "usage",
                "message",
                "sync",
            ],
            "one barrier per step boundary, and one for the turn's last records"
        );
    }

    /// A board notice queued for a running turn is replaced by the next one, so
    /// the same post is never handed to the model twice, while steer text always
    /// runs and keeps its order.
    #[test]
    fn steering_coalesces_undelivered_board_notices_and_keeps_text() {
        let steering = Steering::default();

        steering.push("first instruction");
        steering.push_board("<board_notice>#1</board_notice>".to_owned(), 1);
        steering.push_board_message(
            "<board_notice>#1 #2</board_notice>".to_owned(),
            2,
            "second instruction".to_owned(),
        );
        steering.push("");
        steering.push("  ");
        steering.push_board("<board_notice>#1 #2 #3</board_notice>".to_owned(), 3);

        let inputs = steering.drain();
        let sent: Vec<String> = inputs.iter().flat_map(|input| input.messages()).collect();

        assert_eq!(
            sent,
            vec![
                "first instruction".to_owned(),
                "second instruction".to_owned(),
                "<board_notice>#1 #2 #3</board_notice>".to_owned(),
            ],
            "an empty steer is no message, and the newest notice supersedes every earlier one"
        );
        assert_eq!(inputs[2].notice_upto(), Some(3));

        // The reverse order too: a steer carrying a newer notice drops a
        // standalone older notice so the earlier post is never shown twice.
        steering.push_board("<board_notice>#4</board_notice>".to_owned(), 4);
        steering.push_board_message(
            "<board_notice>#4 #5</board_notice>".to_owned(),
            5,
            "third instruction".to_owned(),
        );

        let sent: Vec<String> = steering
            .drain()
            .iter()
            .flat_map(|input| input.messages())
            .collect();

        assert_eq!(
            sent,
            vec![
                "<board_notice>#4 #5</board_notice>".to_owned(),
                "third instruction".to_owned(),
            ]
        );
    }

    /// The watermark only moves forward, so an out-of-order delivery cannot make
    /// the runtime hand the same post to the model again.
    #[test]
    fn the_delivered_board_watermark_only_grows() {
        let steering = Steering::default();

        steering.mark_delivered_board(4);
        steering.mark_delivered_board(2);

        assert_eq!(steering.delivered_board(), 4);
    }

    /// A board notice and the steer text that rode with it reach the turn as two
    /// user messages. One message carrying both would draw as raw escaped XML:
    /// a board envelope with anything after its closing tag does not parse.
    #[tokio::test]
    async fn a_board_notice_and_steer_text_are_delivered_as_two_messages() {
        const NOTICE: &str = "<board_notice swarm=\"calc\">\n<post id=\"7\" \
            from=\"coordinator\" to=\"lexer\" at=\"1\">run &quot;tests&quot; -&gt; \
            green</post>\nReply with board_post. Posts are shared with the whole \
            swarm.\n</board_notice>";
        const STEER: &str = "also check the tests";

        let ops = Arc::new(Mutex::new(Vec::new()));
        let provider = WatchingProvider::new(
            vec![vec![
                Ok(ProviderEvent::TextDelta("on it".to_owned())),
                Ok(ProviderEvent::Finished(FinishReason::Stop)),
            ]],
            Arc::clone(&ops),
        );
        let agent = Agent::new(
            Arc::new(provider),
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            AgentConfig::new("test/model", "system"),
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );

        agent
            .steering
            .push_board_message(NOTICE.to_owned(), 7, STEER.to_owned());

        let (emitter, mut events) = bounded_channel();
        let mut conversation = Conversation::new();

        agent
            .run(&mut conversation, &emitter, &CancellationToken::new())
            .await
            .expect("turn");

        let delivered = std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| event.event)
            .filter_map(|event| match event {
                AgentEvent::UserMessage { text, source, .. } => Some((text, source)),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            delivered,
            vec![
                (NOTICE.to_owned(), crate::event::UserMessageSource::Steered),
                (STEER.to_owned(), crate::event::UserMessageSource::Steered),
            ],
            "the notice and the text are separate messages"
        );

        let user: Vec<String> = conversation
            .messages()
            .iter()
            .filter(|message| message.role == crate::Role::User)
            .map(|message| message.text())
            .collect();

        assert_eq!(user, vec![NOTICE.to_owned(), STEER.to_owned()]);
        assert!(
            crate::notice::parse_notice(&user[0]).is_some(),
            "the notice keeps the envelope the display decodes"
        );
        assert_eq!(agent.delivered_board(), 7);
    }

    /// A failed board notice or steer text write restores only what was not
    /// recorded: the notice is never delivered twice, and the text keeps its
    /// skill activation.
    #[tokio::test]
    async fn a_failed_board_steer_restores_only_undelivered_parts() {
        const NOTICE: &str = "<board_notice swarm=\"calc\">\n<post id=\"7\" \
            from=\"coordinator\" to=\"lexer\" at=\"1\">run tests</post>\nReply with \
            board_post. Posts are shared with the whole swarm.\n</board_notice>";
        const STEER: &str = "also check the tests";
        let activation = SkillActivation::new(
            crate::event::SkillInvocation::new("review", Some("src/lib.rs".to_owned())),
            false,
            None,
            None,
            None,
        );

        for fail_at in [0, 1] {
            let ops = Arc::new(Mutex::new(Vec::new()));
            let provider = WatchingProvider::new(
                vec![vec![
                    Ok(ProviderEvent::TextDelta("on it".to_owned())),
                    Ok(ProviderEvent::Finished(FinishReason::Stop)),
                ]],
                Arc::clone(&ops),
            );
            let journal = Arc::new(FailingMessageJournal {
                fail_at: Mutex::new(Some(fail_at)),
                ..Default::default()
            });
            let mut agent = Agent::new(
                Arc::new(provider),
                Arc::new(ToolRegistry::new()),
                Policy::new(Mode::Coding),
                AgentConfig::new("test/model", "system"),
                ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
            );

            agent.set_journal(Arc::clone(&journal) as Arc<dyn AgentJournal>);
            agent.steering.push_skill_with(
                Some((7, NOTICE.to_owned())),
                STEER,
                false,
                activation.clone(),
            );

            let (emitter, _events) = bounded_channel();
            let mut conversation = Conversation::new();
            let error = agent
                .run(&mut conversation, &emitter, &CancellationToken::new())
                .await
                .expect_err("the message write fails");

            assert!(matches!(error, AgentError::Journal(_)), "{error}");
            assert_eq!(journal.messages.lock().unwrap().len(), fail_at);
            assert_eq!(conversation.len(), fail_at);

            let pending: Vec<PendingSteer> = agent
                .steering
                .queue()
                .iter()
                .cloned()
                .flat_map(SteerInput::pending_steers)
                .collect();

            if fail_at == 0 {
                assert_eq!(pending.len(), 2);
                assert_eq!(pending[0].text, NOTICE);
                assert_eq!(pending[0].skill, None);
                assert_eq!(pending[1].text, STEER);
                assert_eq!(pending[1].skill.as_ref(), Some(&activation));
            } else {
                assert_eq!(pending.len(), 1);
                assert_eq!(pending[0].text, STEER);
                assert_eq!(pending[0].skill.as_ref(), Some(&activation));
                assert_eq!(agent.delivered_board(), 7);
            }

            // Retrying after the write failure delivers each message once.
            *journal.fail_at.lock().unwrap() = None;

            let (emitter, _events) = bounded_channel();

            agent
                .run(&mut conversation, &emitter, &CancellationToken::new())
                .await
                .expect("retry succeeds");

            let texts: Vec<String> = journal
                .messages
                .lock()
                .unwrap()
                .iter()
                .filter(|message| message.role == crate::Role::User)
                .map(Message::text)
                .collect();

            assert_eq!(texts, [NOTICE.to_owned(), STEER.to_owned()]);
            assert_eq!(
                journal
                    .messages
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|message| message.text() == STEER)
                    .and_then(Message::skill_invocation),
                Some(&activation.invocation)
            );
            assert_eq!(agent.delivered_board(), 7);
        }
    }

    /// A message delivered to a member keeps its provenance: the event says so,
    /// so a live member view draws a received block, and the journaled message
    /// says so, so a rebuilt one draws the same block.
    #[tokio::test]
    async fn a_delivered_message_carries_its_provenance_into_the_conversation() {
        const MESSAGE: &str = "also check the lexer";

        let ops = Arc::new(Mutex::new(Vec::new()));
        let provider = WatchingProvider::new(
            vec![vec![
                Ok(ProviderEvent::TextDelta("on it".to_owned())),
                Ok(ProviderEvent::Finished(FinishReason::Stop)),
            ]],
            Arc::clone(&ops),
        );
        let agent = Agent::new(
            Arc::new(provider),
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            AgentConfig::new("test/model", "system"),
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );

        agent.steering.push_delivered(MESSAGE.to_owned());

        let (emitter, mut events) = bounded_channel();
        let mut conversation = Conversation::new();

        agent
            .run(&mut conversation, &emitter, &CancellationToken::new())
            .await
            .expect("turn");

        let delivered = std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| event.event)
            .filter_map(|event| match event {
                AgentEvent::UserMessage {
                    text,
                    source,
                    delivery_id,
                    ..
                } => Some((text, source, delivery_id)),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].0, MESSAGE);
        assert_eq!(delivered[0].1, crate::event::UserMessageSource::Delivered);
        let event_delivery = delivered[0].2.clone().expect("the live delivery has an id");

        let delivered = conversation
            .messages()
            .iter()
            .find(|message| message.role == crate::Role::User)
            .expect("the delivered message reached the conversation");

        assert_eq!(delivered.text(), MESSAGE);
        assert_eq!(
            delivered.source(),
            Some(crate::message::MessageSource::Delivered)
        );
        assert_eq!(
            delivered.delivery_id(),
            Some(event_delivery.as_str()),
            "the journal and the live event describe one delivery"
        );
    }

    struct NoopAccounting;

    #[async_trait]
    impl CompactionAccounting for NoopAccounting {
        async fn record_attempt(
            &self,
            _attempt: &ModelAttempt,
        ) -> Result<(), crate::journal::JournalError> {
            Ok(())
        }

        async fn record_usage(
            &self,
            _usage: &UsageRecord,
        ) -> Result<(), crate::journal::JournalError> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct CaptureCompactor {
        input: Mutex<Vec<Message>>,
    }

    #[async_trait]
    impl ContextCompactor for CaptureCompactor {
        async fn summarize(
            &self,
            prefix: &[Message],
            _model: &str,
            _agent: &str,
            _request_prefix: &str,
            _limits: crate::compaction::CompactionLimits<'_>,
            _accounting: &dyn CompactionAccounting,
            _cancel: &CancellationToken,
        ) -> Result<CompactionOutput, CompactionError> {
            *self.input.lock().unwrap() = prefix.to_vec();
            Ok(CompactionOutput {
                summary: "new".into(),
                chunks: 1,
                truncated: false,
            })
        }
    }

    #[tokio::test]
    async fn a_prefix_checkpoint_rebuilds_when_the_previous_summary_read_past_it() {
        let mut messages = Vec::new();
        for index in 0..24 {
            let padding = "p".repeat(200);
            if index % 2 == 0 {
                messages.push(Message::user_text(format!("msg {index} {padding}")));
            } else {
                messages.push(Message::assistant(vec![Content::text(format!(
                    "answer {index} {padding} {}",
                    if (16..20).contains(&index) {
                        "DROPPED_MARKER"
                    } else {
                        ""
                    }
                ))]));
            }
        }
        let previous = Projection {
            summary: "previous saw DROPPED_MARKER".into(),
            covered_messages: 10,
            checkpoint: Some(crate::context::Checkpoint {
                user_positions: vec![0],
                read: 20,
                replaced: 10,
                retained: 14,
                before: 100,
                after: 90,
                elapsed_ms: 0,
                summary_chars: 27,
            }),
        };
        let compactor = CaptureCompactor::default();
        let config = AgentConfig::new("test/model", "system");
        let cancel = CancellationToken::new();
        let (output, read) = Agent::summarize_compaction(CompactionJob {
            config: &config,
            compactor: &compactor,
            messages: &messages,
            base: 0,
            previous: Some(&previous),
            covered: 10,
            replace: 14,
            focus: "",
            request_prefix: "p",
            limit: 2_000,
            accounting: &NoopAccounting,
            cancel: &cancel,
        })
        .await
        .unwrap();
        assert_eq!(read, 14);
        assert_eq!(output.summary, "new");
        {
            let input = compactor.input.lock().unwrap();
            assert_eq!(input.len(), 14);
            assert!(
                !input
                    .iter()
                    .any(|message| message.text().contains("DROPPED_MARKER"))
            );
            assert!(input.iter().any(|message| message.text().contains("msg 0")));
        }
        let projection = Projection {
            summary: output.summary,
            covered_messages: 14,
            checkpoint: Some(crate::context::Checkpoint {
                user_positions: Vec::new(),
                read: 14,
                replaced: 14,
                retained: messages.len() - 14,
                before: 100,
                after: 90,
                elapsed_ms: 0,
                summary_chars: 3,
            }),
        };
        assert_eq!(projection.read_through(), 14);
        assert!(projection.valid_for(&messages));

        // A compatible previous summary is still carried forward once.
        let compatible = Projection {
            summary: "previous within prefix".into(),
            covered_messages: 10,
            checkpoint: Some(crate::context::Checkpoint {
                user_positions: Vec::new(),
                read: 10,
                replaced: 10,
                retained: 14,
                before: 100,
                after: 90,
                elapsed_ms: 0,
                summary_chars: 22,
            }),
        };
        let compactor = CaptureCompactor::default();
        let (_, read) = Agent::summarize_compaction(CompactionJob {
            config: &config,
            compactor: &compactor,
            messages: &messages,
            base: 0,
            previous: Some(&compatible),
            covered: 10,
            replace: 14,
            focus: "",
            request_prefix: "p",
            limit: 100_000,
            accounting: &NoopAccounting,
            cancel: &cancel,
        })
        .await
        .unwrap();
        assert_eq!(read, 24);
        {
            let input = compactor.input.lock().unwrap();
            assert!(input[0].text().contains("previous within prefix"));
        }

        // A covered prefix stays in the prior summary; only the suffix is held
        // by a background snapshot.
        let compactor = CaptureCompactor::default();
        let suffix = &messages[10..];
        let (_, read) = Agent::summarize_compaction(CompactionJob {
            config: &config,
            compactor: &compactor,
            messages: suffix,
            base: 10,
            previous: Some(&compatible),
            covered: 10,
            replace: 14,
            focus: "",
            request_prefix: "p",
            limit: 100_000,
            accounting: &NoopAccounting,
            cancel: &cancel,
        })
        .await
        .unwrap();
        assert_eq!(read, 24);
        let input = compactor.input.lock().unwrap();
        assert_eq!(input.len(), 1 + suffix.len());
        assert!(input[0].text().contains("previous within prefix"));
    }

    struct CountingCompactor {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        summary: String,
    }

    #[async_trait]
    impl ContextCompactor for CountingCompactor {
        async fn summarize(
            &self,
            _prefix: &[Message],
            _model: &str,
            _agent: &str,
            _request_prefix: &str,
            _limits: crate::compaction::CompactionLimits<'_>,
            _accounting: &dyn CompactionAccounting,
            _cancel: &CancellationToken,
        ) -> Result<CompactionOutput, CompactionError> {
            self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Ok(CompactionOutput {
                summary: self.summary.clone(),
                chunks: 1,
                truncated: false,
            })
        }
    }

    struct BlockingCompactor {
        calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        entered: std::sync::Arc<tokio::sync::Notify>,
        gate: std::sync::Arc<tokio::sync::Notify>,
        cancelled: std::sync::Arc<AtomicBool>,
    }

    #[async_trait]
    impl ContextCompactor for BlockingCompactor {
        async fn summarize(
            &self,
            _prefix: &[Message],
            _model: &str,
            _agent: &str,
            _request_prefix: &str,
            _limits: crate::compaction::CompactionLimits<'_>,
            _accounting: &dyn CompactionAccounting,
            cancel: &CancellationToken,
        ) -> Result<CompactionOutput, CompactionError> {
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if call == 0 {
                self.entered.notify_one();
                self.gate.notified().await;
                if cancel.is_cancelled() {
                    self.cancelled
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    return Err(CompactionError::Cancelled);
                }
            }
            Ok(CompactionOutput {
                summary: "foreground".into(),
                chunks: 1,
                truncated: false,
            })
        }
    }

    #[tokio::test]
    async fn foreground_compaction_does_not_wait_for_cancelled_preparation() {
        let mut config = AgentConfig::new("test/model", "system");
        config.model.context_limit = Some(100_000);
        config.model.max_output_tokens = None;
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let entered = std::sync::Arc::new(tokio::sync::Notify::new());
        let gate = std::sync::Arc::new(tokio::sync::Notify::new());
        let cancelled = std::sync::Arc::new(AtomicBool::new(false));
        let mut agent = Agent::new(
            std::sync::Arc::new(crate::provider::UnavailableProvider),
            std::sync::Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            config,
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );
        agent.set_compactor(std::sync::Arc::new(BlockingCompactor {
            calls: std::sync::Arc::clone(&calls),
            entered: std::sync::Arc::clone(&entered),
            gate: std::sync::Arc::clone(&gate),
            cancelled: std::sync::Arc::clone(&cancelled),
        }));
        let mut conversation = Conversation::new();
        while estimate_messages(conversation.messages()) < 76_000 {
            conversation.push_user_text("u".repeat(5_000));
            conversation.push(Message::assistant(vec![Content::text("a".repeat(5_000))]));
        }
        let (events, _rx) = bounded_channel();
        let cancel = CancellationToken::new();
        agent.prepare_checkpoint(&conversation, &events).await;
        tokio::time::timeout(std::time::Duration::from_secs(1), entered.notified())
            .await
            .expect("background preparation started");

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            agent.compact(&conversation, 0, 0, &events, &cancel),
        )
        .await
        .expect("foreground compaction must not wait for preparation")
        .expect("foreground compaction succeeds");
        assert_eq!(agent.projection().unwrap().summary, "foreground");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        // A settling cancelled task blocks starting a duplicate background pass.
        agent.prepare_checkpoint(&conversation, &events).await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);

        gate.notify_one();
        agent.drain_preparation().await.unwrap();
        assert!(cancelled.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_non_shrinking_candidate_falls_back_to_a_newer_foreground_cut() {
        let mut config = AgentConfig::new("test/model", "system");
        config.model.context_limit = Some(40_000);
        config.model.max_output_tokens = None;
        config.keep_recent_tokens = 320;
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut agent = Agent::new(
            std::sync::Arc::new(crate::provider::UnavailableProvider),
            std::sync::Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            config,
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );
        agent.set_compactor(std::sync::Arc::new(CountingCompactor {
            calls: std::sync::Arc::clone(&calls),
            summary: "ok".into(),
        }));
        let mut conversation = Conversation::new();
        for index in 0..3 {
            conversation.push_user_text(format!("turn {index} {}", "u".repeat(600)));
            conversation.push(Message::assistant(vec![Content::text("a".repeat(600))]));
        }
        let history = conversation.messages().to_vec();
        let output = CompactionOutput {
            summary: "too large".repeat(1_000),
            chunks: 1,
            truncated: false,
        };
        let read = history.len();
        let task = tokio::spawn(async move { Ok((output, read)) });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        agent.preparation.lock().unwrap().replace(Preparation {
            snapshot: std::sync::Arc::new(history.clone()),
            covered: 0,
            end: history.len(),
            replace: 2,
            started: std::time::Instant::now(),
            task,
            cancel: Some(CancellationToken::new().drop_guard()),
            compactor: std::sync::Arc::new(CountingCompactor {
                calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                summary: "candidate".into(),
            }),
        });
        let (events, _rx) = bounded_channel();
        let cancel = CancellationToken::new();
        agent
            .compact(&conversation, 0, 0, &events, &cancel)
            .await
            .unwrap();
        let projection = agent.projection().unwrap();
        assert_eq!(projection.summary, "ok");
        assert_eq!(projection.covered_messages, 4);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_candidate_that_only_fits_before_checkpoint_framing_falls_back() {
        let mut config = AgentConfig::new("test/model", "system");
        config.model.context_limit = Some(10_000);
        config.model.max_output_tokens = None;
        config.keep_recent_tokens = 500;
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut agent = Agent::new(
            std::sync::Arc::new(crate::provider::UnavailableProvider),
            std::sync::Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            config,
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );
        agent.set_compactor(std::sync::Arc::new(CountingCompactor {
            calls: std::sync::Arc::clone(&calls),
            summary: "ok".into(),
        }));
        let mut conversation = Conversation::new();
        conversation.push_user_text("u".repeat(2_000));
        conversation.push(Message::assistant(vec![Content::text("a".repeat(26_000))]));
        for index in 0..4 {
            conversation.push_user_text(format!("turn {index} {}", "t".repeat(3_600)));
            conversation.push(Message::assistant(vec![Content::text("b".repeat(3_600))]));
        }
        let history = conversation.messages().to_vec();
        let reserve: u64 = 2_500;
        let available: u64 = 7_500;
        let tail_tokens = estimate_messages(&history[2..]);
        let mut bytes =
            usize::try_from((available.saturating_sub(1) - tail_tokens).saturating_mul(4))
                .unwrap_or(0);
        let (summary, after) = loop {
            let summary = "s".repeat(bytes);
            let old = tail_tokens.saturating_add(estimate_tokens(&summary));
            let (_, _, after) = render_projection(
                &history,
                None,
                0,
                0,
                0,
                2,
                history.len(),
                &summary,
                0,
                10_000,
                reserve,
            );
            if old < available && after >= available {
                break (summary, after);
            }
            if old >= available {
                bytes = bytes.saturating_sub(4);
            } else {
                bytes += 4;
            }
        };
        assert!(after >= available);
        let output = CompactionOutput {
            summary,
            chunks: 1,
            truncated: false,
        };
        let read = history.len();
        let task = tokio::spawn(async move { Ok((output, read)) });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        agent.preparation.lock().unwrap().replace(Preparation {
            snapshot: std::sync::Arc::new(history.clone()),
            covered: 0,
            end: history.len(),
            replace: 2,
            started: std::time::Instant::now(),
            task,
            cancel: Some(CancellationToken::new().drop_guard()),
            compactor: std::sync::Arc::new(CountingCompactor {
                calls: std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                summary: "candidate".into(),
            }),
        });
        let (events, _rx) = bounded_channel();
        let cancel = CancellationToken::new();
        agent
            .compact(&conversation, 0, 0, &events, &cancel)
            .await
            .unwrap();
        assert_eq!(agent.projection().unwrap().summary, "ok");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    struct StaleCompactor;

    #[async_trait]
    impl ContextCompactor for StaleCompactor {
        fn is_current(&self) -> bool {
            false
        }

        async fn summarize(
            &self,
            _prefix: &[Message],
            _model: &str,
            _agent: &str,
            _request_prefix: &str,
            _limits: crate::compaction::CompactionLimits<'_>,
            _accounting: &dyn CompactionAccounting,
            _cancel: &CancellationToken,
        ) -> Result<CompactionOutput, CompactionError> {
            panic!("a stale compactor must not summarize")
        }
    }

    #[tokio::test]
    async fn a_finished_candidate_from_a_stale_generation_is_not_adopted() {
        let mut config = AgentConfig::new("test/model", "system");
        config.model.context_limit = Some(40_000);
        config.model.max_output_tokens = None;
        config.keep_recent_tokens = 500;
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut agent = Agent::new(
            std::sync::Arc::new(crate::provider::UnavailableProvider),
            std::sync::Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            config,
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );
        agent.set_compactor(std::sync::Arc::new(CountingCompactor {
            calls: std::sync::Arc::clone(&calls),
            summary: "fresh".into(),
        }));
        let mut conversation = Conversation::new();
        for index in 0..6 {
            conversation.push_user_text(format!("turn {index} {}", "u".repeat(1_000)));
            conversation.push(Message::assistant(vec![Content::text("a".repeat(1_000))]));
        }
        let history = conversation.messages().to_vec();
        let output = CompactionOutput {
            summary: "stale".into(),
            chunks: 1,
            truncated: false,
        };
        let read = history.len();
        let task = tokio::spawn(async move { Ok((output, read)) });
        while !task.is_finished() {
            tokio::task::yield_now().await;
        }
        agent.preparation.lock().unwrap().replace(Preparation {
            snapshot: std::sync::Arc::new(history.clone()),
            covered: 0,
            end: history.len(),
            replace: history.len() - 1,
            started: std::time::Instant::now(),
            task,
            cancel: Some(CancellationToken::new().drop_guard()),
            compactor: std::sync::Arc::new(StaleCompactor),
        });
        let (events, _rx) = bounded_channel();
        let cancel = CancellationToken::new();
        agent
            .compact(&conversation, 0, 0, &events, &cancel)
            .await
            .unwrap();
        assert_eq!(agent.projection().unwrap().summary, "fresh");
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
