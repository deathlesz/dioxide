use dx_core::tool::{BuiltinTool, ToolAction, ToolMetadata};
use std::path::Path;

use async_trait::async_trait;
use dx_core::tool::{
    Tool, ToolCall, ToolContext, ToolDisplayFacts, ToolEffect, ToolError, ToolOutput, ToolSpec,
};
use serde::Deserialize;
use serde_json::json;

use crate::fsutil::{MAX_TEXT_BYTES, blocking, read_text, reject_leaf_symlink, write_atomically};
use crate::paths;

/// Line numbers shown for an ambiguous match before the list is truncated.
const MATCH_SAMPLE: usize = 10;

#[derive(Debug, Deserialize)]
struct EditArgs {
    path: String,
    edits: Vec<EditEntry>,
}

#[derive(Debug, Deserialize)]
struct EditEntry {
    old_text: String,
    new_text: String,
    #[serde(default)]
    replace_all: bool,
}

#[derive(Debug)]
struct Replacement {
    /// Index of the edit that produced this replacement.
    edit: usize,
    start: usize,
    end: usize,
}

#[derive(Debug, Default)]
pub struct EditFileTool;

impl BuiltinTool for EditFileTool {
    const META: ToolMetadata = ToolMetadata {
        name: "edit_file",
        label: "Edit",
        action: Some(&ToolAction::Edit),
        guidance: Some((30, "Exact-text edit")),
        log_name: true,
    };
}

#[async_trait]
impl Tool for EditFileTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Make one or more exact-text replacements in one file in a single \
                          atomic write. Every edit is matched against the original text; each \
                          old_text must match exactly once unless its own replace_all is set. \
                          Overlapping edits fail and nothing is written."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "File path, absolute or relative to the launch directory" },
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "description": "Replacements, all located in the original file",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": { "type": "string", "description": "Exact text to replace, including indentation" },
                                "new_text": { "type": "string", "description": "Replacement text" },
                                "replace_all": { "type": "boolean", "description": "Replace every occurrence of this old_text (default false)" }
                            },
                            "required": ["old_text", "new_text"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["path", "edits"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Mutating
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: EditArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;

        if args.edits.is_empty() {
            return Err(ToolError::InvalidArguments(
                "edits must contain at least one edit".to_owned(),
            ));
        }

        let path = paths::resolve(&ctx.launch_dir, &args.path);
        let project_root = ctx.project_root.clone();
        let scope = paths::PathScope::from_context(ctx);
        let facts = scope.facts(vec![scope.file(&path)]);

        // The read and the write are blocking filesystem work, so they run off
        // the runtime and a cancelled call reports as indeterminate instead of
        // pinning a worker thread.
        blocking(move || edit(&path, &project_root, args, facts)).await
    }
}

fn edit(
    path: &Path,
    project_root: &Path,
    args: EditArgs,
    mut facts: ToolDisplayFacts,
) -> Result<ToolOutput, ToolError> {
    reject_leaf_symlink(path).map_err(ToolError::Failed)?;

    let original = read_text(path).map_err(ToolError::Failed)?;
    let mut replacements = Vec::new();
    let mut size_delta: i128 = 0;

    for (index, edit) in args.edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            return Err(ToolError::InvalidArguments(format!(
                "edits[{index}]: old_text must not be empty; use write_file to create a file"
            )));
        }

        let old_len = i128::try_from(edit.old_text.len()).unwrap_or(i128::MAX);
        let new_len = i128::try_from(edit.new_text.len()).unwrap_or(i128::MAX);

        if edit.replace_all {
            let mut count = 0_usize;
            let mut previous: Option<usize> = None;
            let mut overlapping = false;

            for start in match_positions(&original, &edit.old_text) {
                if let Some(previous) = previous
                    && start < previous.saturating_add(edit.old_text.len())
                {
                    overlapping = true;
                }
                previous = Some(start);
                count += 1;
            }

            if count == 0 {
                return Err(no_match(index, path, project_root));
            }

            if overlapping {
                return Err(overlap_replace_all(index, path, project_root));
            }

            size_delta = size_delta.saturating_add(
                i128::try_from(count)
                    .unwrap_or(i128::MAX)
                    .saturating_mul(new_len.saturating_sub(old_len)),
            );

            continue;
        }

        let mut count = 0_usize;
        let mut sample = Vec::with_capacity(MATCH_SAMPLE);

        for start in match_positions(&original, &edit.old_text) {
            if sample.len() < MATCH_SAMPLE {
                sample.push(start);
            }
            count += 1;
        }

        if count == 0 {
            return Err(no_match(index, path, project_root));
        }

        if count > 1 {
            let lines = line_numbers(&original, &sample);
            let shown = lines
                .iter()
                .map(usize::to_string)
                .collect::<Vec<_>>()
                .join(", ");
            let more = count.saturating_sub(sample.len());
            let suffix = if more > 0 {
                format!(", ... and {more} more")
            } else {
                String::new()
            };

            return Err(ToolError::Failed(format!(
                "edits[{index}]: old_text matches {count} times in {} (lines {shown}{suffix}); \
                 add more context or set replace_all",
                paths::display(path, project_root)
            )));
        }

        let start = sample[0];
        replacements.push(Replacement {
            edit: index,
            start,
            end: start.saturating_add(edit.old_text.len()),
        });
        size_delta = size_delta.saturating_add(new_len.saturating_sub(old_len));
    }

    let updated_len = i128::try_from(original.len())
        .unwrap_or(i128::MAX)
        .saturating_add(size_delta);
    let limit = i128::from(MAX_TEXT_BYTES);

    if updated_len > limit {
        let shown = u128::try_from(updated_len).unwrap_or(u128::MAX);

        return Err(ToolError::Failed(format!(
            "edits would expand {} to {shown} bytes; editing a whole file is limited to \
             {MAX_TEXT_BYTES} bytes",
            paths::display(path, project_root)
        )));
    }

    for (index, edit) in args.edits.iter().enumerate() {
        if !edit.replace_all {
            continue;
        }

        for start in match_positions(&original, &edit.old_text) {
            replacements.push(Replacement {
                edit: index,
                start,
                end: start.saturating_add(edit.old_text.len()),
            });
        }
    }

    replacements.sort_by_key(|replacement| replacement.start);

    for pair in replacements.windows(2) {
        if pair[1].start < pair[0].end {
            return Err(ToolError::Failed(format!(
                "edits[{}]: the replacement range overlaps edits[{}]; nothing was written",
                pair[1].edit, pair[0].edit
            )));
        }
    }

    let replacement_count = replacements.len();
    let mut updated = String::with_capacity(usize::try_from(updated_len).unwrap_or(original.len()));
    let mut cursor = 0;

    for replacement in &replacements {
        updated.push_str(&original[cursor..replacement.start]);
        updated.push_str(&args.edits[replacement.edit].new_text);
        cursor = replacement.end;
    }

    updated.push_str(&original[cursor..]);

    write_atomically(path, &updated, false)
        .map_err(|error| ToolError::Failed(error.to_string()))?;

    let edit_count = args.edits.len();
    let (additions, deletions) = line_deltas(&original, &updated);
    if let Some(file) = facts.files.first_mut() {
        file.additions = Some(additions);
        file.deletions = Some(deletions);
    }

    Ok(ToolOutput {
        content: format!(
            "applied {edit_count} edit{} ({replacement_count} replacement{}) in {} \
                 ({} bytes)",
            if edit_count == 1 { "" } else { "s" },
            if replacement_count == 1 { "" } else { "s" },
            paths::display(path, project_root),
            updated.len()
        ),
        truncated: false,
        metadata: Some(json!({
            "path": path.display().to_string(),
            "edits": edit_count,
            "replacements": replacement_count,
            "bytes": updated.len(),
        })),
        images: Vec::new(),
        facts: Some(facts),
    })
}

/// Every start position where `needle` matches, including overlapping matches.
///
/// `str::match_indices` only reports non-overlapping matches, which would hide
/// an ambiguous `old_text` such as `aa` in `aaa`.
fn match_positions<'a>(haystack: &'a str, needle: &'a str) -> impl Iterator<Item = usize> + 'a {
    haystack
        .char_indices()
        .map(|(index, _)| index)
        .filter(move |index| haystack[*index..].starts_with(needle))
}

fn overlap_replace_all(index: usize, path: &Path, project_root: &Path) -> ToolError {
    ToolError::Failed(format!(
        "edits[{index}]: old_text has overlapping matches in {}; replace_all would \
         have ambiguous semantics, so nothing was written. Use a longer, \
         non-overlapping match",
        paths::display(path, project_root)
    ))
}

fn no_match(index: usize, path: &Path, project_root: &Path) -> ToolError {
    ToolError::Failed(format!(
        "edits[{index}]: no exact match for old_text in {}",
        paths::display(path, project_root)
    ))
}

/// Line numbers for ascending match offsets in one scan of the original text.
fn line_numbers(text: &str, indices: &[usize]) -> Vec<usize> {
    let mut line = 1_usize;
    let mut scanned = 0_usize;

    indices
        .iter()
        .map(|&index| {
            line += text[scanned..index]
                .bytes()
                .filter(|byte| *byte == b'\n')
                .count();
            scanned = index;

            line
        })
        .collect()
}

/// Actual added and deleted line counts between two versions of one file.
fn line_deltas(original: &str, updated: &str) -> (u32, u32) {
    let patch = diffy::create_patch(original, updated);
    let mut additions = 0_u32;
    let mut deletions = 0_u32;

    for hunk in patch.hunks() {
        for line in hunk.lines() {
            match line {
                diffy::Line::Insert(_) => additions = additions.saturating_add(1),
                diffy::Line::Delete(_) => deletions = deletions.saturating_add(1),
                diffy::Line::Context(_) => {}
            }
        }
    }

    (additions, deletions)
}
