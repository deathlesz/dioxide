//! Provider-neutral transport and audit types for the codemode broker.

use async_trait::async_trait;
use serde::Serialize;
use serde_json::{Value, json};

use crate::ids::CallId;
use crate::subagent::AgentId;
use crate::tool::{
    Availability, Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolResult,
    ToolSpec, ToolStatus,
};
use crate::tool::{BuiltinTool, ToolAction, ToolMetadata};

pub const NAME: &str = "codemode";
pub const ARGUMENT_LIMIT: usize = 64 * 1024;
pub const OUTPUT_LIMIT: usize = 32 * 1024;
/// Hard wall for one script unless configuration says otherwise.
pub const DEFAULT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(300);

/// Tools a script may never dispatch.
///
/// Everything else a caller can use is a target. `codemode` would recurse, the
/// two interactive tools own the user's attention rather than the workspace
/// (a script could neither show its question nor present its plan), and the
/// blocking waits exist to sit out a turn that a script's wall budget cannot
/// carry. Scripts poll processes with `process_output` and `process_status`.
pub const NEST_EXCLUDED: &[&str] = &[
    NAME,
    "ask_user_question",
    "present_plan",
    "agent_wait",
    "process_wait",
];

/// Whether a tool name may be dispatched from a script.
///
/// This is the name-only half of eligibility: live availability and the mode
/// gate are checked against the registry, per caller, by the broker.
pub fn target_name(name: &str) -> bool {
    !NEST_EXCLUDED.contains(&name)
}

pub struct Codemode;

impl BuiltinTool for Codemode {
    const META: ToolMetadata = ToolMetadata {
        name: NAME,
        label: "Run JavaScript",
        action: Some(&ToolAction::Script),
        guidance: Some((
            40,
            "Prefer over direct tool calls. Compose any available tool in bounded JavaScript.",
        )),
        log_name: true,
    };
}

#[async_trait]
impl Tool for Codemode {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Compose any available tool with an async JavaScript function body: files, shell and managed processes, MCP, recall, skills, tasks, the swarm board, and subagents. Use `await tools.search(query)`, `await tools.schema(name)`, and `await tools.call(name, args)`. Calls resolve to `{status, content, truncated, images, metadata}`. Return the answer explicitly. Await all requests (use Promise.all for reads). Prefer codemode over direct tool calls.".to_owned(),
            parameters: json!({
                "type": "object", "properties": {"code": {"type": "string"}},
                "required": ["code"], "additionalProperties": false,
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Control
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        // Conditionally offered by the agent, which knows the eligible targets.
        Availability::Offered
    }

    async fn execute(&self, _: &ToolCall, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Failed(
            "codemode requires the host broker; use direct tool calls".to_owned(),
        ))
    }
}

#[derive(Debug)]
pub enum Request {
    Search { query: String },
    Schema { name: String },
    Call { name: String, args: Value },
}

#[derive(Debug)]
pub enum WorkerEvent {
    Request { id: u32, request: Request },
    Finished(Result<String, String>),
}

#[derive(Debug, Serialize)]
pub struct ImageMetadata {
    pub mime_type: String,
}

#[derive(Debug)]
pub enum Reply {
    Json(Value),
    Tool {
        status: ToolStatus,
        content: String,
        truncated: bool,
        images: Vec<ImageMetadata>,
        /// Structured tool output (a background process id, activation names)
        /// for the script, never for the conversation or the journal.
        metadata: Option<Value>,
    },
    Invalid(String),
}

/// The broker, not the runner, owns the deadline and resolves requests. The
/// runner can neither inspect the registry nor execute a tool itself.
#[async_trait]
pub trait Runner: Send + Sync {
    async fn start(&self, deadline: tokio::time::Instant) -> Result<Box<dyn Worker>, String>;
}

#[async_trait]
pub trait Worker: Send {
    /// A cancellable handshake, after the broker already owns the worker guard.
    async fn handshake(&mut self, code: String) -> Result<(), String>;

    /// Cancel-safe: dropping a pending receive never consumes a partial frame.
    async fn receive(&mut self) -> Result<WorkerEvent, String>;
    fn reply(&mut self, id: u32, reply: Reply) -> Result<(), String>;
    /// Terminate and reap, even when the script is hung or has closed its pipes.
    async fn close(self: Box<Self>);
}

/// A nested record belongs to the audit, not the provider conversation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditCall {
    /// A live view of a working member saw the intent without a result yet.
    pub pending: bool,
    pub parent_call_id: CallId,
    /// Turn that dispatched the parent call, when replayed from a journal. Zero
    /// for an audit call built live before any projection.
    pub turn: u64,
    /// Dispatch occurrence of the parent call within its turn. Zero for a live
    /// audit call whose parent slot was not projected.
    pub parent_occurrence: u64,
    pub call: ToolCall,
    pub result: ToolResult,
}
