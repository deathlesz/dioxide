use std::time::Instant;

use dx_core::codemode::AuditCall;
use dx_core::event::{AgentEvent, EventIdentity, ScopedCallId};
use dx_core::tool::{ToolStatus, truncate_output};

use super::{
    AppState, CardPlacement, Entry, TOOL_PROGRESS_CAP, ToolPreview, ToolRun, ToolRunResult,
    friendly_tool_name, preview_from_result, question_entry, status_label,
};

/// Tool calls that have started and not finished, in dispatch order.
#[derive(Debug, Clone, Default)]
pub struct ToolRuns {
    pub runs: Vec<ToolRun>,
    index: std::collections::HashMap<CallKey, usize>,
    nested: std::collections::HashMap<CallKey, Vec<NestedRow>>,
    /// Running calls restored from a journal have no measured start time.
    unknown_starts: std::collections::HashSet<CallKey>,
    /// Dispatch counter behind [`CardPlacement::seq`].
    pub(crate) next_card_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum CallKey {
    Raw(String),
    Scoped(ScopedCallId),
}

struct StartSpec {
    anchor: usize,
    placement: Option<CardPlacement>,
    known_start: bool,
}

impl CallKey {
    fn scoped(scope: Option<&ScopedCallId>, raw: &str) -> Self {
        match scope {
            Some(scope) => Self::Scoped(scope.clone()),
            None => Self::Raw(raw.to_owned()),
        }
    }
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
        self.start_with(
            None,
            call_id,
            tool,
            arguments,
            StartSpec {
                anchor,
                placement: None,
                known_start: true,
            },
        );
    }

    /// A scoped call started; its identity keeps a reused provider call id in
    /// another turn or view from colliding with this run.
    pub(crate) fn start_scoped(
        &mut self,
        scope: ScopedCallId,
        call_id: String,
        tool: String,
        arguments: serde_json::Value,
        anchor: usize,
    ) {
        self.start_with(
            Some(scope),
            call_id,
            tool,
            arguments,
            StartSpec {
                anchor,
                placement: None,
                known_start: true,
            },
        );
    }

    /// Seed a running call restored from a journal at its dispatch placement.
    pub(crate) fn start_restored(
        &mut self,
        scope: Option<ScopedCallId>,
        call_id: String,
        tool: String,
        arguments: serde_json::Value,
        placement: CardPlacement,
    ) {
        let anchor = placement.anchor;
        self.start_with(
            scope,
            call_id,
            tool,
            arguments,
            StartSpec {
                anchor,
                placement: Some(placement),
                known_start: false,
            },
        );
    }

    fn start_with(
        &mut self,
        scope: Option<ScopedCallId>,
        call_id: String,
        tool: String,
        arguments: serde_json::Value,
        spec: StartSpec,
    ) {
        let StartSpec {
            anchor,
            placement,
            known_start,
        } = spec;
        let key = CallKey::scoped(scope.as_ref(), &call_id);
        if self.index.contains_key(&key) {
            return;
        }

        let title = super::tool_title(&tool, &arguments);
        let preview = super::tool_preview(&tool, &arguments);
        let placement = placement.unwrap_or_else(|| self.next_placement(anchor));
        let run = ToolRun {
            call_id: call_id.clone(),
            scope,
            tool,
            title,
            preview,
            arguments,
            started: Instant::now(),
            progress: String::new(),
            progress_bytes: 0,
            truncated: false,
            generation: 0,
            process_id: None,
            result: None,
            facts: None,
            placement,
        };

        if known_start {
            self.unknown_starts.remove(&key);
        } else {
            self.unknown_starts.insert(key.clone());
        }
        self.index.insert(key, self.runs.len());
        self.runs.push(run);
    }

    /// Whether a live run's start event gave a measured start time.
    pub(crate) fn has_known_start(&self, run: &ToolRun) -> bool {
        !self
            .unknown_starts
            .contains(&CallKey::scoped(run.scope.as_ref(), &run.call_id))
    }

    /// Whether the start event for this call measured a start time; results
    /// for a call without a matching start do not fabricate a duration.
    pub(crate) fn known_start_for(&self, scope: Option<&ScopedCallId>, call_id: &str) -> bool {
        let Some(index) = self.locate(scope, call_id) else {
            return false;
        };
        self.has_known_start(&self.runs[index])
    }

    pub(crate) fn contains_raw(&self, call_id: &str) -> bool {
        self.index.contains_key(&CallKey::Raw(call_id.to_owned()))
    }

    fn locate(&self, scope: Option<&ScopedCallId>, call_id: &str) -> Option<usize> {
        let key = CallKey::scoped(scope, call_id);
        if let Some(index) = self.index.get(&key) {
            return Some(*index);
        }
        if scope.is_some() {
            return None;
        }
        if let Some(index) = self.runs.iter().position(|run| run.call_id == call_id) {
            return Some(index);
        }
        let mut matches = self
            .runs
            .iter()
            .enumerate()
            .filter(|(_, run)| run.call_id == call_id);
        let first = matches.next()?.0;

        matches.next().is_none().then_some(first)
    }

    /// Grow the live card of a call that is still running.
    ///
    /// A nested call has no card of its own: its bytes grow the row under the
    /// parent, which is where the model's audit will land anyway.
    pub(crate) fn record_progress(&mut self, call_id: &str, chunk: &str, truncated: bool) {
        self.record_progress_fragment(None, call_id, chunk, truncated, None);
    }

    pub(crate) fn record_progress_scoped(
        &mut self,
        identity: Option<&EventIdentity>,
        call_id: &str,
        chunk: &str,
        truncated: bool,
    ) {
        let scope = identity.and_then(|identity| identity.call.as_ref());
        let span = identity.and_then(|identity| identity.byte_span);
        self.record_progress_fragment(scope, call_id, chunk, truncated, span);
    }

    fn record_progress_fragment(
        &mut self,
        scope: Option<&ScopedCallId>,
        call_id: &str,
        chunk: &str,
        truncated: bool,
        span: Option<(u64, u64)>,
    ) {
        if let Some(index) = self.locate(scope, call_id) {
            append_progress(&mut self.runs[index], chunk, truncated, span);

            return;
        }

        let mut owner = None;

        for (parent, calls) in &mut self.nested {
            let Some(row) = calls.iter_mut().find(|row| row.id == call_id) else {
                continue;
            };

            append_nested_progress(row, chunk, truncated, span);
            owner = Some(parent.clone());

            break;
        }

        if let Some(parent) = owner
            && let Some(&index) = self.index.get(&parent)
            && let Some(calls) = self.nested.get(&parent)
        {
            let run = &mut self.runs[index];
            let source = run.preview.source.take();
            run.preview = audit_preview(calls);
            run.preview.source = source;
            run.generation = run.generation.wrapping_add(1);
        }
    }

    pub(crate) fn take(&mut self, call_id: &str) -> Option<ToolRun> {
        let key = CallKey::Raw(call_id.to_owned());
        let index = if let Some(index) = self.index.remove(&key) {
            index
        } else {
            let mut matches = self
                .runs
                .iter()
                .enumerate()
                .filter(|(_, run)| run.call_id == call_id);
            let first = matches.next()?.0;
            if matches.next().is_some() {
                return None;
            }
            first
        };

        Some(self.remove_at(index))
    }

    pub(crate) fn take_scoped(&mut self, scope: &ScopedCallId) -> Option<ToolRun> {
        let key = CallKey::Scoped(scope.clone());
        let index = match self.index.remove(&key) {
            Some(index) => index,
            None => self
                .runs
                .iter()
                .position(|run| run.call_id == scope.call_id && run.scope.is_none())?,
        };

        Some(self.remove_at(index))
    }

    pub(crate) fn remove_at(&mut self, index: usize) -> ToolRun {
        let run = self.runs.remove(index);
        let key = CallKey::scoped(run.scope.as_ref(), run.call_id.as_str());
        self.nested.remove(&key);
        self.unknown_starts.remove(&key);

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
        self.unknown_starts
            .retain(|key| self.index.contains_key(key));
    }

    pub(crate) fn clear(&mut self) {
        self.runs.clear();
        self.index.clear();
        self.nested.clear();
        self.unknown_starts.clear();
    }

    pub(crate) fn apply_nested(&mut self, event: &AgentEvent) -> bool {
        self.apply_nested_identified(event, None)
    }

    pub(crate) fn apply_nested_identified(
        &mut self,
        event: &AgentEvent,
        identity: Option<&EventIdentity>,
    ) -> bool {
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
        let parent_key = if let Some(call) = identity.and_then(|identity| identity.call.as_ref())
            && let (Some(parent_id), Some(parent_occurrence)) =
                (&call.parent_call_id, call.parent_occurrence)
        {
            let parent_scope =
                ScopedCallId::top_level(call.turn, parent_id.clone(), parent_occurrence);
            let key = CallKey::Scoped(parent_scope);
            if self.index.contains_key(&key) {
                key
            } else {
                CallKey::Raw(parent.clone())
            }
        } else {
            CallKey::Raw(parent.clone())
        };
        let Some(&index) = self.index.get(&parent_key) else {
            return true;
        };
        let calls = self.nested.entry(parent_key).or_default();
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
        let source = run.preview.source.take();
        run.preview = audit_preview(calls);
        run.preview.source = source;
        run.generation = run.generation.wrapping_add(1);
        true
    }

    pub(crate) fn seed_nested_scoped(
        &mut self,
        parent: Option<&ScopedCallId>,
        parent_raw: &str,
        audit: Vec<AuditCall>,
    ) {
        self.seed_nested_key(parent, parent_raw, audit);
    }

    fn seed_nested_key(
        &mut self,
        parent_scope: Option<&ScopedCallId>,
        parent_raw: &str,
        audit: Vec<AuditCall>,
    ) {
        let key = CallKey::scoped(parent_scope, parent_raw);
        let key = if self.index.contains_key(&key) {
            key
        } else {
            CallKey::Raw(parent_raw.to_owned())
        };
        if !audit.is_empty()
            && let Some(&index) = self.index.get(&key)
        {
            let calls = audit.iter().map(NestedRow::from).collect::<Vec<_>>();
            let source = self.runs[index].preview.source.take();
            self.runs[index].preview = audit_preview(&calls);
            self.runs[index].preview.source = source;
            self.nested.insert(key, calls);
        }
    }

    fn reindex(&mut self) {
        self.index.clear();

        for (position, run) in self.runs.iter().enumerate() {
            self.index
                .insert(CallKey::scoped(run.scope.as_ref(), &run.call_id), position);
        }
    }
}

fn append_progress(run: &mut ToolRun, chunk: &str, truncated: bool, span: Option<(u64, u64)>) {
    let piece = progress_suffix(run.progress_bytes, chunk, span);
    if !piece.is_empty() && run.progress.len() < TOOL_PROGRESS_CAP {
        let room = TOOL_PROGRESS_CAP - run.progress.len();
        let mut take = piece.len().min(room);
        while take > 0 && !piece.is_char_boundary(take) {
            take -= 1;
        }
        run.progress.push_str(&piece[..take]);
    }
    if let Some((_, end)) = span {
        run.progress_bytes = run.progress_bytes.max(end);
    } else {
        run.progress_bytes = run.progress_bytes.max(run.progress.len() as u64);
    }
    run.truncated |= truncated;
    run.generation = run.generation.wrapping_add(1);
}

fn append_nested_progress(
    row: &mut NestedRow,
    chunk: &str,
    truncated: bool,
    span: Option<(u64, u64)>,
) {
    let _ = truncated;
    let seen = row.progress.len() as u64;
    let piece = progress_suffix(seen, chunk, span);
    if !piece.is_empty() && row.progress.len() < TOOL_PROGRESS_CAP {
        let room = TOOL_PROGRESS_CAP - row.progress.len();
        let mut take = piece.len().min(room);
        while take > 0 && !piece.is_char_boundary(take) {
            take -= 1;
        }
        row.progress.push_str(&piece[..take]);
    }
}

fn progress_suffix(seen: u64, chunk: &str, span: Option<(u64, u64)>) -> &str {
    let Some((start, end)) = span else {
        return chunk;
    };
    if end <= seen {
        return "";
    }
    let mut skip = seen.saturating_sub(start) as usize;
    skip = skip.min(chunk.len());
    while skip < chunk.len() && !chunk.is_char_boundary(skip) {
        skip += 1;
    }
    &chunk[skip..]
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
            let (bounded, _) =
                crate::transcript::ansi::bounded_text(args, dx_core::codemode::ARGUMENT_LIMIT);
            let (args, _) = truncate_output(safe(&bounded), dx_core::codemode::ARGUMENT_LIMIT);
            let _ = writeln!(text, "    args: {args}");
        }
        if let Some((_, content, truncated)) = &child.outcome {
            let (bounded, _) =
                crate::transcript::ansi::bounded_text(content, dx_core::codemode::OUTPUT_LIMIT);
            let (content, clipped) =
                truncate_output(safe(&bounded), dx_core::codemode::OUTPUT_LIMIT);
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
            let (bounded, _) = crate::transcript::ansi::bounded_text(
                &child.progress,
                dx_core::codemode::OUTPUT_LIMIT,
            );
            let (progress, clipped) =
                truncate_output(safe(&bounded), dx_core::codemode::OUTPUT_LIMIT);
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
        source: None,
        nested: calls
            .iter()
            .map(|child| {
                let mut truncated = child
                    .outcome
                    .as_ref()
                    .is_some_and(|(_, _, truncated)| *truncated);
                let (arguments, clipped_args) = match &child.args {
                    Some(args) => {
                        let (args, clipped) = crate::transcript::ansi::bounded_text(
                            args,
                            dx_core::codemode::ARGUMENT_LIMIT,
                        );
                        (Some(args), clipped)
                    }
                    None => (None, false),
                };
                let (content, clipped_content) = match &child.outcome {
                    Some((_, content, _)) => {
                        let (content, clipped) = crate::transcript::ansi::bounded_text(
                            content,
                            dx_core::codemode::OUTPUT_LIMIT,
                        );
                        (content, clipped)
                    }
                    None => (String::new(), false),
                };
                let (progress, clipped_progress) = if child.outcome.is_none() {
                    let (progress, clipped) = crate::transcript::ansi::bounded_text(
                        &child.progress,
                        dx_core::codemode::OUTPUT_LIMIT,
                    );
                    (progress, clipped)
                } else {
                    (String::new(), false)
                };
                truncated |= clipped_args || clipped_content || clipped_progress;
                super::PreviewNestedCall {
                    id: child.id.clone(),
                    tool: child.tool.clone(),
                    arguments,
                    status: child
                        .outcome
                        .as_ref()
                        .map(|(status, ..)| status_label(*status)),
                    content,
                    truncated,
                    progress,
                }
            })
            .collect(),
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
        scope: Option<ScopedCallId>,
    ) {
        self.commit_reasoning();
        self.set_status(format!("running {}", friendly_tool_name(&tool)));
        self.push_tool_run(call_id, tool, arguments, scope);
    }

    fn push_tool_run(
        &mut self,
        call_id: String,
        tool: String,
        arguments: serde_json::Value,
        scope: Option<ScopedCallId>,
    ) {
        let anchor = self.transcript.entries.len();

        match scope {
            Some(scope) => self
                .tools
                .start_scoped(scope, call_id, tool, arguments, anchor),
            None => self.tools.start(call_id, tool, arguments, anchor),
        }
    }

    pub(super) fn record_tool_progress(&mut self, call_id: &str, chunk: &str, truncated: bool) {
        self.tools.record_progress(call_id, chunk, truncated);
    }

    pub(super) fn record_tool_progress_scoped(
        &mut self,
        identity: Option<&EventIdentity>,
        call_id: &str,
        chunk: &str,
        truncated: bool,
    ) {
        match identity {
            Some(identity) => {
                self.tools
                    .record_progress_scoped(Some(identity), call_id, chunk, truncated)
            }
            None => self.record_tool_progress(call_id, chunk, truncated),
        }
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
    pub(super) facts: Option<dx_core::tool::ToolDisplayFacts>,
    pub(super) identity: Option<EventIdentity>,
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
            facts,
            identity,
        } = outcome;
        let row_key = super::row_key_for_call(identity.as_ref(), &call_id);

        self.commit_reasoning();

        if tool == "ask_user_question" {
            let run = self.take_tool_run(&call_id);
            self.transcript
                .push_row(question_entry(call_id, status, &content, run), row_key);
            return;
        }

        // A background Bash result only says the process started. Keep
        // its live card until the process exits so later output binds
        // to it instead of creating a second card. Every other result,
        // including `process_status`, `process_output`, `process_wait`,
        // and `process_stop` (which also carry a process id), is an
        // ordinary call and commits like one.
        let background_run = if tool == "bash" {
            let target_scope = identity
                .as_ref()
                .and_then(|identity| identity.call.as_ref());
            self.tools
                .runs
                .iter()
                .position(|run| {
                    run.call_id == call_id
                        && target_scope.is_none_or(|scope| run.scope.as_ref() == Some(scope))
                })
                .or_else(|| {
                    target_scope.and_then(|_| {
                        self.tools
                            .runs
                            .iter()
                            .position(|run| run.call_id == call_id && run.scope.is_none())
                    })
                })
                .or_else(|| {
                    self.tools
                        .runs
                        .iter()
                        .position(|run| run.call_id == call_id)
                })
        } else {
            None
        };

        if tool == "bash"
            && let Some(process_id) = process_id
            && let Some(index) = background_run
        {
            let run = &mut self.tools.runs[index];
            run.process_id = Some(process_id.clone());
            run.result = Some(ToolRunResult {
                status: status_label(status),
                content,
                truncated,
            });
            run.facts = facts;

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

        let known_start = self.tools.known_start_for(
            identity
                .as_ref()
                .and_then(|identity| identity.call.as_ref()),
            &call_id,
        );
        let duration = if known_start {
            self.tools
                .runs
                .iter()
                .find(|run| {
                    run.call_id == call_id
                        && identity
                            .as_ref()
                            .and_then(|identity| identity.call.as_ref())
                            .is_none_or(|scope| run.scope.as_ref() == Some(scope))
                })
                .map(|run| run.started.elapsed())
        } else {
            None
        };
        let start = identity
            .as_ref()
            .and_then(|identity| identity.call.as_ref())
            .and_then(|scope| self.tools.take_scoped(scope))
            .or_else(|| self.take_tool_run(&call_id));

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
            Some(&call_id),
            start.as_ref().map(|start| &start.arguments),
            status,
            &content,
            placement,
        ) {
            self.transcript.push_row(card, row_key);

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
                self.transcript.push_row(
                    Entry::Plan {
                        body: body.to_owned(),
                        mode: self.header.mode,
                        placement,
                    },
                    row_key.clone(),
                );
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

        let title = start
            .as_ref()
            .map(|start| {
                crate::transcript::groups::retained_title(&tool, &start.title, &start.arguments)
            })
            .unwrap_or_default();
        let facts = crate::transcript::groups::attach_spawn_facts(
            &tool,
            start.as_ref().map(|start| &start.arguments),
            facts,
        );

        self.transcript.push_row(
            Entry::Tool {
                call_id,
                name: tool,
                status: status_label(status),
                content,
                truncated,
                title,
                preview,
                duration,
                placement,
                images,
                facts,
            },
            row_key,
        );
    }

    /// A skill loaded on explicit user request is a compact user invocation
    /// with expandable instructions, keyed by its durable occurrence.
    pub(super) fn skill_loaded(
        &mut self,
        invocation: dx_core::event::SkillInvocation,
        occurrence: dx_core::event::OccurrenceId,
        content: String,
        truncated: bool,
    ) {
        self.commit_reasoning();
        let name = invocation.name.clone();

        self.transcript.push_row(
            Entry::Skill {
                invocation,
                content,
                truncated,
            },
            Some(super::RowKey::Skill(occurrence)),
        );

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
    call_id: Option<&str>,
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
        call_id: call_id.map(str::to_owned),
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
