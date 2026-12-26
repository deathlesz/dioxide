//! Expandable tool details and child-call rows.
//!
//! Every row is derived from structured call metadata and retained output; no
//! rendered text is parsed to recover a tool, path, range or count. Row action
//! keys are produced alongside the decoration so input handling can bind hit
//! geometry to logical rows without reading cells back.

use std::collections::HashSet;
use std::time::Duration;

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use dx_core::tool::{FileFacts, ToolDisplayFacts};

use crate::state::{PreviewKind, RowKey, ToolPreview};
use crate::theme::Theme;

use super::ansi::AnsiCache;
use super::groups::{self, ActionKind};
use super::{EntryLayout, MentionSpan};

/// One committed or live call as the detail renderer sees it.
pub(crate) struct ToolCall<'a> {
    pub name: &'a str,
    pub status: &'a str,
    pub content: &'a str,
    pub truncated: bool,
    pub title: &'a str,
    pub preview: &'a ToolPreview,
    pub duration: Option<Duration>,
    pub facts: Option<&'a ToolDisplayFacts>,
    pub arguments: Option<&'a serde_json::Value>,
    pub row_key: RowKey,
}

/// Shared caches and layout inputs for one build pass.
pub(crate) struct DetailCtx<'a> {
    pub width: usize,
    pub theme: &'a Theme,
    pub spinner: &'a str,
    pub expanded: bool,
    pub open: &'a HashSet<RowKey>,
    pub ansi: &'a mut std::collections::HashMap<RowKey, AnsiCache>,
    pub highlights: &'a mut crate::markdown::HighlightCache,
    pub tick: u64,
}

struct Label {
    verb: String,
    target: Target,
    suffix: Option<String>,
}

enum Target {
    Command(String),
    Path {
        path: String,
        range: String,
        counts: Vec<(String, Color)>,
        extra: Option<String>,
    },
    Text(String),
}

fn running(call: &ToolCall<'_>) -> bool {
    call.status == "running"
}

fn failed(call: &ToolCall<'_>) -> bool {
    super::tool_failed(call.status, call.facts)
}

fn interrupted(call: &ToolCall<'_>) -> bool {
    matches!(call.status, "indeterminate" | "not executed")
}

fn glyph(call: &ToolCall<'_>, spinner: &str) -> String {
    if running(call) {
        return spinner.to_owned();
    }

    match call.status {
        "ok" if !failed(call) => "✓".to_owned(),
        "indeterminate" | "not executed" => "–".to_owned(),
        "ok" | "error" | "denied" | "input required" => "✗".to_owned(),
        _ => "?".to_owned(),
    }
}

fn glyph_style(call: &ToolCall<'_>, theme: &Theme) -> Style {
    if running(call) {
        return Style::default().fg(theme.accent);
    }
    if interrupted(call) {
        return Style::default().fg(theme.dim);
    }
    if failed(call) {
        return Style::default().fg(theme.error);
    }

    let color = match call.status {
        "ok" => theme.success,
        "denied" => theme.warning,
        "input required" => theme.accent,
        _ => theme.dim,
    };

    Style::default().fg(color)
}

fn path_from_call(call: &ToolCall<'_>) -> (String, String) {
    if let Some(facts) = call.facts
        && let Some(file) = facts.files.first()
        && !file.path.is_empty()
    {
        return (file.path.clone(), range_text(file));
    }

    (call.title.trim().to_owned(), String::new())
}

fn range_text(file: &FileFacts) -> String {
    let Some(range) = file.read_range else {
        return String::new();
    };

    if range.first_line == 0 || range.last_line < range.first_line {
        return String::new();
    }

    format!(":{}-{}", range.first_line, range.last_line)
}

fn sum_count(files: &[FileFacts], select: impl Fn(&FileFacts) -> Option<u32>) -> Option<u32> {
    let mut found = false;
    let mut total = 0u32;
    for file in files {
        if let Some(value) = select(file) {
            found = true;
            total = total.saturating_add(value);
        }
    }
    found.then_some(total)
}

fn path_counts(action: &ActionKind, call: &ToolCall<'_>, theme: &Theme) -> Vec<(String, Color)> {
    let Some(facts) = call.facts else {
        return Vec::new();
    };
    let files = &facts.files;
    let mut counts = Vec::new();

    match action {
        ActionKind::Edit => {
            if let Some(added) = sum_count(files, |file| file.additions) {
                counts.push((format!(" +{added}"), theme.diff_added));
            }
            if let Some(removed) = sum_count(files, |file| file.deletions) {
                counts.push((format!(" −{removed}"), theme.diff_removed));
            }
        }
        ActionKind::Write => {
            if let Some(lines) = sum_count(files, |file| file.written_lines) {
                counts.push((format!(" +{lines}"), theme.diff_added));
            }
        }
        _ => {}
    }

    counts
}

/// The attempted count and structured names of one spawn batch.
///
/// Producer facts are authoritative after a result; structured arguments
/// cover a live call and legacy rows without facts.
fn spawn_batch(call: &ToolCall<'_>) -> (usize, Vec<String>) {
    if let Some(facts) = call.facts {
        if let Some(count) = facts.agents {
            return (
                usize::try_from(count).unwrap_or(usize::MAX),
                facts.agent_names.to_vec(),
            );
        }

        if !facts.agent_names.is_empty() {
            return (facts.agent_names.len(), facts.agent_names.to_vec());
        }
    }

    if let Some(arguments) = call.arguments {
        let (count, names) = groups::spawn_agents_details(Some(arguments));

        if count > 0 {
            return (count, names);
        }
    }

    (groups::spawn_agents_count(call.arguments), Vec::new())
}

fn spawn_label(call: &ToolCall<'_>) -> String {
    let (total, names) = spawn_batch(call);

    if total == 1
        && let Some(name) = names.first()
    {
        return format!("@{name}");
    }

    format!("{total} agent{}", if total == 1 { "" } else { "s" })
}

fn label(call: &ToolCall<'_>, theme: &Theme) -> Label {
    let action = groups::action_kind(call.name);
    let title = call.title.trim();
    let active = running(call);
    let status = call.status;
    let neutral_interrupted = interrupted(call);

    let (verb, target, suffix) = match action {
        ActionKind::Command => {
            let command = if title.is_empty() {
                call.arguments
                    .and_then(|arguments| arguments.get("command"))
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            } else {
                title.to_owned()
            };
            let suffix = if call.name == "bash"
                && let Some(duration) = call.duration
            {
                Some(format!(" · {}", super::format_tool_duration(duration)))
            } else {
                None
            };
            if command.is_empty() {
                (
                    crate::state::friendly_tool_name(call.name).into_owned(),
                    Target::Text(String::new()),
                    suffix,
                )
            } else {
                (
                    if active { "Running" } else { "Ran" }.to_owned(),
                    Target::Command(command),
                    suffix,
                )
            }
        }
        ActionKind::Read => {
            let (path, range) = path_from_call(call);
            (
                if active { "Reading" } else { "Read" }.to_owned(),
                Target::Path {
                    path,
                    range,
                    counts: Vec::new(),
                    extra: None,
                },
                None,
            )
        }
        ActionKind::Edit => {
            let (path, range) = path_from_call(call);
            let extra = call
                .facts
                .filter(|facts| facts.files.len() > 1)
                .map(|facts| format!(" +{} files", facts.files.len() - 1));
            let patch = call.name == "apply_patch";
            let verb = if active {
                if patch { "Patching" } else { "Editing" }
            } else if !failed(call) && status == "ok" {
                if patch { "Patched" } else { "Edited" }
            } else if patch {
                "Patch failed"
            } else {
                "Edit failed"
            };
            (
                verb.to_owned(),
                Target::Path {
                    path,
                    range,
                    counts: path_counts(&action, call, theme),
                    extra,
                },
                None,
            )
        }
        ActionKind::Write => {
            let (path, range) = path_from_call(call);
            let extra = call
                .facts
                .filter(|facts| facts.files.len() > 1)
                .map(|facts| format!(" +{} files", facts.files.len() - 1));
            let verb = if active {
                "Writing"
            } else if !failed(call) && status == "ok" {
                "Wrote"
            } else {
                "Write failed"
            };
            (
                verb.to_owned(),
                Target::Path {
                    path,
                    range,
                    counts: path_counts(&action, call, theme),
                    extra,
                },
                None,
            )
        }
        ActionKind::Script => (
            if active { "Running" } else { "Ran" }.to_owned(),
            Target::Text("codemode script".to_owned()),
            None,
        ),
        ActionKind::Search => (
            if active { "Searching" } else { "Searched" }.to_owned(),
            Target::Text(if title.is_empty() {
                groups::search_detail(call.arguments, "").unwrap_or_default()
            } else {
                title.to_owned()
            }),
            None,
        ),
        ActionKind::Mcp => (
            if active { "Calling" } else { "Called" }.to_owned(),
            Target::Text(
                groups::mcp_detail(call.name)
                    .or_else(|| (!title.is_empty()).then(|| title.to_owned()))
                    .unwrap_or_else(|| call.name.to_owned()),
            ),
            None,
        ),
        ActionKind::Spawn => (
            if active { "Spawning" } else { "Spawned" }.to_owned(),
            Target::Text(spawn_label(call)),
            None,
        ),
        ActionKind::TaskCreate => (
            if active { "Creating" } else { "Created" }.to_owned(),
            Target::Text(if title.is_empty() {
                "task".to_owned()
            } else {
                title.to_owned()
            }),
            None,
        ),
        ActionKind::TaskUpdate => (
            if active { "Updating" } else { "Updated" }.to_owned(),
            Target::Text(if title.is_empty() {
                "task".to_owned()
            } else {
                title.to_owned()
            }),
            None,
        ),
        ActionKind::TaskList => (
            if active { "Listing" } else { "Listed" }.to_owned(),
            Target::Text("tasks".to_owned()),
            None,
        ),
        ActionKind::BoardRead => (
            if active { "Reading" } else { "Read" }.to_owned(),
            Target::Text(if title.is_empty() {
                "the board".to_owned()
            } else {
                title.to_owned()
            }),
            None,
        ),
        ActionKind::Skill => ("Skill".to_owned(), Target::Text(title.to_owned()), None),
        ActionKind::ProcessOutput => (
            if active { "Reading" } else { "Read" }.to_owned(),
            Target::Text(if title.is_empty() {
                "process output".to_owned()
            } else {
                title.to_owned()
            }),
            None,
        ),
        ActionKind::ProcessStatus => (
            if active { "Checking" } else { "Checked" }.to_owned(),
            Target::Text(if title.is_empty() {
                "process".to_owned()
            } else {
                title.to_owned()
            }),
            None,
        ),
        ActionKind::ProcessList => (
            if active { "Listing" } else { "Listed" }.to_owned(),
            Target::Text("processes".to_owned()),
            None,
        ),
        ActionKind::ProcessWait => (
            if active { "Waiting for" } else { "Waited for" }.to_owned(),
            Target::Text(if title.is_empty() {
                "process".to_owned()
            } else {
                title.to_owned()
            }),
            None,
        ),
        ActionKind::ProcessStop => (
            if active { "Stopping" } else { "Stopped" }.to_owned(),
            Target::Text(if title.is_empty() {
                "process".to_owned()
            } else {
                title.to_owned()
            }),
            None,
        ),
        ActionKind::AgentWait => (
            if active { "Waiting for" } else { "Waited for" }.to_owned(),
            Target::Text(if title.is_empty() {
                "agents".to_owned()
            } else {
                title.to_owned()
            }),
            None,
        ),
        ActionKind::AgentStatus => (
            if active { "Checking" } else { "Checked" }.to_owned(),
            Target::Text(if title.is_empty() {
                "agents".to_owned()
            } else {
                title.to_owned()
            }),
            None,
        ),
        ActionKind::AgentUpdate => (
            if active { "Updating" } else { "Updated" }.to_owned(),
            Target::Text(if title.is_empty() {
                "agents".to_owned()
            } else {
                title.to_owned()
            }),
            None,
        ),
        ActionKind::AgentRemove => (
            if active { "Removing" } else { "Removed" }.to_owned(),
            Target::Text(if title.is_empty() {
                "agents".to_owned()
            } else {
                title.to_owned()
            }),
            None,
        ),
        ActionKind::Unknown(name) => (
            crate::state::friendly_tool_name(&name).into_owned(),
            Target::Text(title.to_owned()),
            None,
        ),
    };

    Label {
        verb: if neutral_interrupted {
            "Interrupted".to_owned()
        } else {
            verb
        },
        target,
        suffix,
    }
}

fn count_width(counts: &[(String, Color)]) -> usize {
    counts.iter().map(|(text, _)| Span::raw(text).width()).sum()
}

fn count_spans(counts: &[(String, Color)]) -> Vec<Span<'static>> {
    counts
        .iter()
        .map(|(text, color)| Span::styled(text.clone(), Style::default().fg(*color)))
        .collect()
}

fn elide_path_left(path: &str, range: &str, max: usize) -> (String, String) {
    if max == 0 {
        return (String::new(), String::new());
    }

    let path_width = Span::raw(path).width();
    let range_w = Span::raw(range).width();

    if path_width + range_w <= max {
        return (path.to_owned(), range.to_owned());
    }

    if max <= range_w {
        return (String::new(), super::super::ui::elide(range, max));
    }

    let budget = max - range_w;
    let basename = path.rsplit('/').next().unwrap_or(path);
    let basename_width = Span::raw(basename).width();
    let ellipsis = "…/";
    let ellipsis_w = Span::raw(ellipsis).width();

    if ellipsis_w + basename_width <= budget {
        let parts = path.split('/').collect::<Vec<_>>();
        let mut tail = basename.to_owned();
        for part in parts.iter().take(parts.len().saturating_sub(1)).rev() {
            if part.is_empty() || *part == "~" {
                continue;
            }
            let candidate = format!("{part}/{tail}");
            if ellipsis_w + Span::raw(&candidate).width() <= budget {
                tail = candidate;
            } else {
                break;
            }
        }

        return (format!("{ellipsis}{tail}"), range.to_owned());
    }

    // Even the basename has to lose its beginning; keep its tail and range.
    let ellipsis = "…";
    let prefix = Span::raw(ellipsis).width();
    if budget <= prefix {
        return (ellipsis.to_owned(), range.to_owned());
    }

    let keep = budget - prefix;
    let mut used = 0usize;
    let mut tail = String::new();
    for character in basename.chars().rev() {
        let cells = super::super::ui::character_width(character);
        if used + cells > keep {
            break;
        }
        tail.insert(0, character);
        used += cells;
    }

    (format!("{ellipsis}{tail}"), range.to_owned())
}

fn target_pieces(
    target: &Target,
    expanded: bool,
    theme: &Theme,
) -> (Vec<(String, Style)>, Option<String>) {
    match target {
        Target::Command(command) => (
            vec![(
                if expanded {
                    command.clone()
                } else {
                    command.replace('\n', " ")
                },
                Style::default().fg(theme.fg),
            )],
            None,
        ),
        Target::Path {
            path,
            range,
            counts,
            extra,
        } => {
            if expanded {
                let mut pieces = vec![(path.clone(), Style::default().fg(theme.fg))];
                if !range.is_empty() {
                    pieces.push((range.clone(), Style::default().fg(theme.dim)));
                }
                for (text, color) in counts {
                    pieces.push((text.clone(), Style::default().fg(*color)));
                }
                if let Some(extra) = extra {
                    pieces.push((extra.clone(), Style::default().fg(theme.dim)));
                }
                (pieces, None)
            } else {
                let suffix = if let Some(extra) = extra {
                    let mut text = extra.clone();
                    for (count, _) in counts {
                        text.push_str(count);
                    }
                    Some(text)
                } else if counts.is_empty() {
                    None
                } else {
                    Some(String::new())
                };
                (vec![(path.clone(), Style::default().fg(theme.fg))], suffix)
            }
        }
        Target::Text(text) => (vec![(text.clone(), Style::default().fg(theme.fg))], None),
    }
}

fn truncate_spans(spans: Vec<Span<'static>>, width: usize) -> Vec<Span<'static>> {
    let width = width.max(1);
    if spans.iter().map(|span| span.width()).sum::<usize>() <= width {
        return spans;
    }

    let mut out = Vec::new();
    let mut used = 0usize;
    let mut ended = false;

    for span in spans {
        if ended {
            break;
        }
        let mut text = String::new();
        for character in span.content.chars() {
            let cells = super::super::ui::character_width(character);
            if used + cells + 1 > width {
                out.push(Span::styled(format!("{text}…"), span.style));
                ended = true;
                break;
            }
            text.push(character);
            used += cells;
        }
        if !ended && !text.is_empty() {
            out.push(Span::styled(text, span.style));
        }
    }

    out
}

fn spawn_mention(call: &ToolCall<'_>) -> Option<RowKey> {
    if groups::action_kind(call.name) != ActionKind::Spawn {
        return None;
    }

    let (total, names) = spawn_batch(call);

    (total == 1)
        .then(|| names.first().cloned())
        .flatten()
        .filter(|name| !name.is_empty())
        .map(RowKey::Agent)
}

/// Build one compact child/summary row. The caller supplies the final gutter.
pub(crate) fn summary_line(
    call: &ToolCall<'_>,
    width: usize,
    theme: &Theme,
    spinner: &str,
) -> Line<'static> {
    summary_line_with_mentions(call, width, theme, spinner).0
}

fn summary_line_with_mentions(
    call: &ToolCall<'_>,
    width: usize,
    theme: &Theme,
    spinner: &str,
) -> (Line<'static>, Vec<MentionSpan>) {
    let label = label(call, theme);
    let glyph = glyph(call, spinner);
    let glyph_style = glyph_style(call, theme);
    let fg = Style::default().fg(theme.fg);
    let dim = Style::default().fg(theme.dim);
    let width = width.max(1);

    let mut prefix = vec![Span::styled(format!("{glyph} "), glyph_style)];
    let mut prefix_width = Span::raw(glyph.as_str()).width() + 1;
    let has_target = match &label.target {
        Target::Command(command) => !command.is_empty(),
        Target::Path {
            path,
            range,
            counts,
            extra,
        } => !path.is_empty() || !range.is_empty() || !counts.is_empty() || extra.is_some(),
        Target::Text(text) => !text.is_empty(),
    };
    let has_suffix = label
        .suffix
        .as_deref()
        .is_some_and(|suffix| !suffix.is_empty());

    if !label.verb.is_empty() {
        let verb_width = Span::raw(label.verb.as_str()).width();
        if prefix_width + verb_width + usize::from(has_target || has_suffix) > width {
            let mut spans = vec![Span::styled(format!("{glyph} "), glyph_style)];
            spans.push(Span::styled(
                super::super::ui::elide(&label.verb, width.saturating_sub(prefix_width)),
                fg,
            ));
            return (Line::from(truncate_spans(spans, width)), Vec::new());
        }
        prefix.push(Span::styled(label.verb.clone(), fg));
        prefix_width += verb_width;
        if has_target || has_suffix {
            prefix.push(Span::raw(" "));
            prefix_width += 1;
        }
    }

    let suffix_width = label
        .suffix
        .as_deref()
        .map(|suffix| Span::raw(suffix).width())
        .unwrap_or(0);
    let target_available = width.saturating_sub(prefix_width + suffix_width);
    let mut mentions = Vec::new();

    let spans = match &label.target {
        Target::Command(command) => {
            let command = super::ansi::display_safe(command).replace('\n', " ");
            let available = width.saturating_sub(prefix_width + suffix_width);
            let shown = super::super::ui::elide(&command, available);
            let mut spans = prefix;
            if !shown.is_empty() {
                spans.push(Span::styled(shown, fg));
            }
            if let Some(suffix) = &label.suffix {
                spans.push(Span::styled(suffix.clone(), dim));
            }
            spans
        }
        Target::Text(text) => {
            let flat = super::ansi::display_safe(text).replace('\n', " ");
            let shown = super::super::ui::elide(&flat, target_available);
            let mut spans = prefix;
            if !shown.is_empty() {
                if let Some(row) = spawn_mention(call) {
                    let width = Span::raw(shown.as_str()).width();
                    mentions.push(MentionSpan {
                        row,
                        columns: prefix_width..prefix_width + width,
                    });
                }
                spans.push(Span::styled(shown, fg));
            }
            if let Some(suffix) = &label.suffix {
                spans.push(Span::styled(suffix.clone(), dim));
            }
            spans
        }
        Target::Path {
            path,
            range,
            counts,
            extra,
        } => {
            let counts_w = count_width(counts);
            let extra_w = extra
                .as_ref()
                .map_or(0, |text| Span::raw(text.as_str()).width());
            let path_available = width.saturating_sub(prefix_width + counts_w + extra_w);
            let safe_path = super::ansi::display_safe(path);
            let safe_range = super::ansi::display_safe(range);
            let (shown_path, shown_range) =
                elide_path_left(&safe_path, &safe_range, path_available);
            let mut spans = prefix;
            if !shown_path.is_empty() {
                spans.push(Span::styled(shown_path, fg));
            }
            if !shown_range.is_empty() {
                spans.push(Span::styled(shown_range, dim));
            }
            if let Some(extra) = extra {
                spans.push(Span::styled(extra.clone(), dim));
            }
            spans.extend(count_spans(counts));
            if let Some(suffix) = &label.suffix {
                spans.push(Span::styled(suffix.clone(), dim));
            }
            spans
        }
    };

    (Line::from(truncate_spans(spans, width)), mentions)
}

struct HeaderWriter {
    rows: Vec<Line<'static>>,
    row_mentions: Vec<Vec<MentionSpan>>,
    current_mentions: Vec<MentionSpan>,
    current: Vec<Span<'static>>,
    current_width: usize,
    base_width: usize,
    indent: String,
    indent_width: usize,
    width: usize,
}

impl HeaderWriter {
    fn new(
        prefix: Vec<Span<'static>>,
        prefix_width: usize,
        indent: String,
        indent_width: usize,
        width: usize,
    ) -> Self {
        Self {
            rows: Vec::new(),
            row_mentions: Vec::new(),
            current_mentions: Vec::new(),
            current: prefix,
            current_width: prefix_width,
            base_width: prefix_width,
            indent,
            indent_width,
            width: width.max(1),
        }
    }

    fn next_row(&mut self) {
        self.rows.push(Line::from(truncate_spans(
            std::mem::take(&mut self.current),
            self.width,
        )));
        self.row_mentions
            .push(std::mem::take(&mut self.current_mentions));
        self.current = if self.indent.is_empty() {
            Vec::new()
        } else {
            vec![Span::raw(self.indent.clone())]
        };
        self.current_width = self.indent_width;
        self.base_width = self.indent_width;
    }

    fn push_char(&mut self, character: char, style: Style) {
        if character == '\n' {
            self.next_row();
            return;
        }

        let cells = super::super::ui::character_width(character).min(self.width);
        if self.current_width > 0 && self.current_width + cells > self.width {
            self.next_row();
        }

        if let Some(last) = self.current.last_mut()
            && last.style == style
        {
            last.content.to_mut().push(character);
        } else {
            self.current
                .push(Span::styled(character.to_string(), style));
        }
        self.current_width += cells;
    }

    fn push_text(&mut self, text: &str, style: Style) {
        let mut characters = text.chars().peekable();
        while let Some(character) = characters.next() {
            if character == '\n' {
                self.next_row();
                continue;
            }
            if character.is_whitespace() {
                self.push_char(character, style);
                continue;
            }

            let mut word = character.to_string();
            while let Some(&next) = characters.peek() {
                if next.is_whitespace() {
                    break;
                }
                word.push(next);
                characters.next();
            }

            let cells = Span::raw(word.as_str()).width();
            if self.current_width > self.base_width && self.current_width + cells > self.width {
                self.next_row();
            }
            for character in word.chars() {
                self.push_char(character, style);
            }
        }
    }

    fn flush_mention(&mut self, segment: &mut Option<(usize, usize)>, key: &RowKey) {
        if let Some((start, end)) = segment.take()
            && end > start
        {
            self.current_mentions.push(MentionSpan {
                row: key.clone(),
                columns: start..end,
            });
        }
    }

    fn push_mention_text(&mut self, text: &str, style: Style, key: &RowKey) {
        let mut segment = None;

        for character in text.chars() {
            if character == '\n' {
                self.flush_mention(&mut segment, key);
                self.next_row();
                continue;
            }
            let cells = super::super::ui::character_width(character).min(self.width);
            if self.current_width > 0 && self.current_width + cells > self.width {
                self.flush_mention(&mut segment, key);
                self.next_row();
            }
            if segment.is_none() {
                segment = Some((self.current_width, self.current_width));
            }
            self.push_char(character, style);
            if let Some((_, end)) = segment.as_mut() {
                *end = self.current_width;
            }
        }
        self.flush_mention(&mut segment, key);
    }

    fn finish(mut self) -> (Vec<Line<'static>>, Vec<Vec<MentionSpan>>) {
        self.rows
            .push(Line::from(truncate_spans(self.current, self.width)));
        self.row_mentions
            .push(std::mem::take(&mut self.current_mentions));

        (self.rows, self.row_mentions)
    }
}

fn expanded_header(
    call: &ToolCall<'_>,
    ctx: &DetailCtx<'_>,
) -> (Vec<Line<'static>>, Vec<Vec<MentionSpan>>) {
    let label = label(call, ctx.theme);
    let glyph = glyph(call, ctx.spinner);
    let glyph_style = glyph_style(call, ctx.theme);
    let fg = Style::default().fg(ctx.theme.fg);
    let dim = Style::default().fg(ctx.theme.dim);
    let width = ctx.width.max(1);

    let mut prefix_spans = vec![Span::styled(format!("{glyph} "), glyph_style)];
    let mut prefix_width = Span::raw(glyph.as_str()).width() + 1;
    if !label.verb.is_empty() {
        prefix_width += Span::raw(label.verb.as_str()).width();
        prefix_spans.push(Span::styled(label.verb.clone(), fg));
        prefix_spans.push(Span::raw(" "));
        prefix_width += 1;
    }

    let indent = " ".repeat(prefix_width.min(width.saturating_sub(1)));
    let indent_width = Span::raw(indent.as_str()).width();
    let mut writer = HeaderWriter::new(prefix_spans, prefix_width, indent, indent_width, width);

    let (pieces, suffix_extra) = target_pieces(&label.target, true, ctx.theme);
    let mention_key = match &label.target {
        Target::Text(_) => spawn_mention(call),
        _ => None,
    };
    for (index, (text, style)) in pieces.into_iter().enumerate() {
        let safe = super::ansi::display_safe(&text);
        if index == 0
            && let Some(key) = &mention_key
        {
            writer.push_mention_text(&safe, style, key);
        } else {
            writer.push_text(&safe, style);
        }
    }
    if let Some(suffix) = suffix_extra {
        writer.push_text(&suffix, dim);
    }
    if let Some(suffix) = &label.suffix {
        writer.push_text(suffix, dim);
    }
    writer.finish()
}

fn body_lines_from_highlight(
    ctx: &mut DetailCtx<'_>,
    text: &str,
    language: Option<&str>,
    width: usize,
) -> Vec<Line<'static>> {
    let safe = super::ansi::display_safe(text);
    let theme = *ctx.theme;
    let rows = ctx.highlights.highlight(&safe, language, width, &theme);
    rows.into_iter().map(Line::from).collect()
}

fn body_lines_from_ansi(
    ctx: &mut DetailCtx<'_>,
    owner: &RowKey,
    cache_key: RowKey,
    text: &str,
    truncated: bool,
    width: usize,
    base_style: Style,
) -> Vec<Line<'static>> {
    let cache = ctx.ansi.entry(cache_key).or_default();
    cache.render_for(owner, ctx.tick, text, truncated, width, base_style)
}

fn plain_text_lines(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    super::text_rows(text, width.max(1), Style::default().fg(theme.fg)).collect()
}

fn metadata_lines(
    call: &ToolCall<'_>,
    ctx: &mut DetailCtx<'_>,
    width: usize,
) -> Vec<Line<'static>> {
    let Some(facts) = call.facts else {
        return Vec::new();
    };
    if facts.files.len() <= 1 {
        return Vec::new();
    }

    let fg = Style::default().fg(ctx.theme.fg);
    let mut lines = Vec::new();

    for file in &facts.files {
        let mut text = file.path.clone();
        let range = range_text(file);
        if !range.is_empty() {
            text.push_str(&range);
        }
        if let Some(added) = file.additions {
            text.push_str(&format!(" +{added}"));
        }
        if let Some(removed) = file.deletions {
            text.push_str(&format!(" −{removed}"));
        }
        if let Some(written) = file.written_lines {
            text.push_str(&format!(" +{written}"));
        }

        let safe = super::ansi::display_safe(&text);
        lines.extend(super::text_rows(&safe, width.max(1), fg).collect::<Vec<_>>());
    }

    lines
}

fn append_regular_body(
    call: &ToolCall<'_>,
    ctx: &mut DetailCtx<'_>,
    body_width: usize,
    lines: &mut Vec<Line<'static>>,
    actions: &mut Vec<Option<RowKey>>,
) {
    let theme = *ctx.theme;

    let mut push = |line: Line<'static>| {
        lines.push(line);
        actions.push(None);
    };

    for line in metadata_lines(call, ctx, body_width) {
        push(line);
    }

    let append_preview_failure = |push: &mut dyn FnMut(Line<'static>), ctx: &mut DetailCtx<'_>| {
        if !failed(call)
            || call.content.trim().is_empty()
            || call.content.trim() == call.preview.text.trim()
        {
            return;
        }
        let base = Style::default().fg(theme.dim);
        let rows = body_lines_from_ansi(
            ctx,
            &call.row_key,
            call.row_key.clone(),
            call.content,
            call.truncated,
            body_width,
            base,
        );
        for line in rows {
            push(line);
        }
    };

    if call.preview.kind == PreviewKind::Diff && !call.preview.text.trim().is_empty() {
        for line in super::diff_preview_lines(
            &super::ansi::display_safe(&call.preview.text),
            body_width,
            &theme,
        ) {
            push(line);
        }
        append_preview_failure(&mut push, ctx);
        return;
    }

    if call.preview.kind == PreviewKind::Code && !call.preview.text.is_empty() {
        let language = call.preview.language.as_deref();
        for line in body_lines_from_highlight(ctx, &call.preview.text, language, body_width) {
            push(line);
        }
        append_preview_failure(&mut push, ctx);
        return;
    }

    if call.content.trim().is_empty() {
        return;
    }

    let shell = matches!(call.name, "bash" | "process_output" | "process_stop");
    if shell {
        let base = Style::default().fg(theme.dim);
        for line in body_lines_from_ansi(
            ctx,
            &call.row_key,
            call.row_key.clone(),
            call.content,
            call.truncated,
            body_width,
            base,
        ) {
            push(line);
        }
        return;
    }

    if call.name == "read_file" && !failed(call) {
        let path = call
            .facts
            .and_then(|facts| facts.files.first())
            .map(|file| file.path.as_str())
            .unwrap_or(call.title);
        let language = call.preview.language.as_deref().or_else(|| {
            std::path::Path::new(path)
                .extension()
                .and_then(std::ffi::OsStr::to_str)
        });
        if language.is_some() {
            for line in body_lines_from_highlight(ctx, call.content, language, body_width) {
                push(line);
            }
            return;
        }
    }

    // Ordinary output stays plain; safe ANSI controls are still parsed and
    // every non-color sequence is dropped.
    for line in body_lines_from_ansi(
        ctx,
        &call.row_key,
        call.row_key.clone(),
        call.content,
        call.truncated,
        body_width,
        Style::default().fg(theme.fg),
    ) {
        push(line);
    }
}

fn agent_names(call: &ToolCall<'_>) -> Vec<String> {
    spawn_batch(call).1
}

fn append_agent_targets(
    call: &ToolCall<'_>,
    ctx: &mut DetailCtx<'_>,
    body_width: usize,
    lines: &mut Vec<Line<'static>>,
    actions: &mut Vec<Option<RowKey>>,
) {
    let names = agent_names(call);
    let accent = Style::default().fg(ctx.theme.accent);

    for name in names {
        let text = super::ansi::display_safe(&format!("@{name}"));
        let line = super::text_rows(&text, body_width, accent)
            .next()
            .unwrap_or_else(|| Line::styled(text.clone(), accent));
        lines.push(line);
        actions.push(Some(RowKey::Agent(name)));
    }
}

fn append_codemode_details(
    call: &ToolCall<'_>,
    ctx: &mut DetailCtx<'_>,
    body_width: usize,
    lines: &mut Vec<Line<'static>>,
    actions: &mut Vec<Option<RowKey>>,
) {
    let theme = *ctx.theme;
    let dim = Style::default().fg(theme.dim);
    let fg = Style::default().fg(theme.fg);

    if let Some(source) = call.preview.source.as_deref()
        && !source.trim().is_empty()
    {
        let source_key = RowKey::Source(Box::new(call.row_key.clone()));
        let open = ctx.expanded || ctx.open.contains(&source_key);
        let count = source.lines().count();
        let marker = if open { "▾" } else { "›" };
        let title = format!(
            "{marker} Script · JavaScript · {} line{}",
            count,
            if count == 1 { "" } else { "s" }
        );
        lines.push(Line::styled(title, dim));
        actions.push(Some(source_key.clone()));

        if open {
            let source_width = body_width.saturating_sub(2).max(1);
            for mut line in body_lines_from_highlight(ctx, source, Some("javascript"), source_width)
            {
                prepend_indent(&mut line, 2);
                lines.push(line);
                actions.push(None);
            }
        }
    }

    for nested in &call.preview.nested {
        let nested_key = RowKey::Nested(Box::new(call.row_key.clone()), nested.id.clone());
        let (arguments_text, args_clipped) = match nested.arguments.as_deref() {
            Some(arguments) => {
                let (bounded, clipped_early) =
                    super::ansi::bounded_text(arguments, dx_core::codemode::ARGUMENT_LIMIT);
                let sanitized = super::ansi::display_safe(&bounded);
                let (bounded, clipped_late) =
                    super::ansi::bounded_text(&sanitized, dx_core::codemode::ARGUMENT_LIMIT);
                (Some(bounded), clipped_early || clipped_late)
            }
            None => (None, false),
        };
        let arguments: Option<serde_json::Value> = arguments_text
            .as_deref()
            .and_then(|arguments| serde_json::from_str(arguments).ok());
        let status = nested.status.as_deref().unwrap_or("running");
        let raw_content = if nested.status.is_some() {
            nested.content.as_str()
        } else {
            nested.progress.as_str()
        };
        let (bounded_content, content_clipped) =
            super::ansi::bounded_text(raw_content, dx_core::codemode::OUTPUT_LIMIT);
        let content = bounded_content.as_str();
        let nested_truncated = nested.truncated || args_clipped || content_clipped;
        let title = arguments
            .as_ref()
            .map(|arguments| crate::state::tool_title(&nested.tool, arguments))
            .unwrap_or_default();
        let preview = ToolPreview::default();
        let nested_call = ToolCall {
            name: &nested.tool,
            status,
            content,
            truncated: nested_truncated,
            title: &title,
            preview: &preview,
            duration: None,
            facts: None,
            arguments: arguments.as_ref(),
            row_key: nested_key.clone(),
        };
        let open = ctx.expanded || ctx.open.contains(&nested_key);
        let row = summary_line(&nested_call, body_width, &theme, ctx.spinner);
        lines.push(row);
        actions.push(Some(nested_key.clone()));

        if open {
            if let Some(arguments) = arguments_text.as_deref() {
                let text = format!("args: {arguments}");
                let child_width = body_width.saturating_sub(2).max(1);
                for line in plain_text_lines(&super::ansi::display_safe(&text), child_width, &theme)
                {
                    let mut row = Line::styled(line.to_string(), dim);
                    prepend_indent(&mut row, 2);
                    lines.push(row);
                    actions.push(None);
                }
                if args_clipped {
                    let mut row = Line::styled("(args truncated)", dim);
                    prepend_indent(&mut row, 2);
                    lines.push(row);
                    actions.push(None);
                }
            }
            if !content.trim().is_empty() {
                let cache_key = nested_key.clone();
                let language = arguments.as_ref().and_then(|arguments| {
                    arguments
                        .get("path")
                        .and_then(serde_json::Value::as_str)
                        .and_then(|path| {
                            std::path::Path::new(path)
                                .extension()
                                .and_then(std::ffi::OsStr::to_str)
                                .map(str::to_owned)
                        })
                });
                let child_width = body_width.saturating_sub(2).max(1);
                if !matches!(
                    nested.tool.as_str(),
                    "bash" | "process_output" | "process_stop"
                ) {
                    if let Some(language) = language.as_deref() {
                        for mut line in
                            body_lines_from_highlight(ctx, content, Some(language), child_width)
                        {
                            prepend_indent(&mut line, 2);
                            lines.push(line);
                            actions.push(None);
                        }
                    } else {
                        for mut line in body_lines_from_ansi(
                            ctx,
                            &call.row_key,
                            cache_key,
                            content,
                            nested_truncated,
                            child_width,
                            fg,
                        ) {
                            prepend_indent(&mut line, 2);
                            lines.push(line);
                            actions.push(None);
                        }
                    }
                } else {
                    for mut line in body_lines_from_ansi(
                        ctx,
                        &call.row_key,
                        cache_key,
                        content,
                        nested_truncated,
                        child_width,
                        dim,
                    ) {
                        prepend_indent(&mut line, 2);
                        lines.push(line);
                        actions.push(None);
                    }
                }
                if nested_truncated {
                    let mut row = Line::styled("(truncated)", dim);
                    prepend_indent(&mut row, 2);
                    lines.push(row);
                    actions.push(None);
                }
            }
        }
    }

    if !call.content.trim().is_empty() {
        for line in body_lines_from_ansi(
            ctx,
            &call.row_key,
            call.row_key.clone(),
            call.content,
            call.truncated,
            body_width,
            fg,
        ) {
            lines.push(line);
            actions.push(None);
        }
    }

    if !call.preview.text.is_empty() && call.preview.nested.is_empty() {
        for line in plain_text_lines(
            &super::ansi::display_safe(&call.preview.text),
            body_width,
            &theme,
        ) {
            lines.push(Line::styled(line.to_string(), dim));
            actions.push(None);
        }
    }
}

/// Closed or non-expanded tool row, ready for direct layout or a group child.
pub(crate) fn summary_entry(call: &ToolCall<'_>, ctx: &DetailCtx<'_>) -> EntryLayout {
    let (line, mut mentions) = summary_line_with_mentions(call, ctx.width, ctx.theme, ctx.spinner);
    for mention in &mut mentions {
        mention.columns = (mention.columns.start + super::CONTENT_GUTTER)
            ..(mention.columns.end + super::CONTENT_GUTTER);
    }
    let action = call.row_key.clone();
    let line = super::inset(line, None);

    EntryLayout {
        lines: vec![line],
        bands: vec![None],
        gutter: super::CONTENT_GUTTER,
        actions: vec![Some(action)],
        mentions: vec![mentions],
    }
}

/// Expanded details with muted background and a subtle left edge.
pub(crate) fn detail_header(call: &ToolCall<'_>, ctx: &mut DetailCtx<'_>) -> EntryLayout {
    let (lines, mut mentions) = expanded_header(call, ctx);

    for mention in mentions.iter_mut().flatten() {
        mention.columns = (mention.columns.start + super::CONTENT_GUTTER)
            ..(mention.columns.end + super::CONTENT_GUTTER);
    }
    let actions = vec![Some(call.row_key.clone()); lines.len()];
    let bands = vec![Some(ctx.theme.raised); lines.len()];
    mentions.resize(lines.len(), Vec::new());

    EntryLayout {
        lines: lines
            .into_iter()
            .map(|line| super::inset(line, Some(ctx.theme.border_subtle)))
            .collect(),
        bands,
        gutter: super::CONTENT_GUTTER,
        actions,
        mentions,
    }
}

/// The indented detail body beneath the header, without the header rows.
pub(crate) fn detail_body(call: &ToolCall<'_>, ctx: &mut DetailCtx<'_>) -> EntryLayout {
    let mut lines = Vec::new();
    let mut actions = Vec::new();

    // Indent the body under its header. Tool layouts reserve two columns of
    // right margin so a group's child indent never clips the last cells.
    let body_width = ctx.width.saturating_sub(2).max(1);
    if groups::action_kind(call.name) == ActionKind::Script {
        append_codemode_details(call, ctx, body_width, &mut lines, &mut actions);
    } else {
        append_regular_body(call, ctx, body_width, &mut lines, &mut actions);
        if groups::action_kind(call.name) == ActionKind::Spawn {
            append_agent_targets(call, ctx, body_width, &mut lines, &mut actions);
        }
    }

    if call.truncated {
        lines.push(Line::styled(
            "(capture truncated)",
            Style::default().fg(ctx.theme.dim),
        ));
        actions.push(None);
    }

    for line in lines.iter_mut() {
        prepend_indent(line, 2);
    }

    let bands = vec![Some(ctx.theme.raised); lines.len()];
    actions.resize(lines.len(), None);
    let mentions = vec![Vec::new(); lines.len()];

    EntryLayout {
        lines: lines
            .into_iter()
            .map(|line| super::inset(line, Some(ctx.theme.border_subtle)))
            .collect(),
        bands,
        gutter: super::CONTENT_GUTTER,
        actions,
        mentions,
    }
}

/// Expanded details with muted background and a subtle left edge.
pub(crate) fn detail_entry(call: &ToolCall<'_>, ctx: &mut DetailCtx<'_>) -> EntryLayout {
    let mut header = detail_header(call, ctx);
    let mut body = detail_body(call, ctx);

    header.lines.append(&mut body.lines);
    header.bands.append(&mut body.bands);
    header.actions.append(&mut body.actions);
    header.mentions.append(&mut body.mentions);
    header
}

fn prepend_indent(line: &mut Line<'static>, columns: usize) {
    if columns > 0 {
        line.spans.insert(0, Span::raw(" ".repeat(columns)));
    }
}
