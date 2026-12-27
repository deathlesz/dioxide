//! Tools for inspecting, waiting for, and stopping managed background processes.

use dx_core::tool::{BuiltinTool, ToolAction, ToolMetadata};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use dx_core::notice::ProcessNotice;
use dx_core::subagent::AgentId;
use dx_core::tool::{
    Availability, Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolSpec,
    truncate_output,
};
use serde::Deserialize;
use serde_json::json;

use crate::process::{ProcessManager, ProcessSnapshot, ProcessState};

/// Printed whenever a managed process has stopped.
///
/// Cleanup signals the process group. A descendant that called `setsid` is in a
/// new group, so a clean stop is not proof the whole tree is gone.
const DETACHED_NOTE: &str =
    "[a descendant that called setsid left the process group and may survive]";

/// Seconds `process_wait` waits before it reports a process still running.
const DEFAULT_TIMEOUT_SECS: u64 = 120;

/// One day; keeps `Instant + Duration` far from overflow.
const MAX_WAIT_SECS: u64 = 86_400;

#[derive(Debug, Deserialize)]
struct ProcessIdArgs {
    process_id: String,
}

#[derive(Debug, Deserialize)]
struct ProcessWaitArgs {
    process_id: String,
    #[serde(default)]
    timeout_s: Option<u64>,
}

/// The status line `process_status` and `process_wait` share.
fn process_label(snapshot: &ProcessSnapshot) -> String {
    snapshot.name.as_ref().map_or_else(
        || snapshot.id.clone(),
        |name| format!("{} ({name})", snapshot.id),
    )
}

fn status_line(snapshot: &ProcessSnapshot) -> String {
    format!(
        "{id}: {state}, exit code {code}, signal {signal}, {elapsed} ms, {bytes} bytes \
         (truncated: {truncated})",
        id = process_label(snapshot),
        state = snapshot.state.as_str(),
        code = snapshot
            .exit_code
            .map(|code| code.to_string())
            .unwrap_or_else(|| "none".to_owned()),
        signal = snapshot
            .signal
            .map(|signal| signal.to_string())
            .unwrap_or_else(|| "none".to_owned()),
        elapsed = snapshot.elapsed_ms,
        bytes = snapshot.total_bytes,
        truncated = snapshot.truncated,
    )
}

/// Why `process_output`, `process_wait` and `process_stop` are withheld.
///
/// `process_list` and `process_status` stay static: they answer the question
/// before any process exists.
const NO_PROCESSES: &str = "no managed processes in this dx instance";

/// Whether this dx instance has a managed process to inspect at all.
///
/// A finished process stays listable for the instance's life, including after
/// a session switch, so the condition is "one exists", not "one is running".
fn process_availability(processes: &ProcessManager) -> Availability {
    if processes.is_empty() {
        Availability::Unavailable(NO_PROCESSES.to_owned())
    } else {
        Availability::Offered
    }
}

#[derive(Debug)]
pub struct ProcessOutputTool {
    processes: Arc<ProcessManager>,
}

impl ProcessOutputTool {
    pub fn new(processes: Arc<ProcessManager>) -> Self {
        Self { processes }
    }
}

impl BuiltinTool for ProcessOutputTool {
    const META: ToolMetadata = ToolMetadata {
        name: "process_output",
        label: "Process output",
        action: Some(&ToolAction::ProcessOutput),
        guidance: Some((
            60,
            "Read a managed process's output so far without stopping it",
        )),
        log_name: false,
    };
}

#[async_trait]
impl Tool for ProcessOutputTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Show the output collected so far for a managed background process."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "process_id": { "type": "string", "description": "Id returned by a background bash call" }
                },
                "required": ["process_id"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        process_availability(&self.processes)
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: ProcessIdArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let snapshot = self.processes.snapshot(&args.process_id)?;
        let (output, buffer_truncated, total_bytes) = self.processes.output(&args.process_id)?;

        let mut header = format!(
            "[{} • {} • {total_bytes} bytes]\n",
            snapshot.state.as_str(),
            snapshot.elapsed_ms
        );
        let mut notes = String::new();

        if buffer_truncated {
            notes.push_str("\n[output truncated: process buffer limit reached]\n");
        }

        if snapshot.output_incomplete {
            notes
                .push_str("\n[output may be incomplete: a descendant kept the output pipe open]\n");
        }

        if let Some(error) = &snapshot.cleanup_error {
            notes.push_str(&format!(
                "\n[cleanup error: {error}; the process outcome is indeterminate]\n"
            ));
        }

        // The reply can be much smaller than the process buffer. Fit it here
        // so generic result clipping cannot remove the newest retained bytes.
        let limit = ctx.max_output_bytes;
        let reply_truncated = header.len() + output.len() + notes.len() > limit;
        if reply_truncated && !output.is_empty() {
            const TAIL_NOTE: &str = "[showing the newest retained output]\n";
            if header.len() + TAIL_NOTE.len() + notes.len() < limit {
                header.push_str(TAIL_NOTE);
            } else if header.len() + notes.len() >= limit {
                header.clear();
                notes.clear();
            }
        }

        let room = limit.saturating_sub(header.len() + notes.len());
        let mut start = output.len().saturating_sub(room);
        while !output.is_char_boundary(start) {
            start += 1;
        }

        header.push_str(&output[start..]);
        header.push_str(&notes);
        let (content, _) = truncate_output(header, limit);

        Ok(ToolOutput {
            content,
            truncated: buffer_truncated || reply_truncated,
            metadata: Some(self.processes.describe(&args.process_id)?),
            images: Vec::new(),
            facts: None,
        })
    }
}

#[derive(Debug)]
pub struct ProcessStatusTool {
    processes: Arc<ProcessManager>,
}

impl ProcessStatusTool {
    pub fn new(processes: Arc<ProcessManager>) -> Self {
        Self { processes }
    }
}

impl BuiltinTool for ProcessStatusTool {
    const META: ToolMetadata = ToolMetadata {
        name: "process_status",
        label: "Process status",
        action: Some(&ToolAction::ProcessStatus),
        guidance: Some((70, "Check a managed process")),
        log_name: false,
    };
}

#[async_trait]
impl Tool for ProcessStatusTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Report whether a managed background process is still running and its \
                          exit code or signal."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "process_id": { "type": "string", "description": "Id returned by a background bash call" }
                },
                "required": ["process_id"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: ProcessIdArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let snapshot = self.processes.snapshot(&args.process_id)?;
        let mut content = format!("{}\ncommand: {}", status_line(&snapshot), snapshot.command);

        if snapshot.state != ProcessState::Running {
            content.push('\n');
            content.push_str(DETACHED_NOTE);
        }

        if let Some(error) = &snapshot.cleanup_error {
            content.push_str(&format!(
                "\ncleanup error: {error}; the process outcome is indeterminate"
            ));
        }

        Ok(ToolOutput {
            content,
            truncated: false,
            metadata: Some(self.processes.describe(&args.process_id)?),
            images: Vec::new(),
            facts: None,
        })
    }
}

#[derive(Debug)]
pub struct ProcessListTool {
    processes: Arc<ProcessManager>,
}

impl ProcessListTool {
    pub fn new(processes: Arc<ProcessManager>) -> Self {
        Self { processes }
    }
}

impl BuiltinTool for ProcessListTool {
    const META: ToolMetadata = ToolMetadata {
        name: "process_list",
        label: "Process list",
        action: Some(&ToolAction::ProcessList),
        guidance: Some((80, "List background processes")),
        log_name: false,
    };
}

#[async_trait]
impl Tool for ProcessListTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "List every background process managed by this dx instance.".to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let processes = self.processes.list();

        if processes.is_empty() {
            return Ok(ToolOutput::text(
                "no background processes have been started",
            ));
        }

        let content = processes
            .iter()
            .map(|process| {
                format!(
                    "{id}: {state}, {elapsed} ms, {bytes} bytes — {command}",
                    id = process_label(process),
                    state = process.state.as_str(),
                    elapsed = process.elapsed_ms,
                    bytes = process.total_bytes,
                    command = process.command,
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        Ok(ToolOutput {
            content,
            truncated: false,
            metadata: Some(json!({
                "processes": processes
                    .iter()
                    .map(|process| process.id.clone())
                    .collect::<Vec<_>>(),
            })),
            images: Vec::new(),
            facts: None,
        })
    }
}

#[derive(Debug)]
pub struct ProcessWaitTool {
    processes: Arc<ProcessManager>,
}

impl ProcessWaitTool {
    pub fn new(processes: Arc<ProcessManager>) -> Self {
        Self { processes }
    }
}

impl BuiltinTool for ProcessWaitTool {
    const META: ToolMetadata = ToolMetadata {
        name: "process_wait",
        label: "Process wait",
        action: Some(&ToolAction::ProcessWait),
        guidance: Some((
            90,
            "Wait for a managed background process to exit, or a bounded timeout; call it when the \
         next step needs the result, because that exit is not announced again",
        )),
        log_name: false,
    };
}

#[async_trait]
impl Tool for ProcessWaitTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Wait for a managed background process to exit, or for a timeout. \
                          timeout_s is in seconds: 120 by default, 0 waits with no deadline, and \
                          one day is the maximum. An exit read here is not announced again; the \
                          full output stays in process_output. Coding mode only, because plan \
                          mode has no background processes."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "process_id": { "type": "string", "description": "Id returned by a background bash call" },
                    "timeout_s": { "type": "integer", "minimum": 0, "description": "Seconds to wait (default 120, 0 waits indefinitely)" }
                },
                "required": ["process_id"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        process_availability(&self.processes)
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: ProcessWaitArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let seconds = args
            .timeout_s
            .unwrap_or(DEFAULT_TIMEOUT_SECS)
            .min(MAX_WAIT_SECS);
        // Zero seconds means no deadline at all.
        let limit = (seconds > 0).then(|| Duration::from_secs(seconds));
        let started = Instant::now();
        let (snapshot, exited) = self
            .processes
            .wait_for_exit(&args.process_id, limit)
            .await?;
        let waited_ms = started.elapsed().as_millis();

        let content = if exited {
            exited_report(&self.processes, &args.process_id, &snapshot)?
        } else {
            format!(
                "{} is still running after {seconds} s ({elapsed} ms, {bytes} bytes); call \
                 process_wait again or read process_output with process_id",
                snapshot.id,
                elapsed = snapshot.elapsed_ms,
                bytes = snapshot.total_bytes,
            )
        };

        let mut metadata = self.processes.describe(&args.process_id)?;

        if let Some(object) = metadata.as_object_mut() {
            object.insert("timed_out".to_owned(), json!(!exited));
            object.insert("waited_ms".to_owned(), json!(waited_ms));
        }

        Ok(ToolOutput {
            content,
            truncated: false,
            metadata: Some(metadata),
            images: Vec::new(),
            facts: None,
        })
    }
}

/// The report for an exit this call observed.
fn exited_report(
    processes: &ProcessManager,
    id: &str,
    snapshot: &ProcessSnapshot,
) -> Result<String, ToolError> {
    let (output, _, _) = processes.output(id)?;
    let tail = ProcessNotice::tail(&output);
    let mut content = status_line(snapshot);

    content.push_str("\n\noutput tail:\n");
    content.push_str(&tail);

    if tail.len() < output.len() {
        content.push_str("\n[… earlier bytes in process_output]");
    }

    // A natural exit is not a stop, so only signalled and failed outcomes warn
    // about a descendant that left the process group.
    if matches!(
        snapshot.state,
        ProcessState::Signalled | ProcessState::Failed
    ) {
        content.push('\n');
        content.push_str(DETACHED_NOTE);
    }

    if let Some(error) = &snapshot.cleanup_error {
        content.push_str(&format!(
            "\ncleanup error: {error}; the process outcome is indeterminate"
        ));
    }

    if snapshot.output_incomplete {
        content.push_str("\n[output may be incomplete: a descendant kept the output pipe open]");
    }

    Ok(content)
}

#[derive(Debug)]
pub struct ProcessStopTool {
    processes: Arc<ProcessManager>,
}

impl ProcessStopTool {
    pub fn new(processes: Arc<ProcessManager>) -> Self {
        Self { processes }
    }
}

impl BuiltinTool for ProcessStopTool {
    const META: ToolMetadata = ToolMetadata {
        name: "process_stop",
        label: "Process stop",
        action: Some(&ToolAction::ProcessStop),
        guidance: Some((
            100,
            "Stop a managed background process when its work is no longer needed",
        )),
        log_name: false,
    };
}

#[async_trait]
impl Tool for ProcessStopTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Terminate a managed background process group, escalating to SIGKILL if \
                          it does not stop. A descendant that called setsid is outside the group \
                          and may survive."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "process_id": { "type": "string", "description": "Id returned by a background bash call" }
                },
                "required": ["process_id"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Control
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        process_availability(&self.processes)
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: ProcessIdArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let snapshot = self.processes.stop(&args.process_id).await?;

        Ok(ToolOutput {
            content: format!(
                "{} is now {} (exit code {}, signal {})\n{}",
                snapshot.id,
                snapshot.state.as_str(),
                snapshot
                    .exit_code
                    .map(|code| code.to_string())
                    .unwrap_or_else(|| "none".to_owned()),
                snapshot
                    .signal
                    .map(|signal| signal.to_string())
                    .unwrap_or_else(|| "none".to_owned()),
                DETACHED_NOTE,
            ),
            truncated: false,
            metadata: Some(self.processes.describe(&args.process_id)?),
            images: Vec::new(),
            facts: None,
        })
    }
}
