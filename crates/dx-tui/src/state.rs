use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use dx_core::TurnFinishReason;
use dx_core::event::{AgentEvent, EventIdentity, UsageKind};
use dx_core::provider::ReasoningProfile;
use dx_core::subagent::ChildStatus;
use dx_core::tool::ToolStatus;
use dx_core::usage::{Decimal, Total};

use crate::bridge::{BtwRequestId, UiControl, UiEvent};
use crate::edit::Editor;
use crate::theme::Theme;

mod agents;
mod btw;
mod catalog;
mod completion;
mod discovery;
mod gates;
mod history;
mod login;
mod member;
mod mention;
mod onboarding;
mod overlays;
mod processes;
mod queue;
mod reasoning;
mod rewind;
mod sessions;
mod streams;
mod swarm;
mod tools;
mod transcript;
mod turn;

use agents::{AgentReport, Agents};
use btw::Btw;
pub use catalog::Catalog;
use completion::Completions;
use discovery::Discovery;
use gates::SessionGates;
use history::PromptHistory;
pub use login::{LitellmLoginStage, Login, LoginApply, LoginModal, LoginOrigin};
pub use member::MemberView;
pub use mention::{
    ComposerRoute, PromptRoute, SkillTarget, route_composer, route_prompt, skill_target,
};
pub use onboarding::{
    Onboarding, OnboardingChoice, OnboardingStep, PROVIDERS as ONBOARDING_PROVIDERS,
    SKIP_DESCRIPTION as ONBOARDING_SKIP_DESCRIPTION, SKIP_LABEL as ONBOARDING_SKIP_LABEL,
};
pub use overlays::{Overlays, PlanAction, PlanChoice, UsagePanel, UsagePanelScope, UsageSection};
pub(crate) use overlays::{UsagePanelData, picker_position, tab_step};
use processes::Processes;
use queue::Queue;
pub use reasoning::{Reasoning, ReasoningSource};
use rewind::Rewind;
use sessions::SessionList;
pub use streams::Streams;
pub use swarm::{PostView, SwarmView};
use tools::ToolOutcome;
pub use tools::ToolRuns;
pub use transcript::{BusyTurn, Point, RowKey, Selection, Transcript, TranscriptView, ViewMemory};

/// The most previous views a back stack retains.
pub(crate) const MAX_VIEW_STACK: usize = 64;
/// The most per-view memory records retained for a session epoch.
pub(crate) const MAX_VIEW_MEMORY: usize = 64;
use turn::TurnState;

/// What a `↓` press opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum DownView {
    Agents,
    Processes,
    Tasks,
    Mcp,
    /// The swarm board drawer.
    Board,
}

/// Identity of one transcript view in the session.
///
/// `agent` is `None` for the root transcript and the member id for a member
/// view. The epoch binds the view to the session generation that produced it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ViewKey {
    pub epoch: u64,
    pub agent: Option<String>,
}

impl ViewKey {
    pub fn root(epoch: u64) -> Self {
        Self { epoch, agent: None }
    }

    pub fn member(epoch: u64, agent: impl Into<String>) -> Self {
        Self {
            epoch,
            agent: Some(agent.into()),
        }
    }
}

/// Static information shown in the header.
#[derive(Debug, Clone)]
pub struct Header {
    pub model: String,
    pub mode: dx_core::policy::Mode,
    pub session_id: String,
    pub project_root: PathBuf,
    pub launch_dir: PathBuf,
    pub version: String,
    /// Current Git branch of the launch directory, when one is known.
    pub branch: Option<String>,
}

/// How a tool preview should be colored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreviewKind {
    None,
    Diff,
    Code,
    Audit,
}

/// One nested call retained for a codemode script's expandable audit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewNestedCall {
    pub id: String,
    pub tool: String,
    /// Serialized arguments from the broker event or restored audit.
    pub arguments: Option<String>,
    /// Display status label; `None` while the nested call is still pending.
    pub status: Option<String>,
    pub content: String,
    pub truncated: bool,
    pub progress: String,
}

/// Display-only preview derived from a tool call and its result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPreview {
    pub text: String,
    pub kind: PreviewKind,
    pub language: Option<String>,
    /// Display-safe JavaScript source retained for a codemode call.
    pub source: Option<String>,
    /// Ordered nested calls from a codemode script's audit.
    pub nested: Vec<PreviewNestedCall>,
}

impl Default for ToolPreview {
    fn default() -> Self {
        Self {
            text: String::new(),
            kind: PreviewKind::None,
            language: None,
            source: None,
            nested: Vec::new(),
        }
    }
}

impl ToolPreview {
    pub fn is_empty(&self) -> bool {
        self.kind == PreviewKind::None || self.text.is_empty()
    }
}

fn question_summary(answered: bool, content: &str) -> String {
    if !answered {
        return "Question dismissed or unavailable".to_owned();
    }

    let answer = content.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = answer.chars();
    let shown: String = chars.by_ref().take(160).collect();
    let suffix = if chars.next().is_some() { "…" } else { "" };
    format!("Answer: {shown}{suffix}")
}

fn question_entry(
    call_id: String,
    status: ToolStatus,
    content: &str,
    run: Option<ToolRun>,
) -> Entry {
    Entry::Tool {
        call_id,
        name: "ask_user_question".to_owned(),
        status: status_label(status),
        title: question_summary(status == ToolStatus::Ok, content),
        content: String::new(),
        truncated: false,
        preview: ToolPreview::default(),
        duration: run.as_ref().map(|run| run.started.elapsed()),
        placement: run.map_or_else(CardPlacement::default, |run| run.placement),
        images: Vec::new(),
        facts: None,
    }
}

/// Short, human-facing tool name.
///
/// An MCP tool is `mcp__server__tool`, which reads badly in a card header, so
/// it becomes `Server · tool` with the server name title-cased. Everything else
/// is a static label or the id itself, borrowed rather than allocated.
pub fn friendly_tool_name(id: &str) -> Cow<'_, str> {
    match id {
        "apply_patch" => Cow::Borrowed("Patch"),
        "edit_file" => Cow::Borrowed("Edit"),
        "write_file" => Cow::Borrowed("Write"),
        "read_file" => Cow::Borrowed("Read"),
        "bash" => Cow::Borrowed("Bash"),
        // The domain noun leads and the detail follows, the same convention
        // `Read src/lib.rs` uses. These five carry no path or command, so the
        // label is the whole header and has to say which call it is.
        "process_output" => Cow::Borrowed("Process output"),
        "process_status" => Cow::Borrowed("Process status"),
        "process_list" => Cow::Borrowed("Process list"),
        "process_wait" => Cow::Borrowed("Process wait"),
        "process_stop" => Cow::Borrowed("Process stop"),
        "ask_user_question" => Cow::Borrowed("Ask"),
        "present_plan" => Cow::Borrowed("Plan"),
        "skill" => Cow::Borrowed("Skill"),
        "recall" => Cow::Borrowed("Recall"),
        dx_core::tool_search::NAME => Cow::Borrowed("Search tools"),
        dx_core::codemode::NAME => Cow::Borrowed("Run JavaScript"),
        // The delegation, board, and task tools say what they act on in their
        // title, so the label only has to say which call it is.
        "spawn_agents" => Cow::Borrowed("Spawn agents"),
        "agent_wait" => Cow::Borrowed("Wait for agents"),
        "agent_status" => Cow::Borrowed("Agent status"),
        "agent_steer" => Cow::Borrowed("Message agent"),
        "agent_update" => Cow::Borrowed("Update agent"),
        "agent_remove" => Cow::Borrowed("Remove agents"),
        "board_post" => Cow::Borrowed("Post"),
        "board_read" => Cow::Borrowed("Read board"),
        "swarm_land" => Cow::Borrowed("Land"),
        "task_create" => Cow::Borrowed("Create task"),
        "task_update" => Cow::Borrowed("Update task"),
        "task_list" => Cow::Borrowed("Tasks"),
        other => match dx_core::mcp_name::split_model_name(other) {
            Some((server, tool)) => Cow::Owned(format!("{} · {}", title_case(server), tool)),
            None => Cow::Borrowed(other),
        },
    }
}

/// `my-server` becomes `My-Server`: the first character of each `-`/`_` part is
/// upper-cased and the separators are kept, so a server name stays readable
/// without a lookup table. It deliberately does not try to reproduce an
/// acronym's real casing (`github` becomes `Github`), because guessing would be
/// wrong more often than right.
fn title_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut start = true;

    for character in name.chars() {
        if character == '-' || character == '_' {
            out.push(character);
            start = true;

            continue;
        }

        if start {
            out.extend(character.to_uppercase());
            start = false;
        } else {
            out.push(character);
        }
    }

    out
}

/// Where a tool card belongs in the transcript.
///
/// `anchor` is the number of committed entries when the call was dispatched, so
/// the card renders after entry `anchor - 1` and before entry `anchor`. `seq`
/// keeps parallel calls in dispatch order when several share an anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct CardPlacement {
    pub anchor: usize,
    pub seq: u64,
}

impl CardPlacement {
    /// A card that stays where it was committed instead of moving to a
    /// dispatch anchor. Restored history is already in transcript order, and a
    /// test that builds entries directly has no dispatch to point at.
    pub const INLINE: Self = Self {
        anchor: usize::MAX,
        seq: 0,
    };
}

impl Default for CardPlacement {
    fn default() -> Self {
        Self::INLINE
    }
}

/// One rendered transcript item.
#[derive(Debug, Clone, PartialEq)]
pub enum Entry {
    User(String, dx_core::policy::Mode),
    /// A compact user skill invocation with expandable instructions.
    Skill {
        invocation: dx_core::event::SkillInvocation,
        content: String,
        truncated: bool,
    },
    /// Images submitted with the preceding user prompt, in transcript order.
    Images(Vec<dx_core::content::ImageInput>),
    Assistant(String),
    /// The startup banner. It is seeded once for a fresh session and never
    /// restored from a journal.
    Startup {
        version: String,
    },
    Tool {
        call_id: String,
        name: String,
        status: String,
        content: String,
        truncated: bool,
        /// Short description taken from the tool arguments, e.g. a path.
        title: String,
        /// Argument-derived preview body. Never sent to the model.
        preview: ToolPreview,
        /// Measured from the start event; restored history has no duration.
        duration: Option<Duration>,
        /// Transcript position of the call that produced this card.
        placement: CardPlacement,
        /// Images the tool returned, rendered under the card body.
        images: Vec<dx_core::content::ImageInput>,
        /// Display-only file facts attached to the result, when the tool
        /// produced them. Never sent to the model.
        facts: Option<dx_core::tool::ToolDisplayFacts>,
    },
    /// Provider reasoning, retained for display only and never sent to the model.
    Reasoning {
        text: String,
        duration: Option<Duration>,
    },
    /// Display-only telemetry from the live turn, never journaled.
    TurnSummary {
        mode: dx_core::policy::Mode,
        model: String,
        duration: Duration,
        rate: Option<f64>,
    },
    /// A background-process or child-agent completion, restored from the
    /// journal. It is drawn as a card so it reads the way the live session
    /// showed it, instead of exposing the wire envelope to a person.
    Notice {
        title: String,
        body: String,
        /// `ok`, `error`, or `info`; picks the card's glyph and color.
        status: String,
    },
    Error(String),
    /// A standalone display-only member failure line, associated with the
    /// original agent rather than the current selection. The member transcript
    /// carries the full safe diagnostic and root carries its short reason.
    MemberFailure {
        agent: String,
        message: String,
    },
    Info(String),
    /// A plan presented with `present_plan`. It renders as one panel and is
    /// never collapsed; `mode` picks the footer hint for the mode it arrived
    /// in.
    Plan {
        body: String,
        mode: dx_core::policy::Mode,
        /// The call's position, so the document replaces its tool card.
        placement: CardPlacement,
    },
    /// A user-initiated mode switch, drawn as a divider in the transcript.
    ModeChange {
        from: dx_core::policy::Mode,
        to: dx_core::policy::Mode,
    },
    /// A child agent's span: the prompt it was given, and its report once it
    /// stops. Rendering one card per child keeps the child's own output out of
    /// the parent transcript, which is the point of delegating.
    Agent {
        id: String,
        role: String,
        status: ChildStatus,
        isolation: String,
        worktree: Option<String>,
        branch: Option<String>,
        /// The child's prompt, shown collapsed.
        prompt: String,
        /// The child's report, present once it stops.
        report: Option<String>,
    },
    /// A message the user sent to a named member, or a board post addressed to
    /// the user: both are user-visible cards rather than tool rows.
    MemberCard {
        /// The tool call that produced the card, when one did. Cards built from
        /// delivered messages and notices carry no call id.
        call_id: Option<String>,
        heading: String,
        body: String,
        /// The call's position, so two parallel messages keep dispatch order
        /// the way two parallel tool cards do.
        placement: CardPlacement,
    },
}

impl Entry {
    pub fn label(&self) -> &'static str {
        match self {
            Self::User(..) => "you",
            Self::Skill { .. } => "skill",
            Self::Images(_) => "images",
            Self::Assistant(_) => "dx",
            Self::Startup { .. } => "startup",
            Self::Tool { .. } => "tool",
            Self::Reasoning { .. } => "reasoning",
            Self::TurnSummary { .. } => "turn",
            Self::Notice { .. } => "notice",
            Self::Error(_) => "error",
            Self::MemberFailure { .. } => "failure",
            Self::Info(_) => "info",
            Self::Plan { .. } => "plan",
            Self::ModeChange { .. } => "mode",
            Self::Agent { .. } => "agent",
            Self::MemberCard { .. } => "message",
        }
    }

    pub fn body(&self) -> &str {
        match self {
            Self::User(text, _)
            | Self::Assistant(text)
            | Self::Error(text)
            | Self::Info(text)
            | Self::Reasoning { text, .. } => text,
            Self::Skill { content, .. } => content,
            Self::MemberFailure { message, .. } => message,
            Self::Startup { .. } | Self::TurnSummary { .. } => "",
            Self::Images(_) => "",
            Self::Tool { content, .. } => content,
            Self::Notice { body, .. } => body,
            Self::Plan { body, .. } => body,
            Self::ModeChange { .. } => "",
            Self::Agent { prompt, report, .. } => report.as_deref().unwrap_or(prompt),
            Self::MemberCard { body, .. } => body,
        }
    }

    /// Where this entry belongs when it is a card of a dispatched call.
    pub fn placement(&self) -> Option<CardPlacement> {
        match self {
            Self::Tool { placement, .. }
            | Self::Plan { placement, .. }
            | Self::MemberCard { placement, .. } => Some(*placement),
            _ => None,
        }
    }
}

/// How many prompts the ↑/↓ ring holds.
///
/// Bounded on both sides: the cross-session scan and this session's own prompts
/// share one cap, so a long session cannot grow the ring without limit.
pub const HISTORY_PROMPT_CAP: usize = 200;

/// A `/btw` side answer shown above the composer.
///
/// Kept out of [`AppState::entries`] on purpose: the whole point of a side
/// question is that it never enters the conversation, so it is neither
/// journaled nor restored on resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtwPanel {
    pub id: BtwRequestId,
    pub question: String,
    /// The whole answer so far, replaced on every delta.
    pub answer: String,
    pub streaming: bool,
    /// Why the request failed, when it did.
    pub error: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageTotals {
    pub input_tokens: Total<u64>,
    pub output_tokens: Total<u64>,
    pub cache_read_tokens: Total<u64>,
    pub cache_write_tokens: Total<u64>,
    /// Hit rate of the latest request, not of the whole session.
    pub cache_hit_rate: Option<f64>,
    /// Context tokens of the latest request; cleared by a compaction.
    pub context_used: Option<u64>,
    pub cost_usd: Total<Decimal>,
}

impl UsageTotals {
    fn record(
        &mut self,
        input: Option<u64>,
        output: Option<u64>,
        cache_read: Option<u64>,
        cache_write: Option<u64>,
        cost: Option<&str>,
    ) {
        self.input_tokens.record(input);
        self.output_tokens.record(output);
        self.cache_read_tokens.record(cache_read);
        self.cache_write_tokens.record(cache_write);
        // A cost the provider did not report, or one that is not a decimal, is
        // unknown: it makes the total partial instead of adding zero.
        self.cost_usd.record(cost.and_then(Decimal::parse));

        // The input count is the provider's prompt count and the cache counts
        // are subsets of it, so the hit rate is a share of the input and the
        // context the prompt once plus the output. A provider that reports
        // cache counts outside that prompt would push the share past one;
        // clamp rather than display an impossible rate. A missing cache
        // reading stays unknown instead of becoming a zero hit rate.
        self.cache_hit_rate = match (input, cache_read) {
            (Some(prompt), Some(cache_read)) if prompt > 0 => {
                Some((cache_read as f64 / prompt as f64).min(1.0))
            }
            _ => None,
        };
        self.context_used = input.map(|input| input.saturating_add(output.unwrap_or(0)));
    }

    /// A compaction replaced the conversation, so the last request's context
    /// size no longer describes what the next one will send.
    fn reset_context(&mut self) {
        self.context_used = None;
    }

    /// Replay journaled records into the totals a resumed session shows.
    ///
    /// The journal is the only source: a resume that skipped this would draw a
    /// footer of zeros even though the conversation spent money.
    pub fn from_records(records: &[dx_core::journal::UsageRecord]) -> Self {
        let mut totals = Self::default();

        for record in records {
            totals.record(
                record.usage.input_tokens,
                record.usage.output_tokens,
                record.usage.cache_read_tokens,
                record.usage.cache_write_tokens,
                record.usage.cost_usd.as_deref(),
            );
        }

        totals
    }
}

/// Everything the TUI draws and edits.
#[derive(Debug, Clone)]
pub struct AppState {
    pub header: Header,
    pub theme: Theme,
    /// The entry list, its scroll and selection, and the viewport geometry.
    pub transcript: Transcript,
    /// Assistant text and reasoning that is still arriving.
    pub streams: Streams,
    pub input: Editor,
    /// Last text width the composer wrapped the draft at, so Home and End move
    /// by the visual row the caret is drawn on.
    pub(crate) composer_text_width: usize,
    /// The keyboard and command overlay is open.
    pub help: bool,
    pub(crate) palette_filter: Editor,
    pub(crate) palette_index: usize,
    /// A catalog refresh removed the selected palette row; keep the list
    /// unselected until the user types or moves the selection instead of
    /// falling back to the first row.
    pub(crate) palette_selection_missing: bool,
    pub(crate) activity: crate::activity::Activity,
    /// The swarm board drawer, and the rows it draws.
    pub(crate) board: crate::board::Board,
    /// The swarm on screen, if the session has one.
    pub swarm: Option<SwarmView>,
    /// The member whose conversation replaced the transcript.
    pub member: Option<MemberView>,
    /// Monotonic generation of member opens, echoed by history replies.
    member_open_generation: u64,
    pub status: String,
    /// The latest local validation or refusal the user must see on its own
    /// notice row. Routine progress stays out of this field.
    pub(crate) refusal_notice: Option<String>,
    pub busy: bool,
    /// The current turn's timers, seed, and display-only telemetry.
    pub(crate) turn: TurnState,
    pub should_quit: bool,
    pub usage: UsageTotals,
    /// The follow-up queue and the input the driver has not consumed yet.
    pub queue: Queue,
    /// The active credential and the `/login` modal.
    pub login: Login,
    /// Guided first-run setup while it is open.
    pub onboarding: Option<Onboarding>,
    /// The merged catalog, the model picker, and the selected route's limits.
    pub catalog: Catalog,
    /// The selected model's reasoning capability, effort, and picker.
    pub reasoning: Reasoning,
    pub(crate) completions: Completions,
    /// Saved sessions the driver published.
    pub(crate) sessions: SessionList,
    /// The question panel and the plan hand-off.
    pub overlays: Overlays,
    /// Managed processes and their display-only output.
    pub(crate) processes: Processes,
    /// Child agents and the task graph.
    pub agents: Agents,
    /// The runtime session epoch of the session on screen. The runtime starts
    /// at epoch 1 and advances once per switched session; session-scoped
    /// publications carry this epoch so a late one from a previous session can
    /// be rejected.
    session_epoch: u64,
    /// Gates that order the session-scoped watch snapshots against the
    /// [`UiControl::SessionChanged`] messages applied here.
    session_gates: SessionGates,
    /// What startup discovery published: skills, project files, MCP servers.
    pub(crate) discovery: Discovery,
    /// The `/btw` side answer, when one is open. Never a transcript entry.
    pub(crate) btw: Btw,
    /// The prompt ring a recall walks.
    pub(crate) history: PromptHistory,
    /// The first restored history decides whether the startup banner is shown.
    pub banner_pending: bool,
    /// Tool calls that have started and not finished.
    pub tools: ToolRuns,
    /// Rewind selection, and whether the previous handled key armed it.
    pub(crate) rewind: Rewind,
    /// Draft image identities a rewind dropped, waiting for the run loop to
    /// forward their `RemoveAttachment`.
    pending_attachment_removals: Vec<String>,
    /// Bounded lightweight reading state for each transcript view.
    pub(crate) view_memory: HashMap<ViewKey, ViewMemory>,
    /// Previously visited views for Esc back navigation.
    pub(crate) previous_views: Vec<ViewKey>,
}

impl AppState {
    pub fn new(header: Header) -> Self {
        Self {
            header,
            theme: Theme::fixed(),
            transcript: Transcript::default(),
            streams: Streams::default(),
            input: Editor::new(),
            composer_text_width: usize::MAX,
            help: false,
            palette_filter: Editor::new(),
            palette_index: 0,
            palette_selection_missing: false,
            activity: Default::default(),
            board: Default::default(),
            swarm: None,
            member: None,
            status: "ready".to_owned(),
            refusal_notice: None,
            busy: false,
            turn: TurnState::default(),
            should_quit: false,
            usage: UsageTotals::default(),
            queue: Queue::default(),
            login: Login::default(),
            onboarding: None,
            catalog: Catalog::default(),
            reasoning: Reasoning::default(),
            completions: Completions::default(),
            sessions: SessionList::default(),
            overlays: Overlays::default(),
            processes: Processes::default(),
            agents: Agents::default(),
            session_epoch: 1,
            member_open_generation: 0,
            session_gates: SessionGates::default(),
            discovery: Discovery::default(),
            btw: Btw::default(),
            history: PromptHistory::default(),
            banner_pending: true,
            tools: ToolRuns::default(),
            rewind: Rewind::default(),
            pending_attachment_removals: Vec::new(),
            view_memory: HashMap::new(),
            previous_views: Vec::new(),
        }
    }

    /// Record a status message. It stays internal; the footer shows usage
    /// only, so state changes never flash there.
    pub fn set_status(&mut self, status: impl Into<String>) {
        self.status = status.into();
        self.refusal_notice = None;
    }

    /// Record a local validation or refusal the user has to see.
    ///
    /// Unlike routine progress, a refused action has no transcript entry to
    /// explain it, so it keeps its own notice row above the composer until the
    /// next status replaces it.
    pub(crate) fn refuse(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.status = message.clone();
        self.refusal_notice = Some(message);
    }

    /// Clear a refusal notice and its status before a newly accepted action.
    ///
    /// Older status strings may still name a refusal shape, so both fields
    /// clear together to keep an accepted command from inheriting the previous
    /// notice row.
    pub(crate) fn clear_notice(&mut self) {
        self.status.clear();
        self.refusal_notice = None;
    }

    /// The usage figures of the conversation on screen.
    ///
    /// A member view is a conversation of its own with its own journal, so the
    /// footer follows it while it is open and returns to the session's own
    /// totals when it closes. The two are never mixed: a member's spend is not
    /// the coordinator's, and the coordinator's context is not the member's.
    pub fn active_usage(&self) -> &UsageTotals {
        match &self.member {
            Some(member) => &member.usage,
            None => &self.usage,
        }
    }

    /// Open the attached activity drawer for `view`.
    ///
    /// Slash commands and the keyboard both route through this so every
    /// drawer shares the same lifecycle and panel placement.
    pub fn open_activity(&mut self, view: DownView) {
        crate::activity::Activity::open(self, view);
    }

    /// The drawer `↓` opens for the state on screen: the board while a swarm is
    /// live or done, subagents when an agent exists, and nothing at all
    /// otherwise.
    pub fn down_view(&self) -> Option<DownView> {
        if self.swarm.as_ref().is_some_and(|swarm| swarm.is_active()) {
            return Some(DownView::Board);
        }

        self.agents
            .live()
            .next()
            .is_some()
            .then_some(DownView::Agents)
    }

    /// The lock status a live swarm gives a mode change, if one is active.
    ///
    /// The driver re-checks every switch and is the authority; this keeps the
    /// interface from asking for one that cannot happen, which would end the
    /// coordinator's turn before the refusal.
    pub fn swarm_mode_lock(&self) -> Option<String> {
        self.swarm
            .as_ref()
            .filter(|swarm| swarm.is_active())
            .map(|_| {
                "mode is locked while swarm is active; finish it with /swarm finish".to_owned()
            })
    }

    /// The status line for whichever discovery step is still pending.
    ///
    /// The catalog comes first because it is also the gate that selects the
    /// model, and it usually settles before MCP does. Recomputing from both
    /// flags keeps the line honest when one step settles while the other is
    /// still running: neither snapshot can claim "ready" over the other.
    fn set_discovery_status(&mut self) {
        if self.busy {
            return;
        }

        if self.catalog.pending {
            self.set_status("loading model catalog…".to_owned());
        } else if self.discovery.mcp_pending {
            self.set_status("starting MCP servers…".to_owned());
        } else if self.catalog.failed {
            self.set_status("model catalog unavailable; using fallback limits".to_owned());
        } else {
            self.set_status("ready".to_owned());
        }
    }

    /// Apply one message from the driver. Both the public agent events and the
    /// driver's own control messages reduce here, so there is one entry point
    /// and no second reducer to keep in step.
    pub fn apply_event(&mut self, event: impl Into<UiEvent>) {
        match event.into() {
            UiEvent::Agent(event) => self.apply_agent_event(event),
            UiEvent::Control(control) => self.apply_control(control),
            UiEvent::Scoped {
                view,
                identity,
                event,
            } => self.apply_scoped_event(view, identity, event),
        }
    }

    pub(crate) fn session_epoch(&self) -> u64 {
        self.session_epoch
    }

    /// The view key of whatever transcript is on screen now.
    pub fn view_key(&self) -> ViewKey {
        ViewKey {
            epoch: self.session_epoch,
            agent: self.member.as_ref().map(|member| member.agent.clone()),
        }
    }

    fn apply_scoped_event(
        &mut self,
        view: ViewKey,
        identity: Option<EventIdentity>,
        event: AgentEvent,
    ) {
        if view.epoch != self.session_epoch {
            return;
        }

        let Some(agent) = view.agent else {
            self.apply_agent_event_identified(event, identity);

            return;
        };

        match event {
            AgentEvent::AgentEvent {
                agent: wrapped,
                event,
            } => {
                if wrapped != agent {
                    return;
                }
                if self
                    .member
                    .as_ref()
                    .is_some_and(|member| member.agent == agent)
                {
                    self.member_event_identified(&agent, &event, identity);
                } else {
                    self.cache_member_event_identified(&agent, &event, identity);
                }
                self.agent_event(wrapped, *event);
            }
            event => self.apply_agent_event_identified(event, identity),
        }
    }

    /// Apply one agent event. Text deltas are coalesced into `streaming` until
    /// the model reports the completed message.
    fn apply_agent_event(&mut self, event: AgentEvent) {
        self.apply_agent_event_identified(event, None);
    }

    fn apply_agent_event_identified(&mut self, event: AgentEvent, identity: Option<EventIdentity>) {
        if self.tools.apply_nested(&event) {
            return;
        }
        match event {
            AgentEvent::TurnStarted { turn } => {
                self.overlays.pending_plan = None;
                self.begin_turn(turn);
            }
            AgentEvent::ModelStarted { step, .. } => {
                self.set_status(format!("waiting for the model (step {step})"));
            }
            AgentEvent::ReasoningDelta { text } => {
                self.push_reasoning_delta(text, identity.as_ref());
            }
            AgentEvent::TextDelta { text } => {
                self.push_text_delta(text, identity.as_ref());
            }
            AgentEvent::TextCompleted { text } => {
                self.complete_text(text, identity.as_ref());
            }
            AgentEvent::ToolCallStarted {
                call_id,
                tool,
                arguments,
                ..
            } => {
                let scope = identity.as_ref().and_then(|identity| identity.call.clone());
                self.start_tool_call(call_id, tool, arguments, scope);
            }
            AgentEvent::ToolProgress {
                call_id,
                chunk,
                truncated,
            } => {
                self.record_tool_progress_scoped(identity.as_ref(), &call_id, &chunk, truncated);
            }
            AgentEvent::UserMessage {
                text,
                source,
                images,
                skill,
                skill_truncated,
                ..
            } => {
                let occurrence = identity.as_ref().and_then(|identity| identity.occurrence);
                self.user_message(text, source, images, occurrence, skill, skill_truncated);
            }
            AgentEvent::ToolResult {
                call_id,
                tool,
                status,
                content,
                truncated,
                process_id,
                images,
                facts,
                ..
            } => {
                self.tool_result(ToolOutcome {
                    call_id,
                    tool,
                    status,
                    content,
                    truncated,
                    process_id,
                    images,
                    facts,
                    identity,
                });
            }
            AgentEvent::ProcessStarted {
                process_id,
                command,
            } => {
                self.process_started(process_id, command);
            }
            AgentEvent::ProcessStatus {
                process_id,
                state,
                exit_code,
            } => {
                self.process_status(process_id, state, exit_code);
            }
            AgentEvent::UsageRecorded {
                input_tokens,
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                cost_usd,
                kind,
                agent,
                ..
            } => {
                if kind == UsageKind::Turn
                    && agent == "root"
                    && let Some(turn) = &mut self.turn.display
                {
                    turn.output.record(output_tokens);
                }

                self.usage.record(
                    input_tokens,
                    output_tokens,
                    cache_read_tokens,
                    cache_write_tokens,
                    cost_usd.as_deref(),
                );
            }
            AgentEvent::TurnFinished { reason, .. } => {
                self.flush_streaming();
                self.retain_process_tool_runs();
                // The driver demoted anything undelivered into the follow-up
                // queue, which arrives as `QueueUpdated`.
                self.clear_steering();

                if let Some(summary) = self.finish_turn(reason) {
                    self.transcript.push_row(summary, None);
                }

                let plan = self.overlays.pending_plan.take();
                if reason == TurnFinishReason::PlanPresented
                    && self.header.mode == dx_core::policy::Mode::Plan
                    && let Some(plan) = plan
                {
                    self.overlays.plan_choice = Some(PlanChoice { plan, highlight: 0 });
                }

                self.set_status(format!("turn finished ({})", reason.as_str()));
            }
            AgentEvent::Error { message } => {
                self.flush_streaming();
                self.turn.compacting = None;
                if let Some(member) = self.member.as_mut() {
                    member.compacting = None;
                }
                self.abandon_awaiting_turn();
                self.transcript.push_row(Entry::Error(message), None);
                self.set_status("error".to_owned());
            }
            AgentEvent::MemberFailure {
                agent,
                turn,
                message,
                position,
                launch,
            } => {
                self.member_failure(agent, turn, message, position, launch);
            }
            AgentEvent::InputRequired { kind, detail } => {
                self.transcript.push_row(
                    Entry::Info(format!("input required ({}): {detail}", kind.as_str())),
                    None,
                );
                self.set_status("input required".to_owned());
            }
            AgentEvent::Warning { message } => {
                self.transcript
                    .push_row(Entry::Info(format!("warning: {message}")), None);
                self.set_status("warning".to_owned());
            }
            AgentEvent::CompactionFailed { message } => {
                self.flush_streaming();
                self.turn.compacting = None;
                if let Some(member) = self.member.as_mut() {
                    member.compacting = None;
                }
                self.transcript
                    .push_row(Entry::Info(format!("warning: {message}")), None);
                self.set_status("warning".to_owned());
            }
            AgentEvent::CompactionStarted {
                estimated_tokens,
                context_limit,
            } => {
                self.turn.compacting = Some(Instant::now());
                self.set_status(format!(
                    "compacting context ({}/{} tokens)",
                    crate::ui::format_tokens(Some(estimated_tokens)),
                    crate::ui::format_tokens(Some(context_limit))
                ));
            }
            AgentEvent::CompactionFinished {
                covered_messages,
                summary_chars,
            } => {
                self.turn.compacting = None;
                self.transcript.push_row(
                    Entry::Info(format!(
                        "compacted {covered_messages} messages into a {summary_chars}-character summary"
                    )),
                    None,
                );
                self.usage.reset_context();
                self.set_status("context compacted".to_owned());
            }
            AgentEvent::PlanPresented { .. } => {
                // The tool result already rendered the plan. TurnFinished
                // opens the hand-off once its actions can start a new turn.
                self.flush_streaming();
                self.set_status("plan presented".to_owned());
            }
            AgentEvent::AgentSpawned {
                agent,
                role,
                isolation,
                worktree,
            } => {
                self.agent_spawned(agent, role, isolation, worktree);
            }
            AgentEvent::AgentFinished {
                agent,
                role,
                status,
                summary,
                steps,
                worktree,
                branch,
                elapsed_ms,
                ..
            } => {
                self.agent_finished(AgentReport {
                    agent,
                    role,
                    status,
                    summary,
                    steps,
                    worktree,
                    branch,
                    elapsed_ms,
                });
            }
            AgentEvent::AgentEvent { agent, event } => {
                // A member's own stream is display detail for the drawer, and
                // the viewed member's conversation when one is on screen. For
                // a closed view, keep in-flight reasoning so opening it
                // mid-stream starts from the first chunk.
                if self
                    .member
                    .as_ref()
                    .is_some_and(|member| member.agent == agent)
                {
                    self.member_event_identified(&agent, &event, identity);
                } else {
                    self.cache_member_event_identified(&agent, &event, identity);
                }
                self.agent_event(agent, *event);
            }
            AgentEvent::MemberState {
                agent,
                status,
                queued,
                ..
            } => {
                self.member_status(&agent, status, queued);
                self.member_state(agent, status, queued);
            }
            AgentEvent::MemberRemoved { agent } => {
                self.member_removed(agent);
            }
            AgentEvent::MemberModel { agent, model, .. } => {
                self.member_model_changed(&agent, &model);
            }
            AgentEvent::AgentNoticeDelivered { agent } => {
                self.set_status(format!("{agent} reported"));
            }
            AgentEvent::ProcessNoticeDelivered { process_id } => {
                self.commit_process_run(&process_id);
                self.set_status(format!("{process_id} finished"));
            }
            AgentEvent::TaskChanged {
                id,
                title,
                state,
                blocked,
            } => {
                self.task_changed(id, title, state, blocked);
            }
            // The swarm board and its budget own the drawer and the status
            // rows; only a post addressed to the user also enters the
            // transcript, as a card.
            AgentEvent::BoardPosted {
                swarm,
                id,
                at_ms,
                from,
                to,
                text,
                done,
            } => {
                // The board stamps the post when it numbers it, so a resumed
                // transcript and a live one show the same time.
                self.board_post(
                    &swarm,
                    PostView {
                        id,
                        from,
                        to,
                        text,
                        at_ms,
                        done,
                    },
                );
            }
            AgentEvent::SwarmStarted { name, budget_usd } => {
                self.swarm_started(name, budget_usd);
            }
            AgentEvent::SwarmDone { name } => self.swarm_done(name),
            AgentEvent::SwarmFinished {
                name,
                spent_usd,
                integration_branch,
            } => self.swarm_finished(name, spent_usd, integration_branch),
            AgentEvent::SwarmBudget {
                name,
                budget_usd,
                spent_usd,
                ..
            } => self.swarm_budget(name, budget_usd, spent_usd),
            // Written once, last, by a headless run: the interface has no run to
            // end, and the drawer it draws from the events above already says
            // how the swarm finished.
            AgentEvent::RunFinished { .. } => {}
        }
    }

    /// Apply one control message: state the driver owns and no agent event
    /// describes.
    fn apply_control(&mut self, control: UiControl) {
        match control {
            UiControl::TurnRejected {
                admission,
                epoch,
                agent,
                message,
            } => self.reject_turn(admission, epoch, agent, message),
            UiControl::SkillLoaded {
                invocation,
                occurrence,
                content,
                truncated,
            } => {
                self.acknowledge_skill_delivery(&invocation);
                self.skill_loaded(invocation, occurrence, content, truncated);
            }
            UiControl::McpActionFailed {
                server,
                generation,
                message,
            } => {
                let current = self
                    .discovery
                    .mcp
                    .iter()
                    .find(|row| row.name == server)
                    .map(|row| row.generation);

                if current == Some(generation) {
                    self.apply_agent_event(AgentEvent::Warning { message });
                }
            }
            UiControl::ModeChanged { mode, previous } => {
                self.header.mode = mode;
                self.set_status(format!("mode: {}", mode.label()));

                // Only a user-initiated switch earns a divider; startup and
                // resume syncs announce the current mode with no previous one.
                if let Some(from) = previous
                    && from != mode
                {
                    self.transcript
                        .push_row(Entry::ModeChange { from, to: mode }, None);
                }
            }
            UiControl::ProcessSnapshot { entries } => {
                self.processes.lines = entries;
            }
            UiControl::SessionDeleted { id } => {
                self.session_deleted(&id);
                self.set_status(format!("deleted session {id}"));
            }
            UiControl::ProcessProgress {
                process_id,
                chunk,
                truncated,
                reset,
            } => {
                self.process_progress(process_id, chunk, truncated, reset);
            }
            UiControl::ModelChanged {
                model,
                supports_reasoning,
            } => {
                self.header.model = model;
                self.reasoning.supports = supports_reasoning;

                // Without a published level list, fall back to the capability
                // flag so the picker still hides reasoning for models without it.
                if self.reasoning.source == ReasoningSource::Default {
                    self.replace_reasoning_levels(
                        ReasoningProfile::from_support(supports_reasoning).levels(),
                    );
                }
            }
            UiControl::ReasoningEffortChanged { effort } => {
                self.reasoning.effort = effort;
                self.set_status(format!("reasoning effort: {}", effort.label()));
            }
            UiControl::AttachmentAdded {
                path,
                media_type,
                width,
                height,
                bytes,
            } => {
                self.attach_image(path, media_type, width, height, bytes);
            }
            UiControl::AttachmentRemoved { path } => {
                self.remove_attachment(&path);
            }
            UiControl::QueueUpdated { items, paused } => {
                self.apply_queue(items, paused);
            }
            UiControl::PendingInputRetracted {
                steering,
                follow_ups,
            } => {
                self.restore_retracted_input(steering, follow_ups);
            }
            UiControl::SessionChanged { session_id } => {
                // A different id means a new or resumed session: every live
                // block belongs to the previous one and must be dropped, and a
                // new session gets the startup banner again.
                let new_session = session_id != self.header.session_id;
                let first_announcement = !new_session && self.applied_session_epochs() == 0;
                if new_session {
                    self.reset_for_session();
                    self.activity.reset();
                    self.clear_view_state();
                    self.close_member();
                    self.clear_swarm();
                    self.banner_pending = true;
                    self.session_epoch = self.session_epoch.saturating_add(1);
                    self.clear_view_state();
                    self.reset_skill_catalogs(self.session_epoch);
                }

                // A side answer belongs to the conversation it was asked in.
                self.close_btw();
                // So does this session's prompt ring.
                self.clear_live_prompts();
                self.end_history();
                self.header.session_id = session_id.clone();
                self.set_status(format!("session {session_id}"));

                // The driver advanced its session epoch for exactly this event,
                // so adopt it and apply any session-scoped snapshot that
                // arrived for the new session ahead of it.
                let applied = self.advance_session_epoch();
                if !new_session && !first_announcement {
                    // A same-id resume advances the driver epoch too: reject the
                    // old view keys and drop stale per-view memory, stack and
                    // cached member fragments without folding them forward.
                    self.session_epoch = self.session_epoch.saturating_add(1).max(applied);
                    // The runtime discarded the old sign-in attempt, so no form,
                    // link, callback buffer or picker from it can still apply.
                    self.reset_login_session();
                    // Restored usage records are republished after this event;
                    // drop the old totals first so they are not counted twice.
                    self.usage = UsageTotals::default();
                    self.member = None;
                    self.agents.live_reasoning.clear();
                    self.agents.live_text.clear();
                    self.agents.live_order.clear();
                    self.agents.failures.clear();
                    self.agents.reported_failures.clear();
                    self.transcript.expanded = false;
                    // The old session's stop request and confirmation cannot
                    // apply to the resumed epoch.
                    self.processes.pending_stop = None;
                    self.activity.pending = None;
                    self.activity.confirm = None;
                    self.activity.stop_message = None;
                    self.clear_view_state();
                    self.reset_skill_catalogs(self.session_epoch);
                }
            }
            UiControl::HistoryRestored { entries } => {
                self.restore_history(entries);
            }
            UiControl::Rewound { entries, prompt } => {
                self.apply_rewound(entries, prompt);
            }
            UiControl::MemberHistory {
                session_id,
                agent,
                entries,
                usage,
                context,
            } => {
                self.apply_member_history(&session_id, agent, entries, usage, context);
            }
            UiControl::MemberMessage { target, text } => {
                self.transcript.push_row(
                    Entry::MemberCard {
                        call_id: None,
                        heading: format!("→ @{target}"),
                        body: text,
                        placement: CardPlacement::default(),
                    },
                    None,
                );
            }
            UiControl::UsageSnapshot {
                panel_generation,
                request_generation,
                scope,
                result,
            } => {
                self.apply_usage_snapshot(panel_generation, request_generation, scope, result);
            }
            UiControl::SwarmCard { task, .. } => {
                self.transcript.push_row(
                    Entry::MemberCard {
                        call_id: None,
                        heading: "▸ swarm".to_owned(),
                        body: task,
                        placement: CardPlacement::default(),
                    },
                    None,
                );
            }
            UiControl::SwarmSnapshot {
                name,
                phase,
                budget_usd,
                spent_usd,
                posts,
                integration_branch,
            } => {
                self.apply_swarm_snapshot(
                    name,
                    phase,
                    budget_usd,
                    spent_usd,
                    posts,
                    integration_branch,
                );
            }
            UiControl::OnboardingModelSelected { selected, message } => {
                self.apply_onboarding_model_result(selected, message);
            }
        }
    }

    /// Drop every live block and per-session display state.
    fn reset_for_session(&mut self) {
        // A usage panel measures the session it opened on, so a switch closes
        // it without leaking its old snapshot into the next session. The run
        // loop forwards its pending `UsageLimitsClosed` from the command side.
        let _ = self.close_usage_panel_locally();
        // Totals belong to the session that recorded them; a switch starts
        // from zero and a resume replays its own journal into them.
        self.usage = UsageTotals::default();
        self.streams.text.clear();
        self.streams.reasoning.clear();
        self.streams.reasoning_started = None;
        self.turn.display = None;
        self.streams.reasoning_generation = self.streams.reasoning_generation.wrapping_add(1);
        self.streams.text_generation = self.streams.text_generation.wrapping_add(1);
        self.clear_tool_runs();
        self.processes.buffers.clear();
        self.processes.exits.clear();
        // A stop request belongs to the session that sent it; the old reply is
        // rejected by the session gate, so keeping its pending marker would
        // block every later stop.
        self.processes.pending_stop = None;
        // Child ids restart per session, so a kept tool name, step count, or clock
        // anchor would label the new session's member with the old one's work.
        self.agents.current.clear();
        self.agents.steps.clear();
        self.agents.measured.clear();
        self.agents.live_reasoning.clear();
        self.agents.live_text.clear();
        self.agents.live_order.clear();
        self.agents.failures.clear();
        self.agents.reported_failures.clear();
        self.agents.published_at = std::time::Instant::now();
        self.clear_steering();
        self.transcript.selection = None;
        self.exit_rewind();
        self.pending_attachment_removals.clear();
        self.transcript.jump_to_latest();
        self.transcript.expanded = false;
        self.busy = false;
        self.turn.awaiting = false;
        self.turn.pending_draft = None;
        self.turn.pending_skills.clear();
        self.turn.started = None;
        self.turn.compacting = None;
        self.dismiss_plan_choice();
        self.sessions.confirm_delete = None;
        self.reset_login_session();
        self.discard_prefill();
        self.discovery.skill_command_pending = None;
        self.input.clear_attachments();
        // The side panel and the prompt ring belong to the session that was
        // current when they were built.
        self.close_btw();
        self.history.live.clear();
        self.history.earlier.clear();
        self.history.loaded = false;
        self.history.requested = false;
        self.end_history();
        self.set_status("ready".to_owned());
    }

    /// Typing an answer dismisses the plan hand-off: the user replied with
    /// changes instead of picking an action.
    fn note_composer_activity(&mut self) {
        self.dismiss_plan_choice();
    }

    /// The typed draft, without inline image tokens.
    ///
    /// Command routing, member addressing, history, and submission all read
    /// this; the composer draws [`AppState::input_editor`]'s displayed text.
    pub fn input(&self) -> String {
        self.input.typed_text()
    }

    pub fn input_editor(&self) -> &Editor {
        &self.input
    }

    pub fn set_input(&mut self, text: impl Into<String>) {
        self.input.set_text(text);
        self.note_composer_activity();
        self.refresh_completions();
    }

    /// Empty the draft and report the stable identities of any images it held,
    /// so the caller can tell the driver to forget them.
    pub fn clear_input(&mut self) -> Vec<String> {
        let removed = self.input.clear();

        self.refresh_completions();

        removed
    }

    /// Apply one editing command to the composer.
    ///
    /// Cursor movement leaves the text alone, so it must not rerun the
    /// completion scan: an `@` mention over a large tree is the most expensive
    /// thing the composer can ask for. Returns the stable identities of any
    /// images the edit removed.
    pub fn edit_input(&mut self, edit: crate::edit::Edit) -> Vec<String> {
        if self.input.apply_with_width(edit, self.composer_text_width) {
            // Any typing ends a recall: the recalled text is now the user's own.
            self.end_history();
            self.note_composer_activity();
            self.refresh_completions();
        }

        self.input.take_removed_attachments()
    }

    /// Insert pasted text as one edit.
    ///
    /// A terminal or clipboard paste can be thousands of characters; inserting
    /// it once keeps the completion scan and the cursor bookkeeping to one
    /// pass. The characters land exactly where per-character insertion would
    /// have put them, including any carriage returns the terminal sent.
    pub fn paste_input(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }

        self.end_history();
        self.input.insert_str(text);
        self.note_composer_activity();
        self.refresh_completions();
    }

    /// Replace the transcript with a restored session's history.
    fn restore_history(&mut self, entries: Vec<dx_core::event::HistoryEntry>) {
        let restored = self.replace_transcript(entries);
        self.restore_root_memory();

        if restored > 0 {
            self.set_status(format!("restored {restored} transcript entries"));
        }

        if self.catalog.warning.is_some() && !self.busy {
            self.set_status("model catalog unavailable; using fallback limits".to_owned());
        }
    }

    /// Swap the on-screen conversation for a journal's entries and return how
    /// many were restored.
    ///
    /// Every live block belongs to the conversation that was on screen, so the
    /// streaming buffers, live cards, and pending input are dropped first. Both
    /// a resumed history and a rewind replacement take this path, so neither
    /// can leave a stale live block behind.
    fn replace_transcript(&mut self, entries: Vec<dx_core::event::HistoryEntry>) -> usize {
        // A resumed or rewound history replaces every committed row, so the
        // cached markdown renderings belong to a conversation that is gone.
        crate::markdown::clear_render_cache();
        if !self.streams.text.is_empty() {
            self.streams.text_generation = self.streams.text_generation.wrapping_add(1);
        }

        self.streams.text.clear();
        self.streams.reasoning.clear();
        self.streams.reasoning_started = None;
        self.turn.display = None;
        self.clear_tool_runs();
        self.processes.buffers.clear();
        self.processes.exits.clear();
        self.clear_steering();
        self.discard_prefill();
        self.transcript.selection = None;
        self.exit_rewind();
        // Restored history is a different conversation state, so a
        // panel answering from the old one must not survive it.
        self.close_btw();
        self.adopt_restored_prompts(&entries);
        self.transcript.generation = self.transcript.generation.wrapping_add(1);
        self.transcript.dirty_entries.clear();
        self.transcript.jump_to_latest();
        let restored = entries.len();
        let (entries, keys) = keyed_entries_from_history(entries, self.header.mode);
        self.transcript.replace_rows(entries, keys);

        // Catalog discovery can fail before the driver's history event
        // reaches this channel. Keep that warning attached to the
        // replacement transcript instead of letting it be clobbered.
        if let Some(message) = &self.catalog.warning {
            self.transcript
                .push_row(catalog_warning_entry(message), None);
        }

        if self.banner_pending {
            self.banner_pending = false;

            if restored == 0 {
                self.transcript.push_row(
                    Entry::Startup {
                        version: self.header.version.clone(),
                    },
                    None,
                );
            }
        }

        restored
    }

    pub fn push_char(&mut self, character: char) {
        self.input.insert(character);
        self.note_composer_activity();
        self.refresh_completions();
    }

    pub fn newline(&mut self) {
        self.input.insert('\n');
        self.note_composer_activity();
        self.refresh_completions();
    }

    pub fn backspace(&mut self) {
        if self.input.backspace() {
            self.note_composer_activity();
            self.refresh_completions();
        }
    }
}

/// The short root form of a terminal member diagnostic: its first meaningful
/// line, bounded so a root line never repeats a long provider explanation.
pub(super) fn short_failure_reason(message: &str) -> String {
    const LIMIT: usize = 160;

    let line = message
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("failed");

    if line.chars().count() <= LIMIT {
        return line.to_owned();
    }

    let mut bounded: String = line.chars().take(LIMIT - 1).collect();

    bounded.push('…');

    bounded
}

pub fn now_seconds() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

/// A short elapsed time: `4.0s`, `1m20s`, `1h05m`.
pub fn format_elapsed(ms: u128) -> String {
    let seconds = ms / 1000;

    match seconds {
        0..=59 => format!("{:.1}s", ms as f64 / 1000.0),
        60..=3_599 => format!("{}m{:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h{:02}m", seconds / 3_600, (seconds % 3_600) / 60),
    }
}

/// Compact age of a unix-seconds stamp, used by the saved-session list.
pub fn format_age(at: u64, now: u64) -> String {
    let elapsed = now.saturating_sub(at);

    match elapsed {
        0..=59 => "just now".to_owned(),
        60..=3_599 => format!("{}m", elapsed / 60),
        3_600..=86_399 => format!("{}h", elapsed / 3_600),
        86_400..=604_799 => format!("{}d", elapsed / 86_400),
        _ => format!("{}w", elapsed / 604_800),
    }
}

/// Display-only progress is capped so a chatty command cannot grow the UI.
pub const TOOL_PROGRESS_CAP: usize = 256 * 1024;

/// A tool call that has started and not finished yet.
#[derive(Debug, Clone)]
pub struct ToolRun {
    pub call_id: String,
    /// Scoped identity of this call when the event producer supplied one.
    pub(crate) scope: Option<dx_core::event::ScopedCallId>,
    pub tool: String,
    pub title: String,
    pub arguments: serde_json::Value,
    pub started: Instant,
    /// Output streamed so far; the final result replaces it.
    pub progress: String,
    /// Bytes of progress already appended from identified fragments.
    pub(crate) progress_bytes: u64,
    pub truncated: bool,
    /// Revision of the streamed text, so the live card can cache its layout.
    pub generation: u64,
    pub preview: ToolPreview,
    /// Set when this Bash call launched a managed background process.
    pub process_id: Option<String>,
    /// The tool result, kept on the live card until the background process
    /// exits. Foreground calls commit their result immediately.
    pub result: Option<ToolRunResult>,
    /// Display-only file facts from the call's result, when known.
    pub facts: Option<dx_core::tool::ToolDisplayFacts>,
    /// Where the card sits in the transcript, fixed when the call started.
    pub placement: CardPlacement,
}

/// The authoritative result attached to a live background-process card.
#[derive(Debug, Clone)]
pub struct ToolRunResult {
    pub status: String,
    pub content: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct PendingProcessOutput {
    text: String,
    truncated: bool,
}

/// Turn a journal's history into transcript entries.
///
/// Shared by a restored session and by one member's rebuilt conversation, so a
/// journal renders the same way whichever transcript shows it.
fn entries_from_history(
    entries: Vec<dx_core::event::HistoryEntry>,
    mode: dx_core::policy::Mode,
) -> Vec<Entry> {
    entries
        .into_iter()
        .flat_map(|entry| entries_from_history_entry(entry, mode))
        .collect()
}

/// Convert history rows and keep each row's stable key for view restoration.
fn keyed_entries_from_history(
    entries: Vec<dx_core::event::HistoryEntry>,
    mode: dx_core::policy::Mode,
) -> (Vec<Entry>, Vec<RowKey>) {
    let mut converted = Vec::new();
    let mut keys = Vec::new();

    let mut next_local = 0u64;

    for entry in entries {
        let key = row_key_for_history_entry(&entry);
        for (offset, item) in entries_from_history_entry(entry, mode)
            .into_iter()
            .enumerate()
        {
            converted.push(item);
            if offset == 0 {
                keys.push(key.clone());
            } else {
                keys.push(RowKey::Local(next_local));
                next_local = next_local.wrapping_add(1);
            }
        }
    }

    (converted, keys)
}

/// The stable row key a live tool call carries.
pub(super) fn row_key_for_call(identity: Option<&EventIdentity>, call_id: &str) -> Option<RowKey> {
    if let Some(scope) = identity.and_then(|identity| identity.call.clone()) {
        return Some(RowKey::Call(scope));
    }
    if !call_id.is_empty() {
        return Some(RowKey::CallId(call_id.to_owned()));
    }

    identity
        .and_then(|identity| identity.occurrence)
        .map(RowKey::Message)
}

/// The stable row key a history entry carries.
pub(super) fn row_key_for_history_entry(entry: &dx_core::event::HistoryEntry) -> RowKey {
    if let Some(scope) = &entry.identity.call {
        return RowKey::Call(scope.clone());
    }
    if entry.role == dx_core::event::HistoryRole::Skill {
        return RowKey::Skill(entry.identity.occurrence);
    }
    if entry.role == dx_core::event::HistoryRole::Tool
        && let Some(call_id) = &entry.call_id
        && !call_id.is_empty()
    {
        return RowKey::CallId(call_id.clone());
    }

    RowKey::Message(entry.identity.occurrence)
}

fn entries_from_history_entry(
    entry: dx_core::event::HistoryEntry,
    mode: dx_core::policy::Mode,
) -> Vec<Entry> {
    let role = entry.role;

    if role == dx_core::event::HistoryRole::User {
        let mut restored = Vec::new();

        if !entry.text.is_empty() {
            restored.push(Entry::User(entry.text, mode));
        }

        if !entry.images.is_empty() {
            restored.push(Entry::Images(entry.images));
        }

        return restored;
    }

    vec![match role {
        dx_core::event::HistoryRole::Assistant => {
            if entry.text.trim().is_empty() {
                return Vec::new();
            }

            Entry::Assistant(entry.text)
        }
        dx_core::event::HistoryRole::Reasoning => {
            if entry.text.trim().is_empty() {
                return Vec::new();
            }

            Entry::Reasoning {
                text: entry.text,
                duration: None,
            }
        }
        dx_core::event::HistoryRole::Skill => match entry.skill {
            Some(invocation) => Entry::Skill {
                invocation,
                content: entry.text,
                truncated: entry.truncated,
            },
            None => Entry::User(entry.text, mode),
        },
        dx_core::event::HistoryRole::Tool => {
            let name = entry.tool.unwrap_or_else(|| "tool".to_owned());

            if name == "ask_user_question" {
                return vec![question_entry(
                    String::new(),
                    entry.status.unwrap_or(ToolStatus::Error),
                    &entry.text,
                    None,
                )];
            }

            // A restored plan looks like the live transcript:
            // the call arguments still carry the plan text.
            if name == "present_plan"
                && entry.status == Some(ToolStatus::Ok)
                && let Some(body) = entry
                    .arguments
                    .as_ref()
                    .and_then(|arguments| arguments.get("plan"))
                    .and_then(serde_json::Value::as_str)
            {
                return vec![Entry::Plan {
                    body: body.to_owned(),
                    mode,
                    placement: CardPlacement::default(),
                }];
            }

            // A call the journal dispatched and never answered has no
            // outcome to render: the member view draws it as a live card
            // from its own tool runs and skips the row here. A steer, a
            // post, and a landing are the exception — the text the
            // person wrote is still worth reading after a crash — so
            // each resumes as the card it was dispatched as, marked
            // indeterminate rather than silently dropped. A codemode
            // call keeps its row for the same reason: its nested audit
            // is the only record of what the script already did.
            if entry.running && entry.nested_audit.is_empty() {
                return tools::call_card(
                    &name,
                    entry.call_id.as_deref(),
                    entry.arguments.as_ref(),
                    ToolStatus::Indeterminate,
                    &entry.text,
                    CardPlacement::default(),
                )
                .into_iter()
                .collect();
            }

            // A steer, a post, and a landing are cards, live and after a
            // resume alike.
            if let Some(card) = tools::call_card(
                &name,
                entry.call_id.as_deref(),
                entry.arguments.as_ref(),
                entry.status.unwrap_or(ToolStatus::Ok),
                &entry.text,
                CardPlacement::default(),
            ) {
                return vec![card];
            }

            // An unanswered call has no status of its own: the row says
            // the outcome is unknown instead of claiming success.
            let status = entry
                .status
                .or(entry.running.then_some(ToolStatus::Indeterminate));
            let label = status.map(status_label).unwrap_or_else(|| "ok".to_owned());
            let mut preview = if !entry.nested_audit.is_empty() {
                tools::restored_audit_preview(&entry.nested_audit)
            } else {
                entry
                    .arguments
                    .as_ref()
                    .map(|args| preview_from_restored(&name, args, status, &entry.text))
                    .unwrap_or_default()
            };
            if name == dx_core::codemode::NAME && preview.source.is_none() {
                preview.source = entry
                    .arguments
                    .as_ref()
                    .and_then(|arguments| arguments.get("code"))
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned);
            }
            let title = entry
                .arguments
                .as_ref()
                .map(|arguments| tool_title(&name, arguments))
                .unwrap_or_default();
            let facts = crate::transcript::groups::attach_spawn_facts(
                &name,
                entry.arguments.as_ref(),
                entry.facts,
            );

            Entry::Tool {
                // Carrying the call id means the result that arrives for
                // a call still in flight completes this row instead of
                // adding a second card for the same call.
                call_id: entry.call_id.unwrap_or_default(),
                name,
                status: label,
                content: entry.text,
                truncated: entry.truncated,
                title,
                preview,
                duration: None,
                placement: CardPlacement::default(),
                images: entry.images,
                facts,
            }
        }
        dx_core::event::HistoryRole::User => unreachable!("handled above"),
        dx_core::event::HistoryRole::Info => {
            notice_entry(&entry.text).unwrap_or(Entry::Info(entry.text))
        }
        dx_core::event::HistoryRole::Swarm => {
            Entry::Info(dx_core::event::HistoryRole::SWARM_STARTED.to_owned())
        }
        dx_core::event::HistoryRole::Message => {
            if entry.text.trim().is_empty() {
                return Vec::new();
            }

            Entry::MemberCard {
                call_id: None,
                heading: "Message received".to_owned(),
                body: entry.text,
                placement: CardPlacement::default(),
            }
        }
        dx_core::event::HistoryRole::Error => Entry::MemberFailure {
            agent: String::new(),
            message: entry.text,
        },
    }]
}

/// Turn one member's journal entries into transcript entries.
///
/// A board notice delivered to a member reads as one block per post it carried,
/// not as the single decoded card the session shows for the notice addressed to
/// the coordinator. Everything else takes the shared rebuild.
fn member_entries_from_history(
    entries: Vec<dx_core::event::HistoryEntry>,
    mode: dx_core::policy::Mode,
    agent: &str,
) -> Vec<Entry> {
    entries
        .into_iter()
        .flat_map(|entry| {
            if entry.role == dx_core::event::HistoryRole::Error {
                return vec![Entry::MemberFailure {
                    agent: agent.to_owned(),
                    message: entry.text,
                }];
            }

            if entry.role == dx_core::event::HistoryRole::Info
                && let Some(cards) = board_post_cards(&entry.text)
            {
                return cards;
            }

            entries_from_history(vec![entry], mode)
        })
        .collect()
}

/// One block per post a delivered board notice carries, in the order the notice
/// carries them.
///
/// The body is the post text exactly as the notice delivered it, which may be
/// the notice's truncation of a longer post; the board keeps the full text. The
/// heading carries the post's id and sender, so a member's transcript reads as
/// the messages it received rather than as the publication event that queued
/// them.
fn board_post_cards(text: &str) -> Option<Vec<Entry>> {
    board_post_rows(text).map(|rows| rows.into_iter().map(|(_, card)| card).collect())
}

/// One block per post with the id that identifies it, so a live event can skip a
/// post the history snapshot already drew.
fn board_post_rows(text: &str) -> Option<Vec<(u64, Entry)>> {
    let dx_core::notice::NoticeRow::Board(notice) = dx_core::notice::parse_notice(text)? else {
        return None;
    };

    Some(
        notice
            .posts
            .into_iter()
            .map(|post| {
                (
                    post.id,
                    Entry::MemberCard {
                        call_id: None,
                        heading: format!("Post #{} · @{}", post.id, post.from),
                        body: post.text,
                        placement: CardPlacement::default(),
                    },
                )
            })
            .collect(),
    )
}

/// The short, human-facing tool label.
///
/// A `bash` call shows its whole command, which the card wraps over as many
/// header lines as it needs. A `recall` call shows its quoted query. Every
/// other tool keeps its raw path, name, or first command line; the renderer
/// elides only where the terminal width requires it.
pub(crate) fn tool_title(tool: &str, arguments: &serde_json::Value) -> String {
    // The header renders an MCP tool as `Server · tool`, from
    // `friendly_tool_name`, so naming the tool again here would print it twice
    // (`Exa · web_search_exa web_search_exa`). An MCP call has no path or
    // command to show in its place, so the title stays empty.
    if dx_core::mcp_name::split_model_name(tool).is_some() {
        return String::new();
    }

    if matches!(
        crate::transcript::groups::action_kind(tool),
        crate::transcript::groups::ActionKind::Search
    ) && let Some(detail) = crate::transcript::groups::search_detail(Some(arguments), "")
    {
        return detail;
    }

    if tool == "bash" {
        return arguments
            .get("command")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim()
            .to_owned();
    }

    if tool == "apply_patch"
        && let Some(patch) = arguments.get("patch").and_then(serde_json::Value::as_str)
    {
        let mut paths = patch.lines().filter_map(|line| {
            [
                "+++ b/",
                "*** Add File: ",
                "*** Update File: ",
                "*** Delete File: ",
            ]
            .into_iter()
            .find_map(|prefix| line.strip_prefix(prefix))
        });
        if let Some(path) = paths.next() {
            let additional = paths.count();
            return if additional == 0 {
                path.to_owned()
            } else {
                format!("{path} +{additional}")
            };
        }
    }

    if tool == "recall" {
        let query = arguments
            .get("query")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .trim();

        if !query.is_empty() {
            return format!("\"{query}\"");
        }
    }

    // A post and a landing read as cards once they finish, but the row is live
    // for as long as the runtime takes and a reader waiting on one wants to see
    // what it says. The row shows the first line; the card shows all of it.
    if let Some(key) = match tool {
        "board_post" => Some("text"),
        "swarm_land" => Some("summary"),
        _ => None,
    } {
        let first = arguments
            .get(key)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .lines()
            .next()
            .unwrap_or_default()
            .trim();

        if !first.is_empty() {
            return first.to_owned();
        }
    }

    let raw = arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            arguments
                .get("command")
                .and_then(serde_json::Value::as_str)
                .map(|command| command.lines().next().unwrap_or_default())
        })
        .or_else(|| arguments.get("agent").and_then(serde_json::Value::as_str))
        .or_else(|| arguments.get("name").and_then(serde_json::Value::as_str))
        // The five process tools have no path or command; their id is the one
        // thing that tells five wait/status calls apart.
        .or_else(|| {
            arguments
                .get("process_id")
                .and_then(serde_json::Value::as_str)
        })
        .unwrap_or_default()
        .trim();

    raw.to_owned()
}

/// The member a tool call addresses, from the argument names the delegation
/// tools use.
fn member_address(arguments: &serde_json::Value) -> Option<String> {
    for key in ["agent", "target", "name"] {
        if let Some(agent) = arguments.get(key).and_then(serde_json::Value::as_str) {
            return Some(agent.to_owned());
        }
    }

    arguments
        .get("agents")
        .and_then(serde_json::Value::as_array)
        .and_then(|agents| agents.first())
        .and_then(|agent| {
            agent.as_str().map(str::to_owned).or_else(|| {
                agent
                    .get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
        })
}

fn tool_preview(tool: &str, arguments: &serde_json::Value) -> ToolPreview {
    match tool {
        dx_core::codemode::NAME => {
            let source = arguments
                .get("code")
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);

            ToolPreview {
                source,
                language: Some("javascript".to_owned()),
                ..ToolPreview::default()
            }
        }
        "apply_patch" => {
            let patch = arguments
                .get("patch")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();

            if patch.trim().is_empty() {
                ToolPreview::default()
            } else {
                ToolPreview {
                    text: patch.to_owned(),
                    kind: PreviewKind::Diff,
                    language: None,
                    source: None,
                    nested: Vec::new(),
                }
            }
        }
        "edit_file" => edit_preview(arguments),
        "write_file" => {
            let content = arguments
                .get("content")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let path = arguments.get("path").and_then(serde_json::Value::as_str);

            code_preview(content, path)
        }
        "spawn_agents" => spawn_agents_preview(arguments),
        _ => ToolPreview::default(),
    }
}

/// The prompts a `spawn_agents` call hands to its children.
///
/// A spawn card is otherwise just an id and a role, which tells a person nothing
/// about what was delegated; the prompt is the thing worth expanding.
fn spawn_agents_preview(arguments: &serde_json::Value) -> ToolPreview {
    let agents = arguments
        .get("agents")
        .and_then(serde_json::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();

    if agents.is_empty() {
        return ToolPreview::default();
    }

    let mut text = String::new();

    for (index, agent) in agents.iter().enumerate() {
        let role = agent
            .get("role")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("general");
        let isolation = agent
            .get("isolation")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("shared");
        let prompt = agent
            .get("prompt")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();

        if index > 0 {
            text.push_str("\n\n");
        }

        text.push_str(&format!("[{role} · {isolation}]\n{prompt}"));
    }

    ToolPreview {
        text,
        kind: PreviewKind::Code,
        language: None,
        source: None,
        nested: Vec::new(),
    }
}

fn preview_from_result(
    tool: &str,
    arguments: &serde_json::Value,
    fallback: &ToolPreview,
    status: ToolStatus,
    content: &str,
) -> ToolPreview {
    if fallback.kind == PreviewKind::Audit {
        return fallback.clone();
    }

    if matches!(
        status,
        ToolStatus::Denied | ToolStatus::NotExecuted | ToolStatus::Indeterminate
    ) {
        return ToolPreview::default();
    }

    match tool {
        "recall" if status == ToolStatus::Ok => recall_preview(content),
        "read_file" if status == ToolStatus::Ok => {
            let path = arguments.get("path").and_then(serde_json::Value::as_str);

            code_preview(content, path)
        }
        "bash" if looks_like_diff(content) => ToolPreview {
            text: content.to_owned(),
            kind: PreviewKind::Diff,
            language: None,
            source: None,
            nested: Vec::new(),
        },
        _ => fallback.clone(),
    }
}

/// A recall answer without the wrapper the model sees.
///
/// The `<recall scope="...">` element delimits the answer for the model; on
/// screen the card already names the tool, so the body opens with the scope and
/// continues with the hits.
fn recall_preview(content: &str) -> ToolPreview {
    let (scope, body) = match content.strip_prefix("<recall scope=\"") {
        Some(rest) => match rest.split_once('"') {
            Some((scope, rest)) => (
                scope,
                rest.split_once('\n')
                    .map(|(_, body)| body)
                    .unwrap_or_default(),
            ),
            None => ("", content),
        },
        None => ("", content),
    };
    // Truncation can leave the closing element off; the body is still usable.
    let body = body.strip_suffix("</recall>").unwrap_or(body).trim_end();

    if body.is_empty() {
        return ToolPreview::default();
    }

    let text = if scope.is_empty() {
        body.to_owned()
    } else {
        format!("scope: {scope}\n{body}")
    };

    ToolPreview {
        text,
        kind: PreviewKind::Code,
        language: None,
        source: None,
        nested: Vec::new(),
    }
}

fn preview_from_restored(
    tool: &str,
    arguments: &serde_json::Value,
    status: Option<ToolStatus>,
    content: &str,
) -> ToolPreview {
    let fallback = tool_preview(tool, arguments);

    match status {
        Some(status) => preview_from_result(tool, arguments, &fallback, status, content),
        None => fallback,
    }
}

fn code_preview(content: &str, path: Option<&str>) -> ToolPreview {
    if content.is_empty() {
        return ToolPreview::default();
    }

    ToolPreview {
        text: content.to_owned(),
        kind: PreviewKind::Code,
        language: path.and_then(language_for_path),
        source: None,
        nested: Vec::new(),
    }
}

fn edit_preview(arguments: &serde_json::Value) -> ToolPreview {
    let path = arguments
        .get("path")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("file");
    let mut hunks = Vec::new();

    if let Some(edits) = arguments.get("edits").and_then(serde_json::Value::as_array) {
        for edit in edits {
            let old = edit
                .get("old_text")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            let new = edit
                .get("new_text")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();

            if old.is_empty() && new.is_empty() {
                continue;
            }

            hunks.push((old, new));
        }
    } else {
        // Display-only fallback for a restored transcript recorded before the
        // `edits` array existed.
        let old = arguments
            .get("old_text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();
        let new = arguments
            .get("new_text")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default();

        if !(old.is_empty() && new.is_empty()) {
            hunks.push((old, new));
        }
    }

    if hunks.is_empty() {
        return ToolPreview::default();
    }

    let mut text = format!("--- {path}\n+++ {path}\n");

    for (index, (old, new)) in hunks.iter().enumerate() {
        text.push_str(&format!("@@ edit {} @@\n", index + 1));

        for line in old.lines() {
            text.push('-');
            text.push_str(line);
            text.push('\n');
        }

        for line in new.lines() {
            text.push('+');
            text.push_str(line);
            text.push('\n');
        }
    }

    ToolPreview {
        text,
        kind: PreviewKind::Diff,
        language: None,
        source: None,
        nested: Vec::new(),
    }
}

fn looks_like_diff(text: &str) -> bool {
    text.lines().take(40).any(|line| {
        line.starts_with("diff --git ") || line.starts_with("@@ ") || line.starts_with("@@ -")
    })
}

fn language_for_path(path: &str) -> Option<String> {
    let extension = std::path::Path::new(path)
        .extension()
        .and_then(std::ffi::OsStr::to_str)?
        .to_ascii_lowercase();
    let token = match extension.as_str() {
        "rs" => "rs",
        "toml" => "toml",
        "json" => "json",
        "md" | "markdown" => "md",
        "nix" => "nix",
        "py" => "py",
        "sh" | "bash" | "zsh" => "sh",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" => "cpp",
        "go" => "go",
        "js" | "mjs" | "cjs" => "js",
        "jsx" => "jsx",
        "ts" => "ts",
        "tsx" => "tsx",
        "yaml" | "yml" => "yaml",
        "html" => "html",
        "css" => "css",
        "lua" => "lua",
        "rb" => "rb",
        "java" => "java",
        "kt" => "kt",
        "swift" => "swift",
        "sql" => "sql",
        "xml" => "xml",
        other => other,
    };

    Some(token.to_owned())
}

fn catalog_warning_entry(message: &str) -> Entry {
    Entry::Info(format!(
        "warning: model catalog unavailable ({message}); using fallback limits"
    ))
}

/// A delivered notice, rebuilt as a card header and body.
///
/// Resume replays the conversation, and a notice arrives there (or live, as a
/// steered message) as one message
/// carrying its wire envelope. Showing that text verbatim puts escaped tags and
/// `&amp;&amp;` in front of a person, so the envelope is decoded once here and the
/// plain `Info` row stays the fallback for anything this does not recognise.
pub(super) fn notice_entry(text: &str) -> Option<Entry> {
    let row = dx_core::notice::parse_notice(text)?;

    Some(match row {
        dx_core::notice::NoticeRow::Process(notice) => {
            let mut title = format!("Process {} · {}", notice.process_id, notice.state);

            if let Some(code) = notice.exit_code {
                title.push_str(&format!(" (code {code})"));
            }

            if let Some(signal) = notice.signal {
                title.push_str(&format!(" (signal {signal})"));
            }

            title.push_str(&format!(
                " · {} · {}",
                crate::spinner::format_elapsed(Duration::from_millis(
                    notice.elapsed_ms.try_into().unwrap_or(u64::MAX)
                )),
                crate::images::human_bytes(notice.total_bytes),
            ));

            if notice.truncated {
                title.push_str(" · truncated");
            }

            let mut body = format!("command: {}", notice.command);

            if !notice.output_tail.is_empty() {
                body.push('\n');
                body.push_str(&notice.output_tail);
            }

            let status =
                if notice.exit_code.is_some_and(|code| code != 0) || notice.signal.is_some() {
                    "error"
                } else {
                    "ok"
                };

            Entry::Notice {
                title,
                body,
                status: status.to_owned(),
            }
        }
        dx_core::notice::NoticeRow::Agent(notice) => Entry::Notice {
            title: format!("Agent {} · {}", notice.agent, notice.status_text()),
            body: notice.body,
            status: match notice.status {
                Some(ChildStatus::Sleeping) => "ok",
                Some(ChildStatus::Failed | ChildStatus::Removed) => "error",
                // A member that is working, interrupted, or holding a word this
                // build does not know stays informational.
                Some(ChildStatus::Working | ChildStatus::Paused) | None => "info",
            }
            .to_owned(),
        },
        dx_core::notice::NoticeRow::Board(notice) => {
            let body = notice
                .posts
                .iter()
                .map(|post| format!("#{} @{}: {}", post.id, post.from, post.text))
                .collect::<Vec<_>>()
                .join("\n\n");

            Entry::Notice {
                title: "Swarm · board".to_owned(),
                body,
                status: "info".to_owned(),
            }
        }
    })
}

fn status_label(status: ToolStatus) -> String {
    match status {
        ToolStatus::Ok => "ok",
        ToolStatus::Error => "error",
        ToolStatus::Denied => "denied",
        ToolStatus::Indeterminate => "indeterminate",
        ToolStatus::NotExecuted => "not executed",
        ToolStatus::InputRequired => "input required",
    }
    .to_owned()
}

#[cfg(test)]
mod tests {
    use crate::bridge::{AuthSnapshotExt, ModelRowExt};
    use std::path::PathBuf;

    use dx_core::TurnFinishReason;
    use dx_core::event::{AgentEvent, HistoryEntry, HistoryRole, ProcessState};
    use dx_core::provider::{ReasoningEffort, ReasoningProfile};
    use dx_core::subagent::ChildStatus;
    use dx_core::tool::ToolStatus;
    use dx_core::usage::Decimal;

    use super::{
        AppState, CardPlacement, Entry, Header, ToolPreview, UsageTotals, entries_from_history,
        friendly_tool_name,
    };
    use crate::bridge::{
        AgentsSnapshot, BtwUpdate, ReasoningSnapshot, TasksSnapshot, UiControl, Versioned,
    };

    fn banners(state: &AppState) -> usize {
        state
            .transcript
            .entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Startup { .. }))
            .count()
    }

    fn state() -> AppState {
        AppState::new(Header {
            model: "openrouter/test".to_owned(),
            mode: dx_core::policy::Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: PathBuf::from("/work/project"),
            launch_dir: PathBuf::from("/work/project/sub"),
            version: "0.1.0".to_owned(),
            branch: Some("main".to_owned()),
        })
    }

    #[test]
    fn a_session_switch_forgets_what_each_member_was_doing() {
        let mut state = state();
        state
            .agents
            .current
            .insert("a1".to_owned(), "Bash".to_owned());
        state.agents.steps.insert("a1".to_owned(), 7);
        state
            .agents
            .measured
            .insert("a1".to_owned(), std::time::Instant::now());

        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });

        assert!(
            state.agents.current.is_empty(),
            "the old session's tool survived into the new one"
        );
        assert!(
            state.agents.steps.is_empty(),
            "the old session's step count survived into the new one"
        );
        assert!(
            state.agents.measured.is_empty(),
            "the old session's clock anchor survived into the new one"
        );
    }

    #[test]
    fn a_session_switch_reloads_the_cross_session_prompt_ring() {
        let mut state = state();

        state.apply_history(crate::bridge::HistorySnapshot {
            loaded: true,
            prompts: vec!["earlier prompt".to_owned()],
        });
        state.record_prompt("current prompt");
        assert!(!state.history_needs_load());

        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });

        assert!(!state.history.loaded);
        assert!(state.history.earlier.is_empty());
        assert!(state.history_needs_load());
        assert_eq!(state.history_ring_len(), 0);
    }

    /// A steer, a post, and a landing carry text a person wrote or wants to
    /// read, so each reads as a card rather than a tool row. The live path and
    /// the restored journal path share the card builder, so one table covers
    /// both: live through `apply_event`, restored through the journal rows.
    #[test]
    fn swarm_calls_draw_the_same_card_live_and_restored() {
        struct Case {
            tool: &'static str,
            arguments: serde_json::Value,
            status: ToolStatus,
            content: &'static str,
            heading: &'static str,
            body: &'static [&'static str],
        }

        for case in [
            Case {
                tool: "agent_steer",
                arguments: serde_json::json!({ "agent": "a2", "message": "please rebase onto main" }),
                status: ToolStatus::Ok,
                content: "@a2 is working on your message.",
                heading: "→ @a2",
                body: &["please rebase onto main"],
            },
            Case {
                tool: "agent_steer",
                arguments: serde_json::json!({ "agent": "a2", "message": "please rebase" }),
                status: ToolStatus::Error,
                content: "@a2 was removed; it cannot be woken",
                heading: "→ @a2 · error",
                body: &["please rebase", "@a2 was removed; it cannot be woken"],
            },
            Case {
                tool: "board_post",
                arguments: serde_json::json!({ "to": ["verifier"], "text": "the parser is green", "done": true }),
                status: ToolStatus::Ok,
                content: "posted #12 to @verifier.\nnot delivered: @verifier was removed",
                heading: "Post #12 · done",
                body: &[
                    "the parser is green",
                    "not delivered: @verifier was removed",
                ],
            },
            // A post no longer takes a recipient list: who it reaches is who
            // its text mentions, and two mentions read as a list.
            Case {
                tool: "board_post",
                arguments: serde_json::json!({ "text": "the parser is green" }),
                status: ToolStatus::Ok,
                content: "posted #12, mentioning @coordinator.",
                heading: "Post #12",
                body: &["the parser is green"],
            },
            Case {
                tool: "board_post",
                arguments: serde_json::json!({ "text": "quietly noted" }),
                status: ToolStatus::Ok,
                content: "posted #12 with no mention: every member can read it and nobody was woken.",
                heading: "Post #12",
                body: &["quietly noted"],
            },
            Case {
                tool: "board_post",
                arguments: serde_json::json!({ "text": "that is everything", "done": true }),
                status: ToolStatus::Ok,
                content: "posted #12, mentioning @coordinator. The swarm is done, awaiting /swarm finish.",
                heading: "Post #12 · done",
                body: &["that is everything"],
            },
            Case {
                tool: "board_post",
                arguments: serde_json::json!({ "to": ["all"], "text": "starting now" }),
                status: ToolStatus::Error,
                content: "no active swarm",
                heading: "Post · error",
                body: &["starting now", "no active swarm"],
            },
            Case {
                tool: "swarm_land",
                arguments: serde_json::json!({ "summary": "tighten the parser" }),
                status: ToolStatus::Ok,
                content: "landed abc123 on dx/s1/swarm-audit: 2 file(s) changed, +8 -1.",
                heading: "Land",
                body: &["tighten the parser", "landed abc123"],
            },
            // The report the landing carried is part of the card: it is what the
            // member told the coordinator about the commit.
            Case {
                tool: "swarm_land",
                arguments: serde_json::json!({
                    "summary": "tighten the parser",
                    "report": "deviation: the lexer is unchanged",
                }),
                status: ToolStatus::Ok,
                content: "landed abc123 on dx/s1/swarm-audit: 2 file(s) changed, +8 -1.",
                heading: "Land",
                body: &[
                    "tighten the parser",
                    "deviation: the lexer is unchanged",
                    "landed abc123",
                ],
            },
            // A landing announces itself, so its result ends by saying the post
            // already exists and the member must not announce it again.
            Case {
                tool: "swarm_land",
                arguments: serde_json::json!({ "summary": "tighten the parser" }),
                status: ToolStatus::Ok,
                content: "landed abc123 on dx/s1/swarm-audit: 2 file(s) changed, +8 -1.\nThe user's checkout is untouched; the integration branch is what they review and merge.\n\nThis landing is already on the board as post #7, mentioning @coordinator. Do not announce it again: a detail the coordinator must know belongs in the landing's `report`.",
                heading: "Land",
                body: &[
                    "tighten the parser",
                    "landed abc123",
                    "already on the board as post #7",
                ],
            },
            // A refused landing keeps the arguments the member sent, as the
            // other cards do, with the runtime's refusal under them.
            Case {
                tool: "swarm_land",
                arguments: serde_json::json!({
                    "summary": "tighten the parser",
                    "report": "deviation: the lexer is unchanged",
                }),
                status: ToolStatus::Error,
                content: "land refused: the integration worktree has uncommitted changes (src/lib.rs)",
                heading: "Land · error",
                body: &[
                    "tighten the parser",
                    "deviation: the lexer is unchanged",
                    "land refused: the integration worktree has uncommitted changes (src/lib.rs)",
                ],
            },
        ] {
            let mut state = state();

            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: case.tool.to_owned(),
                arguments: case.arguments.clone(),
            });
            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: case.tool.to_owned(),
                status: case.status,
                content: case.content.to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            });

            let live = state
                .transcript
                .entries
                .last()
                .unwrap_or_else(|| panic!("{} drew nothing", case.tool))
                .clone();
            let Entry::MemberCard { heading, body, .. } = &live else {
                panic!("{} drew a tool row, not a card", case.tool);
            };

            assert_eq!(heading, case.heading, "{}", case.tool);

            for expected in case.body {
                assert!(body.contains(expected), "{}: {body}", case.tool);
            }

            let restored = entries_from_history(
                vec![HistoryEntry {
                    nested_audit: Vec::new(),
                    role: HistoryRole::Tool,
                    text: case.content.to_owned(),
                    images: Vec::new(),
                    tool: Some(case.tool.to_owned()),
                    arguments: Some(case.arguments),
                    status: Some(case.status),
                    truncated: false,
                    call_id: Some("call-1".to_owned()),
                    running: false,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                }],
                dx_core::policy::Mode::Coding,
            );

            assert_eq!(restored.len(), 1, "{} resumed as nothing", case.tool);

            // A restored card sits where the journal recorded it; the dispatch
            // position it had live is not in the journal.
            let Entry::MemberCard {
                heading: restored_heading,
                body: restored_body,
                ..
            } = &restored[0]
            else {
                panic!("{} resumed as a tool row", case.tool);
            };

            assert_eq!(
                (restored_heading, restored_body),
                (heading, body),
                "{} resumed differently",
                case.tool
            );
        }
    }

    /// A message call the journal dispatched and never answered still carries
    /// the text the person wrote, so a resume draws it as the card it was
    /// dispatched as, marked indeterminate. Every other tool waits for the
    /// outcome it does not have.
    #[test]
    fn an_interrupted_message_survives_a_resume_as_an_indeterminate_card() {
        struct Case {
            tool: &'static str,
            arguments: serde_json::Value,
            heading: &'static str,
            body: &'static str,
        }

        for case in [
            Case {
                tool: "agent_steer",
                arguments: serde_json::json!({ "agent": "a2", "message": "please rebase onto main" }),
                heading: "→ @a2 · indeterminate",
                body: "please rebase onto main",
            },
            Case {
                tool: "board_post",
                arguments: serde_json::json!({ "text": "the parser is green" }),
                heading: "Post · indeterminate",
                body: "the parser is green",
            },
            Case {
                tool: "swarm_land",
                arguments: serde_json::json!({ "summary": "tighten the parser" }),
                heading: "Land · indeterminate",
                body: "tighten the parser",
            },
        ] {
            let restored = entries_from_history(
                vec![HistoryEntry {
                    nested_audit: Vec::new(),
                    role: HistoryRole::Tool,
                    text: String::new(),
                    images: Vec::new(),
                    tool: Some(case.tool.to_owned()),
                    arguments: Some(case.arguments),
                    status: None,
                    truncated: false,
                    call_id: Some("call-1".to_owned()),
                    running: true,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                }],
                dx_core::policy::Mode::Coding,
            );

            assert_eq!(
                restored,
                vec![Entry::MemberCard {
                    heading: case.heading.to_owned(),
                    body: case.body.to_owned(),
                    placement: CardPlacement::default(),
                    call_id: Some("call-1".to_owned()),
                }],
                "{}",
                case.tool
            );
        }

        assert!(
            entries_from_history(
                vec![HistoryEntry {
                    nested_audit: Vec::new(),
                    role: HistoryRole::Tool,
                    text: String::new(),
                    images: Vec::new(),
                    tool: Some("read_file".to_owned()),
                    arguments: Some(serde_json::json!({ "path": "src/lib.rs" })),
                    status: None,
                    truncated: false,
                    call_id: Some("call-1".to_owned()),
                    running: true,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                }],
                dx_core::policy::Mode::Coding,
            )
            .is_empty(),
            "a tool with no text to read has no card without its outcome"
        );
    }

    /// While a post or a landing runs, the live row says what it is about; the
    /// card that replaces it carries the whole text. A post takes no recipient
    /// list, so the title is the text's first line and nothing else.
    #[test]
    fn an_in_flight_post_or_landing_shows_its_first_line() {
        for (tool, arguments, expected) in [
            (
                "board_post",
                serde_json::json!({ "text": "the parser is green\nand the tests pass", "done": false }),
                "the parser is green",
            ),
            (
                "swarm_land",
                serde_json::json!({ "summary": "tighten the parser\nrebased first" }),
                "tighten the parser",
            ),
            (
                "board_post",
                serde_json::json!({ "to": ["all", "verifier"], "text": "starting now" }),
                "starting now",
            ),
            ("board_post", serde_json::json!({}), ""),
        ] {
            assert_eq!(super::tool_title(tool, &arguments), expected, "{tool}");
        }
    }

    /// Two posts sent at once keep the order they were dispatched in, however
    /// their results interleave.
    #[test]
    fn parallel_posts_keep_their_dispatch_order_when_they_finish_out_of_order() {
        let mut state = state();

        for (call_id, text) in [("call-1", "first"), ("call-2", "second")] {
            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: "board_post".to_owned(),
                arguments: serde_json::json!({ "text": text }),
            });
        }

        for (call_id, id) in [("call-2", 8), ("call-1", 7)] {
            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: "board_post".to_owned(),
                status: ToolStatus::Ok,
                content: format!("posted #{id} with no mention: every member can read it."),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            });
        }

        let cards = state
            .transcript
            .entries
            .iter()
            .map(|entry| (entry.placement().expect("a card"), entry.body()))
            .collect::<Vec<_>>();

        assert_eq!(cards.len(), 2, "{:?}", state.transcript.entries);
        assert_eq!(cards[0].0.anchor, cards[1].0.anchor);
        assert_eq!(
            cards[0].0.seq, 1,
            "the post that finished first still has the later dispatch"
        );
        assert_eq!(cards[1].0.seq, 0);
    }

    #[test]
    fn every_delegation_board_and_task_tool_has_a_human_label() {
        // A tool with no label falls back to its raw id, which is what put
        // `agent_wait` and `board_post` in front of a person.
        for (id, expected) in [
            ("spawn_agents", "Spawn agents"),
            ("agent_wait", "Wait for agents"),
            ("agent_status", "Agent status"),
            ("agent_steer", "Message agent"),
            ("agent_update", "Update agent"),
            ("agent_remove", "Remove agents"),
            ("board_post", "Post"),
            ("board_read", "Read board"),
            ("swarm_land", "Land"),
            ("task_create", "Create task"),
            ("task_update", "Update task"),
            ("task_list", "Tasks"),
        ] {
            assert_eq!(friendly_tool_name(id), expected, "{id}");
        }
    }

    #[test]
    fn mcp_tool_names_render_as_a_server_and_tool() {
        for (id, expected) in [
            ("mcp__github__create_issue", "Github · create_issue"),
            ("mcp__linear__list_issues", "Linear · list_issues"),
            ("mcp__my-server__read_file", "My-Server · read_file"),
            ("mcp__a_b__tool", "A_B · tool"),
            // Not in the namespace: unchanged, and borrowed rather than copied.
            ("bash", "Bash"),
            ("read_file", "Read"),
            ("custom_tool", "custom_tool"),
        ] {
            assert_eq!(friendly_tool_name(id), expected, "{id}");
        }

        // A plain builtin is borrowed, so the common path allocates nothing.
        assert!(matches!(
            friendly_tool_name("bash"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn each_process_tool_keeps_its_own_label() {
        // All five used to collapse to `Process`, which made a card header say
        // nothing about which call it was.
        for (id, expected) in [
            ("process_output", "Process output"),
            ("process_status", "Process status"),
            ("process_list", "Process list"),
            ("process_wait", "Process wait"),
            ("process_stop", "Process stop"),
            // A server that happens to be called `process` stays distinct from
            // the builtins, which is the point of the namespace rendering.
            ("mcp__process__output", "Process · output"),
        ] {
            assert_eq!(friendly_tool_name(id), expected, "{id}");
        }
    }

    #[test]
    fn a_process_card_title_names_the_process_it_queried() {
        // The label says which call it is; the title says which process. Without
        // both, five wait/status calls are indistinguishable from each other.
        assert_eq!(
            super::tool_title(
                "process_status",
                &serde_json::json!({ "process_id": "process-2" })
            ),
            "process-2"
        );
        assert_eq!(
            super::tool_title("process_list", &serde_json::json!({})),
            ""
        );
        // A path still wins, so an ordinary tool title is unchanged.
        assert_eq!(
            super::tool_title(
                "read_file",
                &serde_json::json!({ "path": "src/lib.rs", "process_id": "process-2" })
            ),
            "src/lib.rs"
        );
    }

    #[test]
    fn a_session_scoped_snapshot_from_the_previous_session_is_ignored() {
        let mut state = state();
        let before_switch = TasksSnapshot {
            tasks: vec![task_row("task-1")],
        };

        state.apply_tasks(Versioned::new(0, before_switch));
        assert_eq!(state.agents.tasks.len(), 1);

        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });

        // Computed before the switch, delivered after it: this must not replace
        // the rows of the session now on screen with the one it left.
        let stale = TasksSnapshot {
            tasks: vec![task_row("task-2")],
        };

        state.apply_tasks(Versioned::new(0, stale));

        assert_eq!(state.agents.tasks, vec![task_row("task-1")]);
    }

    #[test]
    fn a_snapshot_for_the_next_session_is_applied_when_its_event_arrives() {
        let mut state = state();

        // A resume republishes the restored model's state before it announces
        // the switch, so the snapshot can reach the UI first.
        let resumed_levels = ReasoningSnapshot::Loaded {
            levels: vec![ReasoningEffort::Default, ReasoningEffort::High],
        };
        let resumed_agents = AgentsSnapshot {
            agents: vec![crate::bridge::AgentView {
                id: "child-1".to_owned(),
                name: None,
                group: None,
                role: "worker".to_owned(),
                model: "openrouter/test".to_owned(),
                context_limit: None,
                turns: 0,
                queued: false,
                status: ChildStatus::Working,
                elapsed_ms: 0,
                steps: 0,
                swarm: None,
                worktree: None,
                branch: None,
                report: None,
            }],
        };

        state.apply_reasoning(Versioned::new(1, resumed_levels));
        state.apply_agents(Versioned::new(1, resumed_agents));

        // Held, not applied: the session that state describes is not on screen.
        assert_eq!(state.reasoning.levels, ReasoningProfile::unknown().levels());
        assert!(state.agents.views.is_empty());

        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });

        assert!(state.reasoning.levels.contains(&ReasoningEffort::High));
        assert_eq!(state.agents.views.len(), 1);
    }

    #[test]
    fn a_snapshot_for_the_session_on_screen_is_applied() {
        let mut state = state();
        let context = crate::bridge::ContextSnapshot {
            limit: Some(123_456),
            route: Some("openrouter"),
        };

        state.apply_context(Versioned::new(0, context));

        assert_eq!(state.catalog.context_limit, Some(123_456));
        assert_eq!(state.catalog.model_route, Some("openrouter"));
    }

    fn task_row(id: &str) -> crate::bridge::TaskView {
        crate::bridge::TaskView {
            id: id.to_owned(),
            title: id.to_owned(),
            state: dx_core::task::TaskState::Pending,
            blocked: false,
            deps: Vec::new(),
        }
    }

    #[test]
    fn every_new_session_seeds_the_startup_banner_once() {
        let mut state = state();

        state.apply_event(UiControl::HistoryRestored {
            entries: Vec::new(),
        });

        assert_eq!(banners(&state), 1);
        assert!(!state.banner_pending);

        // A second history replacement for the same session is not a new
        // session and must not seed the banner again.
        state.apply_event(UiControl::HistoryRestored {
            entries: Vec::new(),
        });

        assert_eq!(banners(&state), 0);

        // `/new` announces a different session id first, so the banner returns.
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });
        state.apply_event(UiControl::HistoryRestored {
            entries: Vec::new(),
        });

        assert_eq!(banners(&state), 1);
    }

    #[test]
    fn a_resumed_session_never_shows_the_banner() {
        let mut state = state();

        state.apply_event(UiControl::SessionChanged {
            session_id: "session-old".to_owned(),
        });
        state.apply_event(UiControl::HistoryRestored {
            entries: vec![HistoryEntry {
                nested_audit: Vec::new(),
                arguments: None,
                role: HistoryRole::User,
                images: Vec::new(),
                text: "restored prompt".to_owned(),
                tool: None,
                status: None,
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
            }],
        });

        assert_eq!(banners(&state), 0);

        state.apply_event(UiControl::HistoryRestored {
            entries: Vec::new(),
        });

        assert_eq!(banners(&state), 0);
    }

    #[test]
    fn a_new_session_clears_the_previous_live_state() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "sleep 10" }),
        });
        state.apply_event(AgentEvent::UserMessage {
            text: "steer".to_owned(),
            source: dx_core::event::UserMessageSource::Steered,
            images: Vec::new(),
            delivery_id: None,
            skill: None,
            skill_truncated: false,
        });
        state.remember_steering("queued steer".to_owned());
        state.transcript.scroll = 3;
        state.busy = true;

        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });

        assert!(state.tools.runs.is_empty());
        assert!(state.pending_steering().is_empty());
        assert!(state.transcript.selection.is_none());
        assert_eq!(state.transcript.scroll, 0);
        assert!(!state.busy);
        assert!(state.banner_pending);
    }

    #[test]
    fn a_forked_session_restores_the_copied_transcript_and_resets_side_state() {
        let mut state = state();

        state.apply_event(UiControl::QueueUpdated {
            items: vec!["later".to_owned()],
            paused: false,
        });
        state.apply_event(UiControl::AttachmentAdded {
            path: "/state/dx/sessions/session-1/attachments/image-a.png".to_owned(),
            media_type: "image/png".to_owned(),
            width: 2,
            height: 2,
            bytes: 64,
        });
        state.open_btw("side question");
        state.push_info("old session notice");
        state.busy = true;

        // The driver announces the forked session, restores its copied
        // transcript, and publishes the empty queue/attachments it starts with.
        state.apply_event(UiControl::SessionChanged {
            session_id: "fork-1".to_owned(),
        });
        state.apply_event(UiControl::HistoryRestored {
            entries: vec![
                HistoryEntry {
                    nested_audit: Vec::new(),
                    arguments: None,
                    role: HistoryRole::User,
                    images: Vec::new(),
                    text: "copied prompt".to_owned(),
                    tool: None,
                    status: None,
                    truncated: false,
                    call_id: None,
                    running: false,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                },
                HistoryEntry {
                    nested_audit: Vec::new(),
                    arguments: None,
                    role: HistoryRole::Assistant,
                    images: Vec::new(),
                    text: "copied reply".to_owned(),
                    tool: None,
                    status: None,
                    truncated: false,
                    call_id: None,
                    running: false,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                },
            ],
        });
        state.apply_event(UiControl::QueueUpdated {
            items: Vec::new(),
            paused: false,
        });

        assert_eq!(state.header.session_id, "fork-1");
        assert!(state.queue.items.is_empty());
        assert!(state.input_editor().attachments().is_empty());
        assert!(state.btw.panel.is_none());
        assert!(!state.busy);
        assert!(
            !state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Startup { .. })),
            "a forked session with messages must not show the startup banner"
        );
        assert!(
            state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::User(text, _) if text == "copied prompt")),
            "{:?}",
            state.transcript.entries
        );
        assert!(
            state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Assistant(text) if text == "copied reply")),
            "{:?}",
            state.transcript.entries
        );
    }

    #[test]
    fn reasoning_is_buffered_until_the_next_content_boundary() {
        let mut state = state();
        let before = state.reasoning_generation();

        state.apply_event(AgentEvent::ReasoningDelta {
            text: "because".to_owned(),
        });

        assert!(state.transcript.entries.is_empty());
        assert_eq!(state.reasoning(), "because");
        assert!(state.reasoning_generation() > before, "live block changed");

        state.apply_event(AgentEvent::TextDelta {
            text: "answer".to_owned(),
        });

        assert!(
            matches!(&state.transcript.entries[..], [Entry::Reasoning { text, duration: Some(_) }] if text == "because")
        );
        assert!(
            state.reasoning().is_empty(),
            "committed reasoning is drained"
        );
        assert_eq!(state.streams.text, "answer");
    }

    #[test]
    fn root_live_reasoning_keeps_every_chunk_from_the_first_character() {
        let mut state = state();

        for chunk in ["first ", "second ", "third"] {
            state.apply_event(AgentEvent::ReasoningDelta {
                text: chunk.to_owned(),
            });
        }
        state.apply_event(AgentEvent::TextCompleted {
            text: "answer".to_owned(),
        });

        assert!(
            matches!(
                &state.transcript.entries[..],
                [Entry::Reasoning { text, duration: Some(_) }, Entry::Assistant(answer)]
                    if text == "first second third" && answer == "answer"
            ),
            "root reasoning lost its prefix: {:?}",
            state.transcript.entries
        );
    }

    #[test]
    fn root_resume_restores_reasoning_for_every_message() {
        let mut state = state();

        state.apply_event(UiControl::HistoryRestored {
            entries: vec![
                history_entry(HistoryRole::Reasoning, "first thought"),
                history_entry(HistoryRole::Assistant, "first answer"),
                history_entry(HistoryRole::Reasoning, "second thought"),
                history_entry(HistoryRole::Assistant, "second answer"),
            ],
        });

        assert!(
            matches!(
                &state.transcript.entries[..],
                [
                    Entry::Reasoning { text: first_reasoning, duration: None },
                    Entry::Assistant(first_answer),
                    Entry::Reasoning { text: second_reasoning, duration: None },
                    Entry::Assistant(second_answer),
                ] if first_reasoning == "first thought"
                    && first_answer == "first answer"
                    && second_reasoning == "second thought"
                    && second_answer == "second answer"
            ),
            "resume dropped reasoning for earlier messages: {:?}",
            state.transcript.entries
        );
    }

    #[test]
    fn reasoning_is_committed_before_a_tool_call_and_on_turn_finish() {
        let mut state = state();

        state.apply_event(AgentEvent::ReasoningDelta {
            text: "first".to_owned(),
        });
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "read_file".to_owned(),
            arguments: serde_json::json!({ "path": "src/lib.rs" }),
        });

        assert!(
            matches!(&state.transcript.entries[..], [Entry::Reasoning { text, duration: Some(_) }] if text == "first")
        );

        state.apply_event(AgentEvent::ReasoningDelta {
            text: "second".to_owned(),
        });
        state.apply_event(AgentEvent::TurnFinished {
            turn: 1,
            reason: TurnFinishReason::Stop,
        });

        assert!(matches!(&state.transcript.entries[..], [
        Entry::Reasoning { text: first, duration: Some(_) },
        Entry::Reasoning { text: second, duration: Some(_) }
    ] if first == "first" && second == "second"));
        assert!(state.reasoning().is_empty());
    }

    #[test]
    fn restored_history_drops_live_reasoning() {
        let mut state = state();

        state.apply_event(AgentEvent::ReasoningDelta {
            text: "live".to_owned(),
        });
        state.apply_event(UiControl::HistoryRestored {
            entries: Vec::new(),
        });

        assert!(state.reasoning().is_empty());
        assert!(
            !state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Reasoning { .. }))
        );
    }

    #[test]
    fn a_resumed_process_notice_restores_as_a_notice_card() {
        let mut state = state();
        let envelope = dx_core::notice::ProcessNotice {
            process_id: "process-1".to_owned(),
            command: "cd /work && cargo test 2>&1 | tail -5".to_owned(),
            state: "exited".to_owned(),
            exit_code: Some(0),
            signal: None,
            elapsed_ms: 30_500,
            total_bytes: 431,
            truncated: false,
            output_tail: "test result: ok".to_owned(),
        }
        .render();

        state.apply_event(UiControl::HistoryRestored {
            entries: vec![HistoryEntry {
                nested_audit: Vec::new(),
                role: HistoryRole::Info,
                text: envelope,
                images: Vec::new(),
                tool: None,
                arguments: None,
                status: None,
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
            }],
        });

        assert_eq!(
            state.transcript.entries.len(),
            1,
            "{:?}",
            state.transcript.entries
        );
        let Entry::Notice {
            title,
            body,
            status,
        } = &state.transcript.entries[0]
        else {
            panic!("a notice card: {:?}", state.transcript.entries[0]);
        };

        assert_eq!(status, "ok");
        assert!(title.contains("process-1"), "{title}");
        assert!(title.contains("exited"), "{title}");
        assert!(title.contains("code 0"), "{title}");
        assert!(title.contains("431 B"), "{title}");
        assert!(body.contains("cd /work && cargo test 2>&1"), "{body}");
        assert!(body.contains("test result: ok"), "{body}");
        assert!(!body.contains("&amp;"), "{body}");
        assert!(!body.contains("&gt;"), "{body}");
        assert!(!body.contains("<process_notice"), "{body}");
    }

    #[test]
    fn a_resumed_agent_notice_colors_each_status_and_keeps_an_unknown_word() {
        for (reported, expected) in [
            ("sleeping", "ok"),
            ("failed", "error"),
            ("removed", "error"),
            ("working", "info"),
            ("paused", "info"),
            // A word this build does not name: the card still shows the word it
            // was journaled with and stays informational.
            ("interrupted", "info"),
        ] {
            let mut state = state();
            let envelope = format!(
                "<agent_notice agent=\"a1\" status=\"{reported}\">\na1 (researcher) {reported} \
                 after 1 step in 5 ms\n</agent_notice>\nThe agent above ended its turn and is now \
                 sleeping. Nothing it produced was applied to your working tree. Wake it with \
                 agent_steer if it should continue."
            );

            state.apply_event(UiControl::HistoryRestored {
                entries: vec![HistoryEntry {
                    nested_audit: Vec::new(),
                    role: HistoryRole::Info,
                    text: envelope,
                    images: Vec::new(),
                    tool: None,
                    arguments: None,
                    status: None,
                    truncated: false,
                    call_id: None,
                    running: false,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                }],
            });

            let Some(Entry::Notice {
                title,
                body,
                status,
            }) = state.transcript.entries.first()
            else {
                panic!(
                    "a notice card for {reported}: {:?}",
                    state.transcript.entries
                );
            };

            assert_eq!(status, expected, "{reported}");
            assert_eq!(title, &format!("Agent a1 · {reported}"));
            assert_eq!(
                body,
                &format!("a1 (researcher) {reported} after 1 step in 5 ms")
            );
        }
    }

    #[test]
    fn a_failed_process_notice_restores_with_an_error_status() {
        let mut state = state();
        let envelope = dx_core::notice::ProcessNotice {
            process_id: "process-2".to_owned(),
            command: "cargo bench".to_owned(),
            state: "exited".to_owned(),
            exit_code: Some(101),
            signal: None,
            elapsed_ms: 900,
            total_bytes: 12,
            truncated: false,
            output_tail: String::new(),
        }
        .render();

        state.apply_event(UiControl::HistoryRestored {
            entries: vec![HistoryEntry {
                nested_audit: Vec::new(),
                role: HistoryRole::Info,
                text: envelope,
                images: Vec::new(),
                tool: None,
                arguments: None,
                status: None,
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
            }],
        });

        let Some(Entry::Notice { status, title, .. }) = state.transcript.entries.first() else {
            panic!("a notice card: {:?}", state.transcript.entries);
        };

        assert_eq!(status, "error");
        assert!(title.contains("(code 101)"), "{title}");
    }

    #[test]
    fn an_unrecognised_info_line_restores_as_information() {
        for text in [
            "warning: <process_notice> is mentioned inline".to_owned(),
            "restored 3 entries".to_owned(),
            "<process_notice id=\"process-1\">no closing tag".to_owned(),
        ] {
            let mut state = state();

            state.apply_event(UiControl::HistoryRestored {
                entries: vec![HistoryEntry {
                    nested_audit: Vec::new(),
                    role: HistoryRole::Info,
                    text: text.clone(),
                    images: Vec::new(),
                    tool: None,
                    arguments: None,
                    status: None,
                    truncated: false,
                    call_id: None,
                    running: false,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                }],
            });

            assert_eq!(
                state.transcript.entries,
                vec![Entry::Info(text.clone())],
                "{text}"
            );
        }
    }

    #[test]
    fn a_whitespace_only_restored_message_occupies_no_entry() {
        let mut state = state();

        state.apply_event(UiControl::HistoryRestored {
            entries: vec![HistoryEntry {
                nested_audit: Vec::new(),
                role: HistoryRole::Assistant,
                text: "\n\n".to_owned(),
                images: Vec::new(),
                tool: None,
                arguments: None,
                status: None,
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
            }],
        });

        assert!(
            state.transcript.entries.is_empty(),
            "{:?}",
            state.transcript.entries
        );
    }

    #[test]
    fn streaming_text_is_committed_once() {
        let mut state = state();

        state.apply_event(AgentEvent::TextDelta {
            text: "hel".to_owned(),
        });
        state.apply_event(AgentEvent::TextDelta {
            text: "lo".to_owned(),
        });

        assert_eq!(state.streams.text, "hello");
        assert!(state.transcript.entries.is_empty());

        state.apply_event(AgentEvent::TextCompleted {
            text: "hello".to_owned(),
        });

        assert_eq!(
            state.transcript.entries,
            vec![Entry::Assistant("hello".to_owned())]
        );
    }

    #[test]
    fn a_finished_turn_flushes_pending_text() {
        let mut state = state();

        state.apply_event(AgentEvent::TextDelta {
            text: "partial".to_owned(),
        });
        state.apply_event(AgentEvent::TurnFinished {
            turn: 1,
            reason: TurnFinishReason::Cancelled,
        });

        assert_eq!(
            state.transcript.entries,
            vec![Entry::Assistant("partial".to_owned())]
        );
        assert!(!state.busy);
    }

    #[test]
    fn late_turn_rejection_cannot_clear_a_newer_request_or_active_turn() {
        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        let send = |state: &mut AppState, text: &str| {
            state.set_input(text);
            state.send_prompt(&commands, text.to_owned());
        };
        send(&mut state, "first");
        let crate::bridge::TuiCommand::Submit {
            admission: Some(first),
            ..
        } = received.try_recv().unwrap()
        else {
            panic!("expected submission");
        };
        let rejection = |admission| UiControl::TurnRejected {
            admission,
            epoch: 1,
            agent: None,
            message: "refused".to_owned(),
        };
        state.set_input("edited");
        state.apply_event(rejection(first));
        assert_eq!(state.input(), "first\nedited");
        send(&mut state, "second");
        let crate::bridge::TuiCommand::Submit {
            admission: Some(second),
            ..
        } = received.try_recv().unwrap()
        else {
            panic!("expected submission");
        };
        state.apply_event(rejection(first));
        assert!(state.busy && state.turn.awaiting);
        state.apply_event(AgentEvent::TurnStarted { turn: 1 });
        state.apply_event(rejection(second));
        assert!(state.busy && !state.turn.awaiting);
        assert_eq!(state.input(), "");
    }

    /// A submission refused before a turn starts is reported as an error; the
    /// normal error path must release the busy/awaiting state it left behind.
    #[test]
    fn an_error_before_a_turn_start_releases_the_awaiting_composer() {
        let mut state = state();

        state.set_input("describe it");

        let (commands, mut received) = crate::bridge::command_channel();
        state.send_prompt(&commands, state.input());
        assert!(
            matches!(received.try_recv(), Ok(crate::bridge::TuiCommand::Submit {prompt,..}) if prompt == "describe it")
        );
        assert!(state.busy, "the submission did not mark a waiting turn");
        assert!(state.turn.awaiting);

        state.apply_event(AgentEvent::Error {
            message: "the image /state/stale.png is no longer pending; the prompt was not sent"
                .to_owned(),
        });

        assert!(!state.busy, "the refused submission left the composer busy");
        assert!(!state.turn.awaiting);
        assert!(
            state.transcript.entries.iter().any(|entry| {
                matches!(entry, Entry::Error(message) if message.contains("no longer pending"))
            }),
            "the error never reached the transcript"
        );
    }

    #[test]
    fn page_scrolling_uses_the_viewport_and_clamps_both_ends() {
        let mut state = state();

        state.transcript.height = 19;
        state.transcript.max_scroll = 30;

        assert_eq!(state.page_step(), 19);

        state.scroll_up(state.page_step());
        assert_eq!(state.transcript.scroll, 19);

        state.scroll_up(99);
        assert_eq!(state.transcript.scroll, 30);

        // Reversing direction must move immediately, without consuming an
        // invisible excess offset.
        state.scroll_down(1);
        assert_eq!(state.transcript.scroll, 29);

        state.transcript.scroll = usize::MAX;
        state.scroll_down(1);
        assert_eq!(state.transcript.scroll, 29);

        state.scroll_down(99);
        assert_eq!(state.transcript.scroll, 0);
    }

    #[test]
    fn page_step_is_at_least_one_in_a_tiny_terminal() {
        let mut state = state();

        assert_eq!(state.page_step(), 1);

        state.transcript.max_scroll = 0;
        state.scroll_up(10);

        assert_eq!(state.transcript.scroll, 0);
    }

    #[test]
    fn catalog_updates_models_status_and_preserves_the_picker() {
        let mut state = state();

        state.apply_catalog(crate::bridge::CatalogSnapshot::Pending);
        assert!(state.catalog_pending());
        assert!(state.status.contains("loading model catalog"));

        state.apply_catalog(crate::bridge::CatalogSnapshot::Loaded {
            models: vec![row("vendor/one"), row("vendor/two")],
        });

        assert_eq!(
            state.catalog.models,
            vec![row("vendor/one"), row("vendor/two")]
        );
        assert!(!state.catalog_pending());
        assert_eq!(state.status, "ready");

        state.catalog.picker = Some(1);
        state.apply_catalog(crate::bridge::CatalogSnapshot::Loaded {
            models: vec![row("vendor/three"), row("vendor/one"), row("vendor/two")],
        });

        assert_eq!(state.selected_model(), Some(row("vendor/two")));

        state.apply_catalog(crate::bridge::CatalogSnapshot::Failed {
            message: "offline".to_owned(),
        });

        assert!(state.status.contains("fallback"));
        assert!(
            state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Info(text) if text.contains("offline")))
        );
    }

    #[test]
    fn the_status_line_reports_whichever_discovery_step_is_pending() {
        use crate::bridge::{CatalogSnapshot, McpSnapshot};

        // Applied in the order the interface applies its initial snapshots.
        // The catalog wins when both are pending, so the line does not depend
        // on which snapshot was applied last.
        let cases = [
            (false, false, "ready"),
            (false, true, "starting MCP servers…"),
            (true, false, "loading model catalog…"),
            (true, true, "loading model catalog…"),
        ];

        for (catalog_pending, mcp_pending, expected) in cases {
            let mut state = state();

            if catalog_pending {
                state.apply_catalog(CatalogSnapshot::Pending);
            } else {
                state.apply_catalog(CatalogSnapshot::Loaded { models: Vec::new() });
            }

            if mcp_pending {
                state.apply_mcp(McpSnapshot::Pending);
            } else {
                state.apply_mcp(McpSnapshot::Ready {
                    servers: Vec::new(),
                });
            }

            assert_eq!(
                state.status, expected,
                "catalog pending {catalog_pending}, MCP pending {mcp_pending}"
            );
        }

        // Settling one of two pending steps must not claim "ready" over the
        // other one, whichever settles first.
        let mut state = state();

        state.apply_catalog(CatalogSnapshot::Pending);
        state.apply_mcp(McpSnapshot::Pending);
        state.apply_catalog(CatalogSnapshot::Loaded { models: Vec::new() });
        assert_eq!(state.status, "starting MCP servers…");

        let mut state = self::state();

        state.apply_catalog(CatalogSnapshot::Pending);
        state.apply_mcp(McpSnapshot::Pending);
        state.apply_mcp(McpSnapshot::Ready {
            servers: vec![mcp_row(
                "github",
                "ready",
                &["create_issue", "list_issues"],
                "",
            )],
        });
        assert_eq!(state.status, "loading model catalog…");

        // A failed catalog is not erased when the last pending step settles:
        // the session runs on fallback limits and the line says so.
        let mut state = self::state();

        state.apply_catalog(CatalogSnapshot::Pending);
        state.apply_mcp(McpSnapshot::Pending);
        state.apply_catalog(CatalogSnapshot::Failed {
            message: "offline".to_owned(),
        });
        state.apply_mcp(McpSnapshot::Ready {
            servers: Vec::new(),
        });

        assert!(
            state.status.contains("fallback"),
            "a failed catalog was re-labelled ready: {}",
            state.status
        );
    }

    #[test]
    fn mcp_action_failure_warns_only_for_the_current_row_generation() {
        let mut state = state();
        let mut row = mcp_row("github", "ready", &[], "");
        row.generation = 4;
        state.apply_mcp(crate::bridge::McpSnapshot::Ready { servers: vec![row] });
        let warned = |state: &AppState| {
            state.transcript.entries.iter().any(|entry| {
                matches!(entry, Entry::Info(text) if text.contains("could not stop MCP server `github`"))
            })
        };

        state.apply_event(UiControl::McpActionFailed {
            server: "github".to_owned(),
            generation: 3,
            message: "could not stop MCP server `github`: stale".to_owned(),
        });
        assert!(!warned(&state), "a stale row generation warned as current");

        state.apply_event(UiControl::McpActionFailed {
            server: "github".to_owned(),
            generation: 4,
            message: "could not stop MCP server `github`: refused".to_owned(),
        });
        assert!(warned(&state), "a current generation failure was lost");
    }

    #[test]
    fn a_catalog_warning_survives_history_replacement() {
        let mut state = state();

        state.apply_catalog(crate::bridge::CatalogSnapshot::Failed {
            message: "provider offline".to_owned(),
        });
        state.apply_event(UiControl::HistoryRestored {
            entries: vec![HistoryEntry {
                nested_audit: Vec::new(),
                arguments: None,
                role: HistoryRole::User,
                images: Vec::new(),
                text: "restored prompt".to_owned(),
                tool: None,
                status: None,
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
            }],
        });

        let warnings = state
            .transcript
            .entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Info(text) if text.contains("provider offline")))
            .count();

        assert_eq!(warnings, 1, "{:?}", state.transcript.entries);
        assert!(state.status.contains("fallback"));
    }

    #[test]
    fn a_successful_catalog_load_clears_the_fallback_warning() {
        let mut state = state();

        state.apply_catalog(crate::bridge::CatalogSnapshot::Failed {
            message: "provider offline".to_owned(),
        });
        state.apply_catalog(crate::bridge::CatalogSnapshot::Loaded {
            models: vec![row("vendor/one")],
        });

        assert!(state.catalog.warning.is_none());

        state.apply_event(UiControl::HistoryRestored {
            entries: Vec::new(),
        });

        assert!(
            !state.transcript.entries.iter().any(
                |entry| matches!(entry, Entry::Info(text) if text.contains("provider offline"))
            ),
            "stale catalog warning survived a successful load: {:?}",
            state.transcript.entries
        );
        assert!(!state.status.contains("fallback"));
    }

    #[test]
    fn reconnecting_does_not_leave_the_previous_grants_rows_in_the_picker() {
        use crate::CatalogSnapshot;

        let mut state = state();
        let old = crate::bridge::ModelRow::new("old-account-model", Some("chatgpt".into()));
        for replacement in [
            CatalogSnapshot::Pending,
            CatalogSnapshot::Failed {
                message: "not connected".into(),
            },
        ] {
            state.apply_catalog(CatalogSnapshot::Loaded {
                models: vec![old.clone()],
            });
            assert!(state.catalog.models.contains(&old));
            state.apply_catalog(replacement);
            assert!(state.catalog.models.is_empty());
        }
    }

    #[test]
    fn set_models_deduplicates_catalog_pairs() {
        let mut state = state();

        state.set_models(vec![
            row("vendor/one"),
            row("vendor/one"),
            row("openrouter/test"),
        ]);

        assert_eq!(
            state.catalog.models,
            vec![row("vendor/one"), row("openrouter/test")]
        );
    }

    /// A catalog row with no provider, as a single-provider build produces.
    fn row(id: &str) -> crate::bridge::ModelRow {
        crate::bridge::ModelRow::new(id, None)
    }

    #[test]
    fn the_same_id_from_both_providers_stays_two_rows() {
        let mut state = state();

        state.header.model = "deepseek-v4.1-flash".to_owned();

        state.set_models(vec![
            crate::bridge::ModelRow::new("deepseek-v4.1-flash", Some("openrouter".to_owned())),
            crate::bridge::ModelRow::new("deepseek-v4.1-flash", Some("opencode-go".to_owned())),
        ]);

        assert_eq!(state.catalog.models.len(), 2);
        assert_eq!(
            state.catalog.models[0].label(),
            "deepseek-v4.1-flash [OpenRouter]"
        );
        assert_eq!(
            state.catalog.models[1].label(),
            "deepseek-v4.1-flash [OpenCode Go]"
        );
    }

    #[test]
    fn friendly_names_are_shown_and_searchable_beside_the_slug() {
        let mut state = state();
        state.catalog.model_route = Some("opencode-go");
        state.set_models(vec![
            crate::bridge::ModelRow::new("deepseek-v4.1-flash", Some("opencode-go".into()))
                .with_name(Some("DeepSeek V4.1 Flash 1214".into())),
        ]);

        assert_eq!(
            state.catalog.models[0].label(),
            "DeepSeek V4.1 Flash 1214 (deepseek-v4.1-flash) [OpenCode Go]"
        );
        assert_eq!(
            state.model_display_name("deepseek-v4.1-flash"),
            "DeepSeek V4.1 Flash 1214"
        );
        assert_eq!(state.model_display_name("missing"), "missing");

        state.catalog.picker = Some(0);
        type_filter(&mut state, "DeepSeek");
        assert_eq!(state.picker_rows(), vec![0]);
    }

    #[test]
    fn a_chatgpt_row_is_labelled_as_a_subscription_and_filters_by_its_provider() {
        let mut state = state();

        state.set_models(vec![
            crate::bridge::ModelRow::new("gpt-5", Some("chatgpt".to_owned())),
            crate::bridge::ModelRow::new("kimi-k3", Some("opencode-go".to_owned())),
        ]);

        assert_eq!(
            state.catalog.models[0].label(),
            "gpt-5 [ChatGPT (subscription)]"
        );

        state.catalog.picker = Some(0);
        // The filter names the provider, which is not a substring of either id,
        // so only the provider field can match it.
        type_filter(&mut state, "chatgpt");

        let rows = state.picker_rows();

        assert_eq!(rows.len(), 1);
        assert_eq!(state.catalog.models[rows[0]].id, "gpt-5");
        assert_eq!(
            state.selected_model().map(|model| model.provider),
            Some(Some("chatgpt".to_owned()))
        );

        type_filter(&mut state, "kimi");

        assert!(
            state.picker_rows().is_empty(),
            "the filter is still applied"
        );
    }

    /// A snapshot where one field holds `Stored` and every other field holds
    /// `Environment`, so a lookup that reads the wrong field cannot pass.
    fn only(field: &str) -> crate::bridge::AuthSnapshot {
        use crate::bridge::AuthKind;

        let mut auth = crate::bridge::AuthSnapshot {
            openrouter: AuthKind::Environment,
            opencode_go: AuthKind::Environment,
            chatgpt: AuthKind::Environment,
            litellm: AuthKind::Environment,
            ..Default::default()
        };

        match field {
            "openrouter" => auth.openrouter = AuthKind::Stored,
            "opencode-go" => auth.opencode_go = AuthKind::Stored,
            "chatgpt" => auth.chatgpt = AuthKind::Stored,
            "litellm" => auth.litellm = AuthKind::Stored,
            other => unreachable!("no such field: {other}"),
        }

        auth
    }

    #[test]
    fn a_typed_route_alias_reads_its_own_credential_source() {
        for (field, typed) in [
            ("openrouter", "OpenRouter"),
            ("opencode-go", "opencode-go"),
            ("opencode-go", "opencode"),
            ("opencode-go", "opencode_go"),
            ("opencode-go", " OpenCode_Go "),
            ("chatgpt", "ChatGPT"),
            ("litellm", "LiteLLM"),
        ] {
            assert_eq!(
                only(field).for_provider(typed),
                crate::bridge::AuthKind::Stored,
                "{typed:?}"
            );
        }

        // A name no route answers to keeps showing the default route's row.
        assert_eq!(
            only("openrouter").for_provider("unknown"),
            crate::bridge::AuthKind::Stored
        );
    }

    #[test]
    fn the_picker_filter_matches_the_provider_name_too() {
        let mut state = state();

        state.set_models(vec![
            crate::bridge::ModelRow::new("kimi-k3", Some("opencode-go".to_owned())),
            crate::bridge::ModelRow::new("vendor/sol", Some("openrouter".to_owned())),
        ]);
        state.catalog.picker = Some(0);
        type_filter(&mut state, "opencode");

        let rows = state.picker_rows();

        assert_eq!(rows.len(), 1);
        assert_eq!(state.catalog.models[rows[0]].id, "kimi-k3");
        assert_eq!(
            state.selected_model().map(|model| model.provider),
            Some(Some("opencode-go".to_owned()))
        );
    }

    fn type_filter(state: &mut AppState, text: &str) {
        for character in text.chars() {
            state.picker_push_char(character);
        }
    }

    #[test]
    fn streaming_and_history_revisions_track_content_changes() {
        let mut state = state();
        let before = state.streaming_generation();

        state.apply_event(AgentEvent::TextDelta {
            text: "hi".to_owned(),
        });
        assert!(state.streaming_generation() > before);

        let entries = state.entries_generation();

        state.apply_event(UiControl::HistoryRestored {
            entries: Vec::new(),
        });
        assert!(state.entries_generation() > entries);
    }

    #[test]
    fn background_progress_binds_to_the_bash_card_until_exit() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "make", "background": true }),
        });
        state.apply_event(UiControl::ProcessProgress {
            process_id: "process-1".to_owned(),
            chunk: "early\n".to_owned(),
            truncated: false,
            reset: false,
        });

        // Output can arrive before the tool result links the process id.
        assert!(state.transcript.entries.is_empty());

        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "started process-1 in the background".to_owned(),
            truncated: false,
            process_id: Some("process-1".to_owned()),
            images: Vec::new(),
            facts: None,
        });

        assert!(
            state.transcript.entries.is_empty(),
            "the live card was duplicated"
        );
        assert_eq!(state.tools.runs.len(), 1);
        assert_eq!(state.tools.runs[0].progress, "early\n");

        state.apply_event(UiControl::ProcessProgress {
            process_id: "process-1".to_owned(),
            chunk: "later\n".to_owned(),
            truncated: false,
            reset: false,
        });

        assert_eq!(state.tools.runs[0].progress, "early\nlater\n");
        assert!(state.transcript.entries.is_empty());

        state.apply_event(AgentEvent::ProcessStatus {
            process_id: "process-1".to_owned(),
            state: ProcessState::Exited,
            exit_code: Some(0),
        });

        assert!(state.tools.runs.is_empty());
        assert_eq!(state.transcript.entries.len(), 1);

        let Entry::Tool {
            status, content, ..
        } = &state.transcript.entries[0]
        else {
            panic!("expected a tool entry");
        };

        assert_eq!(status, "ok");
        assert!(content.contains("started process-1"), "{content}");
        assert!(content.contains("early\nlater\n"), "{content}");
    }

    #[test]
    fn a_reset_process_progress_chunk_is_capped_on_a_char_boundary() {
        let mut state = state();
        let chunk = "é".repeat(super::TOOL_PROGRESS_CAP);

        state.apply_event(UiControl::ProcessProgress {
            process_id: "process-1".to_owned(),
            chunk,
            truncated: false,
            reset: true,
        });

        let buffer = state
            .processes
            .buffers
            .get("process-1")
            .expect("the reset output is buffered");

        assert!(
            buffer.text.len() <= super::TOOL_PROGRESS_CAP,
            "{} bytes",
            buffer.text.len()
        );
        assert!(buffer.text.is_char_boundary(buffer.text.len()));
        assert!(buffer.truncated);
    }

    #[test]
    fn appended_process_progress_is_capped_without_rewriting() {
        let mut state = state();
        let chunk = "x".repeat(64 * 1024);

        for _ in 0..8 {
            state.apply_event(UiControl::ProcessProgress {
                process_id: "process-1".to_owned(),
                chunk: chunk.clone(),
                truncated: false,
                reset: false,
            });
        }

        let buffer = state
            .processes
            .buffers
            .get("process-1")
            .expect("the progress is buffered");

        assert_eq!(buffer.text.len(), super::TOOL_PROGRESS_CAP);
        assert!(buffer.truncated);

        let capped = buffer.text.clone();

        state.apply_event(UiControl::ProcessProgress {
            process_id: "process-1".to_owned(),
            chunk: "more".to_owned(),
            truncated: true,
            reset: false,
        });

        let buffer = state
            .processes
            .buffers
            .get("process-1")
            .expect("the progress stays buffered");

        assert_eq!(buffer.text, capped, "a capped append rewrote the buffer");
        assert!(buffer.truncated);
    }

    #[test]
    fn a_fast_background_exit_commits_when_the_result_arrives() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "true", "background": true }),
        });
        state.apply_event(UiControl::ProcessProgress {
            process_id: "process-1".to_owned(),
            chunk: "quick\n".to_owned(),
            truncated: false,
            reset: false,
        });
        state.apply_event(AgentEvent::ProcessStatus {
            process_id: "process-1".to_owned(),
            state: ProcessState::Exited,
            exit_code: Some(0),
        });

        // The exit arrived before the result that links the card.
        assert!(state.tools.runs.len() == 1);
        assert!(state.transcript.entries.is_empty());

        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "started process-1".to_owned(),
            truncated: false,
            process_id: Some("process-1".to_owned()),
            images: Vec::new(),
            facts: None,
        });

        assert!(state.tools.runs.is_empty());
        assert_eq!(state.transcript.entries.len(), 1);

        let Entry::Tool { content, .. } = &state.transcript.entries[0] else {
            panic!("expected a tool entry");
        };

        assert!(content.contains("quick\n"), "{content}");
    }

    #[test]
    fn a_turn_boundary_keeps_a_running_background_card_live() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "make", "background": true }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "started process-1".to_owned(),
            truncated: false,
            process_id: Some("process-1".to_owned()),
            images: Vec::new(),
            facts: None,
        });
        state.apply_event(AgentEvent::TurnFinished {
            turn: 1,
            reason: TurnFinishReason::Stop,
        });

        assert_eq!(state.tools.runs.len(), 1);
        assert_eq!(state.tools.runs[0].process_id.as_deref(), Some("process-1"));
        assert!(state.transcript.entries.is_empty());
    }

    #[test]
    fn process_tool_results_are_ordinary_cards() {
        let mut state = state();

        for (call_id, tool) in [
            ("call-status", "process_status"),
            ("call-output", "process_output"),
            ("call-stop", "process_stop"),
        ] {
            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: tool.to_owned(),
                arguments: serde_json::json!({ "process_id": "process-1" }),
            });
            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: tool.to_owned(),
                status: ToolStatus::Ok,
                content: format!("{tool} result"),
                truncated: false,
                process_id: Some("process-1".to_owned()),
                images: Vec::new(),
                facts: None,
            });
        }

        assert!(
            state.tools.runs.is_empty(),
            "a process query is not a background Bash card"
        );
        assert_eq!(state.transcript.entries.len(), 3);
        assert!(
            state
                .transcript
                .entries
                .iter()
                .all(|entry| matches!(entry, Entry::Tool { .. })),
            "{:?}",
            state.transcript.entries
        );
    }

    #[test]
    fn a_card_records_the_position_where_its_call_started() {
        let mut state = state();

        state.apply_event(AgentEvent::UserMessage {
            text: "first".to_owned(),
            source: dx_core::event::UserMessageSource::Submitted,
            images: Vec::new(),
            delivery_id: None,
            skill: None,
            skill_truncated: false,
        });
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "read_file".to_owned(),
            arguments: serde_json::json!({ "path": "src/lib.rs" }),
        });
        // An unrelated entry arrives while the call is still running.
        state.apply_event(AgentEvent::Warning {
            message: "slow provider".to_owned(),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "read_file".to_owned(),
            status: ToolStatus::Ok,
            content: "contents".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        assert_eq!(
            state.transcript.entries.len(),
            3,
            "{:?}",
            state.transcript.entries
        );

        let Entry::Tool { placement, .. } = &state.transcript.entries[2] else {
            panic!(
                "expected the card to commit last: {:?}",
                state.transcript.entries
            );
        };

        assert_eq!(placement.anchor, 1, "the card belongs before the warning");
        assert_eq!(placement.seq, 0);
    }

    #[test]
    fn a_background_card_keeps_the_position_it_was_dispatched_at() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "make", "background": true }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "started process-1".to_owned(),
            truncated: false,
            process_id: Some("process-1".to_owned()),
            images: Vec::new(),
            facts: None,
        });
        state.apply_event(AgentEvent::TextCompleted {
            text: "while it runs".to_owned(),
        });
        state.apply_event(AgentEvent::ProcessStatus {
            process_id: "process-1".to_owned(),
            state: ProcessState::Exited,
            exit_code: Some(0),
        });

        assert!(state.tools.runs.is_empty());
        assert_eq!(
            state.transcript.entries.len(),
            2,
            "{:?}",
            state.transcript.entries
        );

        let Entry::Tool { placement, .. } = &state.transcript.entries[1] else {
            panic!(
                "expected the card to commit last: {:?}",
                state.transcript.entries
            );
        };

        assert_eq!(placement.anchor, 0, "the card stays before the text");
    }

    #[test]
    fn parallel_cards_keep_their_dispatch_order_when_they_finish_out_of_order() {
        let mut state = state();

        for call_id in ["call-1", "call-2"] {
            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: "read_file".to_owned(),
                arguments: serde_json::json!({ "path": "src/lib.rs" }),
            });
        }

        for call_id in ["call-2", "call-1"] {
            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: "read_file".to_owned(),
                status: ToolStatus::Ok,
                content: format!("{call_id} contents"),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            });
        }

        let placements = state
            .transcript
            .entries
            .iter()
            .map(|entry| entry.placement().expect("a card"))
            .collect::<Vec<_>>();

        assert_eq!(placements[0].anchor, placements[1].anchor);
        assert_eq!(
            placements[0].seq, 1,
            "the card that finished first still has the later dispatch"
        );
        assert_eq!(placements[1].seq, 0);
    }

    #[test]
    fn a_session_change_drops_unbound_process_output() {
        let mut state = state();

        state.apply_event(UiControl::ProcessProgress {
            process_id: "process-1".to_owned(),
            chunk: "stale\n".to_owned(),
            truncated: false,
            reset: false,
        });
        state.apply_event(UiControl::SessionChanged {
            session_id: "another-session".to_owned(),
        });
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "make", "background": true }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "started process-1".to_owned(),
            truncated: false,
            process_id: Some("process-1".to_owned()),
            images: Vec::new(),
            facts: None,
        });

        assert_eq!(state.tools.runs[0].progress, "");
    }

    fn image_input(media_type: &str, path: &str) -> dx_core::content::ImageInput {
        dx_core::content::ImageInput::new(
            media_type,
            std::path::PathBuf::from(path),
            640,
            480,
            1536,
        )
    }

    #[test]
    fn an_attachment_is_inline_until_the_journaled_submission_confirms_it() {
        let mut state = state();
        let image = image_input("image/png", "/state/images/one.png");

        state.set_input("look at this".to_owned());
        state.input.set_cursor(7);
        state.apply_event(UiControl::AttachmentAdded {
            path: image.path.display().to_string(),
            media_type: image.media_type.clone(),
            width: image.width,
            height: image.height,
            bytes: image.bytes,
        });

        assert_eq!(state.input_editor().attachments().len(), 1);
        assert_eq!(
            state.input_editor().attachments()[0].id,
            image.path.display().to_string()
        );
        assert!(state.transcript.entries.is_empty());
        assert_eq!(state.input(), "look at this");

        let (commands, mut received) = crate::bridge::command_channel();
        state.send_prompt(&commands, state.input());
        assert!(
            matches!(received.try_recv(), Ok(crate::bridge::TuiCommand::Submit {prompt,attachments,..}) if prompt == "look at this" && attachments == [image.path.display().to_string()])
        );
        assert!(state.input_editor().attachments().is_empty());

        state.apply_event(AgentEvent::UserMessage {
            text: "look at this".to_owned(),
            source: dx_core::event::UserMessageSource::Submitted,
            images: vec![image],
            delivery_id: None,
            skill: None,
            skill_truncated: false,
        });

        assert_eq!(
            state.transcript.entries,
            vec![
                Entry::User("look at this".to_owned(), dx_core::policy::Mode::Coding),
                Entry::Images(vec![image_input("image/png", "/state/images/one.png")]),
            ]
        );
    }

    #[test]
    fn an_image_only_restored_message_keeps_its_position_and_is_not_requeued() {
        let mut state = state();
        let image = image_input("image/webp", "/state/images/restored.webp");

        state.apply_event(UiControl::HistoryRestored {
            entries: vec![
                HistoryEntry {
                    nested_audit: Vec::new(),
                    role: dx_core::event::HistoryRole::User,
                    text: String::new(),
                    images: vec![image.clone()],
                    tool: None,
                    arguments: None,
                    status: None,
                    truncated: false,
                    call_id: None,
                    running: false,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                },
                HistoryEntry {
                    nested_audit: Vec::new(),
                    role: dx_core::event::HistoryRole::Assistant,
                    text: "described".to_owned(),
                    images: Vec::new(),
                    tool: None,
                    arguments: None,
                    status: None,
                    truncated: false,
                    call_id: None,
                    running: false,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                },
            ],
        });

        assert_eq!(
            state.transcript.entries,
            vec![
                Entry::Images(vec![image]),
                Entry::Assistant("described".to_owned()),
            ]
        );
        assert!(state.input_editor().attachments().is_empty());
    }

    #[test]
    fn tool_results_become_transcript_entries() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Denied,
            content: "denied by the user".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        assert_eq!(
            state.transcript.entries,
            vec![Entry::Tool {
                call_id: "call-1".to_owned(),
                name: "bash".to_owned(),
                status: "denied".to_owned(),
                content: "denied by the user".to_owned(),
                truncated: false,
                title: String::new(),
                preview: ToolPreview::default(),
                duration: None,
                placement: CardPlacement { anchor: 0, seq: 0 },
                images: Vec::new(),
                facts: None,
            }]
        );
    }

    #[test]
    fn a_late_file_index_refreshes_an_open_mention_popup() {
        let mut state = state();

        state.set_input("look at @src/ma".to_owned());
        state.refresh_completions();
        assert!(state.completions.items.is_empty());

        state.apply_files(crate::bridge::ProjectFilesSnapshot {
            loaded: true,
            files: vec!["src/main.rs".to_owned()],
        });

        assert!(state.files_loaded());
        assert!(state.completion_is_mention());
        assert_eq!(state.completions.items.len(), 1);
        assert_eq!(
            state.completions.items[0].completed_input(),
            "look at @src/main.rs"
        );

        // Cursor motion re-renders the popup without rescanning project files.
        let scans = state.completion_scans();

        state.edit_input(crate::edit::Edit::LineStart);
        state.edit_input(crate::edit::Edit::WordLeft);
        state.edit_input(crate::edit::Edit::Left);

        assert_eq!(state.completion_scans(), scans);

        state.edit_input(crate::edit::Edit::Insert('x'));

        assert_eq!(state.completion_scans(), scans + 1);
    }

    #[test]
    fn a_large_paste_inserts_in_one_edit() {
        let text = "first line\r\nsecond line\nthird line with héllo\n".repeat(20);

        let mut pasted = state();
        let mut typed = state();

        let scans = pasted.completion_scans();
        pasted.paste_input(&text);

        for character in text.chars() {
            typed.edit_input(crate::edit::Edit::Insert(character));
        }

        assert_eq!(pasted.input(), typed.input());

        let cursor = typed.input_editor().cursor();

        assert_eq!(pasted.input_editor().cursor(), cursor);
        assert_eq!(
            pasted.completion_scans(),
            scans + 1,
            "a paste refreshes completions once"
        );
    }

    #[test]
    fn a_skill_loaded_event_becomes_a_user_invocation() {
        let mut state = state();
        let occurrence =
            dx_core::event::OccurrenceId::new(0, dx_core::event::HistoryRole::Skill, 1);
        let invocation = dx_core::event::SkillInvocation::new("review", Some("src/ui.rs".into()));

        state.apply_event(UiControl::SkillLoaded {
            invocation: invocation.clone(),
            occurrence,
            content: "SKILL-BODY".to_owned(),
            truncated: true,
        });

        assert_eq!(
            state.transcript.entries,
            vec![Entry::Skill {
                invocation,
                content: "SKILL-BODY".to_owned(),
                truncated: true,
            }]
        );
        assert_eq!(
            state.transcript.row_keys,
            vec![crate::state::RowKey::Skill(occurrence)]
        );
        assert_eq!(state.status, "skill review loaded");
    }

    #[test]
    fn a_restored_skill_invocation_keeps_its_occurrence_and_instructions() {
        let mut state = state();
        let occurrence =
            dx_core::event::OccurrenceId::new(0, dx_core::event::HistoryRole::Skill, 1);
        let invocation = dx_core::event::SkillInvocation::new("review", None);

        state.apply_event(UiControl::HistoryRestored {
            entries: vec![HistoryEntry {
                nested_audit: Vec::new(),
                role: HistoryRole::Skill,
                images: Vec::new(),
                text: "SKILL-BODY".to_owned(),
                tool: None,
                arguments: None,
                status: None,
                truncated: true,
                call_id: None,
                running: false,
                delivery_id: None,
                identity: dx_core::event::HistoryIdentity {
                    occurrence,
                    call: None,
                },
                facts: None,
                skill: Some(invocation.clone()),
            }],
        });

        assert_eq!(
            state.transcript.entries,
            vec![Entry::Skill {
                invocation,
                content: "SKILL-BODY".to_owned(),
                truncated: true,
            }]
        );
        assert_eq!(
            state.transcript.row_keys,
            vec![crate::state::RowKey::Skill(occurrence)]
        );
    }

    #[test]
    fn a_tool_run_appears_at_dispatch_and_grows_with_progress() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "cargo test" }),
        });

        assert_eq!(state.tools.runs.len(), 1);
        assert!(
            state.transcript.entries.is_empty(),
            "the card is live, not committed"
        );
        assert_eq!(state.tools.runs[0].title, "cargo test");

        let generation = state.tools.runs[0].generation;

        state.apply_event(AgentEvent::ToolProgress {
            call_id: "call-1".to_owned(),
            chunk: "compile".to_owned(),
            truncated: false,
        });

        assert_eq!(state.tools.runs[0].progress, "compile");
        assert!(state.tools.runs[0].generation > generation);
        assert!(state.transcript.entries.is_empty());

        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "[exit code 0, 1.0s]\ncompile done".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        assert!(state.tools.runs.is_empty(), "the result replaces the card");
        assert_eq!(state.transcript.entries.len(), 1);
        assert!(matches!(
            &state.transcript.entries[0],
            Entry::Tool { title, .. } if title == "cargo test"
        ));
    }

    #[test]
    fn a_nested_call_streams_into_its_row_under_the_parent() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "script".to_owned(),
            tool: "codemode".to_owned(),
            arguments: serde_json::json!({ "code": "return 1" }),
        });
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: Some("script".to_owned()),
            call_id: "nested".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "cargo test" }),
        });

        let generation = state.tools.runs[0].generation;

        state.apply_event(AgentEvent::ToolProgress {
            call_id: "nested".to_owned(),
            chunk: "running 42 tests".to_owned(),
            truncated: false,
        });

        let preview = &state.tools.runs[0].preview.text;
        assert!(
            preview.contains("running 42 tests"),
            "the nested row shows live output: {preview}"
        );
        assert!(
            preview.contains("bash") && preview.contains("pending"),
            "the row is still the nested audit's pending form: {preview}"
        );
        assert!(state.tools.runs[0].generation > generation);

        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: Some(serde_json::json!({ "command": "cargo test" })),
            parent_call_id: Some("script".to_owned()),
            call_id: "nested".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "all 42 passed".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        let preview = &state.tools.runs[0].preview.text;
        assert!(
            preview.contains("all 42 passed") && !preview.contains("running 42 tests"),
            "the result replaces the streamed bytes: {preview}"
        );
    }

    #[test]
    fn streamed_progress_is_capped() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "yes" }),
        });

        let chunk = "x".repeat(64 * 1024);

        for _ in 0..8 {
            state.apply_event(AgentEvent::ToolProgress {
                call_id: "call-1".to_owned(),
                chunk: chunk.clone(),
                truncated: false,
            });
        }

        assert_eq!(state.tools.runs[0].progress.len(), super::TOOL_PROGRESS_CAP);
        assert!(!state.tools.runs[0].truncated);

        state.apply_event(AgentEvent::ToolProgress {
            call_id: "call-1".to_owned(),
            chunk: "more".to_owned(),
            truncated: true,
        });

        assert_eq!(state.tools.runs[0].progress.len(), super::TOOL_PROGRESS_CAP);
        assert!(state.tools.runs[0].truncated);
    }

    #[test]
    fn a_steered_message_replaces_its_pending_line_exactly_once() {
        let mut state = state();

        state.remember_steering("look at the tests".to_owned());
        state.apply_event(AgentEvent::UserMessage {
            text: "look at the tests".to_owned(),
            source: dx_core::event::UserMessageSource::Steered,
            images: Vec::new(),
            delivery_id: None,
            skill: None,
            skill_truncated: false,
        });

        assert!(state.pending_steering().is_empty());
        assert_eq!(
            state.transcript.entries,
            vec![Entry::User(
                "look at the tests".to_owned(),
                dx_core::policy::Mode::Coding
            )]
        );

        state.apply_event(AgentEvent::TurnFinished {
            turn: 1,
            reason: TurnFinishReason::Stop,
        });

        assert_eq!(
            state.transcript.entries,
            vec![Entry::User(
                "look at the tests".to_owned(),
                dx_core::policy::Mode::Coding
            )],
            "the delivered message is not duplicated"
        );
    }

    #[test]
    fn a_finished_turn_drops_undelivered_steering() {
        let mut state = state();

        state.remember_steering("too late".to_owned());
        state.apply_event(AgentEvent::TurnFinished {
            turn: 1,
            reason: TurnFinishReason::Stop,
        });

        assert!(state.pending_steering().is_empty());
    }

    #[test]
    fn retraction_acknowledges_only_exact_occurrences_and_preserves_the_latest_draft() {
        let mut state = state();
        state.remember_steering("same".to_owned());
        state.remember_steering("same".to_owned());
        state.remember_steering("already taken".to_owned());
        state.queue.items = vec!["seen".to_owned()];
        state.queue.paused = true;
        state.set_input("new draft".to_owned());
        state.apply_event(UiControl::QueueUpdated {
            items: vec![],
            paused: false,
        });
        state.apply_event(UiControl::PendingInputRetracted {
            steering: vec!["same".to_owned()],
            follow_ups: vec!["seen".to_owned(), "not yet visible".to_owned()],
        });

        assert_eq!(
            state.input(),
            "same\n\nseen\n\nnot yet visible\n\nnew draft"
        );
        assert_eq!(state.pending_steering(), ["same", "already taken"]);
        assert!(state.queue.items.is_empty());
        assert!(!state.queue.paused);

        state.apply_event(UiControl::PendingInputRetracted {
            steering: vec![],
            follow_ups: vec![],
        });
        assert_eq!(
            state.input(),
            "same\n\nseen\n\nnot yet visible\n\nnew draft"
        );
    }

    #[test]
    fn tool_results_pair_with_their_start_event_for_a_title_and_duration() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "read_file".to_owned(),
            arguments: serde_json::json!({ "path": "src/lib.rs" }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "read_file".to_owned(),
            status: ToolStatus::Ok,
            content: "contents".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        let Entry::Tool {
            title,
            duration,
            call_id,
            ..
        } = &state.transcript.entries[0]
        else {
            panic!("expected a tool entry");
        };

        assert_eq!(call_id, "call-1");
        assert_eq!(title, "src/lib.rs");
        assert!(duration.is_some());
        assert!(state.tools.runs.is_empty());
    }

    #[test]
    fn submit_trims_and_ignores_blank_input() {
        let mut state = state();

        state.set_input("   ".to_owned());

        let (commands, mut received) = crate::bridge::command_channel();
        state.send_prompt(&commands, state.input());
        assert!(received.try_recv().is_err());
        assert!(!state.busy);

        state.set_input("  explain this  ".to_owned());

        state.send_prompt(&commands, state.input());
        assert!(
            matches!(received.try_recv(), Ok(crate::bridge::TuiCommand::Submit {prompt,..}) if prompt == "explain this")
        );
        assert!(state.busy);
        assert!(state.input().is_empty());
        assert!(
            state.transcript.entries.is_empty(),
            "the driver echoes the journaled prompt"
        );
    }

    #[test]
    fn usage_totals_keep_unknown_values_unknown() {
        let mut totals = UsageTotals::default();

        totals.record(Some(10), None, None, None, Some("0.0005"));
        totals.record(Some(5), Some(2), Some(3), None, None);

        assert_eq!(totals.input_tokens.value(), Some(15));
        assert!(!totals.input_tokens.is_partial());
        // The second request reported no output count, so the output total is
        // partial rather than silently counting the unknown step as zero.
        assert_eq!(totals.output_tokens.value(), Some(2));
        assert!(totals.output_tokens.is_partial());
        assert_eq!(totals.cache_read_tokens.value(), Some(3));
        assert_eq!(
            totals.cost_usd.value().map(Decimal::render),
            Some("0.0005".to_owned())
        );
        assert!(totals.cost_usd.is_partial());
        // The hit rate and context come from the latest request only. The cached
        // tokens are part of the input, so they are not counted twice: the
        // context is that prompt plus its output, exactly as
        // `Usage::context_tokens` counts it for compaction.
        assert_eq!(totals.cache_hit_rate, Some(3.0 / 5.0));
        assert_eq!(totals.context_used, Some(7));

        totals.reset_context();
        assert!(totals.context_used.is_none());
    }

    fn usage_record(
        input: Option<u64>,
        output: Option<u64>,
        cost: Option<&str>,
    ) -> dx_core::journal::UsageRecord {
        dx_core::journal::UsageRecord {
            request_id: "request-1".to_owned(),
            model: "vendor/model".to_owned(),
            agent: "root".to_owned(),
            kind: "turn".to_owned(),
            usage: dx_core::usage::Usage {
                input_tokens: input,
                output_tokens: output,
                cache_read_tokens: input.map(|input| input / 2),
                cost_usd: cost.map(str::to_owned),
                ..dx_core::usage::Usage::default()
            },
        }
    }

    #[test]
    fn journaled_usage_replays_into_resumed_totals() {
        let records = vec![
            usage_record(Some(100), Some(10), Some("0.25")),
            usage_record(Some(40), Some(5), Some("0.5")),
        ];
        let totals = UsageTotals::from_records(&records);

        assert_eq!(totals.input_tokens.value(), Some(140));
        assert_eq!(totals.output_tokens.value(), Some(15));
        assert_eq!(totals.cache_read_tokens.value(), Some(70));
        assert_eq!(
            totals.cost_usd.value().map(Decimal::render),
            Some("0.75".to_owned())
        );
        assert!(!totals.cost_usd.is_partial());
        // The latest request decides the rate and the context size.
        assert_eq!(totals.cache_hit_rate, Some(0.5));
        assert_eq!(totals.context_used, Some(45));

        // A record with no provider counts keeps the totals unknown instead of
        // inventing a zero.
        let unknown = UsageTotals::from_records(&[usage_record(None, None, None)]);

        assert_eq!(unknown.input_tokens.value(), None);
        assert_eq!(unknown.output_tokens.value(), None);
        assert_eq!(unknown.cost_usd.value(), None);
        assert!(unknown.input_tokens.is_partial());
        assert!(unknown.cost_usd.is_partial());

        // A cost that is not a decimal is unknown too: it must not sum as zero.
        let unreadable = UsageTotals::from_records(&[usage_record(Some(1), Some(1), Some("n/a"))]);

        assert_eq!(unreadable.cost_usd.value(), None);
        assert!(unreadable.cost_usd.is_partial());
    }

    #[test]
    fn a_session_change_clears_the_previous_usage_totals() {
        let mut state = state();

        state.apply_event(AgentEvent::UsageRecorded {
            request_id: "request-1".to_owned(),
            model: "vendor/model".to_owned(),
            agent: "root".to_owned(),
            kind: dx_core::event::UsageKind::Turn,
            input_tokens: Some(100),
            output_tokens: Some(10),
            cost_usd: Some("0.25".to_owned()),
            generation_id: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
        });

        assert_eq!(state.usage.input_tokens.value(), Some(100));

        state.apply_event(UiControl::SessionChanged {
            session_id: "another-session".to_owned(),
        });

        assert_eq!(state.usage, UsageTotals::default());
    }

    #[test]
    fn a_same_id_resume_counts_replayed_usage_records_once() {
        let mut state = state();
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });
        let usage =
            |request_id: &str, input: u64, output: u64, read: u64, write: u64, cost: &str| {
                AgentEvent::UsageRecorded {
                    request_id: request_id.to_owned(),
                    model: "vendor/model".to_owned(),
                    agent: "root".to_owned(),
                    kind: dx_core::event::UsageKind::Turn,
                    input_tokens: Some(input),
                    output_tokens: Some(output),
                    cost_usd: Some(cost.to_owned()),
                    generation_id: None,
                    cache_read_tokens: Some(read),
                    cache_write_tokens: Some(write),
                    reasoning_tokens: None,
                }
            };
        let records = [
            ("request-1", 100, 10, 40, 20, "0.25"),
            ("request-2", 40, 5, 60, 10, "0.50"),
        ];

        for (request_id, input, output, read, write, cost) in records {
            state.apply_event(usage(request_id, input, output, read, write, cost));
        }
        assert_eq!(state.usage.input_tokens.value(), Some(140));

        // A same-id resume republishes the journal's usage records after
        // SessionChanged; totals start from zero again and count each one once.
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });
        assert_eq!(state.usage, UsageTotals::default());

        for (request_id, input, output, read, write, cost) in records {
            state.apply_event(usage(request_id, input, output, read, write, cost));
        }

        assert_eq!(state.usage.input_tokens.value(), Some(140));
        assert_eq!(state.usage.output_tokens.value(), Some(15));
        assert_eq!(state.usage.cache_read_tokens.value(), Some(100));
        assert_eq!(state.usage.cache_write_tokens.value(), Some(30));
        assert_eq!(
            state.usage.cost_usd.value().map(Decimal::render),
            Some("0.75".to_owned())
        );
    }

    #[test]
    fn a_same_id_resume_clears_the_login_modal_picker_and_secrets() {
        let mut state = state();
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });

        // A picker left open is dropped by the same-id resume.
        state.open_login_picker();
        assert!(state.login.picker.is_some());
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });
        assert!(
            state.login.picker.is_none(),
            "stale login picker survived same-id resume"
        );

        // A picker-origin form holds a modal, authorization URL and callback
        // buffer and saved picker; the resume drops all of it.
        state.open_login_picker();
        state.begin_login(dx_core::route::CHATGPT, crate::state::LoginOrigin::Picker);
        let modal = state.login.modal.as_mut().expect("login modal");
        modal.buffer = dx_core::Secret::new("private-callback");
        modal.authorization_url = Some(dx_core::Secret::new("https://auth.example/private"));

        state.apply_event(UiControl::SessionChanged {
            session_id: "session-1".to_owned(),
        });

        assert!(
            state.login.modal.is_none(),
            "stale login modal survived same-id resume"
        );
        assert!(
            state.login.picker.is_none(),
            "stale login picker survived same-id resume"
        );
        assert!(state.take_chatgpt_paste().is_none());
        assert!(state.take_login_browser_request().is_none());
    }

    #[test]
    fn input_editing_supports_multiline_and_backspace() {
        let mut state = state();

        state.push_char('a');
        state.newline();
        state.push_char('b');

        assert_eq!(state.input(), "a\nb");

        state.backspace();

        assert_eq!(state.input(), "a\n");
    }

    #[test]
    fn a_presented_plan_becomes_exactly_one_plan_entry() {
        let mut state = state();
        let plan = "# Ship it";

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "present_plan".to_owned(),
            arguments: serde_json::json!({ "plan": plan }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "present_plan".to_owned(),
            status: ToolStatus::Ok,
            content: "the plan was stored for review".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        state.apply_event(AgentEvent::PlanPresented {
            plan: plan.to_owned(),
        });

        assert_eq!(
            state.transcript.entries,
            vec![Entry::Plan {
                body: plan.to_owned(),
                mode: dx_core::policy::Mode::Coding,
                placement: CardPlacement { anchor: 0, seq: 0 },
            }]
        );
        assert!(
            !state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Tool { .. } | Entry::Info(_)))
        );
    }

    #[test]
    fn a_live_plan_only_offers_the_hand_off_after_a_successful_turn_boundary() {
        for reason in [TurnFinishReason::PlanPresented, TurnFinishReason::Error] {
            let mut state = state();
            let plan = "# Ship it";

            state.header.mode = dx_core::policy::Mode::Plan;
            state.apply_event(AgentEvent::TurnStarted { turn: 1 });
            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: "present_plan".to_owned(),
                arguments: serde_json::json!({ "plan": plan }),
            });
            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: "present_plan".to_owned(),
                status: ToolStatus::Ok,
                content: "the plan was stored for review".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            });
            state.apply_event(AgentEvent::PlanPresented {
                plan: plan.to_owned(),
            });

            assert!(
                state.overlays.plan_choice.is_none(),
                "the turn is still running"
            );
            assert!(
                state
                    .transcript
                    .entries
                    .iter()
                    .any(|entry| { matches!(entry, Entry::Plan { body, .. } if body == plan) })
            );

            state.apply_event(AgentEvent::TurnFinished { turn: 1, reason });

            if reason == TurnFinishReason::PlanPresented {
                assert_eq!(
                    state.overlays.plan_choice,
                    Some(super::PlanChoice {
                        plan: plan.to_owned(),
                        highlight: 0,
                    })
                );

                state.set_input("reply with changes");
            }

            assert!(state.overlays.plan_choice.is_none(), "{reason:?}");
        }
    }

    #[test]
    fn a_plan_offers_no_hand_off_in_coding_mode_or_on_resume() {
        let mut coding = state();

        coding.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "present_plan".to_owned(),
            arguments: serde_json::json!({ "plan": "# Ship it" }),
        });
        coding.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "present_plan".to_owned(),
            status: ToolStatus::Ok,
            content: String::new(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        coding.apply_event(AgentEvent::TurnFinished {
            turn: 1,
            reason: TurnFinishReason::PlanPresented,
        });
        assert!(coding.overlays.plan_choice.is_none());

        let mut restored = state();

        restored.header.mode = dx_core::policy::Mode::Plan;
        restored.apply_event(UiControl::HistoryRestored {
            entries: vec![HistoryEntry {
                nested_audit: Vec::new(),
                role: HistoryRole::Tool,
                images: Vec::new(),
                text: "the plan was stored for review".to_owned(),
                tool: Some("present_plan".to_owned()),
                arguments: Some(serde_json::json!({ "plan": "# Restored" })),
                status: Some(ToolStatus::Ok),
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
            }],
        });

        assert!(restored.overlays.plan_choice.is_none());
    }

    #[test]
    fn a_failed_present_plan_keeps_the_ordinary_tool_card() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "present_plan".to_owned(),
            arguments: serde_json::json!({ "plan": "not reached" }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "present_plan".to_owned(),
            status: ToolStatus::Error,
            content: "the plan must not be empty".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        assert_eq!(state.transcript.entries.len(), 1);
        assert!(matches!(
            &state.transcript.entries[0],
            Entry::Tool { name, status, .. } if name == "present_plan" && status == "error"
        ));
    }

    #[test]
    fn only_a_user_switch_draws_a_mode_divider() {
        let mut state = state();

        state.apply_event(UiControl::ModeChanged {
            mode: dx_core::policy::Mode::Plan,
            previous: None,
        });

        assert!(state.transcript.entries.is_empty());
        assert_eq!(state.header.mode, dx_core::policy::Mode::Plan);

        state.apply_event(UiControl::ModeChanged {
            mode: dx_core::policy::Mode::Coding,
            previous: Some(dx_core::policy::Mode::Plan),
        });

        assert_eq!(
            state.transcript.entries,
            vec![Entry::ModeChange {
                from: dx_core::policy::Mode::Plan,
                to: dx_core::policy::Mode::Coding,
            }]
        );
    }

    #[test]
    fn a_restored_present_plan_entry_becomes_a_plan_block() {
        let mut state = state();

        state.apply_event(UiControl::HistoryRestored {
            entries: vec![HistoryEntry {
                nested_audit: Vec::new(),
                role: HistoryRole::Tool,
                images: Vec::new(),
                text: "the plan was stored for review".to_owned(),
                tool: Some("present_plan".to_owned()),
                arguments: Some(serde_json::json!({ "plan": "# Restored\n\nBody." })),
                status: Some(ToolStatus::Ok),
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
            }],
        });

        assert_eq!(
            state.transcript.entries,
            vec![Entry::Plan {
                body: "# Restored\n\nBody.".to_owned(),
                mode: dx_core::policy::Mode::Coding,
                placement: CardPlacement::default(),
            }]
        );
    }

    #[test]
    fn patch_calls_carry_their_unified_diff_as_a_preview() {
        let mut state = state();
        let patch = "@@ -1 +1 @@\n-old\n+new";

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "apply_patch".to_owned(),
            arguments: serde_json::json!({ "patch": patch }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "apply_patch".to_owned(),
            status: ToolStatus::Ok,
            content: "applied patch to 1 file(s): src/lib.rs (7 bytes)".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        let Entry::Tool { preview, .. } = &state.transcript.entries[0] else {
            panic!("expected a tool entry");
        };

        assert_eq!(preview.kind, super::PreviewKind::Diff);
        assert_eq!(preview.text, patch);
    }

    #[test]
    fn a_recall_card_shows_the_query_and_hides_the_model_wrapper() {
        let mut state = state();
        let content = "<recall scope=\"all\">\n1 matching message from 22 sessions. Only \
                      prompts and assistant replies are searched.\n\n- abc · user · 2h ago · \
                      coding · /work\n  title: Steering\n  «steering» «recall»\n\nResume one \
                      with `dx --resume <id>`.\n</recall>";

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "recall".to_owned(),
            arguments: serde_json::json!({ "query": "steering recall", "scope": "all" }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "recall".to_owned(),
            status: ToolStatus::Ok,
            content: content.to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        let Entry::Tool { title, preview, .. } = &state.transcript.entries[0] else {
            panic!("expected a tool entry");
        };

        assert_eq!(title, "\"steering recall\"");
        assert_eq!(preview.kind, super::PreviewKind::Code);
        assert!(preview.text.starts_with("scope: all\n"), "{}", preview.text);
        assert!(!preview.text.contains("<recall"), "{}", preview.text);
        assert!(!preview.text.contains("</recall>"), "{}", preview.text);
        assert!(
            preview.text.contains("«steering» «recall»"),
            "{}",
            preview.text
        );
    }

    #[test]
    fn read_results_use_the_path_extension_for_highlighting() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "read_file".to_owned(),
            arguments: serde_json::json!({ "path": "src/lib.rs" }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "read_file".to_owned(),
            status: ToolStatus::Ok,
            content: "fn main() {}".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        let Entry::Tool { preview, .. } = &state.transcript.entries[0] else {
            panic!("expected a tool entry");
        };

        assert_eq!(preview.kind, super::PreviewKind::Code);
        assert_eq!(preview.language.as_deref(), Some("rs"));
        assert_eq!(preview.text, "fn main() {}");
    }

    #[test]
    fn diff_like_bash_output_becomes_a_diff_preview() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "git diff" }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "diff --git a/a b/a\n@@ -1 +1 @@\n-old\n+new".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        let Entry::Tool { preview, .. } = &state.transcript.entries[0] else {
            panic!("expected a tool entry");
        };

        assert_eq!(preview.kind, super::PreviewKind::Diff);
        assert!(preview.text.contains("@@ -1 +1 @@"));
    }

    #[test]
    fn denied_calls_do_not_show_an_argument_preview() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "edit_file".to_owned(),
            arguments: serde_json::json!({
                "path": "src/lib.rs",
                "edits": [{ "old_text": "old", "new_text": "new" }]
            }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "edit_file".to_owned(),
            status: ToolStatus::Denied,
            content: "denied by the user".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        let Entry::Tool { preview, .. } = &state.transcript.entries[0] else {
            panic!("expected a tool entry");
        };

        assert!(preview.is_empty());
    }

    #[test]
    fn edit_calls_become_a_small_old_new_diff() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "edit_file".to_owned(),
            arguments: serde_json::json!({
                "path": "src/lib.rs",
                "edits": [{ "old_text": "let a = 1;", "new_text": "let a = 2;" }]
            }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "edit_file".to_owned(),
            status: ToolStatus::Ok,
            content: "replaced 1 occurrence in src/lib.rs".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        let Entry::Tool { preview, .. } = &state.transcript.entries[0] else {
            panic!("expected a tool entry");
        };

        assert_eq!(preview.kind, super::PreviewKind::Diff);
        assert!(preview.text.contains("@@ edit 1 @@"));
        assert!(preview.text.contains("-let a = 1;"));
        assert!(preview.text.contains("+let a = 2;"));
    }

    #[test]
    fn multiple_edits_render_as_separate_hunks() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "edit_file".to_owned(),
            arguments: serde_json::json!({
                "path": "src/lib.rs",
                "edits": [
                    { "old_text": "one", "new_text": "two" },
                    { "old_text": "three", "new_text": "four" }
                ]
            }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "edit_file".to_owned(),
            status: ToolStatus::Ok,
            content: "applied 2 edits (2 replacements)".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        let Entry::Tool { preview, .. } = &state.transcript.entries[0] else {
            panic!("expected a tool entry");
        };

        assert!(preview.text.contains("@@ edit 1 @@\n-one\n+two"));
        assert!(preview.text.contains("@@ edit 2 @@\n-three\n+four"));
    }

    #[test]
    fn a_restored_legacy_edit_still_renders_a_preview() {
        let mut state = state();

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "edit_file".to_owned(),
            arguments: serde_json::json!({
                "path": "src/lib.rs",
                "old_text": "old",
                "new_text": "new"
            }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "edit_file".to_owned(),
            status: ToolStatus::Ok,
            content: "applied 1 edit (1 replacement)".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        let Entry::Tool { preview, .. } = &state.transcript.entries[0] else {
            panic!("expected a tool entry");
        };

        assert!(preview.text.contains("@@ edit 1 @@\n-old\n+new"));
    }

    #[test]
    fn compaction_status_uses_real_token_counts() {
        let mut state = state();

        state.apply_event(AgentEvent::CompactionStarted {
            estimated_tokens: 412_000,
            context_limit: 1_048_576,
        });

        assert_eq!(state.status, "compacting context (412k/1.0M tokens)");
    }

    #[test]
    fn compaction_finished_reports_the_summary_and_resets_context_usage() {
        let mut state = state();

        state.usage.context_used = Some(123);
        state.apply_event(AgentEvent::CompactionFinished {
            covered_messages: 4,
            summary_chars: 120,
        });

        assert!(state.transcript.entries.iter().any(|entry| matches!(
            entry,
            Entry::Info(text)
                if text == "compacted 4 messages into a 120-character summary"
        )));
        assert_eq!(state.usage.context_used, None);
        assert_eq!(state.status, "context compacted");
    }

    #[test]
    fn manual_and_automatic_compaction_show_the_compacting_busy_line() {
        let mut state = state();

        state.apply_event(AgentEvent::CompactionStarted {
            estimated_tokens: 50_000,
            context_limit: 128_000,
        });
        let manual = state.view().busy.expect("manual compaction busy line");
        assert!(manual.compacting);
        assert!(manual.started.is_some());
        assert!(state.compacting() && state.busy_indicator() && !state.busy);
        assert!(state.spinner_anchor().is_some());

        state.apply_event(AgentEvent::CompactionFinished {
            covered_messages: 4,
            summary_chars: 120,
        });
        assert!(state.view().busy.is_none());
        assert!(!state.busy_indicator());

        // Automatic compaction replaces the running turn's verb until it ends.
        state.apply_event(AgentEvent::TurnStarted { turn: 1 });
        state.apply_event(AgentEvent::CompactionStarted {
            estimated_tokens: 50_000,
            context_limit: 128_000,
        });
        assert!(
            state
                .view()
                .busy
                .expect("automatic compaction line")
                .compacting
        );
        state.apply_event(AgentEvent::CompactionFinished {
            covered_messages: 4,
            summary_chars: 120,
        });
        let turn = state.view().busy.expect("the turn still runs");
        assert!(!turn.compacting);
        assert!(state.busy && !state.compacting());
    }

    #[test]
    fn compaction_loader_clears_on_failure_cancel_and_session_reset() {
        for clear in [
            AgentEvent::CompactionFailed {
                message: "context summary failed".to_owned(),
            },
            AgentEvent::Error {
                message: "compaction failed".to_owned(),
            },
            AgentEvent::TurnFinished {
                turn: 1,
                reason: TurnFinishReason::Cancelled,
            },
        ] {
            let mut state = state();
            state.apply_event(AgentEvent::CompactionStarted {
                estimated_tokens: 50_000,
                context_limit: 128_000,
            });
            assert!(state.compacting());
            state.apply_event(clear.clone());
            assert!(!state.compacting(), "{clear:?}");
            if !matches!(clear, AgentEvent::TurnFinished { .. }) {
                assert!(state.view().busy.is_none(), "{clear:?}");
            }
        }

        let mut state = state();
        state.apply_event(AgentEvent::CompactionStarted {
            estimated_tokens: 50_000,
            context_limit: 128_000,
        });
        state.apply_event(AgentEvent::Warning {
            message: "unrelated warning".to_owned(),
        });
        assert!(
            state.compacting(),
            "an unrelated warning cleared the loader"
        );
        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });
        assert!(!state.compacting());
        assert!(state.view().busy.is_none());
    }

    fn mcp_row(
        name: &str,
        state: &str,
        tools: &[&str],
        detail: &str,
    ) -> crate::bridge::McpServerRow {
        use crate::bridge::{McpActions, McpLifecycle};

        let (lifecycle, actions) = match state {
            "ready" => (
                McpLifecycle::Running,
                McpActions {
                    stop: true,
                    resume: false,
                },
            ),
            "failed" => (McpLifecycle::Failed, McpActions::default()),
            "skipped" => (McpLifecycle::Skipped, McpActions::default()),
            "stopped" => (
                McpLifecycle::Stopped,
                McpActions {
                    stop: false,
                    resume: true,
                },
            ),
            _ => (McpLifecycle::Stopped, McpActions::default()),
        };
        crate::bridge::McpServerRow {
            name: name.to_owned(),
            state: lifecycle,
            tools: tools.iter().map(|tool| (*tool).to_owned()).collect(),
            detail: detail.to_owned(),
            generation: 1,
            actions,
        }
    }

    #[test]
    fn a_side_answer_streams_then_settles() {
        let mut state = state();
        let id = state.open_btw("is the sandbox still on?");

        state.apply_btw(BtwUpdate::Delta {
            id,
            answer: "No — ".to_owned(),
        });
        state.apply_btw(BtwUpdate::Delta {
            id,
            answer: "No — coding mode is unsandboxed.".to_owned(),
        });

        let panel = state.btw.panel.as_ref().expect("panel");

        assert!(panel.streaming);
        assert_eq!(panel.answer, "No — coding mode is unsandboxed.");

        state.apply_btw(BtwUpdate::Finished {
            id,
            answer: "No — coding mode is unsandboxed.".to_owned(),
        });

        let panel = state.btw.panel.as_ref().expect("panel stays open");

        assert!(!panel.streaming);
        assert!(panel.error.is_none());
    }

    #[test]
    fn stale_side_updates_do_not_reach_a_replacement_panel() {
        for close_first in [false, true] {
            let mut state = state();
            let id = state.open_btw("A");
            let late = [
                BtwUpdate::Delta {
                    id,
                    answer: "A delta".into(),
                },
                BtwUpdate::Finished {
                    id,
                    answer: "A final".into(),
                },
                BtwUpdate::Failed {
                    id,
                    message: "A failure".into(),
                },
            ];

            if close_first {
                state.close_btw();
            }
            let id = state.open_btw("B");
            let expected = state.btw.panel.clone();

            for update in late {
                state.apply_btw(update);
                assert_eq!(state.btw.panel, expected);
            }

            state.apply_btw(BtwUpdate::Delta {
                id,
                answer: "B delta".into(),
            });
            let panel = state.btw.panel.as_ref().unwrap();
            assert_eq!(panel.answer, "B delta");
            assert!(panel.streaming);
            state.apply_btw(BtwUpdate::Finished {
                id,
                answer: "B final".into(),
            });
            let panel = state.btw.panel.as_ref().unwrap();
            assert_eq!(panel.answer, "B final");
            assert!(!panel.streaming);
        }
    }

    #[test]
    fn a_failed_side_answer_keeps_the_question_and_shows_the_error() {
        let mut state = state();
        let id = state.open_btw("is the sandbox still on?");

        state.apply_btw(BtwUpdate::Failed {
            id,
            message: "this turn has not reached the model yet; try again in a moment".to_owned(),
        });

        let panel = state.btw.panel.as_ref().expect("panel stays open");

        assert!(!panel.streaming);
        assert_eq!(panel.question, "is the sandbox still on?");
        assert_eq!(
            panel.error.as_deref(),
            Some("this turn has not reached the model yet; try again in a moment")
        );
        assert!(panel.answer.is_empty());
    }

    #[test]
    fn a_side_update_with_no_panel_open_is_ignored() {
        let mut state = state();

        state.apply_btw(BtwUpdate::Delta {
            id: 1,
            answer: "late".to_owned(),
        });

        assert!(state.btw.panel.is_none());
    }

    #[test]
    fn the_side_panel_never_enters_the_transcript() {
        let mut state = state();
        let id = state.open_btw("what is the sandbox?");
        state.apply_btw(BtwUpdate::Delta {
            id,
            answer: "a boundary".to_owned(),
        });
        state.apply_btw(BtwUpdate::Finished {
            id,
            answer: "a boundary".to_owned(),
        });

        assert!(
            state.transcript.entries.is_empty(),
            "the side answer reached the transcript: {:?}",
            state.transcript.entries
        );
    }

    #[test]
    fn a_session_change_closes_the_side_panel() {
        let mut state = state();
        let id = state.open_btw("what is the sandbox?");

        state.apply_event(UiControl::SessionChanged {
            session_id: "session-2".to_owned(),
        });

        assert!(state.btw.panel.is_none());
        assert!(state.open_btw("new session question") > id);
    }

    #[test]
    fn cycling_history_restores_the_draft_after_the_newest_prompt() {
        let mut state = state();

        // Newest first, as the snapshot contract states.
        state.apply_history(crate::bridge::HistorySnapshot {
            loaded: true,
            prompts: vec!["latest".to_owned(), "older".to_owned()],
        });
        state.input.set_text("half typed");

        assert_eq!(state.history_ring_len(), 2);

        assert_eq!(state.history_previous(), Some((1, 2)));
        assert_eq!(state.input(), "latest");

        assert_eq!(state.history_previous(), Some((2, 2)));
        assert_eq!(state.input(), "older");

        assert_eq!(state.history_next(), Some(Some((1, 2))));
        assert_eq!(state.input(), "latest");

        assert_eq!(state.history_next(), Some(None));
        assert_eq!(state.input(), "half typed");
        assert!(state.history.index.is_none());
    }

    #[test]
    fn a_restored_multiline_prompt_keeps_cycling() {
        let mut state = state();

        state.apply_history(crate::bridge::HistorySnapshot {
            loaded: true,
            prompts: vec!["first line\nsecond line".to_owned(), "older".to_owned()],
        });

        assert_eq!(state.history_previous(), Some((1, 2)));
        assert!(state.input().contains('\n'));

        // The composer is multi-line now, and the recall is still active.
        assert_eq!(state.history_previous(), Some((2, 2)));
        assert_eq!(state.input(), "older");
    }

    #[test]
    fn typing_ends_the_history_walk() {
        let mut state = state();

        state.apply_history(crate::bridge::HistorySnapshot {
            loaded: true,
            prompts: vec!["latest".to_owned()],
        });
        state.history_previous();
        state.edit_input(crate::edit::Edit::Insert('x'));

        assert!(state.history.index.is_none());
        assert_eq!(state.input(), "latestx");
    }

    /// A call the journal dispatched and never answered has no outcome to
    /// render: the member view draws it as a live card instead, so no row is
    /// produced here (and never a fake one marked `ok`).
    #[test]
    fn a_restored_unanswered_call_is_left_to_the_live_card() {
        let entries = entries_from_history(
            vec![
                HistoryEntry {
                    nested_audit: Vec::new(),
                    role: HistoryRole::Tool,
                    text: String::new(),
                    images: Vec::new(),
                    tool: Some("bash".to_owned()),
                    arguments: Some(serde_json::json!({ "command": "cargo test" })),
                    status: None,
                    truncated: false,
                    call_id: Some("call-1".to_owned()),
                    running: true,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                },
                HistoryEntry {
                    nested_audit: Vec::new(),
                    role: HistoryRole::Assistant,
                    text: "still working".to_owned(),
                    images: Vec::new(),
                    tool: None,
                    arguments: None,
                    status: None,
                    truncated: false,
                    call_id: None,
                    running: false,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                },
            ],
            dx_core::policy::Mode::Coding,
        );

        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].body(), "still working");
    }

    fn history_entry(role: HistoryRole, text: &str) -> HistoryEntry {
        HistoryEntry {
            nested_audit: Vec::new(),
            role,
            text: text.to_owned(),
            images: Vec::new(),
            tool: None,
            arguments: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
        }
    }

    #[test]
    fn the_live_ring_comes_from_the_restored_transcript() {
        let mut state = state();

        state.apply_event(UiControl::HistoryRestored {
            entries: vec![
                history_entry(HistoryRole::User, "first"),
                history_entry(HistoryRole::Assistant, "reply"),
                history_entry(HistoryRole::User, "second"),
            ],
        });

        assert_eq!(
            state.history.live,
            vec!["second".to_owned(), "first".to_owned()]
        );
    }

    #[test]
    fn a_submitted_prompt_is_recorded_once() {
        let mut state = state();

        state.record_prompt("a");
        state.record_prompt("a");

        assert_eq!(state.history.live, vec!["a".to_owned()]);
    }

    #[test]
    fn this_sessions_prompts_come_before_earlier_ones_and_are_not_repeated() {
        let mut state = state();

        state.apply_history(crate::bridge::HistorySnapshot {
            loaded: true,
            prompts: vec!["live".to_owned(), "older".to_owned()],
        });
        state.record_prompt("live");

        assert_eq!(state.history_ring_len(), 2);

        assert_eq!(state.history_previous(), Some((1, 2)));
        assert_eq!(state.input(), "live");
    }

    fn state_fixture_facts(
        workdir: &str,
        path: &str,
        identity: &str,
        first: u32,
        last: u32,
    ) -> dx_core::tool::ToolDisplayFacts {
        dx_core::tool::ToolDisplayFacts {
            workdir: Some(workdir.to_owned()),
            files: vec![dx_core::tool::FileFacts {
                path: path.to_owned(),
                identity: identity.to_owned(),
                read_range: Some(dx_core::tool::LineRange {
                    first_line: first,
                    last_line: last,
                }),
                written_lines: None,
                additions: None,
                deletions: None,
            }],
            ..dx_core::tool::ToolDisplayFacts::default()
        }
    }

    #[test]
    fn root_live_and_restored_facts_and_special_call_ids() {
        let facts = state_fixture_facts("wd-a:root", "src/ui.rs", "wd-a:src/ui.rs", 120, 184);
        let mut live = state();
        live.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-read".to_owned(),
            tool: "read_file".to_owned(),
            arguments: serde_json::json!({ "path": "src/ui.rs", "start_line": 120, "end_line": 184 }),
        });
        live.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-read".to_owned(),
            tool: "read_file".to_owned(),
            status: ToolStatus::Ok,
            content: "body".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: Some(facts.clone()),
        });

        let Entry::Tool {
            facts: Some(live_facts),
            ..
        } = &live.transcript.entries[0]
        else {
            panic!(
                "read did not commit a tool row: {:?}",
                live.transcript.entries
            );
        };
        assert_eq!(live_facts, &facts);
        let range = live_facts.files[0].read_range.expect("range");
        assert_eq!((range.first_line, range.last_line), (120, 184));

        // Long display paths are retained raw until render instead of being
        // elided in state.
        let long_path = format!("src/{}/ui.rs", "deep/".repeat(20));
        assert!(long_path.chars().count() > 60);
        assert_eq!(
            super::tool_title("read_file", &serde_json::json!({ "path": long_path })),
            long_path
        );

        // Restored history keeps the same structured facts and row identity.
        let mut restored = state();
        restored.apply_event(UiControl::HistoryRestored {
            entries: vec![HistoryEntry {
                nested_audit: Vec::new(),
                role: HistoryRole::Tool,
                text: "body".to_owned(),
                images: Vec::new(),
                tool: Some("read_file".to_owned()),
                arguments: Some(serde_json::json!({ "path": "src/ui.rs" })),
                status: Some(ToolStatus::Ok),
                truncated: false,
                call_id: Some("call-read".to_owned()),
                running: false,
                delivery_id: None,
                identity: dx_core::event::HistoryIdentity::default(),
                facts: Some(facts.clone()),
                skill: None,
            }],
        });
        let restored_facts = restored
            .transcript
            .entries
            .iter()
            .find_map(|entry| match entry {
                Entry::Tool { facts, .. } => facts.clone(),
                _ => None,
            })
            .expect("restored tool facts");
        assert_eq!(restored_facts, facts, "path identity survives restore");

        // Special cards keep their tool call id live and on replay.
        for live_call in [true, false] {
            let mut state = state();
            let arguments = serde_json::json!({ "agent": "a2", "message": "rebase" });
            if live_call {
                state.apply_event(AgentEvent::ToolCallStarted {
                    parent_call_id: None,
                    call_id: "call-special".to_owned(),
                    tool: "agent_steer".to_owned(),
                    arguments: arguments.clone(),
                });
                state.apply_event(AgentEvent::ToolResult {
                    nested_arguments: None,
                    parent_call_id: None,
                    call_id: "call-special".to_owned(),
                    tool: "agent_steer".to_owned(),
                    status: ToolStatus::Ok,
                    content: "@a2 is working".to_owned(),
                    truncated: false,
                    process_id: None,
                    images: Vec::new(),
                    facts: None,
                });
            } else {
                state.apply_event(UiControl::HistoryRestored {
                    entries: vec![HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Tool,
                        text: "@a2 is working".to_owned(),
                        images: Vec::new(),
                        tool: Some("agent_steer".to_owned()),
                        arguments: Some(arguments),
                        status: Some(ToolStatus::Ok),
                        truncated: false,
                        call_id: Some("call-special".to_owned()),
                        running: false,
                        delivery_id: None,
                        identity: dx_core::event::HistoryIdentity::default(),
                        facts: None,
                        skill: None,
                    }],
                });
            }

            let card = state
                .transcript
                .entries
                .iter()
                .find_map(|entry| match entry {
                    Entry::MemberCard { call_id, .. } => Some(call_id.clone()),
                    _ => None,
                })
                .expect("special card");
            assert_eq!(
                card,
                Some("call-special".to_owned()),
                "live={live_call}: the card lost its call id"
            );
        }

        // Missing facts stay optional on failure; a background run keeps them.
        let mut missing = state();
        missing.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-error".to_owned(),
            tool: "read_file".to_owned(),
            status: ToolStatus::Error,
            content: "missing".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        let Entry::Tool {
            facts: missing_facts,
            ..
        } = &missing.transcript.entries[0]
        else {
            panic!("failed call drew no row");
        };
        assert_eq!(*missing_facts, None);

        let mut running = state();
        running.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-bg".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "true" }),
        });
        running.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-bg".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "started".to_owned(),
            truncated: false,
            process_id: Some("process-1".to_owned()),
            images: Vec::new(),
            facts: Some(facts.clone()),
        });
        assert_eq!(
            running.tools.runs[0].facts.as_ref(),
            Some(&state_fixture_facts(
                "wd-a:root",
                "src/ui.rs",
                "wd-a:src/ui.rs",
                120,
                184
            )),
            "live tool run exposes structured facts"
        );
    }
}

#[cfg(test)]
mod session_tests {
    use crate::bridge::{SessionSnapshot, SessionSummary};

    fn summary(id: &str, title: &str, last_message_at: u64) -> SessionSummary {
        SessionSummary {
            id: id.to_owned(),
            title: title.to_owned(),
            last_message_at,
            project: "project".to_owned(),
            resumable: true,
        }
    }

    #[test]
    fn apply_sessions_tracks_the_first_scan() {
        let mut state = super::AppState::new(super::Header {
            model: "vendor/model".to_owned(),
            mode: dx_core::policy::Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: std::path::PathBuf::from("/work/project"),
            launch_dir: std::path::PathBuf::from("/work/project"),
            version: "0.1.0".to_owned(),
            branch: None,
        });

        assert!(!state.sessions_loaded());

        state.apply_sessions(SessionSnapshot::Pending);
        assert!(!state.sessions_loaded());

        state.apply_sessions(SessionSnapshot::Loaded {
            sessions: vec![summary("session-1", "current", 1)],
        });
        assert!(state.sessions_loaded());
        assert_eq!(state.sessions.items.len(), 1);
    }
}
