//! The core [`Tool`] adapter around one MCP server tool.

use async_trait::async_trait;
use dx_core::subagent::AgentId;
use dx_core::tool::{
    Availability, Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolSpec,
};
use rmcp::model::{CallToolRequestParams, CallToolResult, JsonObject, Tool as McpToolDef};
use serde_json::{Map, Value};

use crate::admission::Admission;
use crate::client::ClientHandle;
use crate::config::{ServerConfig, Transport};
use crate::render;
use crate::transport::SpawnMode;

/// One model-visible tool backed by an MCP server.
///
/// Cloning is cheap: the hub clones the adapter into one `Arc` per call to
/// [`McpHub::tools`], and every clone talks to the same server through the same
/// [`ClientHandle`] and connection-generation [`Admission`].
#[derive(Clone)]
pub struct McpTool {
    /// The model-visible name, `mcp__server__tool`.
    name: String,
    /// The server's own spelling, which `tools/call` must send.
    remote_name: String,
    server: String,
    spec: ToolSpec,
    plan: crate::config::PlanTrust,
    read_only_hint: bool,
    /// Whether the server is a local child, and how that child was spawned.
    ///
    /// A local server started for a coding generation runs on the host with
    /// its credentials; a plan-mode agent must not call it, even when the
    /// server is trusted for planning, because plan mode would have started
    /// the same server inside the sandbox with no credentials.
    local: bool,
    spawn: SpawnMode,
    client: ClientHandle,
    /// Shared by every clone of this server generation's tools.
    admission: Admission,
}

impl McpTool {
    pub fn new(
        model_name: String,
        server: &ServerConfig,
        definition: &McpToolDef,
        client: ClientHandle,
        admission: Admission,
        spawn: SpawnMode,
    ) -> Self {
        let remote_name = definition.name.to_string();
        let parameters = schema_of(definition);
        let description = description_of(server, definition);
        let spec = ToolSpec {
            name: model_name.clone(),
            description,
            parameters,
        };

        Self {
            name: model_name,
            remote_name,
            server: server.name.clone(),
            spec,
            plan: server.plan,
            read_only_hint: definition
                .annotations
                .as_ref()
                .is_some_and(|annotations| annotations.read_only_hint == Some(true)),
            local: matches!(server.transport, Transport::Stdio { .. }),
            spawn,
            client,
            admission,
        }
    }

    pub fn server(&self) -> &str {
        &self.server
    }

    /// The model-visible name, `mcp__server__tool`.
    pub fn model_name(&self) -> &str {
        &self.name
    }

    /// The server's own tool name, as `tools/call` sends it.
    pub fn remote_name(&self) -> &str {
        &self.remote_name
    }
}

/// The server's `inputSchema`, passed to the model unchanged.
///
/// `rmcp` models the schema as a JSON object, so there is nothing to fall back
/// to: the model is always offered the object the server declared, and a
/// schema the model cannot satisfy fails at call time in the server's own terms.
fn schema_of(definition: &McpToolDef) -> Value {
    Value::Object((*definition.input_schema).clone())
}

fn description_of(server: &ServerConfig, definition: &McpToolDef) -> String {
    let base = definition
        .description
        .as_deref()
        .map(str::trim)
        .filter(|description| !description.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| {
            format!(
                "`{}` from the `{}` MCP server",
                definition.name, server.name
            )
        });

    if server.plan.is_read_only() {
        base
    } else {
        format!(
            "{base} (MCP server `{}`; available in coding mode only unless it is trusted for \
             planning)",
            server.name
        )
    }
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        self.spec.clone()
    }

    fn schema_deferred(&self) -> bool {
        true
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        if self.admission.is_open()
            && self
                .client
                .current()
                .is_some_and(|peer| !peer.is_transport_closed())
        {
            Availability::Always
        } else {
            Availability::Unavailable(format!("MCP server `{}` is not running", self.server))
        }
    }

    fn effect(&self) -> ToolEffect {
        if self.plan.is_read_only() {
            ToolEffect::ReadOnly
        } else {
            ToolEffect::Mutating
        }
    }

    fn codemode_can_overlap(&self) -> bool {
        // Plan trust authorizes the whole server; it does not, by itself,
        // promise that any particular pair of calls can run concurrently.
        self.plan.is_read_only() && self.read_only_hint
    }

    fn denial_reason(&self) -> Option<String> {
        if self.plan.is_read_only() {
            return None;
        }

        Some(crate::hub::untrusted_message(&self.server))
    }

    fn plan_tool_denial(&self) -> Option<String> {
        coding_generation_denial(&self.server, self.local, self.spawn)
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        // Keep the permit alive across the real transport call; every return
        // and cancellation releases it through `Permit::drop`.
        let _permit = self.admission.try_enter().ok_or_else(|| {
            ToolError::Failed(format!(
                "MCP server `{}` is not running, so `{}` cannot be called",
                self.server, self.remote_name
            ))
        })?;
        let arguments = arguments_object(&call.arguments)?;
        let client = self.client.current().ok_or_else(|| {
            ToolError::Failed(format!(
                "MCP server `{}` is not running, so `{}` cannot be called",
                self.server, self.remote_name
            ))
        })?;

        let request =
            CallToolRequestParams::new(self.remote_name.clone()).with_arguments(arguments);

        let timeout = ctx.default_timeout;
        let result = tokio::time::timeout(timeout, client.call_tool(request))
            .await
            .map_err(|_| {
                ToolError::Failed(format!(
                    "MCP server `{}` did not answer `{}` within {} ms",
                    self.server,
                    self.remote_name,
                    timeout.as_millis()
                ))
            })?
            .map_err(|error| {
                ToolError::Failed(format!(
                    "MCP server `{}` could not run `{}`: {error}",
                    self.server, self.remote_name
                ))
            })?;

        finish(result, ctx.max_output_bytes)
    }
}

/// Why plan mode refuses a tool whose local server was started outside the
/// planning sandbox.
///
/// Plan mode starts a trusted local server `Sandboxed`, with credentials
/// withheld. A child keeps the mode it was spawned in, so a plan-mode child can
/// outlive a plan-to-coding switch and be rebuilt from the coding generation's
/// tools: without this check it would reach the host process, its credentials,
/// and its write access. Remote servers have no local generation to leak, so
/// their existing `plan` trust rules stand.
fn coding_generation_denial(server: &str, local: bool, spawn: SpawnMode) -> Option<String> {
    if !local || spawn != SpawnMode::Direct {
        return None;
    }

    Some(format!(
        "this MCP server (`{server}`) was started for coding mode; a plan-mode agent cannot use \
         it, because plan mode starts a trusted local server inside the planning sandbox without \
         credentials"
    ))
}

/// MCP arguments must be a JSON object; deeper validation is the server's job.
fn arguments_object(value: &Value) -> Result<JsonObject, ToolError> {
    match value {
        Value::Object(map) => Ok(map.clone()),
        Value::Null => Ok(Map::new()),
        other => Err(ToolError::InvalidArguments(format!(
            "MCP tool arguments must be a JSON object, not {}",
            kind_of(other)
        ))),
    }
}

fn kind_of(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::String(_) => "a string",
        Value::Array(_) => "an array",
        Value::Object(_) => "an object",
    }
}

/// Bound a server result the way `bash` bounds its output, without rendering
/// more of it than the bound allows.
fn finish(result: CallToolResult, limit: usize) -> Result<ToolOutput, ToolError> {
    let is_error = result.is_error.unwrap_or(false);
    let (text, truncated) = render::render(&result, limit);

    if is_error {
        return Err(ToolError::Failed(text));
    }

    Ok(ToolOutput::text(text).with_truncation(truncated))
}

#[cfg(test)]
mod tests {
    use super::{arguments_object, coding_generation_denial, finish};
    use crate::transport::SpawnMode;
    use rmcp::model::{CallToolResult, ContentBlock};
    use serde_json::json;

    fn text_result(body: &str) -> CallToolResult {
        CallToolResult::success(vec![ContentBlock::text(body)])
    }

    #[test]
    fn only_a_direct_local_generation_is_refused_in_plan_mode() {
        // (local, spawn, refused)
        let cases = [
            (true, SpawnMode::Direct, true),
            (true, SpawnMode::Sandboxed, false),
            (false, SpawnMode::Direct, false),
            (false, SpawnMode::Sandboxed, false),
        ];

        for (local, spawn, refused) in cases {
            let reason = coding_generation_denial("fake", local, spawn);

            assert_eq!(
                reason.is_some(),
                refused,
                "local={local}, spawn={spawn:?}: {reason:?}"
            );

            if let Some(reason) = reason {
                assert!(reason.contains("started for coding mode"), "{reason}");
                assert!(reason.contains("planning sandbox"), "{reason}");
            }
        }
    }

    #[test]
    fn a_non_object_argument_is_rejected() {
        assert!(arguments_object(&json!({"a": 1})).is_ok());
        assert!(arguments_object(&json!(null)).is_ok());

        for value in [json!(1), json!("text"), json!([1, 2]), json!(true)] {
            assert!(arguments_object(&value).is_err(), "{value}");
        }
    }

    #[test]
    fn an_error_result_becomes_a_failure() {
        let error = finish(
            CallToolResult::error(vec![ContentBlock::text("boom")]),
            1024,
        )
        .expect_err("an error result is a failure");

        assert_eq!(error.to_string(), "boom");
    }

    #[test]
    fn an_oversized_result_is_truncated_and_says_so() {
        let output = finish(
            CallToolResult::success(vec![ContentBlock::text("a".repeat(4096))]),
            256,
        )
        .expect("not an error");

        assert!(output.truncated);
        assert!(output.content.len() <= 256, "{}", output.content.len());
        assert!(
            output
                .content
                .ends_with("(truncated to fit the output limit)"),
            "{}",
            output.content
        );
    }

    #[test]
    fn a_result_within_the_limit_is_not_flagged() {
        let output = finish(text_result("short"), 256).expect("not an error");

        assert!(!output.truncated);
        assert_eq!(output.content, "short");
    }
}
