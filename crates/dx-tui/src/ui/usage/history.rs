//! One UTC week of the all-time snapshot. Navigation never reloads provider data.
use dx_core::metrics::{UsageSnapshotV1, UsageTotalsV1};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

use super::{civil_from_days, compact_count, total_count};
use crate::state::{UsagePanel, UsagePanelScope};
use crate::theme::Theme;

const DAYS: [&str; 7] = ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"];
const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn range(monday: i64) -> String {
    let (year, m, d) = civil_from_days(monday);
    let (end_year, end_m, end_d) = civil_from_days(monday + 6);
    let first = MONTHS[m as usize - 1];
    let last = MONTHS[end_m as usize - 1];
    if year != end_year {
        format!("{first} {d}, {year} – {last} {end_d}, {end_year} UTC")
    } else {
        format!("{first} {d} – {last} {end_d}, {year} UTC")
    }
}

struct Day {
    tokens: u128,
    known: bool,
    partial: bool,
    today: bool,
    cells: [String; 4],
}

impl Day {
    fn new(index: usize, totals: Option<&UsageTotalsV1>, today: bool, covered: bool) -> Self {
        let mut cells = [
            DAYS[index].to_owned(),
            String::new(),
            String::new(),
            String::new(),
        ];
        let Some(t) = totals else {
            cells[1..].fill(if covered { "0" } else { "—" }.to_owned());
            return Self {
                tokens: 0,
                known: covered,
                partial: false,
                today,
                cells,
            };
        };
        cells[1] = compact_count(t.logical_requests);
        cells[2] = total_count(&t.input_tokens);
        cells[3] = total_count(&t.output_tokens);
        let counts = [&t.input_tokens, &t.output_tokens];
        Self {
            known: counts.iter().any(|t| t.value().is_some()),
            tokens: counts
                .iter()
                .filter_map(|t| t.value())
                .map(u128::from)
                .sum(),
            partial: counts.iter().any(|t| t.is_partial() || t.value().is_none()),
            today,
            cells,
        }
    }
}

pub(super) fn push(
    lines: &mut Vec<Line<'static>>,
    panel: &UsagePanel,
    snapshot: &UsageSnapshotV1,
    theme: Theme,
    width: usize,
) {
    let dim = Style::default().fg(theme.dim);
    if panel.scope == UsagePanelScope::Session {
        lines.push(Line::styled("Press s for All time history.", dim));
        return;
    }
    let today = (snapshot.coverage.generated_at / 86400) as i64;
    // 1970-01-01 was a Thursday.
    let monday = today - (today + 3).rem_euclid(7) - 7 * i64::from(panel.weeks_back);
    let trends = &snapshot.trends;
    let days: [Day; 7] = std::array::from_fn(|i| {
        let date = monday + i as i64;
        let totals = trends
            .daily
            .binary_search_by_key(&date, |bucket| (bucket.starts_at / 86400) as i64)
            .ok()
            .map(|j| &trends.daily[j].totals);
        let covered = date <= today
            && trends
                .coverage_start
                .is_some_and(|s| date >= (s / 86400) as i64);
        Day::new(i, totals, date == today, covered)
    });
    let total: u128 = days.iter().map(|day| day.tokens).sum();
    let partial = days.iter().any(|day| day.partial);
    let amount = if !days.iter().any(|d| d.known) {
        "—".to_owned()
    } else {
        format!(
            "{}{}",
            super::compact_amount(total),
            if partial { "+" } else { "" }
        )
    };
    let title = range(monday);
    let summary = format!("{amount} tokens");
    let bold = Style::default().fg(theme.fg).add_modifier(Modifier::BOLD);
    let gap = width
        .min(74)
        .saturating_sub(Span::raw(&title).width() + Span::raw(&summary).width());
    if gap >= 2 {
        lines.push(Line::styled(
            format!("{title}{}{summary}", " ".repeat(gap)),
            bold,
        ));
    } else {
        lines.push(Line::styled(title, bold));
        lines.push(Line::styled(summary, bold));
    }
    let peak = days.iter().map(|day| day.tokens).max().unwrap_or_default();
    let cell = days
        .iter()
        .flat_map(|d| &d.cells)
        .map(|s| Span::raw(s).width())
        .max()
        .unwrap_or(3)
        + 1;
    let available = width.saturating_sub(9);
    let columns = (available / cell).clamp(1, 7);
    // Keep a single scale even when a narrow terminal needs multiple rows.
    let columns = if (4..7).contains(&columns) {
        4
    } else {
        columns
    };
    let stride = (available / columns).min(9);
    for group in days.chunks(columns) {
        lines.push(Line::default());
        chart(lines, group, peak, stride, theme);
    }
}

fn chart(lines: &mut Vec<Line<'static>>, days: &[Day], peak: u128, stride: usize, theme: Theme) {
    const BLOCKS: [&str; 9] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"];
    let height = if days.len() == 7 { 6 } else { 3 };
    let dim = Style::default().fg(theme.dim);
    let normal = Style::default().fg(theme.fg);
    let accent = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    for level in (0..height).rev() {
        let mut line = Line::raw("         ");
        for day in days {
            let units = (day.tokens * height * 8).div_ceil(peak.max(1));
            let block = BLOCKS[units.saturating_sub(level * 8).min(8) as usize];
            let bar = block.repeat(if stride >= 6 { 3 } else { 1 });
            line.spans.push(Span::styled(
                format!("{bar:^stride$}"),
                if day.today {
                    accent
                } else {
                    Style::default().fg(theme.tool)
                },
            ));
        }
        lines.push(line);
    }
    for (i, label) in ["", "Requests", "Input", "Output"].iter().enumerate() {
        let mut line = Line::styled(format!("{label:<9}"), dim);
        for day in days {
            let cell = &day.cells[i];
            line.spans.push(Span::styled(
                format!("{cell:^stride$}"),
                if day.today { accent } else { normal },
            ));
        }
        lines.push(line);
    }
}
