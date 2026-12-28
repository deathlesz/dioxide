//! The on-demand `/usage` panel.

use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use dx_core::metrics::{ContextBucket, Purpose, ToolBreakdown, UsageSnapshotV1, UsageTotalsV1};
use dx_core::usage::{Decimal, Total, format_usd};

use crate::bridge::{LimitStatus, LimitUnit, LimitsView};
use crate::state::{AppState, UsagePanelData, UsagePanelScope, UsageSection};
use crate::theme::Theme;

use super::{MenuPanel, elide};

mod history;

/// Build the visible rows and control hint for the open usage panel.
pub(super) fn panel(state: &mut AppState, width: u16, max_rows: usize) -> MenuPanel {
    // panel_frame reserves a left rail when more than one cell is available.
    let width = usize::from(width.saturating_sub(u16::from(width > 1)));
    let theme = super::tinted_theme(state);
    let panel = &state.overlays.usage;
    let full_body = build_body(panel, &state.catalog.models, theme, width);
    let mut body = Vec::new();
    let scopes = [UsagePanelScope::Session, UsagePanelScope::AllTime];
    let mut header = Line::styled(
        "Usage   ",
        Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
    );
    header.spans.extend(
        super::tabs::strip(
            &theme,
            &scopes.map(|s| s.label()),
            usize::from(panel.scope == UsagePanelScope::AllTime),
            width.saturating_sub(8),
        )
        .spans,
    );
    body.push(header);
    if max_rows >= 12 {
        body.push(Line::default());
    }
    body.push(super::tabs::strip(
        &theme,
        &UsageSection::ALL.map(UsageSection::label),
        panel.section.index(),
        width,
    ));
    if max_rows >= 8 {
        body.push(Line::default());
    }
    let budget = max_rows.saturating_sub(body.len() + 1);
    let page_rows = budget.max(1);
    let total_lines = full_body.len();
    let max_scroll = total_lines.saturating_sub(budget);

    let panel = &mut state.overlays.usage;

    panel.page_rows = page_rows;
    panel.total_lines = total_lines;
    panel.scroll = panel.scroll.min(max_scroll);

    let scroll = panel.scroll;
    body.extend(full_body.into_iter().skip(scroll).take(budget));
    if max_rows >= 10 && body.len() + 1 < max_rows {
        body.push(Line::default());
    }
    let hint = if panel.section == UsageSection::History && panel.scope == UsagePanelScope::AllTime
    {
        match width {
            90.. => {
                "[ previous week · ] next week · t today · s scope · PgUp/PgDn page · ↑↓ scroll · Esc close"
            }
            62.. => "[ ] week · t today · s scope · PgUp/PgDn page · ↑↓ · Esc close",
            43.. => "[ ] week · t today · s scope · ↑↓ · Esc",
            _ => "[ ] week · t today · Esc",
        }
        .to_owned()
    } else {
        hint_line(width, total_lines, scroll, budget)
    };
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
        "Tab/←→ section".to_owned(),
        "PgUp/PgDn page".to_owned(),
        "s scope".to_owned(),
        "↑↓ scroll".to_owned(),
        "Esc close".to_owned(),
    ]);

    let full = parts.join(" · ");

    if Span::raw(&full).width() <= width {
        return full;
    }

    let medium = "Tab/←→ section · PgUp/PgDn page · s scope · ↑↓ · Esc close";

    if Span::raw(medium).width() <= width {
        return medium.to_owned();
    }

    let sections = "Tab/←→ section · ↑↓ · s scope · Esc close";

    if Span::raw(sections).width() <= width {
        return sections.to_owned();
    }

    let short = "s scope · ↑↓ · Esc close";

    if Span::raw(short).width() <= width {
        return short.to_owned();
    }

    "Esc close".to_owned()
}

fn build_body(
    panel: &crate::state::UsagePanel,
    models: &[crate::bridge::ModelRow],
    theme: Theme,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    if panel.section == UsageSection::Overview {
        push_limits(&mut lines, panel, theme, width);
        if !lines.is_empty() {
            lines.push(Line::default());
        }
    }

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
            push_snapshot(&mut lines, snapshot, models, panel, theme, width);
        }
    }

    lines
}

fn reset_label(at: u64, now: u64) -> String {
    let minutes = at.saturating_sub(now).div_ceil(60);
    match minutes {
        0 => "reset due".into(),
        1..60 => format!("resets in {minutes}m"),
        60..1440 => format!("resets in {}h {}m", minutes / 60, minutes % 60),
        _ => format!("resets in {}d {}h", minutes / 1440, minutes / 60 % 24),
    }
}

fn push_limits(
    lines: &mut Vec<Line<'static>>,
    panel: &crate::state::UsagePanel,
    theme: Theme,
    width: usize,
) {
    let limits = &panel.limits;
    let provider = match limits.route.as_deref() {
        Some("openrouter") => return,
        Some(dx_core::route::CHATGPT) => {
            lines.push(Line::styled(
                elide("Provider usage unavailable", width),
                Style::default().fg(theme.warning),
            ));

            return;
        }
        Some(route) => dx_core::route::display_name(route),
        _ => "Subscription",
    };
    let view = if limits.request_id == panel.generation {
        &limits.view
    } else {
        &LimitsView::Loading
    };
    let (text, color) = match view {
        LimitsView::Loading => ("Active provider limits: refreshing…".to_owned(), theme.dim),
        LimitsView::Unavailable { reason } => (
            format!("Provider usage unavailable — {reason}"),
            theme.warning,
        ),
        LimitsView::Failed { message } => (
            format!("Active provider limits: failed — {message}"),
            theme.error,
        ),
        LimitsView::Available { windows } => {
            if windows.is_empty() {
                return;
            }
            lines.push(Line::styled(
                elide(&format!("Provider usage · {provider}"), width),
                Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
            ));
            lines.push(Line::default());
            let now = dx_session::state::unix_seconds();
            // Keep percentages in one column, even if only one window has a warning.
            let show_bars = windows.iter().all(|w| {
                let floor = if w.unit == LimitUnit::Usd { 44 } else { 36 };
                width >= floor
                    && match w.status {
                        LimitStatus::RateLimited => width >= 50,
                        LimitStatus::Unknown => width >= 45,
                        LimitStatus::Ok => true,
                    }
            });
            for window in windows {
                let name = match window.name.as_str() {
                    "rolling" => "5h",
                    "weekly" => "Weekly",
                    "monthly" => "Monthly",
                    other => other,
                };
                let used = window
                    .used_percent
                    .or_else(|| 100u8.checked_sub(window.remaining_percent?));
                let amount = if window.unit == LimitUnit::Usd {
                    usd_amount_text(window)
                } else {
                    used.map(|p| format!("{p:>3}% used"))
                        .unwrap_or_else(|| "  —".into())
                };
                let warning = match window.status {
                    LimitStatus::RateLimited => "  rate limited",
                    LimitStatus::Unknown => "  unknown",
                    LimitStatus::Ok => "",
                };
                let prefix = format!("{name:<7}  ");
                let meter_text = if show_bars && let Some(percent) = used {
                    meter(percent.into(), 100)
                } else {
                    String::new()
                };
                let meter_gap = if meter_text.is_empty() { 0 } else { 2 };
                let mut suffix = format!("{amount}{warning}");
                let suffix_color = if warning.is_empty() {
                    theme.fg
                } else {
                    theme.warning
                };
                let reset = window.reset_at.map(|at| reset_label(at, now));
                if let Some(reset) = reset
                    && Span::raw(&prefix).width()
                        + Span::raw(&meter_text).width()
                        + meter_gap
                        + Span::raw(&suffix).width()
                        + 2
                        + Span::raw(&reset).width()
                        <= width
                {
                    suffix.push_str("  ");
                    suffix.push_str(&reset);
                }
                let remaining = width.saturating_sub(
                    Span::raw(&prefix).width() + Span::raw(&meter_text).width() + meter_gap,
                );
                let mut spans = vec![Span::styled(prefix, Style::default().fg(suffix_color))];
                if !meter_text.is_empty() {
                    spans.push(Span::styled(meter_text, Style::default().fg(theme.accent)));
                    spans.push(Span::raw("  "));
                }
                spans.push(Span::styled(
                    elide(&suffix, remaining),
                    Style::default().fg(suffix_color),
                ));
                lines.push(Line::from(spans));
            }
            return;
        }
    };
    lines.push(Line::styled(
        elide(&text, width),
        Style::default().fg(color),
    ));
}

/// Format one USD budget window's amounts: spend against the cap when capped,
/// or the spend alone when uncapped.
fn usd_amount_text(window: &crate::bridge::LimitWindow) -> String {
    let spend = window.amount_used.as_deref().and_then(Decimal::parse);
    let limit = window.amount_limit.as_deref().and_then(Decimal::parse);
    match (spend, limit) {
        (spend, Some(limit)) => format!(
            "{} / {}",
            spend.map(format_usd).unwrap_or_else(|| "—".to_owned()),
            format_usd(limit)
        ),
        (Some(spend), None) => format!("{} spent (uncapped)", format_usd(spend)),
        (None, _) => "—".to_owned(),
    }
}

fn push_snapshot(
    lines: &mut Vec<Line<'static>>,
    snapshot: &UsageSnapshotV1,
    models: &[crate::bridge::ModelRow],
    panel: &crate::state::UsagePanel,
    theme: Theme,
    width: usize,
) {
    if !matches!(
        panel.section,
        UsageSection::Performance | UsageSection::History
    ) && snapshot_is_empty(snapshot)
    {
        lines.push(Line::styled(
            elide("No usage recorded in this scope yet.", width),
            Style::default().fg(theme.dim),
        ));
        return;
    }

    match panel.section {
        UsageSection::Overview => push_totals_summary(lines, theme, width, &snapshot.totals),
        UsageSection::Models => push_table(
            lines,
            theme,
            width,
            "Model",
            snapshot
                .by_model
                .iter()
                .map(|row| TableRow::new(usage_model_label(row, models), &row.totals)),
        ),
        UsageSection::Agents => {
            push_agents(lines, theme, width, snapshot);
            lines.push(Line::default());
            push_table(
                lines,
                theme,
                width,
                "Purpose",
                snapshot
                    .by_purpose
                    .iter()
                    .map(|row| TableRow::new(purpose_label(row.purpose), &row.totals)),
            );
        }
        UsageSection::Tools => push_tools(lines, theme, width, snapshot),
        UsageSection::History => history::push(lines, panel, snapshot, theme, width),
        UsageSection::Performance => {
            push_performance(lines, theme, width, snapshot);
            if snapshot.context_estimates.covered_requests > 0
                || !snapshot.context_estimates.shares.is_empty()
            {
                if !lines.is_empty() {
                    lines.push(Line::default());
                }
                push_context(lines, theme, width, snapshot);
            }

            if lines.is_empty() {
                lines.push(Line::styled(
                    "No usage recorded in this scope yet.",
                    Style::default().fg(theme.dim),
                ));
            }
        }
    }
}

/// Friendly model and provider names for a usage row, falling back to the
/// recorded identifiers when the catalog no longer holds that model.
fn usage_model_label(
    row: &dx_core::metrics::ModelBreakdown,
    models: &[crate::bridge::ModelRow],
) -> String {
    let route = row.route.as_deref().filter(|route| !route.is_empty());
    let matched = models
        .iter()
        .find(|model| {
            model.id == row.model
                && match (model.provider.as_deref(), route) {
                    (Some(provider), Some(route)) => provider == route,
                    _ => true,
                }
        })
        .or_else(|| models.iter().find(|model| model.id == row.model));
    let name = matched
        .map(crate::bridge::ModelRow::display_name)
        .unwrap_or(&row.model);

    match route {
        Some(route) => format!("{} · {name}", dx_core::route::display_name(route)),
        None => name.to_owned(),
    }
}

fn snapshot_is_empty(snapshot: &UsageSnapshotV1) -> bool {
    snapshot.totals.logical_requests == 0
        && snapshot.by_model.is_empty()
        && snapshot.by_agent.is_empty()
        && snapshot.by_purpose.is_empty()
        && snapshot.tools.is_empty()
}

fn push_totals_summary(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    totals: &UsageTotalsV1,
) {
    let fields = [
        ("Requests", compact_count(totals.logical_requests)),
        ("Input", total_count(&totals.input_tokens)),
        ("Output", total_count(&totals.output_tokens)),
        ("Cache read", total_count(&totals.cache_read_tokens)),
        ("Cache write", total_count(&totals.cache_write_tokens)),
        ("Reasoning", total_count(&totals.reasoning_tokens)),
    ];
    let value_width = fields
        .iter()
        .map(|(_, value)| Span::raw(value).width())
        .max()
        .unwrap_or_default();
    let cell = (13 + value_width).min(width);
    let columns = ((width + 3) / (cell + 3)).clamp(1, 3);
    let style = Style::default().fg(theme.fg);
    for row in fields.chunks(columns) {
        let cells = row
            .iter()
            .map(|(name, value)| {
                let label_width = cell.saturating_sub(Span::raw(value).width() + 1);
                let name = elide(name, label_width);
                format!("{name:<label_width$} {value}")
            })
            .collect::<Vec<_>>();
        lines.push(Line::styled(cells.join("   "), style));
    }
    let reported = &totals.charges.reported_usd;
    if reported.value().is_some() {
        lines.push(Line::styled(
            format!("Reported USD {:>value_width$}", total_money(reported)),
            style,
        ));
    }
}

fn compact_count(value: u64) -> String {
    compact_amount(value.into())
}

fn compact_amount(value: u128) -> String {
    for (base, suffix) in [(1_000_000_000, "B"), (1_000_000, "M"), (1_000, "K")] {
        // Promote 999.95K to 1M rather than displaying 1000K (likewise for M).
        if value >= base - base / 20_000 {
            let tenths = value * 10;
            let rounded = (tenths + base / 2) / base;
            return if rounded.is_multiple_of(10) {
                format!("{}{suffix}", rounded / 10)
            } else {
                format!("{}.{}{suffix}", rounded / 10, rounded % 10)
            };
        }
    }
    value.to_string()
}

fn meter(tokens: u128, total: u128) -> String {
    // Sixteen cells with three fill steps each, rounded to the nearest step.
    let units = (tokens * 48 + total / 2).checked_div(total).unwrap_or(0);
    (0..16)
        .map(|i| ['░', '▒', '▓', '█'][units.saturating_sub(i * 3).min(3) as usize])
        .collect()
}

fn push_agents(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    snapshot: &UsageSnapshotV1,
) {
    let mut groups: [Option<UsageTotalsV1>; 3] = Default::default();
    for row in &snapshot.by_agent {
        let index = match row.agent.as_deref() {
            Some("root") => 0,
            None | Some("") => 2,
            _ => 1,
        };
        let group = groups[index].get_or_insert_default();
        let t = &row.totals;
        group.logical_requests = group.logical_requests.saturating_add(t.logical_requests);
        group.input_tokens.merge(&t.input_tokens);
        group.output_tokens.merge(&t.output_tokens);
        group.charges.reported_usd.merge(&t.charges.reported_usd);
    }
    let [root, children, unknown] = &groups;
    let mut rows = Vec::new();
    if let Some(t) = root {
        rows.push(TableRow::new("Root", t));
    }
    if let Some(t) = children {
        rows.push(TableRow::new("Subagents", t));
        for (role, totals) in &snapshot.by_role {
            let mut chars = role.chars();
            if let Some(first) = chars.next() {
                rows.push(TableRow {
                    name: format!("  {}{}", first.to_uppercase(), chars.as_str()),
                    totals,
                    nested: true,
                });
            }
        }
    }
    if let Some(t) = unknown {
        rows.push(TableRow::new("unknown agent", t));
    }
    push_table(lines, theme, width, "Agent", rows.into_iter());
}

struct TableRow<'a> {
    name: String,
    totals: &'a UsageTotalsV1,
    nested: bool,
}

impl<'a> TableRow<'a> {
    fn new(name: impl Into<String>, totals: &'a UsageTotalsV1) -> Self {
        Self {
            name: name.into(),
            totals,
            nested: false,
        }
    }
}

fn push_table<'a>(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    title: &str,
    rows: impl Iterator<Item = TableRow<'a>>,
) {
    let rows: Vec<_> = rows.collect();
    if rows.is_empty() {
        lines.push(Line::styled(
            format!("No {} records.", title.to_lowercase()),
            Style::default().fg(theme.dim),
        ));
        return;
    }
    let tokens = |t: &UsageTotalsV1| {
        [t.input_tokens.value(), t.output_tokens.value()]
            .into_iter()
            .flatten()
            .map(u128::from)
            .sum::<u128>()
    };
    let total = rows
        .iter()
        .filter(|row| !row.nested)
        .map(|row| tokens(row.totals))
        .sum();
    let labels = [
        if width < 45 { "Req" } else { "Requests" },
        "Input",
        "Output",
        "USD",
    ];
    let values: Vec<_> = rows
        .iter()
        .map(|row| {
            let t = row.totals;
            [
                compact_count(t.logical_requests),
                total_count(&t.input_tokens),
                total_count(&t.output_tokens),
                total_money(&t.charges.reported_usd),
            ]
        })
        .collect();
    let gap = if width >= 65 { 4 } else { 2 };
    let mut space = width;
    let mut columns = Vec::new();
    for (i, label) in labels.iter().enumerate() {
        let Some(size) = values
            .iter()
            .map(|v| &v[i])
            .filter(|v| *v != "—")
            .map(|v| Span::raw(v).width())
            .max()
        else {
            continue;
        };
        let cells = size.max(label.len()) + gap;
        if space < cells + 10 {
            break;
        }
        space -= cells;
        columns.push((i, cells));
    }
    let show_meter = total > 0 && space >= 18 + gap + 16;
    if show_meter {
        space -= 16 + gap;
    }
    let name_width = space.min(36);
    let render = |name: &str, fields: &[&str], bar: String, style: Style| {
        let name = elide(name, name_width);
        let pad = name_width.saturating_sub(Span::raw(&name).width());
        let mut spans = vec![Span::styled(name, style)];
        spans.push(Span::raw(" ".repeat(pad)));
        for &(i, cells) in &columns {
            spans.push(Span::styled(format!("{:>cells$}", fields[i]), style));
        }
        if show_meter {
            spans.push(Span::styled(
                format!("{}{bar}", " ".repeat(gap)),
                Style::default().fg(theme.accent),
            ));
        }
        Line::from(spans)
    };
    lines.push(render(
        title,
        &labels,
        "Usage".into(),
        Style::default().fg(theme.dim),
    ));
    for (row, fields) in rows.into_iter().zip(values) {
        let t = row.totals;
        let bar = if !show_meter {
            String::new()
        } else if t.input_tokens.value().is_none() && t.output_tokens.value().is_none() {
            "—".into()
        } else {
            meter(tokens(t), total)
        };
        lines.push(render(
            &row.name,
            &fields.each_ref().map(String::as_str),
            bar,
            Style::default().fg(theme.fg),
        ));
    }
}

fn purpose_label(purpose: Purpose) -> &'static str {
    match purpose {
        Purpose::Turn => "normal work",
        Purpose::Compaction => "compaction",
        Purpose::Warming => "warming",
        Purpose::Btw => "/btw",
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
        let longest = snapshot
            .tools
            .iter()
            .map(|t| Span::raw(&t.name).width())
            .max()
            .unwrap_or_default();
        let name_width = longest.clamp(24, width - 54);
        let header = format!(
            "{:<name_width$} {:>6} {:>6} {:>4} {:>5} {:>5} {:>6} {:>15}",
            "Name", "Direct", "Nested", "OK", "Error", "Other", "p50", "In / Out bytes",
        );

        lines.push(Line::styled(
            elide(&header, width),
            Style::default().fg(theme.dim),
        ));
        lines.push(Line::default());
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
                name,
                compact_count(tool.direct),
                compact_count(tool.nested),
                compact_count(tool.ok),
                compact_count(tool.error),
                compact_count(other),
                p50,
                bytes,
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
        for (i, tool) in snapshot.tools.iter().enumerate() {
            if i > 0 {
                lines.push(Line::default());
            }
            lines.push(Line::styled(
                elide(&tool.name, width),
                Style::default().fg(theme.fg),
            ));

            let other = other_outcomes(tool);
            let detail = format!(
                "Direct {} · Nested {} · OK {} · Error {} · Other {} · p50 {} · In / Out {} / {}",
                compact_count(tool.direct),
                compact_count(tool.nested),
                compact_count(tool.ok),
                compact_count(tool.error),
                compact_count(other),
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
                compact_count(tool.duration.samples)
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
    let rates = [
        (
            "Output speed",
            performance
                .output_tokens_per_second
                .map(|v| format!("{v:.1} tok/s")),
        ),
        (
            "Failure rate",
            performance
                .failure_rate
                .map(|v| format!("{:.1}%", v * 100.0)),
        ),
        (
            "Cache read fraction",
            performance
                .cache_read_fraction
                .map(|v| format!("{:.1}%", v * 100.0)),
        ),
    ];
    let durations: Vec<_> = [
        ("Request", &performance.request_duration),
        ("Tool", &performance.tool_duration),
        ("First delta", &performance.time_to_first_delta),
    ]
    .into_iter()
    .filter(|(_, stats)| stats.samples > 0)
    .map(|(name, stats)| (name, format_ms(stats.p50_ms), format_ms(stats.p95_ms)))
    .collect();
    let value_width = rates
        .iter()
        .filter_map(|(_, v)| v.as_ref().map(String::len))
        .max()
        .unwrap_or(0);
    let time_width = durations
        .iter()
        .map(|(_, a, b)| a.len().max(b.len()))
        .max()
        .unwrap_or(0)
        .max(3);
    let gap = if width >= 40 { 4 } else { 1 };
    let style = Style::default().fg(theme.fg);
    for (name, value) in rates {
        if let Some(value) = value {
            let label = 19.min(width.saturating_sub(value_width + gap));
            let name = elide(name, label);
            lines.push(Line::styled(
                format!("{name:<label$}{:>size$}", value, size = value_width + gap),
                style,
            ));
        }
    }

    if durations.is_empty() {
        return;
    }
    if value_width > 0 {
        lines.push(Line::default());
    }
    let cell = time_width + gap;
    let label = 19.min(width.saturating_sub(2 * cell));
    let row = |name: &str, a: &str, b: &str| {
        let name = elide(name, label);
        format!("{name:<label$}{a:>cell$}{b:>cell$}")
    };
    lines.push(Line::styled(
        row("", "p50", "p95"),
        Style::default().fg(theme.dim),
    ));
    for (name, p50, p95) in durations {
        lines.push(Line::styled(row(name, &p50, &p95), style));
    }
}

fn push_context(
    lines: &mut Vec<Line<'static>>,
    theme: Theme,
    width: usize,
    snapshot: &UsageSnapshotV1,
) {
    let context = &snapshot.context_estimates;
    let shares: Vec<_> = context
        .shares
        .iter()
        .filter(|s| s.bytes > 0 && s.bucket != ContextBucket::Excluded)
        .filter_map(|s| Some((s, s.percent?)))
        .collect();
    lines.push(Line::styled(
        "Context estimates",
        Style::default().fg(theme.fg).add_modifier(Modifier::BOLD),
    ));
    if shares.is_empty() {
        lines.push(Line::styled(
            "No context estimates recorded.",
            Style::default().fg(theme.dim),
        ));
        return;
    }
    let colors = [
        theme.accent,
        theme.success,
        theme.warning,
        theme.tool,
        theme.title,
        theme.primary,
        theme.fg,
    ];
    let total: u128 = shares.iter().map(|(s, _)| u128::from(s.bytes)).sum();
    let mut bar = Line::default();
    let mut legend = Vec::new();
    let mut cumulative = 0;
    let mut start = 0;
    for (i, (share, percent)) in shares.iter().enumerate() {
        let glyph = ["█", "▓", "▒", "░"][i % 4];
        let style = Style::default().fg(colors[i % colors.len()]);
        // Round cumulative boundaries so the segments always fill the row.
        cumulative += u128::from(share.bytes);
        let end = ((cumulative * width as u128 + total / 2) / total) as usize;
        bar.spans
            .push(Span::styled(glyph.repeat(end - start), style));
        start = end;
        let label_width = width.saturating_sub(20).min(16);
        let label = elide(context_bucket_label(share.bucket), label_width);
        let bytes = compact_bytes(share.bytes);

        legend.push(Line::from(vec![
            Span::styled(glyph, style),
            Span::styled(
                format!(" {label:<label_width$} {bytes:>9} {percent:>5.1}%"),
                Style::default().fg(theme.fg),
            ),
        ]));
    }
    lines.push(bar);
    lines.push(Line::default());
    lines.extend(legend);
}

fn compact_bytes(bytes: u64) -> String {
    for (base, unit) in [
        (1_000_000_000_000, "TB"),
        (1_000_000_000, "GB"),
        (1_000_000, "MB"),
        (1_000, "KB"),
    ] {
        if bytes >= base {
            let value = format!("{:.1}", bytes as f64 / base as f64);
            return format!("{} {unit}", value.trim_end_matches(".0"));
        }
    }
    format!("{bytes} B")
}

fn context_bucket_label(bucket: ContextBucket) -> &'static str {
    match bucket {
        ContextBucket::Instructions => "Instructions",
        ContextBucket::ToolDefinitions => "Tool definitions",
        ContextBucket::Conversation => "Conversation",
        ContextBucket::ToolCalls => "Tool calls",
        ContextBucket::ToolResults => "Tool results",
        ContextBucket::Summary => "Summary",
        ContextBucket::Other => "Other",
        ContextBucket::Excluded => "Excluded",
    }
}

fn total_count(total: &Total<u64>) -> String {
    match total.value() {
        Some(value) => format!(
            "{}{}",
            compact_count(value),
            if total.is_partial() { "+" } else { "" }
        ),
        None => "—".to_owned(),
    }
}

fn total_money(total: &Total<Decimal>) -> String {
    match total.value() {
        Some(value) => {
            let marker = if total.is_partial() { "+" } else { "" };

            format!("{}{marker}", format_usd(value))
        }
        None => "—".to_owned(),
    }
}

fn format_ms(milliseconds: Option<f64>) -> String {
    match milliseconds {
        None => "—".to_owned(),
        Some(value) if value < 10.0 && value.fract() != 0.0 => format!("{value:.1}ms"),
        Some(value) => format!("{value:.0}ms"),
    }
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

    use super::hint_line;

    #[test]
    fn usage_reset_times_round_up_and_never_underflow() {
        for (at, label) in [
            (0, "reset due"),
            (101, "resets in 1m"),
            (8140, "resets in 2h 14m"),
            (266500, "resets in 3d 2h"),
        ] {
            assert_eq!(super::reset_label(at, 100), label);
        }
    }

    #[test]
    fn usage_calendar_matches_known_dates() {
        for (seconds, expected) in [
            (0, (1970, 1, 1)),
            (951_782_400, (2000, 2, 29)),
            (1_795_273_200, (2026, 11, 21)),
        ] {
            assert_eq!(super::civil_from_days(seconds / 86_400), expected);
        }
    }

    #[test]
    fn usage_compact_counts_and_shares() {
        assert_eq!(super::compact_count(1_400_000_000), "1.4B");
        assert_eq!(super::compact_count(999_999), "1M");
        assert_eq!(super::total_count(&Default::default()), "—");
        assert_eq!(super::meter(0, 100), "░".repeat(16));
        assert_eq!(super::meter(100, 100), "█".repeat(16));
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
            if width >= 63 {
                assert!(hint.contains("Tab/←→ section"), "width {width}: {hint:?}");
                assert!(hint.contains("PgUp/PgDn page"), "width {width}: {hint:?}");
            }
        }
    }
}
