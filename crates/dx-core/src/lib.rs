//! Core contracts shared by every dx frontend, provider, and tool.
//!
//! This crate deliberately knows nothing about terminals, HTTP, or process
//! management. It owns the normalized conversation model, the provider and tool
//! interfaces, the central policy gate, the typed event stream, context
//! budgeting, and the agent loop. Frontends consume [`event::AgentEvent`], which
//! is the public JSONL schema; a frontend's own session, queue, and display
//! messages stay out of it.

pub mod agent;
pub mod board;
pub mod codemode;
pub mod compaction;
pub mod content;
pub mod context;
pub mod continuation;
pub mod error;
pub mod event;
pub mod ids;
pub mod journal;
pub mod mcp_name;
pub mod message;
pub mod metrics;
pub mod notice;
pub mod policy;
pub mod prompt;
pub mod provider;
pub mod secret;
pub use secret::{CREDENTIAL_VARIABLES, Secret, is_credential_variable};
pub mod question;
pub mod readscope;
pub mod route;
pub mod sandbox;
pub mod subagent;
pub mod swarm;
pub mod task;
pub mod tool;
pub mod tool_search;
pub mod usage;
pub mod worktree;

pub use agent::{
    Agent, AgentBuilder, AgentConfig, AgentModelProfile, CompactionOutcome, ConversationSnapshot,
    Steering, SystemPrompts, TurnFinish, TurnFinishReason, TurnOutcome,
};
pub use board::{
    Addressee, BOARD_NOTICE_POST_BYTES, Board, Mentioned, Post, Recipients, mentions,
    resolve_mentions,
};
pub use compaction::{
    CompactionAccounting, CompactionError, CompactionHold, CompactionOutput, CompactionStatus,
    ContextCompactor,
};
pub use content::{Content, ImageInput};
pub use context::{
    COMPACTION_KEEP_RECENT_TOKENS, COMPACTION_RESERVE_TOKENS, CompactionCut, ContextBudget,
    DEFAULT_CONTEXT_LIMIT_FALLBACK, DEFAULT_OUTPUT_RESERVE_PERCENT, Projection, compaction_cut,
    estimate_messages, estimate_projected, estimate_tokens, estimate_tools, resolve_output_budget,
    turn_ranges,
};
pub use continuation::Continuation;
pub use error::{AgentError, ProviderError};
pub use event::{
    AgentEvent, BoundedEvent, BoundedEventSink, EventEmitter, EventSink, InputKind, ProcessState,
    SwarmSummary, UsageKind,
};
pub use ids::{CallId, GenerationId};
pub use journal::{
    AgentJournal, CompactionRecord, JournalError, ModelAttempt, NullJournal, ReasoningRecord,
    UsageRecord,
};
pub use message::{Conversation, Message, Role};
pub use metrics::{
    ChargeSource, ChargesBySource, Coverage, MeasurementV1, MetricsSink, NullMetrics, Purpose,
    RequestKey, UsageScope, UsageSnapshotV1,
};
pub use notice::{
    AgentNoticeRow, BoardNoticeRow, BoardPostRow, Notice, NoticeRow, PROCESS_NOTICE_TAIL,
    ProcessNotice, ProcessNoticeRow, parse_notice,
};
pub use policy::{Decision, Mode, Policy};
pub use provider::{
    CachePolicy, FinishReason, ModelInfo, Provider, ProviderEvent, ProviderRequest, ProviderStream,
    ReasoningEffort, UnavailableProvider,
};
pub use question::{
    FixedQuestionRouter, Question, QuestionAnswer, QuestionOption, QuestionOutcome,
    QuestionRequest, QuestionRouter,
};
pub use readscope::ReadScope;
pub use sandbox::{Sandbox, SandboxError, SandboxedCommand, SandboxedProcess};
pub use subagent::{
    ALWAYS_EXCLUDED_CHILD_TOOLS, AgentId, AgentLimits, AgentNotice, AgentRegistry, AgentReport,
    BUILTIN_ROLES, BuiltinRole, ChildAgent, ChildFactory, ChildProfile, ChildSnapshot, ChildStatus,
    Isolation, MemberCommand, MemberHandle, MemberLauncher, NoticeQueue, RESERVED_MEMBER_NAMES,
    RestoredMember, RoleProfile, SpawnError, SpawnRequest, ToolEdit, ToolSelection,
    ToolSelectionError, WakeOutcome, Worktree, validate_member_name,
};
pub use swarm::{SpendOutcome, Swarm, SwarmPhase, Watchdog};
pub use task::{Task, TaskError, TaskGraph, TaskId, TaskRecord, TaskRow, TaskState};
pub use tool::{
    Availability, SpawnContext, Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput,
    ToolRegistry, ToolResult, ToolSpec, ToolStatus, lossy_text, truncate_output,
};
pub use usage::Usage;
pub use worktree::{NoWorktrees, WorktreeError, Worktrees};

/// Default maximum base64-encoded image payload accepted by `/attach`.
pub const DEFAULT_MAX_IMAGE_ENCODED_BYTES: usize = 20 * 1024 * 1024;
