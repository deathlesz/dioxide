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

pub const NAME: &str = "codemode";
pub const ARGUMENT_LIMIT: usize = 64 * 1024;
pub const OUTPUT_LIMIT: usize = 32 * 1024;

pub fn target_name(name: &str) -> bool {
    matches!(
        name,
        "read_file" | "write_file" | "edit_file" | "apply_patch"
    ) || crate::mcp_name::split_model_name(name).is_some()
}

pub struct Codemode;

#[async_trait]
impl Tool for Codemode {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: NAME.to_owned(),
            description: "Compose file and MCP tools with an async JavaScript function body. Use `await tools.search(query)`, `await tools.schema(name)`, and `await tools.call(name, args)`. Return the answer explicitly. Await all requests (use Promise.all for reads). Direct tools remain available.".to_owned(),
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
    pub call: ToolCall,
    pub result: ToolResult,
}
