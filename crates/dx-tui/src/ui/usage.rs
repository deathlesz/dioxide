//! The on-demand `/usage` panel.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use dx_core::metrics::{
    ContextBucket, Coverage, Purpose, ToolBreakdown, UsageSnapshotV1, UsageTotalsV1,
};
use dx_core::usage::{Decimal, Total};

use crate::bridge::{LimitStatus, LimitsView, UsageReportState};
use crate::state::{AppState, UsagePanelData, UsagePanelScope, UsageSection};
use crate::theme::Theme;

use super::{MenuPanel, elide};

/// Build the visible rows and control hint for the open usage panel.
pub(super) fn panel(state: &mut AppState, width: u16, max_rows: usize) -> MenuPanel {
    // panel_frame reserves a left rail when more than one cell is available.
    let width = usize::from(width.saturating_sub(u16::from(width > 1)));
    let theme = state.theme;
    let (full_body, section_offsets) = {
        let panel = &state.overlays.usage;

        build_body(panel, theme, width)
    };

    let max_rows = max_rows.max(1);
    let budget = max_rows.saturating_sub(1);
    let page_rows = budget.max(1);
    let total_lines = full_body.len();
    let max_scroll = total_lines.saturating_sub(budget);

    let panel = &mut state.overlays.usage;

    panel.section_offsets = section_offsets;
    panel.page_rows = page_rows;
    panel.total_lines = total_lines;
    panel.scroll = panel.scroll.min(max_scroll);

    let scroll = panel.scroll;
    let body = full_body.into_iter().skip(scroll).take(budget).collect();
    let hint = hint_line(width, total_lines, scroll, budget);
    let hint_style = Style::default().fg(theme.dim);

    MenuPanel {
        body,
        hint: Line::styled(elide(&hint, width), hint_style),
        cursor: None,
    }
}

fn hint_line(width: usize, total_lines: usize, scroll: usize, budget: usize) -> String {
    let mut parts = Vec::new();

    if budget > 0 && total_lines > budget {
        let last = (scroll + budget).min(total_lines);

        parts.push(format!("{}-{}/{}", scroll + 1, last, total_lines));
    }

    parts.extend([
        "Tab scope".to_owned(),
        "←→ section".to_owned(),
        "↑↓ scroll".to_owned(),
        "PgUp/PgDn page".to_owned(),
        "Home/End".to_owned(),
        "Esc close".to_owned(),
    ]);

    let full = parts.join(" · ");

    if Span::raw(&full).width() <= width {
        return full;
    }

    let medium = "Tab scope · ←→ · ↑↓ scroll · Esc close";

    if Span::raw(medium).width() <= width {
        return medium.to_owned();
    }

    let short = "Tab scope · ↑↓ · Esc close";

    if Span::raw(short).width() <= width {
        return short.to_owned();
    }

    "Esc close".to_owned()
}

fn build_body(
    panel: &crate::state::UsagePanel,
    theme: Theme,
    width: usize,
) -> (Vec<Line<'static>>, [usize; UsageSection::ALL.len()]) {
    let mut lines = Vec::new();
    let mut offsets = [0; UsageSection::ALL.len()];

    push_header(&mut lines, panel, theme);
    push_limits(&mut lines, panel, theme, width);
    push_report_status(&mut lines, panel, theme, width);

    match &panel.data {
        UsagePanelData::Loading => {
            lines.push(Line::styled(
                elide("Loading local usage snapshot…", width),
                Style::default().fg(theme.dim),
            ));
        }
        UsagePanelData::Failed(message) => {
            lines.push(Line::styled(
                elide(&format!("Cannot load local usage: {message}"), width),
                Style::default().fg(theme.error),
            ));
        }
        UsagePanelData::Ready(snapshot) => {
            push_snapshot(&mut lines, snapshot, panel, theme, width, &mut offsets);
        }
    }

    (lines, offsets)
}

fn push_header(lines: &mut Vec<Line<'static>>, panel: &crate::state::UsagePanel, theme: Theme) {
    let mut spans = vec![Span::styled(
        "Usage",
        Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
    )];

    for scope in [UsagePanelScope::Session, UsagePanelScope::AllTime] {
        spans.push(Span::raw("   "));

        let selected = panel.scope == scope;

        spans.push(Span::styled(
            if selected {
                format!("[{}]", scope.label())
            } else {
                scope.label().to_owned()
            },
            if selected {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.dim)
            },
        ));
    }

    spans.push(Span::raw("   "));
    spans.push(Span::styled(
        "[R] Save HTML",
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
    ));

    lines.push(Line::from(spans));
}

fn push_report_status(
    lines: &mut Vec<Line<'static>>,
    panel: &crate::state::UsagePanel,
    theme: Theme,
    width: usize,
) {
    lines.push(Line::styled(
        elide(
            "Save HTML (R) sends aggregate usage data to the active model and may incur usage.",
            width,
        ),
        Style::default().fg(theme.dim),
    ));

    match &panel.report {
        Some(UsageReportState::Generating) => lines.push(Line::styled(
            elide("Generating HTML report… Esc closes and cancels.", width),
            Style::default().fg(theme.warning),
        )),
        Some(UsageReportState::Saved { path }) => lines.push(Line::styled(
            elide(&format!("Saved report: {path}"), width),
            Style::default().fg(theme.accent),
        )),
        Some(UsageReportState::Failed { message }) => lines.push(Line::styled(
            elide(&format!("Report failed: {message}"), width),
            Style::default().fg(theme.error),
        )),
        Some(UsageReportState::Cancelled) => lines.push(Line::styled(
            elide("Report generation cancelled.", width),
            Style::default().fg(theme.warning),
        )),
        None => {}
    }
}

fn push_limits(
    lines: &mut Vec<Line<'static>>,
    panel: &crate::state::UsagePanel,
    theme: Theme,
    width: usize,
) {
    let limits = &panel.limits;
    let route = limits
        .route
        .as_deref()
        .map(|route| format!(" ({route})"))
        .unwrap_or_default();
    let (text, style) = if limits.panel_generation != panel.generation {
        (
            format!("Active provider limits: refreshing…{route}"),
            Style::default().fg(theme.dim),
        )
    } else {
        match &limits.view {
            LimitsView::Loading => (
                format!("Active provider limits: refreshing…{route}"),
                Style::default().fg(theme.dim),
            ),
            LimitsView::Available { windows } => {
                let prefix = format!("Active provider limits:{route}");
                let style = Style::default().fg(theme.fg);

                if windows.is_empty() {
                    lines.push(Line::styled(
                        elide(&format!("{prefix} no windows reported"), width),
                        style,
                    ));

                    return;
                }

                let fields = windows
                    .iter()
                    .map(|window| {
                        let amount = match (window.remaining_percent, window.used_percent) {
                            (Some(remaining), _) => {
                                format!("{remaining}{} left", window.unit.suffix())
                            }
                            (None, Some(used)) => format!("{used}{} used", window.unit.suffix()),
                            (None, None) => "—".to_owned(),
                        };
                        let status = match window.status {
                            LimitStatus::Ok => String::new(),
                            LimitStatus::RateLimited => " rate limited".to_owned(),
                            LimitStatus::Unknown => " unknown".to_owned(),
                        };
                        let reset = window
                            .reset_at
                            .map(|at| format!(" (resets {})", format_utc(at)))
                            .unwrap_or_default();

                        format!("{} {amount}{status}{reset}", window.name)
                    })
                    .collect::<Vec<_>>();

                let mut current = prefix;

                for field in fields {
                    if Span::raw(&current).width() + 1 + Span::raw(&field).width() <= width
                        || current.ends_with(':')
                    {
                        current.push(' ');
                        current.push_str(&field);
                    } else {
                        lines.push(Line::styled(elide(&current, width), style));
                        current = format!("  {field}");
                    }
                }

                lines.push(Line::styled(elide(&current, width), style));

                return;
            }
            LimitsView::Unavailable { reason } => (
                format!("Active provider limits: unavailable{route} — {reason}"),
                Style::default().fg(theme.warning),
            ),
            LimitsView::Failed { message } => (
                format!("Active provider limits: failed{route} — {message}"),
                Style::default().fg(theme.error),
            ),
        }
    };

    lines.push(Line::styled(elide(&text, width), style));
}

fn push_snapshot(
    lines: &mut Vec<Line<'static>>,
    snapshot: &UsageSnapshotV1,
    panel: &crate::state::UsagePanel,
    theme: Theme,
    width: usize,
    offsets: &mut [usize; UsageSection::ALL.len()],
) {
    let coverage_state = if snapshot.coverage.complete {
        "complete coverage"
    } else {
        "incomplete coverage"
    };
    let coverage_style = if snapshot.coverage.complete {
        Style::default().fg(theme.dim)
    } else {
        Style::default().fg(theme.warning)
    };
    let coverage_line = format!(
        "Snapshot {} · {coverage_state} · {} session(s)",
        format_utc(snapshot.coverage.generated_at),
        snapshot.coverage.sessions
    );

    lines.push(Line::styled(elide(&coverage_line, width), coverage_style));

    if let Some(details) = coverage_details(&snapshot.coverage) {
        lines.push(Line::styled(
            elide(&format!("Coverage details: {details}"), width),
            Style::default().fg(theme.dim),
        ));
    }

    if snapshot_is_empty(snapshot) {
        lines.push(Line::styled(
            elide("No usage recorded in this scope yet.", width),
            Style::default().fg(theme.dim),
        ));
    }

    push_totals_summary(lines, theme, width, &snapshot.totals);
    push_section_nav(lines, panel.section, theme, width);

    push_section_heading(lines, offsets, UsageSection::Models, panel, theme);
    push_models(lines, theme, width, snapshot);

    push_section_heading(lines, offsets, UsageSection::Agents, panel, theme);
    push_agents(lines, theme, width, snapshot);

    push_section_heading(lines, offsets, UsageSection::Purpose, panel, theme);
    push_purposes(lines, theme, width, snapshot);

    push_section_heading(lines, offsets, UsageSection::Tools, panel, theme);
    push_tools(lines, theme, width, snapshot);

    push_section_heading(lines, offsets, UsageSection::Performance, panel, theme);
    push_performance(lines, theme, width, snapshot);

    push_section_heading(lines, offsets, UsageSection::Context, panel, theme);
    push_context(lines, theme, width, snapshot);

    push_section_heading(lines, offsets, UsageSection::Trends, panel, theme);
    push_trends(lines, theme, width, snapshot);
}

fn snapshot_is_empty(snapshot: &UsageSnapshotV1) -> bool {
    snapshot.totals.logical_requests == 0
        && snapshot.by_model.is_empty()
        && snapshot.by_agent.is_empty()
        && snapshot.by_purpose.is_empty()
        && snapshot.tools.is_empty()
}

fn coverage_details(coverage: &Coverage) -> Option<String> {
    let mut parts = Vec::new();

    if coverage.unknown_timestamps > 0 {
        parts.push(format!("unknown dates {}", coverage.unknown_timestamps));
    }

    if coverage.unknown_agents > 0 {
        parts.push(format!("unknown agents {}", coverage.unknown_agents));
    }

    for (name, metric) in &coverage.metrics {
        if metric.known < metric.eligible || metric.gaps > 0 {
            parts.push(format!(
                "{name} {}/{} ({} gaps)",
                metric.known, metric.eligible, metric.gaps
            ));
        }
    }

    if parts.is_empty() && !coverage.complete {
        parts.push("some sources were read only partially".to_owned());
    }

    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn push_totals_summary(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    totals: &UsageTotalsV1,
) {
    let charges = &totals.charges;
    let fields = [
        format!("Requests {}", totals.logical_requests),
        format!("Input {}", total_count(&totals.input_tokens)),
        format!("Output {}", total_count(&totals.output_tokens)),
        format!("Reported USD {}", total_money(&charges.reported_usd)),
        format!("Cache read {}", total_count(&totals.cache_read_tokens)),
        format!("Cache write {}", total_count(&totals.cache_write_tokens)),
        format!("Reasoning {}", total_count(&totals.reasoning_tokens)),
        format!("Go allowance {}", total_money(&charges.go_allowance)),
        format!(
            "Go list cost {}",
            total_money(&charges.go_list_cost_fallback)
        ),
        format!("Legacy cost {}", total_money(&charges.legacy_unknown)),
        format!("Unavailable {}", unavailable_count(&charges.unavailable)),
    ];

    pack_fields(lines, width, &fields, Style::default().fg(theme.fg));
}

fn push_section_nav(
    lines: &mut Vec<Line<'static>>,
    selected: UsageSection,
    theme: Theme,
    width: usize,
) {
    let mut spans = Vec::new();

    for (index, section) in UsageSection::ALL.into_iter().enumerate() {
        if index > 0 {
            spans.push(Span::styled(" · ", Style::default().fg(theme.dim)));
        }

        let active = section == selected;

        spans.push(Span::styled(
            if active {
                format!("[{}]", section.label())
            } else {
                section.label().to_owned()
            },
            if active {
                Style::default()
                    .fg(theme.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.dim)
            },
        ));
    }

    let plain = UsageSection::ALL
        .into_iter()
        .map(|section| {
            if section == selected {
                format!("[{}]", section.label())
            } else {
                section.label().to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join(" · ");

    if Span::raw(&plain).width() > width {
        lines.push(Line::styled(
            elide(&plain, width),
            Style::default().fg(theme.dim),
        ));
    } else {
        lines.push(Line::from(spans));
    }
}

fn push_section_heading(
    lines: &mut Vec<Line<'static>>,
    offsets: &mut [usize; UsageSection::ALL.len()],
    section: UsageSection,
    panel: &crate::state::UsagePanel,
    theme: Theme,
) {
    offsets[section.index()] = lines.len();

    let active = panel.section == section;
    let style = if active {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(theme.title)
            .add_modifier(Modifier::BOLD)
    };

    lines.push(Line::from(vec![
        Span::styled("▸ ", style),
        Span::styled(section.label(), style),
    ]));
}

fn push_models(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    snapshot: &UsageSnapshotV1,
) {
    if snapshot.by_model.is_empty() {
        lines.push(Line::styled(
            "No model records.",
            Style::default().fg(theme.dim),
        ));

        return;
    }

    for row in &snapshot.by_model {
        let label = match row.route.as_deref() {
            Some(route) if !route.is_empty() => format!("{route}:{}", row.model),
            _ => row.model.clone(),
        };

        push_named_row(lines, theme, width, &label, &totals_detail(&row.totals));
    }
}

fn push_agents(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    snapshot: &UsageSnapshotV1,
) {
    if snapshot.by_agent.is_empty() {
        lines.push(Line::styled(
            "No agent records.",
            Style::default().fg(theme.dim),
        ));

        return;
    }

    for row in &snapshot.by_agent {
        let label = row
            .agent
            .as_deref()
            .filter(|agent| !agent.is_empty())
            .unwrap_or("unknown agent");

        push_named_row(lines, theme, width, label, &totals_detail(&row.totals));
    }
}

fn push_purposes(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    snapshot: &UsageSnapshotV1,
) {
    if snapshot.by_purpose.is_empty() {
        lines.push(Line::styled(
            "No purpose records.",
            Style::default().fg(theme.dim),
        ));

        return;
    }

    for row in &snapshot.by_purpose {
        push_named_row(
            lines,
            theme,
            width,
            purpose_label(row.purpose),
            &totals_detail(&row.totals),
        );
    }
}

fn purpose_label(purpose: Purpose) -> &'static str {
    match purpose {
        Purpose::Turn => "normal work",
        Purpose::Compaction => "compaction",
        Purpose::Warming => "warming",
        Purpose::Btw => "/btw",
        Purpose::Report => "report generation",
        Purpose::LegacyUnknown => "unknown legacy purpose",
    }
}

fn push_tools(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    snapshot: &UsageSnapshotV1,
) {
    if snapshot.tools.is_empty() {
        lines.push(Line::styled(
            "No tool calls recorded.",
            Style::default().fg(theme.dim),
        ));

        return;
    }

    if width >= 84 {
        let name_width = width.saturating_sub(54).max(8);
        let header = format!(
            "{:<name_width$} {:>6} {:>6} {:>4} {:>5} {:>5} {:>6} {:>15}",
            "Name", "Direct", "Nested", "OK", "Error", "Other", "p50", "In / Out bytes",
        );

        lines.push(Line::styled(
            elide(&header, width),
            Style::default().fg(theme.dim),
        ));

        for tool in &snapshot.tools {
            let other = other_outcomes(tool);
            let name = elide(&tool.name, name_width);
            let p50 = format_ms(tool.duration.p50_ms);
            let bytes = format!(
                "{} / {}",
                total_count(&tool.argument_bytes),
                total_count(&tool.result_bytes)
            );
            let row = format!(
                "{:<name_width$} {:>6} {:>6} {:>4} {:>5} {:>5} {:>6} {:>15}",
                name, tool.direct, tool.nested, tool.ok, tool.error, other, p50, bytes,
            );

            lines.push(Line::styled(
                elide(&row, width),
                Style::default().fg(theme.fg),
            ));

            if let Some(detail) = tool_detail(tool) {
                lines.push(Line::styled(
                    elide(&format!("  {detail}"), width),
                    Style::default().fg(theme.dim),
                ));
            }
        }
    } else {
        for tool in &snapshot.tools {
            lines.push(Line::styled(
                elide(&tool.name, width),
                Style::default().fg(theme.fg),
            ));

            let other = other_outcomes(tool);
            let detail = format!(
                "Direct {} · Nested {} · OK {} · Error {} · Other {} · p50 {} · In / Out {} / {}",
                tool.direct,
                tool.nested,
                tool.ok,
                tool.error,
                other,
                format_ms(tool.duration.p50_ms),
                total_count(&tool.argument_bytes),
                total_count(&tool.result_bytes),
            );

            lines.push(Line::styled(
                elide(&format!("  {detail}"), width),
                Style::default().fg(theme.dim),
            ));

            if let Some(extra) = tool_detail(tool) {
                lines.push(Line::styled(
                    elide(&format!("  {extra}"), width),
                    Style::default().fg(theme.dim),
                ));
            }
        }
    }
}

fn other_outcomes(tool: &ToolBreakdown) -> u64 {
    tool.cancelled
        .saturating_add(tool.denied)
        .saturating_add(tool.unresolved)
        .saturating_add(tool.not_executed)
        .saturating_add(tool.other)
}

fn tool_detail(tool: &ToolBreakdown) -> Option<String> {
    let mut parts = Vec::new();

    if tool.blocked > 0 {
        parts.push(format!("blocked {}", tool.blocked));
    }

    if tool.cancelled > 0 {
        parts.push(format!("cancelled {}", tool.cancelled));
    }

    if tool.denied > 0 {
        parts.push(format!("denied {}", tool.denied));
    }

    if tool.unresolved > 0 {
        parts.push(format!("unresolved {}", tool.unresolved));
    }

    if tool.not_executed > 0 {
        parts.push(format!("not executed {}", tool.not_executed));
    }

    if tool.other > 0 {
        parts.push(format!("other {}", tool.other));
    }

    if tool.truncated_results > 0 {
        parts.push(format!("truncated results {}", tool.truncated_results));
    }

    (!parts.is_empty()).then(|| {
        let mut text = parts.join(" · ");

        if tool.duration.samples > 0 {
            text.push_str(&format!(
                " · p95 {} · {} samples",
                format_ms(tool.duration.p95_ms),
                tool.duration.samples
            ));
        }

        text
    })
}

fn push_performance(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    snapshot: &UsageSnapshotV1,
) {
    let performance = &snapshot.performance;
    let speed = performance
        .output_tokens_per_second
        .map(|speed| format!("{speed:.1} tok/s"))
        .unwrap_or_else(|| "—".to_owned());
    let failure = performance
        .failure_rate
        .map(|rate| format!("{:.1}%", rate * 100.0))
        .unwrap_or_else(|| "—".to_owned());
    let cache = performance
        .cache_read_fraction
        .map(|fraction| format!("{:.1}%", fraction * 100.0))
        .unwrap_or_else(|| "—".to_owned());
    let counts = format!(
        "Attempts {} · Retries {} · Failures {} · Billable generations {}",
        total_count(&snapshot.totals.physical_attempts),
        total_count(&snapshot.totals.retries),
        total_count(&snapshot.totals.failures),
        total_count(&snapshot.totals.billable_generations),
    );
    let rows = [
        counts,
        format!(
            "Output speed {speed} ({} samples)",
            performance.output_speed_samples
        ),
        format!(
            "Failure rate {failure} ({} terminal requests)",
            performance.terminal_requests
        ),
        format!(
            "Cache read fraction {cache} ({} samples)",
            performance.cache_samples
        ),
        format!(
            "Request p50 {} · p95 {} ({} samples)",
            format_ms(performance.request_duration.p50_ms),
            format_ms(performance.request_duration.p95_ms),
            performance.request_duration.samples,
        ),
        format!(
            "Tool p50 {} · p95 {} ({} samples)",
            format_ms(performance.tool_duration.p50_ms),
            format_ms(performance.tool_duration.p95_ms),
            performance.tool_duration.samples,
        ),
        format!(
            "First delta p50 {} · p95 {} ({} samples)",
            format_ms(performance.time_to_first_delta.p50_ms),
            format_ms(performance.time_to_first_delta.p95_ms),
            performance.time_to_first_delta.samples,
        ),
    ];

    for row in rows {
        lines.push(Line::styled(
            elide(&row, width),
            Style::default().fg(theme.fg),
        ));
    }
}

fn push_context(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    snapshot: &UsageSnapshotV1,
) {
    let context = &snapshot.context_estimates;
    let meta = format!(
        "Context estimates · {} v{} · covered {}/{} requests",
        context.method, context.version, context.covered_requests, context.eligible_requests
    );

    lines.push(Line::styled(
        elide(&meta, width),
        Style::default().fg(theme.fg),
    ));

    let notice = "Estimated context share by serialized text size, not billed tokens";
    let style = Style::default().fg(theme.dim);

    if width >= notice.len() {
        lines.push(Line::styled(notice, style));
    } else {
        for part in [
            "Estimated context share",
            "by serialized text size,",
            "not billed tokens",
        ] {
            lines.push(Line::styled(elide(part, width), style));
        }
    }

    if context.shares.is_empty() {
        lines.push(Line::styled(
            "No context estimates recorded.",
            Style::default().fg(theme.dim),
        ));

        return;
    }

    for share in &context.shares {
        let percent = share
            .percent
            .map(|percent| format!("{percent:.1}%"))
            .unwrap_or_else(|| "—".to_owned());
        let row = format!(
            "  {} {} bytes · {percent}",
            context_bucket_label(share.bucket),
            crate::state::grouped_tokens(share.bytes)
        );

        lines.push(Line::styled(
            elide(&row, width),
            Style::default().fg(theme.fg),
        ));
    }
}

fn context_bucket_label(bucket: ContextBucket) -> &'static str {
    match bucket {
        ContextBucket::Instructions => "instructions",
        ContextBucket::ToolDefinitions => "tool definitions",
        ContextBucket::Conversation => "conversation",
        ContextBucket::ToolCalls => "tool calls",
        ContextBucket::ToolResults => "tool results",
        ContextBucket::Summary => "summary",
        ContextBucket::Other => "other",
        ContextBucket::Excluded => "excluded",
    }
}

fn push_trends(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    snapshot: &UsageSnapshotV1,
) {
    let trends = &snapshot.trends;
    let timezone = if trends.timezone.is_empty() {
        "UTC"
    } else {
        trends.timezone.as_str()
    };
    let coverage_start = trends
        .coverage_start
        .map(format_utc)
        .unwrap_or_else(|| "unknown".to_owned());
    let meta = format!("Trends ({timezone}) · coverage start {coverage_start}");

    lines.push(Line::styled(
        elide(&meta, width),
        Style::default().fg(theme.fg),
    ));

    if trends.daily.is_empty() && trends.weekly.is_empty() {
        lines.push(Line::styled(
            "No dated history recorded.",
            Style::default().fg(theme.dim),
        ));

        return;
    }

    if !trends.daily.is_empty() {
        lines.push(Line::styled(
            format!("Daily ({timezone})"),
            Style::default().fg(theme.dim),
        ));

        for bucket in &trends.daily {
            push_named_row(
                lines,
                theme,
                width,
                &bucket.bucket,
                &totals_detail(&bucket.totals),
            );
        }
    }

    if !trends.weekly.is_empty() {
        lines.push(Line::styled(
            format!("Weekly ({timezone})"),
            Style::default().fg(theme.dim),
        ));

        for bucket in &trends.weekly {
            push_named_row(
                lines,
                theme,
                width,
                &bucket.bucket,
                &totals_detail(&bucket.totals),
            );
        }
    }
}

fn totals_detail(totals: &UsageTotalsV1) -> String {
    format!(
        "req {} · in {} · out {} · reported {}",
        totals.logical_requests,
        total_count(&totals.input_tokens),
        total_count(&totals.output_tokens),
        total_money(&totals.charges.reported_usd),
    )
}

fn push_named_row(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    label: &str,
    details: &str,
) {
    let details_width = Span::raw(details).width();
    let label_style = Style::default().fg(theme.fg);

    if width > details_width + 4 {
        let label = elide(label, width - details_width - 2);
        let row = format!("{label}  {details}");

        lines.push(Line::styled(elide(&row, width), label_style));
    } else {
        let row = format!("{label} {details}");

        lines.push(Line::styled(elide(&row, width), label_style));
    }
}

fn pack_fields(lines: &mut Vec<Line<'static>>, width: usize, fields: &[String], style: Style) {
    let width = width.max(1);
    let mut current = String::new();

    for field in fields {
        if current.is_empty() {
            current.push_str(field);
        } else if Span::raw(&current).width() + 3 + Span::raw(field).width() <= width {
            current.push_str("   ");
            current.push_str(field);
        } else {
            lines.push(Line::styled(elide(&current, width), style));
            current = field.clone();
        }
    }

    if !current.is_empty() {
        lines.push(Line::styled(elide(&current, width), style));
    }
}

fn total_count(total: &Total<u64>) -> String {
    match total.value() {
        Some(value) => format!(
            "{}{}",
            crate::state::grouped_tokens(value),
            if total.is_partial() { "+" } else { "" }
        ),
        None => "—".to_owned(),
    }
}

fn total_money(total: &Total<Decimal>) -> String {
    match total.value() {
        Some(value) => {
            let digits = if value > Decimal::zero() && value < Decimal::CENT {
                3
            } else {
                2
            };
            let marker = if total.is_partial() { "+" } else { "" };

            format!("${}{marker}", value.render_fixed(digits))
        }
        None => "—".to_owned(),
    }
}

fn unavailable_count(total: &Total<Decimal>) -> String {
    if total.eligible() > 0 {
        crate::state::grouped_tokens(total.eligible())
    } else {
        "—".to_owned()
    }
}

fn format_ms(milliseconds: Option<f64>) -> String {
    match milliseconds {
        None => "—".to_owned(),
        Some(value) if value < 10.0 && value.fract() != 0.0 => format!("{value:.1}ms"),
        Some(value) => format!("{value:.0}ms"),
    }
}

/// Format Unix seconds as a UTC timestamp, without adding a date dependency.
fn format_utc(seconds: u64) -> String {
    let days = (seconds / 86_400) as i64;
    let remainder = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = remainder / 3_600;
    let minute = (remainder % 3_600) / 60;

    format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02} UTC")
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;

    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use ratatui::text::Span;

    use super::{format_utc, hint_line};

    #[test]
    fn format_utc_matches_known_dates() {
        for (seconds, expected) in [
            (0, "1970-01-01 00:00 UTC"),
            (951_782_400, "2000-02-29 00:00 UTC"),
            (1_795_273_200, "2026-11-21 15:00 UTC"),
        ] {
            assert_eq!(format_utc(seconds), expected, "{seconds}");
        }
    }

    #[test]
    fn usage_hint_never_elides_the_escape_hint() {
        for width in [9, 20, 27, 28, 39, 40, 63, 64, 79, 80, 87, 88, 95, 96, 120] {
            let hint = hint_line(width, 12_345, 9_999, 30);

            assert!(
                Span::raw(&hint).width() <= width,
                "width {width} was too narrow for {hint:?}"
            );
            assert!(hint.contains("Esc close"), "width {width}: {hint:?}");
        }
    }
}
