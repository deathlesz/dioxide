use dx_core::tool::{BuiltinTool, ToolAction, ToolMetadata};
use std::path::Path;

use async_trait::async_trait;
use dx_core::tool::{
    Tool, ToolCall, ToolContext, ToolDisplayFacts, ToolEffect, ToolError, ToolOutput, ToolSpec,
};
use serde::Deserialize;
use serde_json::json;

use crate::fsutil::{blocking, write_atomically};
use crate::paths;

#[derive(Debug, Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
    #[serde(default)]
    create_parents: bool,
}

#[derive(Debug, Default)]
pub struct WriteFileTool;

impl BuiltinTool for WriteFileTool {
    const META: ToolMetadata = ToolMetadata {
        name: "write_file",
        label: "Write",
        action: Some(&ToolAction::Write),
        guidance: Some((20, "Create or rewrite a file")),
        log_name: true,
    };
}

#[async_trait]
impl Tool for WriteFileTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Create a file or deliberately replace its entire contents. Use \
                          edit_file for small changes to an existing file."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the launch directory" },
                    "content": { "type": "string", "description": "Complete new file contents" },
                    "create_parents": { "type": "boolean", "description": "Create missing parent directories (default false)" }
                },
                "required": ["path", "content"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Mutating
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: WriteArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let path = paths::resolve(&ctx.launch_dir, &args.path);
        let project_root = ctx.project_root.clone();
        let scope = paths::PathScope::from_context(ctx);
        let facts = scope.facts(vec![scope.file(&path)]);

        // The write is blocking filesystem work, so it runs off the runtime and a
        // cancelled call reports as indeterminate instead of pinning a worker.
        blocking(move || write(&path, &project_root, args, facts)).await
    }
}

fn write(
    path: &Path,
    project_root: &Path,
    args: WriteArgs,
    mut facts: ToolDisplayFacts,
) -> Result<ToolOutput, ToolError> {
    if path.is_dir() {
        return Err(ToolError::Failed(format!(
            "{} is a directory",
            path.display()
        )));
    }

    let existed = path.exists();

    write_atomically(path, &args.content, args.create_parents).map_err(|error| {
        // A missing directory is the one refusal with a flag that lifts it, and
        // models retry the same call unless the message names it.
        match error.kind() {
            std::io::ErrorKind::NotFound if !args.create_parents => {
                ToolError::Failed(format!("{error}; pass create_parents: true to create it"))
            }
            _ => ToolError::Failed(error.to_string()),
        }
    })?;

    let bytes = args.content.len();
    let action = if existed { "replaced" } else { "created" };
    let written_lines = u32::try_from(args.content.lines().count()).unwrap_or(u32::MAX);
    if let Some(file) = facts.files.first_mut() {
        file.written_lines = Some(written_lines);
    }

    Ok(ToolOutput {
        content: format!(
            "{action} {} ({bytes} bytes)",
            paths::display(path, project_root)
        ),
        truncated: false,
        metadata: Some(json!({
            "path": path.display().to_string(),
            "bytes": bytes,
            "created": !existed,
        })),
        images: Vec::new(),
        facts: Some(facts),
    })
}
