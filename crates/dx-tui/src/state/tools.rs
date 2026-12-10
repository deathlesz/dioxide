use std::time::Instant;

use dx_core::codemode::AuditCall;
use dx_core::event::AgentEvent;
use dx_core::tool::{ToolStatus, truncate_output};

use super::{
    AppState, CardPlacement, Entry, TOOL_PROGRESS_CAP, ToolPreview, ToolRun, ToolRunResult,
    friendly_tool_name, preview_from_result, question_entry, status_label,
};

/// Tool calls that have started and not finished, in dispatch order.
#[derive(Debug, Clone, Default)]
pub struct ToolRuns {
    pub runs: Vec<ToolRun>,
    pub(crate) index: std::collections::HashMap<String, usize>,
    nested: std::collections::HashMap<String, Vec<NestedRow>>,
    /// Dispatch counter behind [`CardPlacement::seq`].
    pub(crate) next_card_seq: u64,
}

impl ToolRuns {
    /// Placement for a card dispatched now: after everything committed so far.
    pub(crate) fn next_placement(&mut self, anchor: usize) -> CardPlacement {
        let placement = CardPlacement {
            anchor,
            seq: self.next_card_seq,
        };

        self.next_card_seq = self.next_card_seq.wrapping_add(1);

        placement
    }

    /// A call started: its live card appears at `anchor` and grows with progress.
    ///
    /// One id is one call. A second start for an id still in flight would orphan
    /// the card already tracking it, so the run that got there first wins.
    pub(crate) fn start(
        &mut self,
        call_id: String,
        tool: String,
        arguments: serde_json::Value,
        anchor: usize,
    ) {
        if self.index.contains_key(&call_id) {
            return;
        }

        let title = super::tool_title(&tool, &arguments);
        let preview = super::tool_preview(&tool, &arguments);
        let placement = self.next_placement(anchor);
        let run = ToolRun {
            call_id: call_id.clone(),
            tool,
            title,
            preview,
            arguments,
            started: Instant::now(),
            progress: String::new(),
            truncated: false,
            generation: 0,
            process_id: None,
            result: None,
            placement,
        };

        self.index.insert(call_id, self.runs.len());
        self.runs.push(run);
    }

    /// Grow the live card of a call that is still running.
    ///
    /// A nested call has no card of its own: its bytes grow the row under the
    /// parent, which is where the model's audit will land anyway.
    pub(crate) fn record_progress(&mut self, call_id: &str, chunk: &str, truncated: bool) {
        if let Some(index) = self.index.get(call_id).copied() {
            let run = &mut self.runs[index];

            if run.progress.len() < TOOL_PROGRESS_CAP {
                let room = TOOL_PROGRESS_CAP - run.progress.len();
                let mut take = chunk.len().min(room);

                // Never split a character: the reporter hands over arbitrary
                // byte chunks.
                while take > 0 && !chunk.is_char_boundary(take) {
                    take -= 1;
                }

                run.progress.push_str(&chunk[..take]);
            }

            run.truncated |= truncated;
            run.generation = run.generation.wrapping_add(1);

            return;
        }

        let mut owner = None;

        for (parent, calls) in &mut self.nested {
            let Some(row) = calls.iter_mut().find(|row| row.id == call_id) else {
                continue;
            };

            if row.progress.len() < TOOL_PROGRESS_CAP {
                let room = TOOL_PROGRESS_CAP - row.progress.len();
                let mut take = chunk.len().min(room);

                while take > 0 && !chunk.is_char_boundary(take) {
                    take -= 1;
                }

                row.progress.push_str(&chunk[..take]);
            }

            owner = Some(parent.clone());

            break;
        }

        if let Some(parent) = owner
            && let Some(&index) = self.index.get(&parent)
            && let Some(calls) = self.nested.get(&parent)
        {
            let run = &mut self.runs[index];
            run.preview = audit_preview(calls);
            run.generation = run.generation.wrapping_add(1);
        }
    }

    pub(crate) fn take(&mut self, call_id: &str) -> Option<ToolRun> {
        let index = self.index.remove(call_id)?;

        Some(self.remove_at(index))
    }

    pub(crate) fn remove_at(&mut self, index: usize) -> ToolRun {
        let run = self.runs.remove(index);
        self.nested.remove(&run.call_id);

        // Removing shifts every later index; rebuild the lookup.
        self.reindex();

        run
    }

    /// A turn boundary commits finished calls but keeps a background process
    /// card live; its exit is not tied to the turn that started it.
    pub(crate) fn retain_processes(&mut self) {
        self.runs.retain(|run| run.process_id.is_some());
        self.nested.clear();
        self.reindex();
    }

    pub(crate) fn clear(&mut self) {
        self.runs.clear();
        self.index.clear();
        self.nested.clear();
    }

    pub(crate) fn apply_nested(&mut self, event: &AgentEvent) -> bool {
        let (parent, id, tool, args, result) = match event {
            AgentEvent::ToolCallStarted {
                parent_call_id: Some(parent),
                call_id,
                tool,
                arguments,
            } => (parent, call_id, tool, Some(arguments), None),
            AgentEvent::ToolResult {
                parent_call_id: Some(parent),
                call_id,
                tool,
                nested_arguments,
                status,
                content,
                truncated,
                ..
            } => (
                parent,
                call_id,
                tool,
                nested_arguments.as_ref(),
                Some((*status, content.as_str(), *truncated)),
            ),
            _ => return false,
        };
        let Some(&index) = self.index.get(parent) else {
            return true;
        };
        let calls = self.nested.entry(parent.clone()).or_default();
        let row = if let Some(position) = calls.iter().position(|row| row.id == *id) {
            &mut calls[position]
        } else {
            calls.push(NestedRow {
                id: id.clone(),
                tool: tool.clone(),
                args: None,
                outcome: None,
                progress: String::new(),
            });
            calls.last_mut().expect("inserted nested row")
        };
        if let Some(args) = args {
            row.args = Some(args.to_string());
        }
        if let Some((status, content, truncated)) = result {
            row.outcome = Some((status, content.to_owned(), truncated));
        }
        let run = &mut self.runs[index];
        run.preview = audit_preview(calls);
        run.generation = run.generation.wrapping_add(1);
        true
    }

    pub(crate) fn seed_nested(&mut self, parent: &str, audit: Vec<AuditCall>) {
        if !audit.is_empty()
            && let Some(&index) = self.index.get(parent)
        {
            let calls = audit.iter().map(NestedRow::from).collect::<Vec<_>>();
            self.runs[index].preview = audit_preview(&calls);
            self.nested.insert(parent.to_owned(), calls);
        }
    }

    fn reindex(&mut self) {
        self.index.clear();

        for (position, run) in self.runs.iter().enumerate() {
            self.index.insert(run.call_id.clone(), position);
        }
    }
}

#[derive(Debug, Clone)]
struct NestedRow {
    id: String,
    tool: String,
    args: Option<String>,
    outcome: Option<(ToolStatus, String, bool)>,
    /// Display-only bytes streamed while this nested call runs.
    progress: String,
}

impl From<&AuditCall> for NestedRow {
    fn from(audit: &AuditCall) -> Self {
        Self {
            id: audit.call.id.as_str().to_owned(),
            tool: audit.call.name.clone(),
            args: Some(audit.call.arguments.to_string()),
            outcome: (!audit.pending).then(|| {
                (
                    audit.result.status,
                    audit.result.content.clone(),
                    audit.result.truncated,
                )
            }),
            progress: String::new(),
        }
    }
}

pub(super) fn restored_audit_preview(audit: &[AuditCall]) -> ToolPreview {
    audit_preview(&audit.iter().map(NestedRow::from).collect::<Vec<_>>())
}

fn audit_preview(calls: &[NestedRow]) -> ToolPreview {
    use std::fmt::Write as _;

    let mut text = String::new();
    for child in calls {
        let status = child.outcome.as_ref().map_or_else(
            || "pending".to_owned(),
            |(status, ..)| status_label(*status),
        );
        let safe = |text: &str| {
            text.chars()
                .map(|ch| {
                    if ch.is_control() && ch != '\n' {
                        '�'
                    } else {
                        ch
                    }
                })
                .collect::<String>()
        };
        let _ = writeln!(text, "  · {}: {status}", safe(&child.tool));
        if let Some(args) = &child.args {
            let (args, _) = truncate_output(safe(args), dx_core::codemode::ARGUMENT_LIMIT);
            let _ = writeln!(text, "    args: {args}");
        }
        if let Some((_, content, truncated)) = &child.outcome {
            let (content, clipped) =
                truncate_output(safe(content), dx_core::codemode::OUTPUT_LIMIT);
            let _ = writeln!(
                text,
                "    result{}: {content}",
                if *truncated || clipped {
                    " (truncated)"
                } else {
                    ""
                }
            );
        } else if !child.progress.is_empty() {
            // A running nested call shows what it has produced so far; the
            // capped row is display-only and the result replaces it.
            let (progress, clipped) =
                truncate_output(safe(&child.progress), dx_core::codemode::OUTPUT_LIMIT);
            let _ = writeln!(
                text,
                "    progress{}: {progress}",
                if clipped { " (truncated)" } else { "" }
            );
        }
    }
    ToolPreview {
        text,
        kind: super::PreviewKind::Audit,
        language: None,
    }
}

impl AppState {
    /// Placement for a card dispatched now: after everything committed so far.
    pub(super) fn next_card_placement(&mut self) -> CardPlacement {
        self.tools.next_placement(self.transcript.entries.len())
    }

    /// A tool call started: the live card appears now and grows with progress.
    pub(super) fn start_tool_call(
        &mut self,
        call_id: String,
        tool: String,
        arguments: serde_json::Value,
    ) {
        self.commit_reasoning();
        self.set_status(format!("running {}", friendly_tool_name(&tool)));
        self.push_tool_run(call_id, tool, arguments);
    }

    fn push_tool_run(&mut self, call_id: String, tool: String, arguments: serde_json::Value) {
        let anchor = self.transcript.entries.len();

        self.tools.start(call_id, tool, arguments, anchor);
    }

    pub(super) fn record_tool_progress(&mut self, call_id: &str, chunk: &str, truncated: bool) {
        self.tools.record_progress(call_id, chunk, truncated);
    }

    pub(super) fn take_tool_run(&mut self, call_id: &str) -> Option<ToolRun> {
        self.tools.take(call_id)
    }

    pub(super) fn remove_tool_run_at(&mut self, index: usize) -> ToolRun {
        self.tools.remove_at(index)
    }

    pub(super) fn retain_process_tool_runs(&mut self) {
        self.tools.retain_processes();
    }

    pub(super) fn clear_tool_runs(&mut self) {
        self.tools.clear();
    }
}

/// A finished tool call, as the frontend receives it.
pub(super) struct ToolOutcome {
    pub(super) call_id: String,
    pub(super) tool: String,
    pub(super) status: ToolStatus,
    pub(super) content: String,
    pub(super) truncated: bool,
    pub(super) process_id: Option<String>,
    pub(super) images: Vec<dx_core::content::ImageInput>,
}

impl AppState {
    /// A tool call finished: either it commits as a card now, or it keeps a
    /// live card because a background process owns the rest of its output.
    pub(super) fn tool_result(&mut self, outcome: ToolOutcome) {
        let ToolOutcome {
            call_id,
            tool,
            status,
            content,
            truncated,
            process_id,
            images,
        } = outcome;

        self.commit_reasoning();

        if tool == "ask_user_question" {
            let run = self.take_tool_run(&call_id);
            self.transcript
                .entries
                .push(question_entry(call_id, status, &content, run));
            return;
        }

        // A background Bash result only says the process started. Keep
        // its live card until the process exits so later output binds
        // to it instead of creating a second card. Every other result,
        // including `process_status`, `process_output`, `process_wait`,
        // and `process_stop` (which also carry a process id), is an
        // ordinary call and commits like one.
        if tool == "bash"
            && let Some(process_id) = process_id
            && let Some(run) = self
                .tools
                .runs
                .iter_mut()
                .find(|run| run.call_id == call_id)
        {
            run.process_id = Some(process_id.clone());
            run.result = Some(ToolRunResult {
                status: status_label(status),
                content,
                truncated,
            });

            if let Some(buffer) = self.processes.buffers.get(&process_id) {
                run.progress = buffer.text.clone();
                run.truncated |= buffer.truncated;
            }

            run.generation = run.generation.wrapping_add(1);

            // A fast process can exit before this result reaches the
            // frontend. Commit now rather than leaving a live card
            // that will never receive another event.
            if self.processes.exits.remove(&process_id).is_some() {
                self.commit_process_run(&process_id);
            }

            return;
        }

        let start = self.take_tool_run(&call_id);

        // A result with no matching start event has no dispatch
        // position, so it belongs where it arrived.
        let placement = start
            .as_ref()
            .map(|start| start.placement)
            .unwrap_or_else(|| self.next_card_placement());

        // A steer, a board post, and a landing carry text a person wrote or
        // wants to read, so each is drawn as a card instead of a one-line tool
        // row.
        if let Some(card) = call_card(
            &tool,
            start.as_ref().map(|start| &start.arguments),
            status,
            &content,
            placement,
        ) {
            self.transcript.entries.push(card);

            return;
        }

        // A successful plan is a document, not a tool card: the plan
        // text from the call's own arguments renders as one block.
        if tool == "present_plan" && status == ToolStatus::Ok {
            let body = start
                .as_ref()
                .and_then(|start| start.arguments.get("plan"))
                .and_then(serde_json::Value::as_str);

            if let Some(body) = body {
                self.transcript.entries.push(Entry::Plan {
                    body: body.to_owned(),
                    mode: self.header.mode,
                    placement,
                });
                self.set_status("plan presented".to_owned());

                // Display the proposal now, but don't offer actions until
                // the turn settles. An early submission would be queued
                // behind the very turn that presented the plan.
                if self.header.mode == dx_core::policy::Mode::Plan {
                    self.overlays.pending_plan = Some(body.to_owned());
                }

                return;
            }
        }

        let preview = start
            .as_ref()
            .map(|start| {
                preview_from_result(&tool, &start.arguments, &start.preview, status, &content)
            })
            .unwrap_or_default();

        self.transcript.entries.push(Entry::Tool {
            call_id,
            name: tool,
            status: status_label(status),
            content,
            truncated,
            title: start
                .as_ref()
                .map(|start| start.title.clone())
                .unwrap_or_default(),
            preview,
            duration: start.map(|start| start.started.elapsed()),
            placement,
            images,
        });
    }

    /// A skill loaded on explicit user request gets the same card the `skill`
    /// tool returns, so every activation path renders one way.
    pub(super) fn skill_loaded(&mut self, name: String, content: String, truncated: bool) {
        self.commit_reasoning();
        let placement = self.next_card_placement();

        self.transcript.entries.push(Entry::Tool {
            call_id: format!("skill:{name}"),
            name: "skill".to_owned(),
            status: "ok".to_owned(),
            content,
            truncated,
            title: name.clone(),
            preview: ToolPreview::default(),
            duration: None,
            placement,
            images: Vec::new(),
        });

        if !self.busy {
            self.set_status(format!("skill {name} loaded"));
        }
    }
}

/// The card a call reads as, when its own text is what a person wants to read
/// rather than the tool's one-line row.
///
/// The live path and the restored journal path share this, so a resume draws the
/// same cards the session showed. `placement` is where the card belongs: two
/// parallel messages keep their dispatch order the way two tool cards do.
pub(super) fn call_card(
    tool: &str,
    arguments: Option<&serde_json::Value>,
    status: ToolStatus,
    content: &str,
    placement: CardPlacement,
) -> Option<Entry> {
    let (heading, body) = match tool {
        // A steer is a message to one member, so it reads the way a message
        // to that member does. The argument is `message`: the model that
        // posted one always sent it under that name.
        "agent_steer" => {
            let target = arguments
                .and_then(super::member_address)
                .unwrap_or_else(|| "member".to_owned());
            let mut body = argument_text(arguments, "message");

            // A refused steer never reaches the member, so the tool's own
            // text is the only thing that says why.
            if status != ToolStatus::Ok {
                push_paragraph(&mut body, content);
            }

            (heading_with_status(format!("→ @{target}"), status), body)
        }
        "board_post" => {
            let mut body = argument_text(arguments, "text");
            let mut heading = "Post".to_owned();

            if status == ToolStatus::Ok {
                // The receipt is the one thing the post itself does not say.
                if let Some(id) = posted_id(content) {
                    heading = format!("Post #{id}");
                }

                if argument_flag(arguments, "done") {
                    heading.push_str(" · done");
                }

                // A delivery the runtime refused is reported under the
                // receipt, and the heading cannot show it.
                if let Some((_, undelivered)) = content.split_once('\n') {
                    push_paragraph(&mut body, undelivered);
                }
            } else {
                push_paragraph(&mut body, content);
            }

            (heading_with_status(heading, status), body)
        }
        // A landing reads as what it says it does, then the report the member
        // posted with it, then the commit and diffstat the runtime reported. A
        // refused call keeps the arguments and adds the refusal under them, as
        // the other cards do.
        "swarm_land" => {
            let mut body = argument_text(arguments, "summary");

            push_paragraph(&mut body, &argument_text(arguments, "report"));
            push_paragraph(&mut body, content);

            (heading_with_status("Land".to_owned(), status), body)
        }
        _ => return None,
    };

    Some(Entry::MemberCard {
        heading,
        body,
        placement,
    })
}

/// A heading with the call's status appended when it did not succeed: a refused
/// call never did what its heading says, so the heading has to say so.
fn heading_with_status(heading: String, status: ToolStatus) -> String {
    match status {
        ToolStatus::Ok => heading,
        other => format!("{heading} · {}", status_label(other)),
    }
}

/// One string argument of a call, empty when the call carried none.
fn argument_text(arguments: Option<&serde_json::Value>, key: &str) -> String {
    arguments
        .and_then(|arguments| arguments.get(key))
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .to_owned()
}

/// One boolean argument of a call, `false` when the call carried none.
fn argument_flag(arguments: Option<&serde_json::Value>, key: &str) -> bool {
    arguments
        .and_then(|arguments| arguments.get(key))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

/// Put `text` under `body` as its own paragraph, trimmed, and skipped when there
/// is nothing to say.
fn push_paragraph(body: &mut String, text: &str) {
    let text = text.trim();

    if text.is_empty() {
        return;
    }

    if !body.trim().is_empty() {
        body.push_str("\n\n");
    }

    body.push_str(text);
}

/// The post id a successful `board_post` reports: `posted #12, mentioning
/// @coordinator.` or `posted #12 with no mention: …`.
fn posted_id(content: &str) -> Option<&str> {
    let rest = content.trim_start().strip_prefix("posted #")?;
    let end = rest
        .find(|character: char| !character.is_ascii_digit())
        .unwrap_or(rest.len());

    (end > 0).then(|| &rest[..end])
}
