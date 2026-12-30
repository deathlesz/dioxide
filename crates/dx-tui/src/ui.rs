//! Rendering. Everything here is a pure function of [`AppState`] so it can be
//! exercised with ratatui's `TestBackend`.

use crate::bridge::ModelRowExt;
use std::path::{Path, PathBuf};

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use crate::question::QuestionProgress;
use crate::state::{AppState, DownView, PlanChoice};
use crate::theme::Theme;
use crate::transcript::{
    CARD_GUTTER, TRANSCRIPT_RIGHT_INSET, mode_tint, mode_title, render_transcript,
};
use dx_core::question::Question;

pub use crate::transcript::{TranscriptLayout, WrapCache, wrap_ranges};

mod tabs;
mod usage;

pub fn render(frame: &mut Frame, state: &mut AppState, layout: &mut TranscriptLayout) {
    let screen = frame.area();
    let area = screen;

    if let Some(bg) = state.theme.bg {
        frame.render_widget(Block::default().style(Style::default().bg(bg)), screen);
    }

    let history_loading = match state.member.as_ref() {
        Some(member) => member.loading,
        None => state.banner_pending && state.transcript.entries.is_empty(),
    };
    let member_compacting = state
        .member
        .as_ref()
        .is_some_and(|member| member.compacting.is_some());
    let busy_spacing = u16::from(
        ((state.busy_indicator() && state.member.is_none()) || member_compacting)
            && !state.detached(),
    );
    let jump_height = u16::from(state.detached() || history_loading);
    let menu_open = state.overlays.question.is_some() || state.overlays.plan_choice.is_some();
    if state.help && menu_open {
        state.invalidate_palette();
    }
    let completion_height = if menu_open {
        0
    } else {
        completion_popup_height(state)
    };

    // Leave room for the composer's rail, padding, and at least one text cell.
    let max_inset = area.width.saturating_sub(4) / 2;
    let left = (CARD_GUTTER.len() as u16).min(max_inset);
    let right = TRANSCRIPT_RIGHT_INSET.min(max_inset);
    let composer_bounds = Rect {
        x: area.x + left,
        width: area.width - left - right,
        ..area
    };
    let composer_row = |row: Rect| Rect {
        y: row.y,
        height: row.height,
        ..composer_bounds
    };

    // The rows above the composer share its horizontal bounds too, so they
    // elide and wrap at the width they are drawn into.
    let row_width = composer_bounds.width as usize;
    let compact_drawer =
        area.height <= 16 && (state.board.open || state.activity.open) && !menu_open;
    // A rejected command or refused composer send is the only feedback it
    // gives, so it gets a row of its own. Otherwise real process and agent
    // progress keeps its notice; there is no roster, swarm line or viewing
    // banner taking a row above the composer.
    let notice = if let Some(notice) = state.refusal_notice.clone() {
        Some(notice)
    } else if status_keeps_its_row(state) {
        Some(state.status.clone())
    } else {
        queue_notice(state, row_width)
    };
    let follow_ups = follow_up_lines(state, row_width);
    let gap = busy_spacing;

    // Wrap the draft and locate the cursor once per frame. A visible member
    // target is chrome beside the text, so the draft wraps in the narrower
    // column after it.
    let available_width = composer_text_width(composer_bounds, 0).max(1);
    let destination_width = composer_destination_width(state, available_width);
    let text_width = available_width.saturating_sub(destination_width).max(1) as usize;
    state.composer_text_width = text_width;
    let composer = composer_layout(
        state.input_editor().as_str(),
        state.input_editor().cursor(),
        text_width,
    );
    let input_height = if menu_open { 0 } else { composer.height() + 4 };
    let footer_height = 1;
    // Skip the cosmetic margin when it would displace the minimum composer,
    // transcript, or footer on very short terminals.
    let bottom_padding = u16::from(area.height >= 8 && !compact_drawer);
    let notice_height = u16::from(notice.is_some());
    let follow_up_height = follow_ups.len() as u16;
    let reserved = 1_u16
        .saturating_add(gap)
        .saturating_add(jump_height)
        .saturating_add(notice_height)
        .saturating_add(follow_up_height)
        .saturating_add(footer_height)
        .saturating_add(bottom_padding);
    let panel_max = area
        .height
        .saturating_sub(reserved)
        .saturating_sub(input_height)
        .saturating_sub(completion_height) as usize;
    // The panel slot above the composer shares the composer's horizontal
    // bounds, so the whole column reads as one inset block.
    let panel_width = composer_bounds.width;
    // Reserve the same space below the composer for every activity tab.
    let drawer_max = panel_max.min(area.height as usize / 3);
    let drawer = (!menu_open && drawer_max >= 3 && state.drawer_view().is_some())
        .then(|| drawer_panel(state, panel_width, drawer_max));
    let activity =
        state.activity.open && state.activity.view == DownView::Mcp && !menu_open && panel_max >= 3;
    let panel_theme = tinted_theme(state);
    let menu = if drawer.is_some() {
        None
    } else if activity {
        Some(activity_panel(state, panel_width, panel_max.min(14)))
    } else if let Some(progress) = &state.overlays.question {
        Some(question_panel(
            progress,
            &panel_theme,
            panel_width,
            panel_max,
        ))
    } else if let Some(choice) = &state.overlays.plan_choice {
        Some(plan_panel(choice, &panel_theme, panel_width, panel_max))
    } else if state.overlays.usage.open && panel_max >= 1 {
        Some(usage::panel(state, panel_width, panel_max))
    } else {
        // The side answer is not part of the conversation, so it sits in the
        // panel slot above the composer rather than in the transcript.
        state.btw.panel.as_ref().map(|btw| {
            let rows = layout.sync_btw(btw, panel_width as usize, &panel_theme);

            btw_panel(btw, rows, &panel_theme, panel_width, panel_max)
        })
    };
    let panel_height = menu.as_ref().map(MenuPanel::height).unwrap_or(0);
    let drawer_height = drawer.as_ref().map(MenuPanel::height).unwrap_or(0);
    let mut rows = [0; 10];
    let mut remaining = area.height - bottom_padding;
    let mut allocate = |index, requested: u16| {
        let count = requested.min(remaining);
        rows[index] += count;
        remaining -= count;
    };

    let active = if menu_open {
        (5, panel_height)
    } else {
        (7, input_height)
    };
    allocate(active.0, 1);
    allocate(9, footer_height);
    allocate(0, 1);
    allocate(active.0, active.1.saturating_sub(1));
    allocate(2, jump_height);
    allocate(5, if menu_open { 0 } else { panel_height });
    allocate(6, completion_height);
    allocate(3, notice_height);
    allocate(4, follow_up_height);
    // Last, so a short terminal clips the drawer before it clips the composer,
    // the footer, or a notice.
    allocate(8, drawer_height);
    rows[0] += remaining;

    // Keep the spinner as the last transcript row, with a blank page row
    // beneath it when following the tail. Don't squeeze out a focused panel.
    let gap = gap.min(rows[0].saturating_sub(1));
    rows[0] -= gap;
    let mut y = area.y;
    let chunks = std::array::from_fn::<_, 10, _>(|index| {
        let height = rows[index];
        let section = Rect { y, height, ..area };
        y += height;
        if index == 0 {
            y += gap;
        }
        section
    });

    // Only the transcript knows whether its last visible row is a raised band.
    // Ask it to leave a separator if other dashboard rows don't already do so.
    let separate_tail = gap == 0
        && rows[1..5].iter().all(|height| *height == 0)
        && rows[5..8].iter().any(|height| *height != 0);

    // One renderer for both views: a member's conversation is a transcript of its
    // own, with its own layout cache, so switching views never rebuilds the
    // session's transcript.
    let focus_accent = composer_tint(state);
    match state.member.as_mut() {
        Some(member) => {
            let mut member_layout = std::mem::take(&mut member.layout);
            let theme = state.theme;
            let show_reasoning = state.reasoning.show_reasoning;
            let session_id = &state.header.session_id;
            let spinner_phase = state.turn.spinner_phase;
            let mut view = member.view(theme, show_reasoning, session_id, spinner_phase);
            view.focus_accent = focus_accent;

            render_transcript(
                frame,
                chunks[0],
                &mut view,
                &mut member_layout,
                separate_tail,
            );
            member.layout = member_layout;
        }
        None => {
            let mut view = state.view();

            render_transcript(frame, chunks[0], &mut view, layout, separate_tail);
        }
    }

    state.active_transcript_mut().jump_area = Rect::default();
    const JUMP: &str = "Jump to latest ↓";
    let jump_width = Span::raw(JUMP).width() as u16;
    let divider = chunks[2];
    let jump_row = composer_row(divider);
    if state.detached() && jump_row.height > 0 && jump_row.width >= jump_width {
        let jump_area = Rect::new(jump_row.right() - jump_width, jump_row.y, jump_width, 1);

        state.active_transcript_mut().jump_area = jump_area;
        frame.render_widget(
            Paragraph::new(Line::styled(
                JUMP,
                Style::default().fg(composer_tint(state)).bold(),
            )),
            jump_area,
        );
    }

    if history_loading && state.active_transcript().jump_area.is_empty() && !divider.is_empty() {
        frame.render_widget(
            Paragraph::new(
                Line::styled("Loading history…", Style::default().fg(state.theme.dim))
                    .alignment(ratatui::layout::Alignment::Right),
            ),
            divider,
        );
    }

    if let Some(notice) = notice.as_deref() {
        render_notice(frame, composer_row(chunks[3]), state, notice);
    }

    if !follow_ups.is_empty() {
        render_follow_ups(frame, composer_row(chunks[4]), state, &follow_ups);
    }

    if let Some(menu) = &menu {
        render_menu_panel(
            frame,
            composer_row(chunks[5]),
            &state.theme,
            composer_tint(state),
            menu,
        );
    }

    state.board.area = state.board.open.then_some(if drawer.is_some() {
        composer_row(chunks[8])
    } else {
        Rect::default()
    });
    state.activity.area = state.activity.open.then_some(if drawer.is_some() {
        composer_row(chunks[8])
    } else if activity {
        composer_row(chunks[5])
    } else {
        Rect::default()
    });

    render_completions(frame, composer_row(chunks[6]), composer_bounds, state);
    render_composer(frame, composer_row(chunks[7]), state, &composer);

    if let Some(drawer) = &drawer {
        let area = composer_row(chunks[8]);

        state.board.size_reader(
            state
                .board
                .reader_rows
                .min(area.height.saturating_sub(1) as usize),
        );
        render_menu_panel(frame, area, &state.theme, composer_tint(state), drawer);
    }

    render_footer(frame, composer_row(chunks[9]), state);

    let area = screen;
    if !menu_open && let Some(selected) = state.catalog.picker {
        render_picker(frame, area, state, selected);
    }

    if !menu_open && let Some(selected) = state.sessions.picker {
        render_session_picker(frame, area, state, selected);
    }

    if !menu_open && let Some(selected) = state.reasoning.picker {
        render_reasoning_picker(frame, area, state, selected);
    }

    if state.help && !menu_open {
        // Keep a refusal notice row visible while the palette stays open for
        // another selection: fit the palette above the notice row.
        let help_area = if state.refusal_notice.is_some() && chunks[3].height > 0 {
            Rect {
                height: chunks[3].y.saturating_sub(area.y),
                ..area
            }
        } else {
            area
        };
        render_help(frame, help_area, state);
    }

    if !menu_open && let Some(picker) = &state.login.picker {
        let rows = picker.rows();
        let popup = picker_popup(area, rows.len());
        render_picker_panel(
            frame,
            &state.theme,
            popup,
            Picker {
                title: "Login",
                search: Some(picker.search.as_str()),
                total: rows.len(),
                selected: picker.selected,
                limit: None,
                reserve: 0,
            },
            |window, width, _| {
                if rows.is_empty() {
                    return vec![hint_line(&state.theme, "No matches")];
                }
                window
                    .map(|i| {
                        let chosen = i == picker.selected;
                        let marker = if chosen { "> " } else { "  " };
                        Line::styled(
                            elide(&format!("{marker}{}", rows[i].1), width),
                            row_style(&state.theme, chosen),
                        )
                    })
                    .collect()
            },
        );
    }

    if !menu_open && state.login.modal.is_some() {
        render_login(frame, area, state);
    }

    if !menu_open
        && state.login.modal.is_none()
        && let Some(
            crate::state::OnboardingStep::Provider
            | crate::state::OnboardingStep::Models
            | crate::state::OnboardingStep::SelectingModel,
        ) = state.onboarding.as_ref().map(|onboarding| onboarding.step)
    {
        render_onboarding(frame, area, state);
    }
}

/// Draw the guided first-run setup over the dashboard.
///
/// Labels stay compact so every row fits a narrow terminal, while the selected
/// row's description and the reopening hints wrap inside the panel.
fn render_onboarding(frame: &mut Frame, area: Rect, state: &AppState) {
    let Some(onboarding) = state.onboarding.as_ref() else {
        return;
    };
    let theme = &state.theme;
    let dim = Style::default().fg(theme.dim);
    let width = area.width.saturating_sub(4).clamp(36, 72).min(area.width);
    let inner_width = floating_content_width(width);
    let mut lines = Vec::new();

    match onboarding.step {
        crate::state::OnboardingStep::Provider => {
            lines.extend(wrapped_line(
                "Choose a provider to sign in.",
                inner_width,
                dim,
            ));
            lines.push(Line::default());
            let rows = onboarding.visible_rows();
            for (index, (label, _)) in rows.iter().enumerate() {
                let chosen = index == onboarding.selected;
                let marker = if chosen { "→ " } else { "  " };
                let marker_style = if chosen {
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    dim
                };
                let label_style = if chosen {
                    Style::default()
                        .fg(theme.accent)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(theme.fg).add_modifier(Modifier::BOLD)
                };
                lines.push(Line::from(vec![
                    Span::styled(marker, marker_style),
                    Span::styled(*label, label_style),
                ]));
            }
            if let Some((label, description)) = rows.get(onboarding.selected) {
                lines.push(Line::default());
                lines.extend(wrapped_line(
                    &format!("{label}: {description}"),
                    inner_width,
                    dim,
                ));
            }
            lines.push(Line::default());
            lines.extend(wrapped_line(
                "↑/↓ move · Enter select · Esc skip",
                inner_width,
                dim,
            ));
            lines.extend(wrapped_line("Reopen later: /onboarding", inner_width, dim));
        }
        crate::state::OnboardingStep::Models => {
            lines.push(Line::styled("Signed in to dx.", dim));
            lines.push(Line::default());
            let hint = if state.catalog_pending() {
                lines.extend(wrapped_line(
                    "Discovering available models…",
                    inner_width,
                    Style::default().fg(theme.fg),
                ));
                "Esc skip · /onboarding reopens"
            } else if let Some(warning) = &state.catalog.warning {
                lines.push(Line::styled(
                    "Model discovery failed:",
                    Style::default().fg(theme.error),
                ));
                lines.extend(capped_wrap(
                    warning,
                    inner_width,
                    5,
                    Style::default().fg(theme.error),
                ));
                "R retry · Enter or Esc skip"
            } else {
                lines.extend(wrapped_line(
                    "No models were discovered for this account.",
                    inner_width,
                    Style::default().fg(theme.error),
                ));
                "R retry · Enter or Esc skip"
            };
            lines.push(Line::default());
            lines.extend(wrapped_line(hint, inner_width, dim));
        }
        crate::state::OnboardingStep::ChoosingModel => {}
        crate::state::OnboardingStep::SelectingModel => {
            lines.extend(wrapped_line(
                "Saving default model…",
                inner_width,
                Style::default().fg(theme.fg),
            ));
        }
    }

    let popup = centered(area, width, floating_height(lines.len() + 1));
    let body = floating_panel(frame, popup, theme, "Set up dx");
    frame.render_widget(Paragraph::new(lines), body);
}

fn wrapped_line(text: &str, width: usize, style: Style) -> Vec<Line<'static>> {
    wrap_words(text, width)
        .into_iter()
        .map(|line| Line::styled(line, style))
        .collect()
}

fn capped_wrap(text: &str, width: usize, max_lines: usize, style: Style) -> Vec<Line<'static>> {
    let mut lines = wrap_words(text, width);
    if lines.len() > max_lines {
        lines.truncate(max_lines.max(1));
        if let Some(last) = lines.last_mut() {
            last.push('…');
        }
    }
    lines
        .into_iter()
        .map(|line| Line::styled(line, style))
        .collect()
}

/// The context window of the conversation on screen.
///
/// A member is measured against the limit normalized from its own route and
/// model, never the session catalog's limit; an unknown member limit stays
/// unknown.
fn active_context_limit(state: &AppState) -> Option<u64> {
    match &state.member {
        Some(member) => member.context_limit.filter(|limit| *limit > 0),
        None => state.catalog.context_limit.filter(|limit| *limit > 0),
    }
}

fn context_percent(state: &AppState) -> Option<f64> {
    let used = state.active_usage().context_used?;
    let limit = active_context_limit(state)?;

    Some(used as f64 / limit as f64 * 100.0)
}

fn usage_cost(state: &AppState) -> Option<String> {
    let usage = state.active_usage();
    let cost = usage.cost_usd.value()?;
    let marker = partial_marker(usage.cost_usd.is_partial());

    Some(format!("{}{marker}", dx_core::usage::format_usd(cost)))
}

/// Mark a total that could not count every reading.
///
/// A trailing `+` matches the ledger's own `12k+` labels: the shown part is
/// exact, and something it should include is unknown.
fn partial_marker(partial: bool) -> &'static str {
    if partial { "+" } else { "" }
}

fn padded_cell(text: &str, width: usize) -> String {
    let mut cell = elide(text, width);
    let padding = width.saturating_sub(Span::raw(&cell).width());
    cell.push_str(&" ".repeat(padding));
    cell
}

fn right_cell(text: &str, width: usize) -> String {
    let cell = elide(text, width);
    let padding = width.saturating_sub(Span::raw(&cell).width());

    format!("{}{cell}", " ".repeat(padding))
}

/// The columns shared by every roster row at one viewport width.
///
/// Widths depend only on the viewport, never on the rows currently shown,
/// selected or ticking, so every drawer keeps its name, state, elapsed and
/// metadata columns in the same cells while data changes.
#[derive(Debug, Clone, Copy)]
struct DrawerColumns {
    width: usize,
    name: usize,
    status: usize,
    elapsed: usize,
    meta: usize,
    gap: usize,
}

impl DrawerColumns {
    const MARKER: &'static str = "› ";
    const GUTTER: &'static str = "  ";

    fn for_width(width: usize) -> Self {
        let width = width.max(1);
        let gap = if width >= 48 { 2 } else { 1 };
        let status = 11;
        let elapsed = if width >= 44 { 6 } else { 0 };
        let show_meta = width >= 60;
        let mut fixed = Span::raw(Self::MARKER).width() + gap + status;

        if elapsed > 0 {
            fixed += gap + elapsed;
        }
        if show_meta {
            fixed += gap;
        }

        let room = width.saturating_sub(fixed);
        let name = if show_meta {
            room.saturating_sub((width / 5).clamp(16, 24)).max(1)
        } else {
            room.max(1)
        };
        let meta = if show_meta {
            room.saturating_sub(name)
        } else {
            0
        };

        Self {
            width,
            name,
            status,
            elapsed,
            meta,
            gap,
        }
    }

    fn row(
        &self,
        selected: bool,
        name: &str,
        status: &str,
        elapsed: Option<u128>,
        meta: &str,
    ) -> String {
        let marker = if selected { Self::MARKER } else { Self::GUTTER };
        let gap = " ".repeat(self.gap);
        let mut line = String::new();

        line.push_str(marker);
        line.push_str(&padded_cell(name, self.name));
        line.push_str(&gap);
        let status = if status == "sleeping (queued)" {
            "queued"
        } else {
            status
        };
        line.push_str(&padded_cell(status, self.status));
        if self.elapsed > 0 {
            let time = elapsed
                .map(crate::state::format_elapsed)
                .unwrap_or_default();
            line.push_str(&gap);
            line.push_str(&right_cell(&time, self.elapsed));
        }
        if self.meta > 0 {
            line.push_str(&gap);
            line.push_str(&padded_cell(meta, self.meta));
        }
        elide(&line, self.width)
    }
}

fn drawer_panel(state: &mut AppState, width: u16, max_rows: usize) -> MenuPanel {
    let views = state.drawer_tabs();
    let labels: Vec<_> = views.iter().copied().map(view_title).collect();
    let active = views
        .iter()
        .position(|v| Some(*v) == state.drawer_view())
        .unwrap_or(0);
    let (strip, start) = tabs::strip_with_start(
        &tinted_theme(state),
        &labels,
        active,
        width.saturating_sub(1) as usize,
    );
    // Hit ranges are relative to the drawer, after its left rail.
    state.activity.tab_hits.clear();
    let mut x = 1;
    for (span, view) in strip.spans.iter().zip(&views[start..]) {
        let end = x + span.width() as u16;
        state.activity.tab_hits.push((x..end, *view));
        x = end;
    }
    let mut panel = if state.board.open {
        board_panel(state, width, max_rows - 1)
    } else {
        activity_panel(state, width, max_rows - 1)
    };
    panel.body.insert(0, strip);
    panel.body.resize(max_rows - 1, Line::default());
    panel
}

fn board_panel(state: &mut AppState, width: u16, max_rows: usize) -> MenuPanel {
    let theme = &tinted_theme(state);
    let width = width.saturating_sub(1).max(1) as usize;
    let Some(swarm) = state.swarm.as_ref() else {
        return MenuPanel {
            body: vec![Line::from("no swarm in this session")],
            hint: hint_line(theme, "esc close"),
            cursor: None,
        }
        .clipped(max_rows, theme);
    };

    let mut body = vec![Line::styled(
        elide(&swarm.header(), width),
        Style::default()
            .fg(theme.title)
            .add_modifier(Modifier::BOLD),
    )];

    // The reader owns the drawer body ahead of the roster and feed. Its cached
    // markdown is windowed to the rows the frame gives it, and the offset is
    // clamped here so a shorter resize can never strand the reader past its last
    // page.
    if let Some(id) = state.board.reader {
        let compact = max_rows <= 4;
        if compact {
            body.clear();
        }
        let height = max_rows.saturating_sub(if compact { 1 } else { 2 });
        let (lines, offset, total) = match swarm.posts.iter().find(|post| post.id == id) {
            Some(post) => reader_lines(&mut state.board, post, height, width, theme),
            None => (Vec::new(), 0, 0),
        };

        state.board.reader_rows = height;
        body.extend(lines);

        let position = if total == 0 {
            "0/0".to_owned()
        } else {
            format!("{}/{}", (offset + 1).min(total), total)
        };
        let full = format!("reader · {position} · j/k row · pgup/pgdn page · enter/esc back");
        let compact = format!("#{id} · {position} · Esc back");
        let hint = fitted_hint(width, &full, &compact);

        return MenuPanel {
            body,
            hint: hint_line(theme, hint),
            cursor: None,
        }
        .clipped(max_rows, theme);
    }

    use crate::board::{Board, Pane};
    let board = &state.board;
    if max_rows < 4 {
        body.clear();
    } else if max_rows >= 7 {
        body.push(Line::default());
    }
    let height = max_rows.saturating_sub(body.len() + 1);
    let columns = DrawerColumns::for_width(width);
    let hint = match board.pane {
        Pane::Roster => {
            let rows = Board::roster(state);
            let selected = board.roster_index(&rows);
            let first = (selected + 1).saturating_sub(height);
            for (i, row) in rows.iter().enumerate().skip(first).take(height) {
                let model = state.model_display_name(&row.model);
                let label = &row.label;
                let with_glyph = format!("{} {}", row.glyph(), label);
                // Keep the member address readable first: a narrow name column
                // drops the glyph before it elides the name itself.
                let name = if Span::raw(&with_glyph).width() <= columns.name {
                    with_glyph
                } else {
                    label.clone()
                };
                body.push(Line::styled(
                    columns.row(i == selected, &name, &row.status, row.elapsed_ms, &model),
                    drawer_row_style(theme, i == selected),
                ));
            }
            fitted_hint(
                width,
                "↑↓ select · Enter open · m steer · Tab switch · Esc close",
                "Enter open · Tab · Esc close",
            )
            .to_owned()
        }
        Pane::Feed => {
            let posts = board.posts(swarm);
            let selected = board.post_index(&posts);
            let first = selected.map_or(0, |i| (i + 1).saturating_sub(height));
            if posts.is_empty() {
                body.push(hint_line(theme, "No posts"));
            }
            for (i, post) in posts.iter().enumerate().skip(first).take(height) {
                let sender = format!("#{} {}", post.id, post.sender());
                let row = if width < 45 {
                    format!("{sender} · {}", post.summary())
                } else {
                    format!(
                        "{}   {}   {}",
                        padded_cell(&sender, (width / 3).min(26)),
                        post.clock(),
                        post.summary()
                    )
                };
                body.push(Line::styled(
                    elide(&row, width),
                    drawer_row_style(theme, Some(i) == selected),
                ));
            }
            if board.filtering {
                format!("filter: {}▏ · Enter keep · Esc clear", board.filter)
            } else if !board.filter.is_empty() {
                format!("filter: {} · Esc clear · Enter read", board.filter)
            } else {
                fitted_hint(
                    width,
                    "Enter read · Tab switch · f follow · p filter · Esc close",
                    "Enter read · Tab · Esc close",
                )
                .to_owned()
            }
        }
    };
    if max_rows >= 7 && body.len() + 1 < max_rows {
        body.push(Line::default());
    }
    MenuPanel {
        body,
        hint: hint_line(theme, &hint),
        cursor: None,
    }
    .clipped(max_rows, theme)
}

fn row_style(theme: &Theme, selected: bool) -> Style {
    if selected {
        Style::default().fg(theme.fg).bg(theme.element).bold()
    } else {
        Style::default().fg(theme.fg)
    }
}

/// The reader's cached lines windowed to `height` rows, plus the first row
/// shown and the post's total row count.
///
/// The markdown is cached on the board by post, width, and theme: the drawer
/// redraws at least once a second while members work, and re-parsing a post of a
/// few kilobytes for the few rows that fit is the most expensive part of that
/// frame. The height and the offset only window the cached lines; the layout
/// reserves every other row, so `height` is exactly what the reader shows. The
/// offset is clamped here as well, so a resize cannot leave it past the last
/// page.
fn reader_lines(
    board: &mut crate::board::Board,
    post: &crate::state::PostView,
    height: usize,
    width: usize,
    theme: &Theme,
) -> (Vec<Line<'static>>, usize, usize) {
    if board.cached_reader(post.id, width, *theme).is_none() {
        board.cache_reader(post.id, width, *theme, render_reader(post, width, theme));

        #[cfg(test)]
        {
            board.reader_renders += 1;
        }
    }

    let lines = board.cached_reader(post.id, width, *theme);
    let total = lines.map_or(0, |lines| lines.len());
    let offset = board.reader_offset.min(total.saturating_sub(height.max(1)));
    let visible = lines
        .unwrap_or_default()
        .iter()
        .skip(offset)
        .take(height)
        .cloned()
        .collect();

    board.reader_offset = offset;

    (visible, offset, total)
}

/// One post's header and markdown, as the reader draws it.
fn render_reader(post: &crate::state::PostView, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let mut lines = vec![Line::styled(
        elide(&format!("#{} {}", post.id, post.sender()), width),
        Style::default().fg(theme.dim),
    )];

    for line in crate::markdown::render(&post.text, width, theme) {
        let mut row = Line::from(line.spans);

        if let Some(band) = line.band {
            row = row.style(Style::default().bg(band));
        }

        lines.push(row);
    }

    lines
}

fn view_title(view: DownView) -> &'static str {
    match view {
        DownView::Agents => "Subagents",
        DownView::Processes => "Processes",
        DownView::Tasks => "Tasks",
        DownView::Mcp => "MCP servers",
        DownView::Board => "Board",
    }
}

fn empty_text(state: &AppState, view: DownView) -> &'static str {
    match view {
        DownView::Agents => "No subagents",
        DownView::Processes => "No processes",
        DownView::Tasks => "No tasks",
        DownView::Mcp if state.mcp_pending() => "starting MCP servers…",
        DownView::Mcp => "No MCP servers configured",
        DownView::Board => "",
    }
}

fn confirm_hint(width: usize) -> String {
    fitted_hint(width, "Enter confirm · Esc cancel", "Enter · Esc cancel").to_owned()
}

fn list_hint(
    view: DownView,
    rows: &[crate::activity::Row<'_>],
    selected: usize,
    pending: bool,
    width: usize,
) -> String {
    if rows.is_empty() {
        return "Esc close".to_owned();
    }
    let target = rows.get(selected);
    let stop = target.is_some_and(|row| row.actions.stop) && !pending;
    let resume = target.is_some_and(|row| row.actions.resume) && !pending;

    match view {
        DownView::Agents => fitted_hint(
            width,
            "↑↓ select · Enter open · m steer · Esc close",
            "Enter open · m steer · Esc",
        )
        .to_owned(),
        DownView::Processes => {
            if stop {
                fitted_hint(
                    width,
                    "↑↓ select · Enter details · s stop · Esc close",
                    "Enter details · s stop · Esc",
                )
                .to_owned()
            } else {
                fitted_hint(
                    width,
                    "↑↓ select · Enter details · Esc close",
                    "Enter details · Esc",
                )
                .to_owned()
            }
        }
        DownView::Tasks => fitted_hint(
            width,
            "↑↓ select · Enter details · Esc close",
            "Enter details · Esc",
        )
        .to_owned(),
        DownView::Mcp => {
            let full = match (stop, resume) {
                (true, _) => "↑↓ select · Enter details · s stop · Esc close",
                (_, true) => "↑↓ select · Enter details · r resume · Esc close",
                _ => "↑↓ select · Enter details · Esc close",
            };
            let compact = match (stop, resume) {
                (true, _) => "Enter details · s stop · Esc",
                (_, true) => "Enter details · r resume · Esc",
                _ => "Enter details · Esc",
            };
            fitted_hint(width, full, compact).to_owned()
        }
        DownView::Board => "Esc close".to_owned(),
    }
}

fn detail_hint(
    view: DownView,
    target: Option<&crate::activity::Row<'_>>,
    pending: bool,
    width: usize,
) -> String {
    let stop = target.is_some_and(|row| row.actions.stop) && !pending;
    let resume = target.is_some_and(|row| row.actions.resume) && !pending;

    match view {
        DownView::Processes => {
            if stop {
                fitted_hint(width, "↑↓ scroll · s stop · Esc back", "s stop · Esc back").to_owned()
            } else {
                fitted_hint(width, "↑↓ scroll · Esc back", "Esc back").to_owned()
            }
        }
        DownView::Tasks => fitted_hint(width, "↑↓ scroll · Esc back", "Esc back").to_owned(),
        DownView::Mcp => {
            let full = match (stop, resume) {
                (true, _) => "↑↓ scroll · s stop · Esc back",
                (_, true) => "↑↓ scroll · r resume · Esc back",
                _ => "↑↓ scroll · Esc back",
            };
            let compact = match (stop, resume) {
                (true, _) => "s stop · Esc back",
                (_, true) => "r resume · Esc back",
                _ => "Esc back",
            };
            fitted_hint(width, full, compact).to_owned()
        }
        DownView::Agents | DownView::Board => "Esc back".to_owned(),
    }
}

fn process_detail_content(
    drawer: &crate::activity::Activity,
    rows: &[crate::activity::Row<'_>],
    id: &str,
    width: usize,
) -> (String, Vec<String>) {
    let header = rows.iter().find(|row| row.id == id).map_or_else(
        || "process".to_owned(),
        |row| match row.elapsed_ms {
            Some(elapsed) => format!(
                "{} · {} · {}",
                row.name,
                row.status,
                crate::state::format_elapsed(elapsed)
            ),
            None => format!("{} · {}", row.name, row.status),
        },
    );
    let lines = match drawer.output.as_deref() {
        Some("") => vec!["no output".to_owned()],
        Some(output) => output
            .split('\n')
            .flat_map(|line| composer_lines(line, width))
            .collect(),
        None => vec!["Loading process output…".to_owned()],
    };

    (header, lines)
}

fn task_detail_content(state: &AppState, id: &str, width: usize) -> (String, Vec<String>) {
    let Some(task) = state.agents.tasks.iter().find(|task| task.id == id) else {
        return (
            id.to_owned(),
            vec!["task is no longer available".to_owned()],
        );
    };
    let header = format!(
        "{} · {}",
        task.id,
        crate::activity::task_status_label(task.state)
    );
    let mut lines = Vec::new();

    // Task snapshots carry no separate description, so the title is also the
    // detail body line.
    if task.title.is_empty() {
        lines.push("No title".to_owned());
    } else {
        lines.extend(composer_lines(&task.title, width));
    }
    if task.deps.is_empty() {
        lines.push("No dependencies".to_owned());
    } else {
        let label = if task.blocked {
            "Blocked by"
        } else {
            "Depends on"
        };
        for dep in &task.deps {
            let title = state
                .agents
                .tasks
                .iter()
                .find(|candidate| candidate.id == *dep)
                .map_or("missing task", |candidate| candidate.title.as_str());
            let text = format!("{label} {dep} · {title}");
            lines.extend(composer_lines(&text, width));
        }
    }

    (header, lines)
}

fn mcp_detail_content(state: &AppState, id: &str, width: usize) -> (String, Vec<String>) {
    let Some(server) = state.discovery.mcp.iter().find(|server| server.name == id) else {
        let text = if state.mcp_pending() {
            "starting MCP servers…"
        } else {
            "server is no longer available"
        };
        return (id.to_owned(), vec![text.to_owned()]);
    };
    let status = crate::activity::mcp_status_label(server.state);
    let tools = server.tools.len();
    let header = if tools == 0 {
        format!("{} · {}", server.name, status)
    } else {
        format!(
            "{} · {} · {} tool{}",
            server.name,
            status,
            tools,
            if tools == 1 { "" } else { "s" }
        )
    };
    let mut lines = Vec::new();

    if let crate::bridge::McpLifecycle::Stopping { active_calls } = server.state {
        lines.push("Draining active calls…".to_owned());
        if active_calls > 0 {
            lines.push(format!(
                "{active_calls} active call{}",
                if active_calls == 1 { "" } else { "s" }
            ));
        }
    }
    if server.tools.is_empty() {
        lines.push("No tools available".to_owned());
    } else {
        lines.push("Tools:".to_owned());
        for tool in &server.tools {
            lines.extend(composer_lines(&format!("  {tool}"), width));
        }
    }
    if !server.detail.is_empty() {
        lines.extend(composer_lines(&server.detail, width));
    }

    (header, lines)
}

fn activity_panel(state: &AppState, width: u16, max_rows: usize) -> MenuPanel {
    let drawer = &state.activity;
    let theme = &tinted_theme(state);
    let width = width.saturating_sub(1).max(1) as usize;
    let columns = DrawerColumns::for_width(width);
    let rows = drawer.rows(state);
    let selected = drawer.selected(&rows);
    let detail_target = drawer
        .detail
        .as_ref()
        .and_then(|(_, id)| rows.iter().find(|row| row.id == id));
    let in_detail = drawer.detail.is_some() || drawer.output.is_some();
    let pending = if drawer.view == DownView::Processes {
        drawer
            .pending
            .as_deref()
            .or(state.processes.pending_stop.as_deref())
    } else if drawer.view == DownView::Mcp {
        drawer.pending.as_deref().filter(|id| {
            rows.iter()
                .any(|row| row.id == *id && row.generation == drawer.pending_generation)
        })
    } else {
        drawer.pending.as_deref()
    };
    let display_name = |id: &str| {
        rows.iter().find(|row| row.id == id).map_or_else(
            || {
                if drawer.view == DownView::Processes {
                    "process"
                } else {
                    id
                }
                .to_owned()
            },
            |row| row.name.clone(),
        )
    };
    let notice = if let Some(id) = &drawer.confirm {
        Some(format!("Stop {}?", display_name(id)))
    } else if let Some(id) = pending {
        if drawer.view == DownView::Mcp && drawer.pending_resume {
            Some(format!("Resuming {}…", display_name(id)))
        } else {
            Some(format!("Stopping {}…", display_name(id)))
        }
    } else {
        drawer.stop_message.clone()
    };
    let reserve_notice = usize::from(notice.is_some());
    let mut body = Vec::new();
    let hint = if in_detail {
        let id = drawer.detail.as_ref().map_or("", |(_, id)| id.as_str());
        let (header, lines) = match drawer.view {
            DownView::Processes => process_detail_content(drawer, &rows, id, width),
            DownView::Tasks => task_detail_content(state, id, width),
            DownView::Mcp => mcp_detail_content(state, id, width),
            DownView::Agents | DownView::Board => (id.to_owned(), Vec::new()),
        };
        let capacity = max_rows.saturating_sub(1).saturating_sub(reserve_notice);
        if capacity > 1 || lines.is_empty() && capacity > 0 {
            body.push(Line::styled(
                elide(&header, width),
                Style::default().fg(theme.title).bold(),
            ));
        }
        let lines_capacity = capacity.saturating_sub(body.len());
        let first = drawer
            .detail_scroll
            .min(lines.len().saturating_sub(lines_capacity));
        for line in lines.into_iter().skip(first).take(lines_capacity) {
            body.push(Line::from(elide(&line, width)));
        }
        if drawer.confirm.is_some() {
            confirm_hint(width)
        } else {
            detail_hint(drawer.view, detail_target, pending.is_some(), width)
        }
    } else {
        if drawer.view == DownView::Mcp {
            body.push(Line::styled(
                view_title(drawer.view),
                Style::default().fg(theme.title).bold(),
            ));
        }
        if max_rows >= 6 {
            body.push(Line::default());
        }
        let rows_capacity = max_rows
            .saturating_sub(1)
            .saturating_sub(reserve_notice)
            .saturating_sub(body.len())
            .saturating_sub(usize::from(rows.is_empty()));
        if rows.is_empty() {
            body.push(Line::from(elide(empty_text(state, drawer.view), width)));
        } else {
            let first = selected.saturating_sub(rows_capacity.saturating_sub(1));
            for (index, row) in rows.iter().enumerate().skip(first).take(rows_capacity) {
                let line = columns.row(
                    index == selected,
                    &row.name,
                    &row.status,
                    row.elapsed_ms,
                    &row.meta,
                );
                body.push(Line::styled(
                    line,
                    drawer_row_style(theme, index == selected),
                ));
            }
        }
        if drawer.confirm.is_some() {
            confirm_hint(width)
        } else {
            list_hint(drawer.view, &rows, selected, pending.is_some(), width)
        }
    };

    if let Some(notice) = notice {
        body.push(Line::styled(
            elide(&notice, width),
            Style::default().fg(theme.warning),
        ));
    }

    MenuPanel {
        body,
        hint: hint_line(theme, &elide(&hint, width)),
        cursor: None,
    }
    .clipped(max_rows, theme)
}

/// Maximum rendered rows in the Model and Reasoning pickers.
const PICKER_MAX_ROWS: usize = 8;

/// Window a result list around its selected item without changing result indices.
///
/// This is the one visible-range calculation for picker drawing, selection and
/// later mouse hit testing.
pub(crate) fn picker_window(
    total: usize,
    selected: usize,
    capacity: usize,
) -> std::ops::Range<usize> {
    let count = capacity.min(total);
    let first = selected
        .min(total.saturating_sub(1))
        .saturating_sub(count / 2)
        .min(total - count);

    first..first + count
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(area.width);
    let height = height.min(area.height);

    Rect::new(
        area.x + (area.width - width) / 2,
        area.y + (area.height - height) / 2,
        width,
        height,
    )
}

/// Space a floating panel puts between its left rail and content.
///
/// Vertical space is left to the centered popup's outer gap instead of being
/// subtracted inside the panel: a threshold that turned padding on as the
/// terminal grew would leave fewer content rows on a taller screen.
fn floating_margins(area: Rect) -> ratatui::layout::Margin {
    ratatui::layout::Margin {
        horizontal: u16::from(area.width >= 4),
        vertical: 0,
    }
}

/// Width available inside a floating panel of the given outer width.
fn floating_content_width(width: u16) -> usize {
    let rail = u16::from(width > 1);
    let margin = floating_margins(Rect::new(0, 0, width, 0)).horizontal;

    width.saturating_sub(rail + 2 * margin).max(1) as usize
}

/// Outer height needed for a floating panel with `rows` content rows.
///
/// Every row is content or the title header, so growing the terminal never
/// reduces the number of rows a picker can show.
fn floating_height(rows: usize) -> u16 {
    rows.max(1).min(u16::MAX as usize) as u16
}

/// Draw shared floating panel chrome: clear the area, paint the raised
/// background and thick gray left rail, then draw the muted `esc` upper left
/// with the centered title beside it. Returns the body below the header with
/// every margin already applied.
fn floating_panel(frame: &mut Frame<'_>, area: Rect, theme: &Theme, title: &str) -> Rect {
    if area.is_empty() {
        return Rect::default();
    }

    let mut block = Block::default().style(Style::default().bg(theme.raised).fg(theme.fg));
    if area.width > 1 {
        block = block
            .borders(Borders::LEFT)
            .border_type(BorderType::Thick)
            .border_style(Style::default().fg(theme.border_active));
    }
    let inner = block.inner(area);
    frame.render_widget(ratatui::widgets::Clear, area);
    frame.render_widget(block, area);

    let content = inner.inner(floating_margins(area));
    if content.height == 0 || content.width == 0 {
        return Rect::new(content.x, content.y, content.width, 0);
    }

    let header = Rect::new(content.x, content.y, content.width, 1);
    let esc = "esc";
    let esc_width = Span::raw(esc).width() as u16;
    frame.render_widget(
        Paragraph::new(Line::styled(esc, Style::default().fg(theme.dim))),
        Rect::new(header.x, header.y, esc_width.min(header.width), 1),
    );

    // Keep equal space on both sides of the centered title, enough that the
    // upper-left Esc can never share a cell with it.
    let title_room = header.width.saturating_sub(esc_width.saturating_mul(2));
    let title_text = elide(title, title_room as usize);
    let title_width = Span::raw(&title_text).width() as u16;
    if title_width > 0 {
        let x = header.x + (header.width - title_width) / 2;
        frame.render_widget(
            Paragraph::new(Line::styled(
                title_text,
                Style::default().fg(theme.title).bold(),
            )),
            Rect::new(x, header.y, title_width, 1),
        );
    }

    Rect::new(
        content.x,
        content.y + 1,
        content.width,
        content.height.saturating_sub(1),
    )
}

struct Picker<'a> {
    title: &'a str,
    search: Option<&'a str>,
    total: usize,
    selected: usize,
    /// Cap on rendered list rows. `None` lets the terminal height decide.
    limit: Option<usize>,
    /// Non-list rows the caller's closure appends below the window.
    reserve: usize,
}

fn render_picker_panel(
    frame: &mut Frame,
    theme: &Theme,
    popup: Rect,
    picker: Picker<'_>,
    rows: impl FnOnce(std::ops::Range<usize>, usize, usize) -> Vec<Line<'static>>,
) {
    let body = floating_panel(frame, popup, theme, picker.title);
    let width = body.width as usize;
    let height = body.height as usize;
    let dim = Style::default().fg(theme.dim);
    let filter = picker.search.filter(|_| height >= 2);
    let available = height.saturating_sub(usize::from(filter.is_some()));
    let list_capacity = available
        .saturating_sub(picker.reserve)
        .min(picker.limit.unwrap_or(usize::MAX));
    let window = picker_window(picker.total, picker.selected, list_capacity);
    let mut lines = Vec::new();

    if let Some(filter) = filter {
        lines.push(Line::styled(
            elide(&format!("Search: {filter}▏"), width),
            dim,
        ));
    }
    lines.extend(
        rows(window, width, list_capacity)
            .into_iter()
            .take(available),
    );
    frame.render_widget(Paragraph::new(lines), body);
}

fn render_help(frame: &mut Frame, area: Rect, state: &mut AppState) {
    let theme = state.theme;
    let filter = state.palette_filter.as_str().to_owned();
    let rows = crate::commands::palette_rows(state, &filter);
    let results = rows
        .iter()
        .map(crate::commands::PaletteRow::id)
        .collect::<Vec<_>>();
    let popup = picker_popup(area, rows.len().saturating_add(1));
    let body = floating_panel(frame, popup, &theme, "Commands");
    let width = body.width as usize;
    let height = body.height as usize;
    let has_filter = height >= 2;
    let available = height.saturating_sub(usize::from(has_filter));
    let selected = if rows.is_empty() || state.palette_selection_missing {
        None
    } else {
        Some(state.palette_index.min(rows.len() - 1))
    };
    let selected_index = selected.unwrap_or_else(|| {
        if rows.is_empty() {
            0
        } else {
            state.palette_index.min(rows.len() - 1)
        }
    });
    let group = |row: &crate::commands::PaletteRow| row.group();
    let mut lines = Vec::new();

    if has_filter {
        lines.push(Line::styled(
            elide(&format!("Search: {filter}▏"), width),
            Style::default().fg(theme.dim),
        ));
    }

    let mut display = Vec::new();
    if rows.is_empty() {
        display.push((None, hint_line(&theme, "No matches")));
    } else {
        // Budget headings before drawing. Compact panes show the active group
        // once rather than sacrificing the selected command to group chrome.
        let mut window = picker_window(rows.len(), selected_index, available);
        let mut grouped = false;
        if available >= 7 {
            let headings = rows[window.clone()]
                .chunk_by(|a, b| group(a) == group(b))
                .count();
            if headings < available {
                window = picker_window(rows.len(), selected_index, available - headings);
                grouped = window.len()
                    + rows[window.clone()]
                        .chunk_by(|a, b| group(a) == group(b))
                        .count()
                    <= available;
            }
        }
        if !grouped && available >= 2 {
            if let Some(row) = selected.and_then(|index| rows.get(index)) {
                display.push((
                    None,
                    hint_line(&theme, &format!("Selected group: {}", group(row))),
                ));
            }
            window = picker_window(rows.len(), selected_index, available - display.len());
        }

        let mut previous = None;
        for index in window {
            let row = &rows[index];
            if grouped && previous != Some(row.group()) {
                display.push((None, hint_line(&theme, row.group())));
                previous = Some(row.group());
            }

            let chosen = selected == Some(index);
            let marker = if chosen { '›' } else { ' ' };
            let shortcut = row.shortcut();
            let shortcut = if shortcut.is_empty() {
                String::new()
            } else {
                format!(" [{shortcut}]")
            };
            let row_text = format!("{marker} {}{shortcut} — {}", row.name(), row.description());

            display.push((
                Some(row.id()),
                Line::styled(elide(&row_text, width), row_style(&theme, chosen)),
            ));
        }
    }

    display.truncate(available);
    let filter_rows = usize::from(has_filter);
    let mut hits = Vec::new();
    let bottom = body.y.saturating_add(body.height);
    for (offset, (id, line)) in display.into_iter().enumerate() {
        if let Some(id) = id {
            let y = body.y + filter_rows as u16 + offset as u16;
            if body.width > 0 && y < bottom {
                hits.push((id, Rect::new(body.x, y, body.width, 1)));
            }
        }
        lines.push(line);
    }
    frame.render_widget(Paragraph::new(lines), body);

    let selected_row = selected.map(|index| results[index].clone());
    state.publish_palette_geometry(
        state.header.session_id.clone(),
        filter,
        popup,
        results,
        selected_row,
        hits,
    );
}

fn picker_popup(area: Rect, rows: usize) -> Rect {
    let width = area.width.saturating_sub(4).clamp(28, 64);
    let content_rows = rows.max(1).saturating_add(2);

    centered(area, width, floating_height(content_rows))
}

fn render_picker(frame: &mut Frame, area: Rect, state: &AppState, selected: usize) {
    let theme = &state.theme;
    let rows = state.picker_rows();
    let filter = state.picker_filter();
    let popup = picker_popup(area, rows.len().min(PICKER_MAX_ROWS));

    render_picker_panel(
        frame,
        theme,
        popup,
        Picker {
            title: "Model",
            search: Some(filter),
            total: rows.len(),
            selected,
            limit: Some(PICKER_MAX_ROWS),
            reserve: 0,
        },
        |window, width, _| {
            if rows.is_empty() {
                let placeholder = if state.catalog.models.is_empty() && state.catalog_pending() {
                    "loading models…"
                } else if state.catalog.models.is_empty() {
                    "no models discovered"
                } else {
                    "No matches"
                };

                return vec![hint_line(theme, placeholder)];
            }

            window
                .map(|position| {
                    let model = &state.catalog.models[rows[position]];
                    let chosen = position == selected;
                    let applied = model.id == state.header.model
                        && model
                            .provider
                            .as_deref()
                            .is_none_or(|route| Some(route) == state.catalog.model_route);
                    let marker = if chosen { "> " } else { "  " };
                    let current = if applied { " ✓" } else { "" };
                    let current_width = Span::raw(current).width();
                    let style = row_style(theme, chosen);
                    let dim = Style::default().fg(theme.dim);
                    let suffix = model
                        .provider_label()
                        .map_or_else(String::new, |provider| format!(" [{provider}]"));
                    let suffix = elide(&suffix, width.saturating_sub(3 + current_width));
                    let suffix_width = Span::raw(&suffix).width();
                    let room = width.saturating_sub(2 + current_width + suffix_width);
                    let name = model.display_name();

                    if name == model.id {
                        Line::from(vec![
                            Span::styled(marker, style),
                            Span::styled(elide_model_id(&model.id, room), style),
                            Span::styled(current, style),
                            Span::styled(suffix, dim),
                        ])
                        .style(style)
                    } else {
                        // Show the provider's friendly name and its slug side by
                        // side, keeping both legible when the popup is narrow.
                        let slug_room = room.saturating_sub(Span::raw(name).width().min(room / 2));
                        let slug = if slug_room >= 5 {
                            let id = elide_model_id(&model.id, slug_room - 3);
                            format!(" ({id})")
                        } else {
                            String::new()
                        };
                        let slug_width = Span::raw(&slug).width();
                        let name_room = room.saturating_sub(slug_width);

                        Line::from(vec![
                            Span::styled(marker, style),
                            Span::styled(elide(name, name_room), style),
                            Span::styled(slug, dim),
                            Span::styled(current, style),
                            Span::styled(suffix, dim),
                        ])
                        .style(style)
                    }
                })
                .collect()
        },
    );
}

/// Model families often differ only at the end of the ID. Keep that part
/// legible alongside the route, rather than producing identical prefixes.
fn elide_model_id(id: &str, width: usize) -> String {
    if width < 8 || Span::raw(id).width() <= width {
        return elide(id, width);
    }

    let mut room = width / 3;
    let mut suffix = id.len();
    for (index, ch) in id.char_indices().rev() {
        let Some(left) = room.checked_sub(character_width(ch)) else {
            break;
        };
        suffix = index;
        room = left;
    }
    let suffix = &id[suffix..];
    let prefix = elide(id, width.saturating_sub(Span::raw(suffix).width()));

    format!("{prefix}{suffix}")
}

fn render_session_picker(frame: &mut Frame, area: Rect, state: &AppState, selected: usize) {
    let theme = &state.theme;
    let rows = state.session_picker_rows();
    let filter = state.session_picker_filter();
    let popup = picker_popup(area, rows.len());
    let title = if state.sessions.confirm_delete.is_some() {
        "delete session? Delete confirms · Esc cancels"
    } else {
        "resume session · Delete removes"
    };

    render_picker_panel(
        frame,
        theme,
        popup,
        Picker {
            title,
            search: Some(filter),
            total: rows.len(),
            selected,
            limit: None,
            reserve: 0,
        },
        |window, width, _| {
            if rows.is_empty() {
                let placeholder = if !state.sessions_loaded() {
                    "loading sessions…"
                } else if state.resumable_sessions().next().is_none() {
                    "no saved sessions"
                } else {
                    "No matches"
                };

                return vec![hint_line(theme, placeholder)];
            }

            let now = dx_session::state::unix_seconds();
            let ages: Vec<_> = rows[window.clone()]
                .iter()
                .map(|session| crate::state::format_age(session.last_message_at, now))
                .collect();
            let age_width = ages.iter().map(String::len).max().unwrap_or_default();
            let title_width = width.saturating_sub(4 + age_width);

            window
                .zip(ages)
                .map(|(position, age)| {
                    let session = &rows[position];
                    let title = session.title.trim();
                    let chosen = position == selected;
                    let marker = if chosen { "> " } else { "  " };
                    let title = if title.is_empty() {
                        "untitled session".to_owned()
                    } else {
                        title.to_owned()
                    };
                    let title = elide(&title, title_width);
                    let padding = title_width.saturating_sub(Span::raw(&title).width()) + 2;

                    Line::from(vec![
                        Span::styled(marker, row_style(theme, chosen)),
                        Span::styled(title, row_style(theme, chosen)),
                        Span::styled(
                            format!("{:padding$}{age:>age_width$}", ""),
                            Style::default().fg(theme.dim),
                        ),
                    ])
                    .style(row_style(theme, chosen))
                })
                .collect()
        },
    );
}

fn render_reasoning_picker(frame: &mut Frame, area: Rect, state: &AppState, selected: usize) {
    let theme = &state.theme;
    let levels = state.reasoning_rows();
    let unsupported =
        state.reasoning_options().len() <= 2 && state.reasoning.supports == Some(false);
    let visible = levels.len().clamp(1, PICKER_MAX_ROWS);
    let popup = picker_popup(area, visible + usize::from(unsupported));

    render_picker_panel(
        frame,
        theme,
        popup,
        Picker {
            title: "Reasoning",
            search: Some(state.reasoning.filter.as_str()),
            total: levels.len(),
            selected,
            limit: Some(PICKER_MAX_ROWS),
            reserve: usize::from(unsupported),
        },
        |window, width, _| {
            let mut rows: Vec<_> = window
                .map(|index| {
                    let effort = state.reasoning_options()[levels[index]];
                    let chosen = index == selected;
                    let marker = if chosen { "> " } else { "  " };
                    let note = if effort == state.reasoning.effort {
                        " ✓"
                    } else {
                        ""
                    };

                    Line::styled(
                        elide(&format!("{marker}{}{note}", effort.label()), width),
                        row_style(theme, chosen),
                    )
                })
                .collect();
            if levels.is_empty() {
                rows.push(hint_line(theme, "No matches"));
            }
            if unsupported {
                rows.push(Line::styled(
                    elide("this model does not advertise reasoning", width),
                    Style::default().fg(theme.warning),
                ));
            }

            rows
        },
    );
}

/// A panel drawn in the composer slot. The question form and the plan hand-off
/// share it so their shape and hints cannot drift apart.
struct MenuPanel {
    body: Vec<Line<'static>>,
    hint: Line<'static>,
    /// Row inside `body` and column inside the panel that hold the cursor.
    cursor: Option<(usize, usize)>,
}

impl MenuPanel {
    /// Cut the body down to the rows the layout can give it, keeping the hint
    /// line and marking the truncation.
    fn clipped(mut self, max_rows: usize, theme: &Theme) -> Self {
        let max_rows = max_rows.max(1);

        if self.body.len() + 1 > max_rows {
            if max_rows == 1 {
                self.body.clear();
            } else {
                self.body.truncate(max_rows - 2);
                self.body.push(Line::from(Span::styled(
                    "…".to_owned(),
                    Style::default().fg(theme.dim),
                )));
            }

            if self.cursor.is_some_and(|(row, _)| row >= self.body.len()) {
                self.cursor = None;
            }
        }

        self
    }

    fn height(&self) -> u16 {
        (self.body.len() + 1) as u16
    }
}

fn panel_frame(
    frame: &mut Frame,
    area: Rect,
    theme: &Theme,
    background: Color,
    tint: Color,
) -> Rect {
    let mut block = Block::default().style(Style::default().bg(background).fg(theme.fg));
    if area.width > 1 {
        // The heavy rail the composer draws down its own left edge, so the two
        // bars line up as one column instead of a thin line beside a thick one.
        block = block
            .borders(Borders::LEFT)
            .border_type(BorderType::Thick)
            .border_style(Style::default().fg(tint));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

fn render_menu_panel(frame: &mut Frame, area: Rect, theme: &Theme, tint: Color, panel: &MenuPanel) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    let inner = panel_frame(frame, area, theme, theme.bg.unwrap_or(Color::Reset), tint);
    let mut lines = panel.body.clone();

    lines.push(panel.hint.clone());
    frame.render_widget(Paragraph::new(lines), inner);

    if let Some((row, column)) = panel.cursor
        && row < panel.body.len().min(area.height as usize)
    {
        frame.set_cursor_position(Position::new(
            inner.x + (column as u16).min(inner.width.saturating_sub(1)),
            area.y + row as u16,
        ));
    }
}

/// One selectable row of a panel.
struct OptionRow<'a> {
    number: Option<usize>,
    inline_description: bool,
    /// `Some(checked)` renders a multi-select box.
    checked: Option<bool>,
    label: &'a str,
    description: Option<&'a str>,
    selected: bool,
}

fn push_option(body: &mut Vec<Line<'static>>, theme: &Theme, row: OptionRow<'_>, width: usize) {
    let width = width.max(1);
    let marker = if row.selected { "→ " } else { "  " };
    let marker_style = if row.selected {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.dim)
    };
    let dim = Style::default().fg(theme.dim);
    let label_style = if row.selected {
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.fg).add_modifier(Modifier::BOLD)
    };
    let mut prefix_width = marker.chars().count();
    let mut spans = vec![Span::styled(marker.to_owned(), marker_style)];

    if let Some(number) = row.number {
        let prefix = format!("{number}. ");

        prefix_width += prefix.chars().count();
        spans.push(Span::styled(prefix, dim));
    }

    if let Some(checked) = row.checked {
        let (prefix, style) = if checked {
            ("[✓] ", Style::default().fg(theme.accent))
        } else {
            ("[ ] ", dim)
        };

        prefix_width += prefix.chars().count();
        spans.push(Span::styled(prefix.to_owned(), style));
    }

    let label_width = width.saturating_sub(prefix_width).max(1);
    let label_lines = if row.description.is_some() {
        wrap_words(row.label, label_width)
    } else {
        vec![elide(row.label, label_width)]
    };
    let description = row.description.unwrap_or_default();
    let mut first = Line::from(spans);

    first.spans.push(Span::styled(
        label_lines.first().cloned().unwrap_or_default(),
        label_style,
    ));

    let single_label = label_lines.len() == 1 && (row.number.is_none() || row.inline_description);

    if single_label && !description.is_empty() {
        let used = prefix_width + label_lines[0].chars().count();
        let separator = "  – ";
        let available = width.saturating_sub(used);

        if available > separator.chars().count() + 8 {
            let mut chunks = wrap_words(description, available - separator.chars().count());
            let head = chunks.remove(0);

            first.spans.push(Span::styled(separator.to_owned(), dim));
            first.spans.push(Span::styled(head, dim));
            body.push(first);

            for chunk in chunks {
                body.push(desc_line(theme, prefix_width, chunk));
            }

            return;
        }
    }

    body.push(first);

    for chunk in label_lines.iter().skip(1) {
        body.push(Line::from(vec![
            Span::raw(" ".repeat(prefix_width)),
            Span::styled(chunk.clone(), label_style),
        ]));
    }

    if !description.is_empty() {
        for chunk in wrap_words(description, width.saturating_sub(prefix_width).max(1)) {
            body.push(desc_line(theme, prefix_width, chunk));
        }
    }
}

fn desc_line(theme: &Theme, indent: usize, text: String) -> Line<'static> {
    Line::from(vec![
        Span::raw(" ".repeat(indent)),
        Span::styled(text, Style::default().fg(theme.dim)),
    ])
}

/// Wrap prose on word boundaries. Words wider than the line are hard-wrapped.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    let mut current = String::new();
    let mut current_width = 0usize;

    for word in text.split_whitespace() {
        let word_width = Span::raw(word).width();

        if word_width > width {
            if !current.is_empty() {
                lines.push(std::mem::take(&mut current));
            }
            let mut chunks = composer_lines(word, width);

            if let Some(last) = chunks.pop() {
                lines.extend(chunks);
                current_width = Span::raw(last.as_str()).width();
                current = last;
            }

            continue;
        }

        let needed = if current_width == 0 {
            word_width
        } else {
            current_width + 1 + word_width
        };

        if needed <= width {
            if current_width > 0 {
                current.push(' ');
                current_width += 1;
            }

            current.push_str(word);
            current_width += word_width;
        } else {
            lines.push(std::mem::take(&mut current));
            current.push_str(word);
            current_width = word_width;
        }
    }

    if current_width > 0 || lines.is_empty() {
        lines.push(current);
    }

    lines
}

fn tab_line(progress: &QuestionProgress, theme: &Theme) -> Line<'static> {
    let accent = Style::default()
        .fg(theme.accent)
        .add_modifier(Modifier::BOLD);
    let dim = Style::default().fg(theme.dim);
    let mut spans = Vec::new();

    for (index, question) in progress.request.questions.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(" "));
        }

        let label = elide(&question.header, 14);

        if index == progress.index {
            spans.push(Span::styled(format!("[{label}]"), accent));
        } else {
            spans.push(Span::styled(label, dim));
        }
    }

    spans.push(Span::raw(" "));

    if progress.review() {
        spans.push(Span::styled("[Review]", accent));
    } else {
        spans.push(Span::styled("Review", dim));
    }

    Line::from(spans)
}

fn push_prompt(body: &mut Vec<Line<'static>>, theme: &Theme, question: &Question, width: usize) {
    for line in wrap_words(&question.question, width) {
        body.push(Line::from(Span::styled(
            line,
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        )));
    }
}

fn options_body(
    progress: &QuestionProgress,
    question: &Question,
    theme: &Theme,
    width: usize,
    descriptions: bool,
    offer_custom: bool,
) -> Vec<Line<'static>> {
    let mut body = Vec::new();

    for (index, option) in question.options.iter().enumerate() {
        push_option(
            &mut body,
            theme,
            OptionRow {
                number: Some(index + 1),
                inline_description: false,
                checked: question
                    .multi_select
                    .then(|| progress.checked.contains(&index)),
                label: &option.label,
                description: descriptions.then_some(option.description.as_str()),
                selected: progress.highlight == index,
            },
            width,
        );
    }

    if offer_custom {
        let draft = progress.custom_draft.as_deref().unwrap_or("");

        push_option(
            &mut body,
            theme,
            OptionRow {
                number: None,
                inline_description: false,
                checked: question
                    .multi_select
                    .then(|| progress.custom_draft.is_some()),
                label: "Type something.",
                description: descriptions.then_some(draft),
                selected: progress.on_custom_row(),
            },
            width,
        );
    }

    if question.multi_select {
        let dim = Style::default().fg(theme.dim);
        let marker_style = if progress.on_done_row() {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            dim
        };
        let enabled = !progress.checked.is_empty() || progress.custom_draft.is_some();
        let label_style = if progress.on_done_row() {
            marker_style
        } else if enabled {
            Style::default().fg(theme.fg)
        } else {
            dim
        };

        body.push(Line::from(vec![
            Span::styled(
                if progress.on_done_row() { "→ " } else { "  " },
                marker_style,
            ),
            Span::styled("Done", label_style),
        ]));
    }

    body
}

fn preview_for<'a>(progress: &QuestionProgress, question: &'a Question) -> Option<&'a str> {
    if question.multi_select || progress.is_custom() || progress.review() {
        return None;
    }

    question
        .options
        .get(progress.highlight)
        .and_then(|option| option.preview.as_deref())
        .filter(|text| !text.trim().is_empty())
}

fn split_preview(
    left: Vec<Line<'static>>,
    preview: &str,
    left_width: usize,
    right_width: usize,
    theme: &Theme,
) -> Vec<Line<'static>> {
    let rendered = crate::markdown::render(preview, right_width, theme)
        .into_iter()
        .map(|line| {
            let mut out = Line::from(line.spans);

            if let Some(band) = line.band {
                out = out.style(Style::default().bg(band));
            }

            out
        })
        .collect::<Vec<_>>();
    let rows = left.len().max(rendered.len());
    let mut body = Vec::with_capacity(rows);

    for index in 0..rows {
        let mut spans = Vec::new();
        let used = match left.get(index) {
            Some(line) => {
                let used = line.width();

                spans.extend(line.spans.clone());
                used
            }
            None => 0,
        };

        if used < left_width {
            spans.push(Span::raw(" ".repeat(left_width - used)));
        }

        spans.push(Span::styled("│", Style::default().fg(theme.dim)));

        if let Some(line) = rendered.get(index) {
            spans.extend(line.spans.clone());
        }

        body.push(Line::from(spans));
    }

    body
}

fn fitted_hint<'a>(width: usize, full: &'a str, compact: &'a str) -> &'a str {
    if Span::raw(full).width() <= width {
        full
    } else {
        compact
    }
}

fn question_panel(
    progress: &QuestionProgress,
    theme: &Theme,
    width: u16,
    max_rows: usize,
) -> MenuPanel {
    let inner_width = width.saturating_sub(1).max(1) as usize;
    let budget = max_rows.saturating_sub(1);
    let mut body = Vec::new();
    let mut cursor = None;
    let hint;

    if progress.review() {
        for (index, question) in progress.request.questions.iter().enumerate() {
            let Some(answer) = progress.answers.get(index) else {
                body.push(Line::styled(
                    format!("{}: unanswered", question.header),
                    Style::default().fg(theme.warning),
                ));
                continue;
            };

            body.push(Line::from(vec![
                Span::styled(
                    format!("{}: ", question.header),
                    Style::default().fg(theme.dim),
                ),
                Span::styled(answer.text(question), Style::default().fg(theme.fg)),
            ]));
        }
        if body.len() < budget {
            body.insert(0, tab_line(progress, theme));
        }

        hint = fitted_hint(
            inner_width,
            "enter submit · ←→ questions · esc back",
            "Enter submit · Esc back",
        );
    } else if let Some(question) = progress.current() {
        if progress.request.questions.len() > 1 {
            body.push(tab_line(progress, theme));
        }
        push_prompt(&mut body, theme, question, inner_width);

        if progress.is_custom() {
            let input = composer_layout(
                progress.custom.as_str(),
                progress.custom.cursor(),
                inner_width,
            );
            let input_height = (input.row + 1).max(input.lines.len());
            if body.len() + input_height + 1 > budget {
                body.truncate(usize::from(budget > 2));
            }

            if body.len() + 1 < budget {
                body.push(hint_line(theme, "Your answer:"));
            }
            let room = budget.saturating_sub(body.len());
            if room != 0 {
                let first = input.row.saturating_sub(room - 1);
                cursor = Some((body.len() + input.row - first, input.column));
                for index in first..(first + room).min(input_height) {
                    body.push(Line::from(
                        input.lines.get(index).cloned().unwrap_or_default(),
                    ));
                }
            }

            hint = fitted_hint(
                inner_width,
                "Enter submit · Shift+Enter newline · Esc back",
                "Enter submit · Esc back",
            );
        } else {
            let preview = preview_for(progress, question).filter(|_| inner_width >= 100);
            let left_width = if preview.is_some() {
                inner_width.div_ceil(2).max(40)
            } else {
                inner_width
            };
            let full_options = options_body(progress, question, theme, left_width, true, true);
            let options = if body.len() + full_options.len() <= budget {
                full_options
            } else {
                let options = options_body(progress, question, theme, left_width, false, true);
                // Reserve the selected row before optional headers or prompt detail.
                let prompt = elide(
                    &question
                        .question
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" "),
                    inner_width,
                );
                body.clear();
                let room = budget.saturating_sub(usize::from(budget > 1));
                if budget > 1 {
                    body.push(Line::styled(
                        prompt,
                        Style::default().fg(theme.accent).bold(),
                    ));
                }
                if progress.request.questions.len() > 1 && options.len() < room {
                    body.insert(0, tab_line(progress, theme));
                }
                let window = picker_window(
                    options.len(),
                    progress.highlight,
                    budget.saturating_sub(body.len()),
                );

                options[window].to_vec()
            };
            let room = budget.saturating_sub(body.len());

            if let Some(preview) = preview {
                let right_width = inner_width.saturating_sub(left_width + 1).max(1);
                body.extend(
                    split_preview(options, preview, left_width, right_width, theme)
                        .into_iter()
                        .take(room),
                );
            } else {
                body.extend(options);
            }

            hint = if progress.on_done_row() {
                "Enter Done · ↑↓ Move · Esc back"
            } else if question.multi_select {
                fitted_hint(
                    inner_width,
                    "↑↓ navigate · enter or space toggle · 1-4 toggle · t custom · ←→ questions · esc back",
                    "Space toggle · ↑↓ Move · Esc back",
                )
            } else {
                fitted_hint(
                    inner_width,
                    "↑↓ navigate · enter select · 1-4 select · t custom · ←→ questions · esc back",
                    "Enter select · ↑↓ Move · Esc back",
                )
            };
        }
    } else {
        hint = "Enter select · Esc cancel";
    }

    MenuPanel {
        body,
        hint: hint_line(theme, hint),
        cursor,
    }
    .clipped(max_rows, theme)
}

/// Startup has no session transcript, composer or footer to compete with the
/// decision. Keep the requested settings and the actions on the same screen.
pub(crate) fn render_startup_question(
    frame: &mut Frame,
    progress: &QuestionProgress,
    theme: &Theme,
    cancel_hint: &str,
) {
    let Some(question) = progress.current() else {
        return;
    };
    let screen = frame.area();
    let width = screen.width.saturating_sub(4).min(100);
    let inner_width = width.saturating_sub(1).max(1) as usize;
    let rows = screen.height.saturating_sub(2).max(1) as usize;

    if let Some(bg) = theme.bg {
        frame.render_widget(Block::default().style(Style::default().bg(bg)), screen);
    }

    let panel = if progress.is_custom() {
        question_panel(progress, theme, width, rows)
    } else {
        let prompt: Vec<_> = question
            .question
            .lines()
            .flat_map(|line| wrap_words(line, inner_width))
            .map(|line| Line::styled(line, Style::default().fg(theme.accent).bold()))
            .collect();
        let offer_custom = progress.on_custom_row();
        let detailed = options_body(progress, question, theme, inner_width, true, offer_custom);
        let budget = rows.saturating_sub(1);
        let (mut body, options) = if prompt.len() + detailed.len() <= budget {
            (prompt, detailed)
        } else {
            let options = options_body(progress, question, theme, inner_width, false, offer_custom);
            let option_count = options.len();
            let minimum_actions = option_count.min(budget);
            let detail_rows = budget.saturating_sub(minimum_actions);
            let body = if prompt.len() > detail_rows && detail_rows >= 2 {
                let mut detail = prompt[..detail_rows - 1].to_vec();
                detail.push(hint_line(theme, "… more details on a taller terminal"));
                detail
            } else {
                prompt.into_iter().take(detail_rows).collect()
            };

            let window = picker_window(
                option_count,
                progress.highlight,
                budget.saturating_sub(body.len()),
            );
            (body, options[window].to_vec())
        };
        body.extend(options);

        MenuPanel {
            body,
            hint: hint_line(theme, &format!("{cancel_hint} · ↑↓ Choose · Enter select")),
            cursor: None,
        }
    };

    let area = centered(screen, width, panel.height());
    render_menu_panel(
        frame,
        area,
        theme,
        mode_tint(theme, dx_core::policy::Mode::Coding),
        &panel,
    );
}

fn plan_panel(choice: &PlanChoice, theme: &Theme, width: u16, max_rows: usize) -> MenuPanel {
    let inner_width = width.saturating_sub(1).max(1) as usize;
    let rows = [
        ("Implement here", "switch to coding mode and start now"),
        ("Implement in a new session", "keep this session untouched"),
        ("Stay in plan mode", "reply with changes instead"),
    ];
    let mut body = vec![Line::from(Span::styled(
        "Plan ready",
        Style::default()
            .fg(theme.accent)
            .add_modifier(Modifier::BOLD),
    ))];

    let compact = inner_width < 65 || max_rows < 7;
    for (index, (label, description)) in rows.iter().enumerate() {
        push_option(
            &mut body,
            theme,
            OptionRow {
                number: Some(index + 1),
                inline_description: true,
                checked: None,
                label,
                description: (!compact).then_some(description),
                selected: index == choice.highlight,
            },
            inner_width,
        );
    }

    if body.len() >= max_rows {
        let window = picker_window(rows.len(), choice.highlight, max_rows.saturating_sub(1));
        body = body[window.start + 1..window.end + 1].to_vec();
    }

    MenuPanel {
        body,
        hint: hint_line(
            theme,
            fitted_hint(
                inner_width,
                "↑↓ navigate · enter select · 1-3 select · esc stay in plan mode",
                "Esc stay · Enter select · ↑↓ Move",
            ),
        ),
        cursor: None,
    }
    .clipped(max_rows, theme)
}

/// The `/btw` side answer, in its own panel above the composer.
///
/// `rows` is the cached markdown rendering of the answer; the panel shows its
/// tail, because a streaming answer is read at the bottom.
fn btw_panel(
    panel: &crate::state::BtwPanel,
    rows: &[crate::markdown::StreamRow],
    theme: &Theme,
    width: u16,
    max_rows: usize,
) -> MenuPanel {
    let inner_width = width.saturating_sub(1).max(1) as usize;
    let question_width = inner_width.saturating_sub("⚑ btw  ".len());
    let mut body = vec![Line::from(vec![
        Span::styled(
            "⚑ btw  ",
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            elide(&panel.question, question_width),
            Style::default().fg(theme.dim),
        ),
    ])];

    // One row for the header and one for the closing hint or error.
    let body_max = max_rows.saturating_sub(2).max(1);
    let cut = rows.len() > body_max;
    let shown = if cut {
        // Reserve the row that carries the cut marker.
        let visible = body_max.saturating_sub(1);

        &rows[rows.len().saturating_sub(visible)..]
    } else {
        rows
    };

    if cut {
        body.push(Line::from(Span::styled(
            "…".to_owned(),
            Style::default().fg(theme.dim),
        )));
    }

    for (row, band) in shown {
        let mut line = row.clone();

        if let Some(band) = band {
            line = line.style(Style::default().bg(*band));
        }

        body.push(line);
    }

    let footer = match (&panel.error, panel.streaming) {
        (Some(error), _) => Line::from(Span::styled(
            elide(error, inner_width),
            Style::default().fg(theme.warning),
        )),
        (None, true) => hint_line(theme, "streaming…"),
        (None, false) => hint_line(theme, "esc closes"),
    };

    MenuPanel {
        body,
        hint: footer,
        cursor: None,
    }
}

fn hint_line(theme: &Theme, text: &str) -> Line<'static> {
    Line::from(Span::styled(
        text.to_owned(),
        Style::default().fg(theme.dim),
    ))
}

/// Up to six command rows plus the key hint.
const COMPLETION_ROWS: usize = 6;

fn completion_popup_height(state: &AppState) -> u16 {
    if !state.completion_visible() || state.completions.items.is_empty() {
        return 0;
    }

    (state.completions.items.len().min(COMPLETION_ROWS) + 1) as u16
}

fn render_completions(frame: &mut Frame, area: Rect, composer_bounds: Rect, state: &mut AppState) {
    let popup = (area.height > 0 && area.width > 0 && state.completion_visible()).then_some(area);

    state.set_completion_popup(popup);

    if popup.is_none() {
        return;
    }

    let theme = state.theme;
    let tint = composer_tint(state);
    let inner = panel_frame(frame, area, &theme, theme.bg.unwrap_or(Color::Reset), tint);
    if inner.height == 0 || inner.width == 0 {
        return;
    }

    let available_width = composer_text_width(composer_bounds, 0).max(1);
    let text_column = composer_text_column(
        composer_bounds,
        composer_destination_width(state, available_width),
    );
    // The rail now owns the left edge cell, so only the cells between it and
    // the composer's text column carry the selection marker and padding.
    let label_offset = text_column.saturating_sub(inner.x) as usize;
    let width = inner.width as usize;
    let height = inner.height as usize;
    let anchor = state.completions.selected.unwrap_or(0);
    let capacity = height.saturating_sub(1).clamp(1, COMPLETION_ROWS);
    let start = anchor.saturating_sub(capacity - 1);
    let end = (start + capacity).min(state.completions.items.len());
    let visible = state.completions.items.get(start..end).unwrap_or(&[]);
    let available = width.saturating_sub(label_offset);
    let label_natural = visible
        .iter()
        .map(|row| Span::raw(row.label()).width())
        .max()
        .unwrap_or(0);
    let hint_natural = visible
        .iter()
        .map(|row| Span::raw(row.hint()).width())
        .max()
        .unwrap_or(0);
    // Preserve whole command labels first: a long argument hint must never
    // crowd out the primary name on a narrow terminal. The hint column is only
    // kept when it leaves room for the description; otherwise it is dropped
    // before the description is elided.
    let label_width = label_natural.min(available);
    let remaining = available.saturating_sub(label_width);
    let hint_field = if hint_natural > 0 {
        let wanted = hint_natural + 1;
        let room = remaining.saturating_sub(2);
        if room >= wanted + 8 { wanted } else { 0 }
    } else {
        0
    };
    let description_width = remaining.saturating_sub(hint_field + 2);
    let mut lines = Vec::new();

    for (position, completion) in visible.iter().enumerate() {
        let label = elide(&completion.label(), label_width);
        let label_padding = label_width.saturating_sub(Span::raw(&label).width());
        let hint = if completion.hint().is_empty() {
            " ".repeat(hint_field)
        } else {
            let hint = elide(&format!(" {}", completion.hint()), hint_field);
            let padding = hint_field.saturating_sub(Span::raw(&hint).width());
            format!("{hint}{}", " ".repeat(padding))
        };
        let chosen = state.completions.selected == Some(start + position);
        let name_style = if chosen {
            Style::default().fg(tint).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.fg)
        };
        let marker_style = if chosen {
            Style::default().fg(tint).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.dim)
        };
        let description_style = Style::default().fg(theme.dim);
        // The selection marker and the gaps up to the composer's text column
        // are one prefix, so every label starts where the draft does.
        let marker = if chosen { '>' } else { ' ' };
        let prefix = if label_offset == 0 {
            String::new()
        } else {
            format!("{marker}{}", " ".repeat(label_offset.saturating_sub(1)))
        };

        let row = Line::from(vec![
            Span::styled(prefix, marker_style),
            Span::styled(label, name_style),
            Span::raw(" ".repeat(label_padding)),
            Span::styled(hint, description_style),
            Span::raw("  "),
            Span::styled(
                elide(completion.description(), description_width),
                description_style,
            ),
        ]);
        lines.push(if chosen {
            row.style(Style::default().bg(theme.element))
        } else {
            row
        });
    }

    lines.push(Line::from(Span::styled(
        elide(
            if state.completion_is_mention() {
                "Tab complete · Enter accept · Esc dismiss"
            } else {
                "Tab complete · Enter activate · Esc dismiss"
            },
            width,
        ),
        Style::default().fg(theme.dim),
    )));

    frame.render_widget(Paragraph::new(lines), inner);
}

/// Composer text wrapped to the terminal width, plus the cursor position in
/// the wrapped result. Built once per frame and shared by the layout pass and
/// the input widget.
struct ComposerLayout {
    lines: Vec<String>,
    row: usize,
    column: usize,
}

impl ComposerLayout {
    fn height(&self) -> u16 {
        self.lines.len().max(self.row + 1).clamp(1, 6) as u16
    }
}

fn composer_layout(input: &str, cursor: usize, width: usize) -> ComposerLayout {
    let width = width.max(1);
    let (row, column) = cursor_offset_at(input, cursor, width);

    ComposerLayout {
        lines: composer_lines(input, width),
        row,
        column,
    }
}

/// Rows the prompt box needs, capped at six.
#[cfg(test)]
fn composer_rows(input: &str, cursor: usize, width: usize) -> u16 {
    composer_layout(input, cursor, width.max(1)).height()
}

/// Hard-wrap one logical composer line at `width` characters.
///
/// A running column counter keeps this linear in the input; recounting the
/// current line for every character made it quadratic in the width.
pub fn composer_lines(input: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();

    for logical in input.split('\n') {
        if logical.is_empty() {
            lines.push(String::new());

            continue;
        }

        let mut current = String::with_capacity(width.min(logical.len()));
        let mut column = 0;

        for character in logical.chars() {
            if crate::edit::wrap_advance(&mut column, character, width) {
                lines.push(std::mem::take(&mut current));
                current.reserve(width);
            }

            current.push(character);
        }

        lines.push(current);
    }

    lines
}

fn render_input(
    frame: &mut Frame,
    area: Rect,
    composer: &ComposerLayout,
    state: &AppState,
    show_cursor: bool,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    let (row, column) = (composer.row, composer.column);
    let height = area.height as usize;
    // Keep the cursor row inside the visible window as the composer grows.
    let first = row.saturating_sub(height.saturating_sub(1));
    let visible = draft_spans(composer, state, first, height);

    frame.render_widget(Paragraph::new(visible), area);

    let y = area.y + (row.saturating_sub(first)).min(area.height.saturating_sub(1) as usize) as u16;
    let x = area.x + (column as u16).min(area.width.saturating_sub(1));

    if show_cursor {
        frame.set_cursor_position(Position::new(x, y));
    }
}

/// The invalid token's character range in the displayed draft, when the
/// command buffer currently has one.
fn draft_invalid_char_range(state: &AppState) -> Option<std::ops::Range<usize>> {
    let typed = state.input();
    let start = typed.find(|character: char| !character.is_whitespace())?;
    if !typed[start..].starts_with('/') {
        return None;
    }

    let selected = state.selected_completion();
    let crate::commands::CommandDecision::Invalid { range, .. } =
        crate::commands::resolve_command(state, &typed, selected.as_ref())
    else {
        return None;
    };
    if range.is_empty() {
        return None;
    }

    let start_char = typed.get(..range.start)?.chars().count();
    let end_char = typed.get(..range.end)?.chars().count();
    let editor = state.input_editor();
    let displayed_start = display_char_index(editor, start_char);
    let displayed_end = display_char_index(editor, end_char);

    (displayed_start < displayed_end).then_some(displayed_start..displayed_end)
}

/// Map a typed character index to its position in the displayed draft, past
/// any inline image tokens inserted before it.
fn display_char_index(editor: &crate::edit::Editor, typed_index: usize) -> usize {
    let mut hidden = 0;
    let mut shift = 0;

    for token in editor.attachments() {
        let range = token.char_range();
        let length = range.end - range.start;
        let typed_start = range.start.saturating_sub(hidden);

        if typed_start <= typed_index {
            shift += length;
        }
        hidden += length;
    }

    typed_index + shift
}

/// Map the editor's character ranges to spans after wrapping, without treating
/// typed lookalikes as attachments or shifting a cell of the draft.
fn draft_spans<'a>(
    composer: &'a ComposerLayout,
    state: &AppState,
    first: usize,
    height: usize,
) -> Vec<Line<'a>> {
    let editor = state.input_editor();
    let invalid = draft_invalid_char_range(state);

    if editor.attachments().is_empty() && invalid.is_none() {
        return composer
            .lines
            .iter()
            .skip(first)
            .take(height)
            .map(|line| Line::from(line.as_str()))
            .collect();
    }

    let mut remaining = editor.as_str().chars().peekable();
    let mut ranges = editor
        .attachments()
        .iter()
        .map(crate::edit::DraftAttachment::char_range)
        .peekable();
    let mut offset = 0;
    let token_style = Style::default()
        .fg(composer_tint(state))
        .bg(state.theme.element);
    let invalid_style = Style::default().fg(state.theme.error);
    let mut visible = Vec::new();

    for (row, line) in composer.lines.iter().take(first + height).enumerate() {
        let mut spans = Vec::new();
        let mut start = 0;
        let mut current: Option<Style> = None;
        for (byte, _) in line.char_indices() {
            while ranges.peek().is_some_and(|range| range.end <= offset) {
                ranges.next();
            }
            let attached = ranges.peek().is_some_and(|range| range.contains(&offset));
            let invalid_here = invalid
                .as_ref()
                .is_some_and(|range| range.contains(&offset));
            let style = if attached {
                Some(token_style)
            } else if invalid_here {
                Some(invalid_style)
            } else {
                None
            };

            if style != current {
                if row >= first && start < byte {
                    spans.push(Span::styled(
                        &line[start..byte],
                        current.unwrap_or_default(),
                    ));
                }
                start = byte;
                current = style;
            }
            remaining.next();
            offset += 1;
        }
        if remaining.next_if_eq(&'\n').is_some() {
            offset += 1;
        }

        if row >= first {
            spans.push(Span::styled(&line[start..], current.unwrap_or_default()));
            visible.push(Line::from(spans));
        }
    }

    visible
}

/// Cells the visible member-target chrome occupies before the draft.
///
/// `composer_destination` draws that chrome within the same width. Both
/// `render_composer` and `render_completions` derive their origin and text
/// width from [`composer_text_column`] and [`composer_text_width`], so
/// accounting for the destination here is what keeps suggestion labels aligned.
fn composer_destination_width(state: &AppState, available_width: u16) -> u16 {
    composer_destination(state, available_width)
        .map(|line| (line.width() as u16).min(available_width.saturating_sub(1)))
        .unwrap_or(0)
}

/// Column where the composer's editable text starts inside `bounds`.
fn composer_text_column(bounds: Rect, destination_width: u16) -> u16 {
    let inset = if bounds.height < 5 || bounds.width < 4 {
        u16::from(bounds.width > 1)
    } else {
        2
    };

    bounds
        .x
        .saturating_add(inset)
        .saturating_add(destination_width)
}

/// Width of the editable composer text inside `bounds`.
fn composer_text_width(bounds: Rect, destination_width: u16) -> u16 {
    if bounds.height < 5 || bounds.width < 4 {
        bounds
            .width
            .saturating_sub(u16::from(bounds.width > 1))
            .saturating_sub(destination_width)
    } else {
        bounds
            .width
            .saturating_sub(3)
            .saturating_sub(destination_width)
    }
}

/// The member target the composer shows while that member's conversation is
/// open.
///
/// It is chrome at the composer's text start, never editable draft text. It
/// keeps one text cell to its right and is elided on a width too narrow for the
/// whole name.
fn composer_destination(state: &AppState, width: u16) -> Option<Line<'static>> {
    let member = state.member.as_ref()?;
    let width = width as usize;

    if width < 2 {
        return None;
    }

    Some(Line::styled(
        elide(&member.destination(), width - 1),
        Style::default().fg(state.theme.dim),
    ))
}

/// Draw the draft after the visible destination, in the column the layout pass
/// wrapped it for.
fn render_composer_text(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    composer: &ComposerLayout,
) {
    let available_width = area.width.max(1);
    let destination = composer_destination(state, available_width);
    let destination_width = destination.as_ref().map_or(0, |line| line.width() as u16);

    if let Some(destination) = destination {
        frame.render_widget(
            Paragraph::new(destination),
            Rect {
                width: destination_width.min(area.width),
                height: area.height.min(1),
                ..area
            },
        );
    }

    render_input(
        frame,
        Rect {
            x: area.x.saturating_add(destination_width),
            width: available_width.saturating_sub(destination_width).max(1),
            ..area
        },
        composer,
        state,
        state.login.modal.is_none()
            && state.onboarding.is_none()
            && state.login.picker.is_none()
            && !state.help
            && state.catalog.picker.is_none()
            && state.sessions.picker.is_none()
            && state.reasoning.picker.is_none()
            && !state.board.shown()
            && !state.activity.shown(),
    );
}

pub(crate) fn composer_tint(state: &AppState) -> Color {
    if state.swarm.as_ref().is_some_and(|swarm| swarm.is_active()) {
        state.theme.title
    } else {
        mode_tint(&state.theme, state.header.mode)
    }
}

/// A theme whose accent follows the composer rail for attached panels.
///
/// Floating pickers keep their own neutral treatment; attached boards,
/// activity drawers and `/usage` use the current mode tint for active tabs,
/// meters, selected rows and highlights.
fn tinted_theme(state: &AppState) -> Theme {
    Theme {
        accent: composer_tint(state),
        ..state.theme
    }
}

fn drawer_row_style(theme: &Theme, selected: bool) -> Style {
    if selected {
        Style::default().fg(theme.accent).bg(theme.element).bold()
    } else {
        Style::default().fg(theme.fg)
    }
}

fn render_composer(frame: &mut Frame, area: Rect, state: &AppState, composer: &ComposerLayout) {
    if area.is_empty() {
        return;
    }

    let theme = &state.theme;
    let mode = composer_tint(state);
    let edge = area.bottom() - 1;
    let band = Rect {
        height: area.height.saturating_sub(1),
        ..area
    };
    frame.render_widget(
        Block::default().style(Style::default().bg(theme.raised).fg(theme.fg)),
        band,
    );
    for y in area.y..edge {
        if let Some(cell) = frame.buffer_mut().cell_mut((area.x, y)) {
            cell.set_symbol("┃").set_fg(mode);
        }
    }

    let text_column = composer_text_column(area, 0);
    let text_width = composer_text_width(area, 0).max(1);

    if area.height < 5 || area.width < 4 {
        let inner = Rect {
            x: text_column,
            width: text_width,
            ..area
        };
        render_composer_text(frame, inner, state, composer);
        return;
    }

    let inner = Rect::new(text_column, area.y + 1, text_width, area.height - 4);
    render_composer_text(frame, inner, state, composer);
    let identity = Rect::new(inner.x, edge - 1, inner.width, 1);
    frame.render_widget(
        Paragraph::new(composer_identity(state, inner.width as usize)),
        identity,
    );

    let edge_line = Line::from(vec![
        Span::styled("╹", Style::default().fg(mode)),
        Span::styled(
            "▀".repeat(area.width.saturating_sub(1) as usize),
            Style::default().fg(theme.raised),
        ),
    ]);
    frame.render_widget(
        Paragraph::new(edge_line),
        Rect::new(area.x, edge, area.width, 1),
    );
}

/// The mode word shown beside the model in the composer.
///
/// A live or done swarm owns the mode label on both root and member views and
/// keeps it purple regardless of the coding or plan mode underneath.
fn composer_mode_title(state: &AppState) -> String {
    if state.swarm.as_ref().is_some_and(|swarm| swarm.is_active()) {
        let mode = match state.header.mode {
            dx_core::policy::Mode::Coding => "coding",
            dx_core::policy::Mode::Plan => "plan",
        };

        format!("Swarm ({mode})")
    } else {
        mode_title(state.header.mode).to_owned()
    }
}

fn composer_identity(state: &AppState, width: usize) -> Line<'static> {
    let theme = &state.theme;
    let dim = Style::default().fg(theme.dim);
    let mode = composer_mode_title(state);
    let member = state.member.as_ref();
    let raw_model = member
        .map_or(state.header.model.as_str(), |member| member.model.as_str())
        .trim();
    let (model, style) = if raw_model.is_empty() {
        ("no model".to_owned(), dim)
    } else {
        (
            state.model_display_name(raw_model),
            Style::default().fg(theme.fg),
        )
    };
    let model_room = width.saturating_sub(mode.len() + 3);
    // A member carries only its model; the session's route and reasoning effort
    // belong to the coordinator and must not be borrowed for it.
    let mut provider = if member.is_some() {
        String::new()
    } else {
        state.catalog.model_route.map_or_else(String::new, |route| {
            format!(" · {}", dx_core::route::display_name(route))
        })
    };
    let mut effort = if member.is_some()
        || state.reasoning.effort == dx_core::provider::ReasoningEffort::Default
    {
        String::new()
    } else {
        format!(" · {}", state.reasoning.effort.label())
    };
    if Span::raw(&model).width() + Span::raw(&provider).width() + Span::raw(&effort).width()
        > model_room
    {
        effort.clear();
    }
    if Span::raw(&model).width() + Span::raw(&provider).width() > model_room {
        provider.clear();
    }

    let mut spans = vec![Span::styled(
        mode.clone(),
        Style::default().fg(composer_tint(state)),
    )];
    if model_room != 0 {
        spans.extend([
            Span::styled(" · ", dim),
            Span::styled(elide(&model, model_room), style),
            Span::styled(provider, dim),
            Span::styled(effort, Style::default().fg(theme.warning)),
        ]);
    }
    Line::from(spans)
}

fn render_notice(frame: &mut Frame, area: Rect, state: &AppState, notice: &str) {
    if area.height == 0 {
        return;
    }

    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            elide(notice, area.width as usize),
            Style::default().fg(state.theme.dim),
        ))),
        area,
    );
}

/// Whether a status is a validation or refusal the user has to see.
///
/// Command errors and refused composer sends are the only statuses that reach
/// the screen, so they keep their row instead of the progress notice. New
/// refusal paths call [`AppState::refuse`] directly; this prefix table also
/// covers restored statuses and legacy paths with the same message shapes.
fn refusal_status(status: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "unknown command",
        "usage:",
        "cannot send: ",
        "no model selected",
        "no discovered models",
        "a swarm is active; finish it",
        "no active swarm to ",
        "the swarm already spent ",
        "no swarm in this session",
        "cannot invoke skill: ",
        "follow-up queue is not supported",
        "answer every question first",
        "choose at least one option",
        "turn refused: ",
        "skill not loaded: ",
        "input queue full; command refused",
        "invalid reasoning level",
    ];

    PREFIXES.iter().any(|prefix| status.starts_with(prefix))
}

fn status_keeps_its_row(state: &AppState) -> bool {
    refusal_status(&state.status)
}

/// The process notice is its own line above the queued follow-ups.
fn queue_notice(state: &AppState, width: usize) -> Option<String> {
    let processes = state.processes.lines.len();
    let agents = state
        .agents
        .views
        .iter()
        .filter(|agent| agent.status.is_working())
        .count();
    if processes == 0 && agents == 0 {
        return None;
    }

    let mut parts = Vec::new();

    if processes > 0 {
        parts.push(format!(
            "{processes} process{} running",
            if processes == 1 { "" } else { "es" }
        ));
    }

    if agents > 0 {
        parts.push(format!(
            "{agents} agent{} working",
            if agents == 1 { "" } else { "s" }
        ));
    }

    Some(elide(&parts.join(" · "), width.max(1)))
}

/// Keep pending follow-ups compact above the composer.
pub const FOLLOW_UP_ROWS: usize = 3;

fn follow_up_lines(state: &AppState, width: usize) -> Vec<(String, bool)> {
    let steering = state.pending_steering();
    let queued = &state.queue.items;

    if steering.is_empty() && queued.is_empty() {
        return Vec::new();
    }

    let width = width.max(1);
    let mut rows = steering
        .iter()
        .map(|text| (format!("Steering: {text}"), true))
        .chain(
            queued
                .iter()
                .map(|text| (format!("Follow-up: {text}"), false)),
        )
        .collect::<Vec<_>>();
    let hidden = rows.len().saturating_sub(FOLLOW_UP_ROWS);

    rows.truncate(FOLLOW_UP_ROWS);

    let mut lines = rows
        .into_iter()
        .map(|(text, steering)| (elide(&text, width), steering))
        .collect::<Vec<_>>();
    let mut hint = String::new();

    if state.queue.paused {
        hint.push_str("held · ");
    }

    if hidden > 0 {
        hint.push_str(&format!("+{hidden} more · "));
    }

    hint.push_str("↳ alt+up to edit pending messages");

    if !hint.is_empty() {
        lines.push((elide(&hint, width), false));
    }

    lines
}

fn render_follow_ups(frame: &mut Frame, area: Rect, state: &AppState, lines: &[(String, bool)]) {
    let theme = &state.theme;
    let rendered = lines
        .iter()
        .map(|(line, steering)| {
            let mut style = Style::default().fg(theme.dim);

            if *steering {
                style = style.add_modifier(Modifier::ITALIC);
            }

            Line::from(Span::styled(line.clone(), style))
        })
        .collect::<Vec<_>>();

    frame.render_widget(Paragraph::new(rendered), area);
}

fn render_login(frame: &mut Frame, area: Rect, state: &mut AppState) {
    let theme = state.theme;
    let Some(login) = state.login.modal.as_ref() else {
        return;
    };
    let width = area.width.saturating_sub(6).clamp(30, 72).min(area.width);
    let inner_width = floating_content_width(width);
    let dim = Style::default().fg(theme.dim);
    let title = if login.litellm_stage.is_some() {
        "LiteLLM"
    } else if let Some(provider) = login.api_key_provider {
        provider_name(provider)
    } else {
        "ChatGPT"
    };
    let masked_line = |login: &crate::state::LoginModal| {
        let room = inner_width.saturating_sub(1);
        let mask: String = login.masked().chars().take(room).collect();

        Line::from(format!("{mask}▏"))
    };

    if login.litellm_stage.is_some() || login.api_key_provider.is_some() {
        let lines = match login.litellm_stage {
            Some(crate::state::LitellmLoginStage::Url) => {
                let mut lines = vec![Line::styled("Gateway URL".to_owned(), dim)];
                let input = format!("{}▏", login.litellm_url_input);
                lines.extend(
                    composer_lines(&input, inner_width)
                        .into_iter()
                        .map(Line::from),
                );
                if let Some(error) = &login.litellm_error {
                    for line in wrap_words(error, inner_width) {
                        lines.push(Line::styled(line, Style::default().fg(theme.error)));
                    }
                }
                lines
            }
            Some(crate::state::LitellmLoginStage::Key) => {
                let mut lines = vec![Line::styled("API key".to_owned(), dim), masked_line(login)];
                if let Some(error) = &login.litellm_error {
                    for line in wrap_words(error, inner_width) {
                        lines.push(Line::styled(line, Style::default().fg(theme.error)));
                    }
                }
                lines
            }
            None => vec![Line::styled("API key".to_owned(), dim), masked_line(login)],
        };
        let popup = centered(area, width, floating_height(1 + lines.len().max(1)));
        let body = floating_panel(frame, popup, &theme, title);
        frame.render_widget(Paragraph::new(lines), body);

        return;
    }

    let url_lines: Vec<String> = match &login.authorization_url {
        Some(url) => composer_lines(url.expose(), inner_width),
        None => vec!["Preparing a sign-in link…".to_owned()],
    };
    let preparing = login.authorization_url.is_none();
    let desired_body = url_lines.len() + 3;
    let popup = centered(area, width, floating_height(1 + desired_body));
    let body = floating_panel(frame, popup, &theme, title);
    if body.height == 0 || body.width == 0 {
        return;
    }

    // The footer action, field label and input keep their rows at any height;
    // the wrapped URL gets the remaining area and scrolls inside it.
    let footer_height = 1u16.min(body.height);
    let above_footer = body.height - footer_height;
    let input_height = u16::from(above_footer >= 1);
    let label_height = u16::from(above_footer >= 2);
    let url_height = above_footer.saturating_sub(label_height + input_height);
    let url_area = Rect::new(body.x, body.y, body.width, url_height);
    let label_y = body.y + url_height;
    let input_y = label_y + label_height;
    let footer_y = body.y + body.height - footer_height;

    if url_height > 0 {
        let max_scroll = url_lines.len().saturating_sub(url_height as usize);
        if let Some(modal) = state.login.modal.as_mut() {
            modal.url_scroll = modal.url_scroll.min(max_scroll);
        }
        let scroll = state
            .login
            .modal
            .as_ref()
            .map_or(0, |modal| modal.url_scroll);
        let rendered = url_lines
            .iter()
            .skip(scroll)
            .take(url_height as usize)
            .map(|line| {
                if preparing {
                    Line::styled(line.clone(), dim)
                } else {
                    Line::from(line.clone())
                }
            })
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(rendered), url_area);
    }
    if label_height > 0 {
        frame.render_widget(
            Paragraph::new(Line::styled("Callback URL".to_owned(), dim)),
            Rect::new(body.x, label_y, body.width, 1),
        );
    }
    if input_height > 0
        && let Some(login) = state.login.modal.as_ref()
    {
        let room = (body.width as usize).saturating_sub(1);
        let mask: String = login.masked().chars().take(room).collect();
        frame.render_widget(
            Paragraph::new(Line::from(format!("{mask}▏"))),
            Rect::new(body.x, input_y, body.width, 1),
        );
    }
    frame.render_widget(
        Paragraph::new(Line::styled("ctrl+o open browser".to_owned(), dim)),
        Rect::new(body.x, footer_y, body.width, 1),
    );
}

/// The provider name an API-key prompt shows.
fn provider_name(provider: &str) -> &str {
    dx_core::route::display_name(provider)
}

pub fn display_path(path: &Path) -> String {
    let home = std::env::var_os("HOME").map(PathBuf::from);

    display_path_in(path, home.as_deref())
}

fn display_path_in(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home
        && let Ok(rest) = path.strip_prefix(home)
    {
        if rest.as_os_str().is_empty() {
            return "~".to_owned();
        }

        return format!("~/{}", rest.display());
    }

    path.display().to_string()
}

/// Compact token counts; unknown totals stay visibly unknown.
///
/// One decimal is kept below ten units and dropped above it, so `1.7k` and
/// `43k` both stay short.
pub fn format_tokens(tokens: Option<u64>) -> String {
    fn scaled(value: u64, unit: u64, suffix: &str) -> String {
        let scaled = value as f64 / unit as f64;

        if scaled < 10.0 {
            format!("{scaled:.1}{suffix}")
        } else {
            format!("{scaled:.0}{suffix}")
        }
    }

    match tokens {
        None => "?".to_owned(),
        Some(tokens) if tokens >= 1_000_000 => scaled(tokens, 1_000_000, "M"),
        Some(tokens) if tokens >= 1_000 => scaled(tokens, 1_000, "k"),
        Some(tokens) => tokens.to_string(),
    }
}

pub(crate) fn elide(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }

    if Span::raw(text).width() <= width {
        return text.to_owned();
    }

    let mut remaining = width - 1;
    for (index, ch) in text.char_indices() {
        let measured = character_width(ch);
        let Some(next) = remaining.checked_sub(measured) else {
            return format!("{}…", &text[..index]);
        };
        remaining = next;
    }

    text.to_owned()
}

pub(crate) fn character_width(character: char) -> usize {
    let mut bytes = [0; 4];
    let text: &str = character.encode_utf8(&mut bytes);
    Span::raw(text).width()
}

fn context_window(state: &AppState) -> String {
    match active_context_limit(state) {
        Some(limit) => {
            let percent = context_percent(state)
                .map_or_else(|| "?".to_owned(), |percent| format!("{percent:.1}%"));
            format!("{percent}/{}", format_tokens(Some(limit)))
        }
        None => String::new(),
    }
}

fn format_context_tokens(tokens: u64) -> String {
    match tokens {
        1_000_000.. => format!("{:.1}M", tokens as f64 / 1_000_000.0),
        1_000.. => format!("{:.1}k", tokens as f64 / 1_000.0),
        _ => tokens.to_string(),
    }
}

fn usage_summary(state: &AppState, width: usize, compact: bool) -> String {
    let context = context_window(state);
    if compact {
        return if Span::raw(&context).width() <= width {
            context
        } else {
            String::new()
        };
    }

    let usage = state.active_usage();
    let field = |prefix: &str, total: &dx_core::usage::Total<u64>| -> String {
        let Some(count) = total.value().filter(|tokens| *tokens > 0 || prefix == "↑") else {
            return String::new();
        };
        let marker = partial_marker(total.is_partial());

        format!("{prefix}{}{marker}", format_tokens(Some(count)))
    };
    let input = field("↑", &usage.input_tokens);
    let output = field("↓", &usage.output_tokens);
    let read = field("R", &usage.cache_read_tokens);
    let write = field("W", &usage.cache_write_tokens);
    let detail = {
        let fields = [read.as_str(), write.as_str()]
            .into_iter()
            .filter(|field| !field.is_empty())
            .collect::<Vec<_>>();

        if fields.is_empty() {
            String::new()
        } else {
            format!("({})", fields.join(" "))
        }
    };
    let join_tokens = |with_detail: bool| {
        [
            input.as_str(),
            if with_detail { detail.as_str() } else { "" },
            output.as_str(),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
    };
    let tokens_with_detail = join_tokens(true);
    let tokens_without_detail = join_tokens(false);
    let cache = usage
        .cache_hit_rate
        .filter(|rate| *rate > 0.0)
        .map_or_else(String::new, |rate| format!("CH{:.1}%", rate * 100.0));
    let used = match (usage.context_used, context_percent(state)) {
        (Some(used), Some(percent)) => format!("{} ({percent:.1}%)", format_context_tokens(used)),
        (Some(used), None) => format_tokens(Some(used)),
        _ => context,
    };
    let cost = usage_cost(state).unwrap_or_default();
    let join = |tokens: &str, cache: &str, cost: &str| {
        [tokens, cache, used.as_str(), cost]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    };
    let all = join(&tokens_with_detail, &cache, &cost);
    let with_hint = if all.is_empty() {
        "? commands".to_owned()
    } else {
        format!("{all} · ? commands")
    };
    for candidate in [
        with_hint,
        all,
        join(&tokens_with_detail, &cache, ""),
        join(&tokens_without_detail, &cache, ""),
        join(&tokens_without_detail, "", ""),
        join("", "", ""),
    ] {
        if Span::raw(&candidate).width() <= width {
            return candidate;
        }
    }
    String::new()
}

/// Key hint that replaces the location while rewind selection owns the keyboard.
const REWIND_FOOTER_HINT: &str = "↑↓ choose · Enter rewind · Esc cancel";
const REWIND_FOOTER_HINT_COMPACT: &str = "↑↓ choose · Enter rewind · Esc";

/// Key hint shown only while tool focus mode owns Up/Down, Enter and Esc.
const FOCUS_FOOTER_HINT: &str = "↑↓ move · enter toggle · esc back";
const FOCUS_FOOTER_HINT_COMPACT: &str = "↑↓ move · enter toggle · esc";

/// The Down navigation hint, when there is a destination on screen.
///
fn footer_navigation(state: &AppState) -> Option<&'static str> {
    state.down_view().map(|_| "↓ activity")
}

fn render_footer(frame: &mut Frame, area: Rect, state: &AppState) {
    if area.is_empty() {
        return;
    }

    let theme = &state.theme;
    let dim = Style::default().fg(theme.dim);
    let mut location = display_path(&state.header.launch_dir);
    if let Some(branch) = &state.header.branch {
        location.push_str(&format!(" ({branch})"));
    }

    let width = area.width as usize;
    // Rewind selection owns the keymap while it is open, so the footer says
    // which keys are live instead of the busy interrupt or the location.
    let rewind_hint = state.rewind_active();
    let focus_hint = !rewind_hint && state.active_transcript().focus.is_some();
    let member = state.member.is_some();
    let member_compacting = state.member_compacting();
    let navigation = footer_navigation(state);
    let required_status_width = if rewind_hint {
        Span::raw(REWIND_FOOTER_HINT).width()
    } else if focus_hint {
        Span::raw(FOCUS_FOOTER_HINT).width()
    } else if member_compacting {
        "esc cancel".len()
    } else if member {
        "esc back".len()
    } else if state.busy_indicator() {
        "esc interrupt".len()
    } else {
        Span::raw(&location).width()
    };
    let mut right_budget = width.saturating_sub(required_status_width.min(width / 2) + 1);
    let mut usage = usage_summary(state, right_budget, width < 40);
    let mut right_width = Span::raw(&usage).width().min(width) as u16;
    let mut left_width = area
        .width
        .saturating_sub(right_width.saturating_add(u16::from(right_width != 0)));

    // A required action keeps its cells: drop usage detail further before the
    // action would be clipped on a narrow screen. The compact footer keeps a
    // context figure only when its whole value fits; a shortened fragment is
    // worse than no usage at all.
    if (rewind_hint || focus_hint || member || state.busy_indicator())
        && (left_width as usize) < required_status_width
    {
        let budget = width.saturating_sub(required_status_width.min(width.saturating_sub(1)) + 1);
        if budget < right_budget {
            right_budget = budget;
            let compact = width < 40;
            let full_context = context_window(state);
            usage = if compact && Span::raw(&full_context).width() > right_budget {
                String::new()
            } else {
                usage_summary(state, right_budget, compact)
            };
            right_width = Span::raw(&usage).width().min(width) as u16;
            left_width = area
                .width
                .saturating_sub(right_width.saturating_add(u16::from(right_width != 0)));
        }
    }

    let left = Rect {
        width: left_width,
        ..area
    };
    let right = Rect {
        x: area.right() - right_width,
        width: right_width,
        ..area
    };

    let nav_fits = |text: &str| Span::raw(text).width() <= left_width as usize;
    let status = if rewind_hint {
        if Span::raw(REWIND_FOOTER_HINT).width() <= left_width as usize {
            Line::from(vec![
                Span::styled("↑↓", Style::default().fg(theme.fg)),
                Span::styled(" choose · ", dim),
                Span::styled("Enter", Style::default().fg(theme.fg)),
                Span::styled(" rewind · ", dim),
                Span::styled("Esc", Style::default().fg(theme.fg)),
                Span::styled(" cancel", dim),
            ])
        } else if Span::raw(REWIND_FOOTER_HINT_COMPACT).width() <= left_width as usize {
            Line::from(vec![
                Span::styled("↑↓", Style::default().fg(theme.fg)),
                Span::styled(" choose · ", dim),
                Span::styled("Enter", Style::default().fg(theme.fg)),
                Span::styled(" rewind · ", dim),
                Span::styled("Esc", Style::default().fg(theme.fg)),
            ])
        } else {
            Line::styled(elide(REWIND_FOOTER_HINT_COMPACT, left_width as usize), dim)
        }
    } else if focus_hint {
        if Span::raw(FOCUS_FOOTER_HINT).width() <= left_width as usize {
            Line::from(vec![
                Span::styled("↑↓", Style::default().fg(theme.fg)),
                Span::styled(" move · ", dim),
                Span::styled("enter", Style::default().fg(theme.fg)),
                Span::styled(" toggle · ", dim),
                Span::styled("esc", Style::default().fg(theme.fg)),
                Span::styled(" back", dim),
            ])
        } else if Span::raw(FOCUS_FOOTER_HINT_COMPACT).width() <= left_width as usize {
            Line::from(vec![
                Span::styled("↑↓", Style::default().fg(theme.fg)),
                Span::styled(" move · ", dim),
                Span::styled("enter", Style::default().fg(theme.fg)),
                Span::styled(" toggle · ", dim),
                Span::styled("esc", Style::default().fg(theme.fg)),
            ])
        } else {
            Line::styled(elide(FOCUS_FOOTER_HINT_COMPACT, left_width as usize), dim)
        }
    } else if member_compacting {
        let full = navigation.map(|hint| format!("esc cancel · {hint}"));
        let show_navigation = full.as_deref().is_some_and(nav_fits);
        let mut spans = vec![
            Span::styled("esc", Style::default().fg(theme.fg)),
            Span::styled(" cancel", dim),
        ];
        if show_navigation && let Some(hint) = navigation {
            spans.push(Span::styled(" · ", dim));
            spans.push(Span::styled(hint, dim));
        }
        Line::from(spans)
    } else if member {
        let full = navigation.map(|hint| format!("esc back · {hint}"));
        let show_navigation = full.as_deref().is_some_and(nav_fits);
        let mut spans = vec![
            Span::styled("esc", Style::default().fg(theme.fg)),
            Span::styled(" back", dim),
        ];
        if show_navigation && let Some(hint) = navigation {
            spans.push(Span::styled(" · ", dim));
            spans.push(Span::styled(hint, dim));
        }
        Line::from(spans)
    } else if state.busy_indicator() {
        let full = navigation.map(|hint| format!("esc interrupt · {hint}"));
        let show_navigation = full.as_deref().is_some_and(nav_fits);
        let mut spans = vec![
            Span::styled("esc", Style::default().fg(theme.fg)),
            Span::styled(" interrupt", dim),
        ];
        if show_navigation && let Some(hint) = navigation {
            spans.push(Span::styled(" · ", dim));
            spans.push(Span::styled(hint, dim));
        }
        Line::from(spans)
    } else {
        let full = navigation.map(|hint| format!("{location} · {hint}"));
        let text = if full.as_deref().is_some_and(nav_fits) {
            full.unwrap_or_default()
        } else {
            elide(&location, left_width as usize)
        };
        Line::styled(text, dim)
    };
    frame.render_widget(Paragraph::new(status), left);
    frame.render_widget(Paragraph::new(Line::styled(usage, dim)), right);
}

/// Row and column of the composer cursor inside the prompt box.
///
/// Wrapping is hard: the `width`-th character moves the cursor to the next
/// row, matching [`composer_lines`].
fn cursor_offset_at(input: &str, cursor: usize, inner_width: usize) -> (usize, usize) {
    let width = inner_width.max(1);
    let mut row = 0;
    let mut column = 0;

    for (index, character) in input.chars().enumerate() {
        if index == cursor {
            let wrapped = if character == '\n' {
                column == width
            } else {
                let mut probe = column;

                crate::edit::wrap_advance(&mut probe, character, width)
            };

            return if wrapped { (row + 1, 0) } else { (row, column) };
        }

        if character == '\n' {
            row += 1;
            column = 0;
        } else if crate::edit::wrap_advance(&mut column, character, width) {
            row += 1;
        }
    }

    if column == width {
        (row + 1, 0)
    } else {
        (row, column)
    }
}

/// Row and column of the cursor when it sits at the end of the text.
#[cfg(test)]
fn cursor_offset(input: &str, inner_width: usize) -> (usize, usize) {
    cursor_offset_at(input, input.chars().count(), inner_width)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use dx_core::event::ProcessState;
    use dx_core::policy::Mode;
    use dx_core::subagent::ChildStatus;
    use dx_core::swarm::SwarmPhase;
    use ratatui::crossterm::event::KeyCode;
    use ratatui::text::Span;

    use super::{
        composer_layout, composer_lines, composer_rows, composer_text_column, composer_text_width,
        cursor_offset, cursor_offset_at, display_char_index, draft_invalid_char_range,
    };
    use crate::bridge::{AgentView, ProcessView};
    use crate::state::{AppState, DownView, Header, PostView, SwarmView};
    use crate::transcript::TranscriptLayout;

    fn display_column(line: &str, needle: &str) -> Option<usize> {
        line.find(needle)
            .map(|index| Span::raw(&line[..index]).width())
    }

    #[test]
    fn composer_wrapping_agrees_with_the_cursor_row_at_the_end() {
        let input = "x".repeat(8_000);
        let wrapped = composer_lines(&input, 20);

        assert_eq!(wrapped.len(), 400);
        assert!(wrapped.iter().all(|line| line.chars().count() == 20));

        let layout = composer_layout(&input, input.chars().count(), 20);

        // A full last line leaves the cursor on the row after it, where the
        // next character would go; the composer adds that row automatically.
        assert_eq!(layout.row, 400);
        assert_eq!(layout.column, 0);
        assert_eq!(layout.height(), 6);
    }

    #[test]
    fn composer_wrapping_counts_characters_not_bytes_and_breaks_at_the_width() {
        assert_eq!(composer_lines("ééé\nab", 2), vec!["éé", "é", "ab"]);
        assert_eq!(composer_lines("abcd", 2), vec!["ab", "cd"]);
        assert_eq!(composer_lines("ab", 2), vec!["ab"]);
        assert_eq!(composer_lines("a\n", 10), vec!["a", ""]);

        let layout = composer_layout("héllo", 2, 2);

        assert_eq!((layout.row, layout.column), (1, 0));
        assert_eq!(layout.lines, vec!["hé", "ll", "o"]);
    }

    #[test]
    fn the_composer_grows_with_wrapped_input_and_caps_at_six_rows() {
        assert_eq!(composer_rows("", 0, 20), 1);
        assert_eq!(composer_rows("abc", 3, 20), 1);
        assert_eq!(composer_rows("a\nb", 3, 20), 2);
        assert_eq!(composer_rows(&"x".repeat(45), 45, 20), 3);
        assert_eq!(composer_rows(&"x".repeat(500), 500, 20), 6);
        // The composer sizes from the whole draft, not the cursor row, so
        // moving to an earlier row never collapses the rest out of view.
        assert_eq!(composer_rows("a\nb\nc", 1, 20), 3);
        assert_eq!(composer_rows("a\nb\nc", 0, 20), 3);
        assert_eq!(composer_rows(&"x".repeat(500), 0, 20), 6);
    }

    #[test]
    fn cursor_offsets_follow_wrapping_and_newlines() {
        assert_eq!(cursor_offset_at("", 0, 10), (0, 0));
        assert_eq!(cursor_offset_at("abc", 1, 10), (0, 1));
        assert_eq!(cursor_offset_at("a\nb", 2, 10), (1, 0));
        assert_eq!(cursor_offset("", 10), (0, 0));
        assert_eq!(cursor_offset("abc", 10), (0, 3));
        assert_eq!(cursor_offset("abcdefghij", 5), (2, 0));
        assert_eq!(cursor_offset("a\nb", 10), (1, 1));
        assert_eq!(cursor_offset("測a\n次", 3), (1, 2));
        assert_eq!(cursor_offset_at("ab界c", 2, 3), (1, 0));
        assert_eq!(composer_lines("測試a", 3), ["測", "試a"]);
    }

    fn state() -> AppState {
        let mut state = AppState::new(Header {
            model: "vendor/model".to_owned(),
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: PathBuf::from("/work/project"),
            launch_dir: PathBuf::from("/work/project"),
            version: "0.1.0".to_owned(),
            branch: None,
        });

        state.swarm = Some(SwarmView {
            name: "auth-fix".to_owned(),
            phase: SwarmPhase::Live,
            budget_usd: "5.00".to_owned(),
            spent_usd: "1.20".to_owned(),
            posts: Vec::new(),
            integration_branch: None,
        });

        state
    }

    fn member(id: &str, name: &str, status: ChildStatus, elapsed_ms: u128) -> AgentView {
        AgentView {
            id: id.to_owned(),
            name: Some(name.to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status,
            elapsed_ms,
            steps: 2,
            swarm: Some("audit".to_owned()),
            worktree: None,
            branch: None,
            report: None,
        }
    }

    fn process(id: &str, command: &str) -> ProcessView {
        ProcessView {
            session_generation: 0,
            name: None,
            id: id.to_owned(),
            command: command.to_owned(),
            state: ProcessState::Running,
            exit_code: None,
            signal: None,
            elapsed_ms: 3_000,
            total_bytes: 12,
            truncated: false,
            output_incomplete: false,
            cleanup_error: None,
        }
    }

    fn post(id: u64, text: &str) -> PostView {
        PostView {
            id,
            from: "parser".to_owned(),
            to: vec!["coordinator".to_owned()],
            text: text.to_owned(),
            at_ms: 1_796_000_000_000,
            done: false,
        }
    }

    #[test]
    fn modal_keeps_selected_row_and_actions_visible() {
        use crate::bridge::{ModelRow, SessionSummary};
        use dx_core::provider::ReasoningEffort::*;

        let mut state = state();
        state.set_models(
            (0..16)
                .map(|i| {
                    ModelRow::new(
                        format!(
                            "vendor/{i:02}-測試-with-a-model-name-too-long-for-the-popup-{i:02}"
                        ),
                        Some("openrouter".to_owned()),
                    )
                })
                .collect(),
        );
        state.catalog.picker = Some(15);
        state.sessions.items = (0..16)
            .map(|i| SessionSummary {
                id: format!("long-id-for-a-saved-session-{i:02}"),
                title: format!("Task {i:02}: explain the dashboard regression"),
                last_message_at: 1 + (15 - i),
                project: "project".to_owned(),
                resumable: true,
            })
            .collect();
        state.reasoning.levels = vec![Default, Off, Minimal, Low, Medium, High, XHigh, Max];

        for (width, height) in [(128, 35), (48, 14)] {
            state.catalog.picker = Some(15);
            let screen = draw_board(&mut state, width, height);
            assert!(
                screen
                    .lines()
                    .any(|row| row.contains("> vendor/15-") && row.contains("-15 [OpenRouter]")),
                "{screen}"
            );
            assert!(
                screen.contains("esc") && !screen.contains("Esc close"),
                "{screen}"
            );
            state.catalog.picker = None;

            state.sessions.picker = Some(15);
            let screen = draw_board(&mut state, width, height);
            assert!(
                screen.lines().any(|row| row.contains("> Task 15:")
                    && row.contains(&crate::state::format_age(
                        1,
                        dx_session::state::unix_seconds(),
                    ))),
                "{screen}"
            );
            assert!(
                screen.contains("esc") && !screen.contains("Esc close"),
                "{screen}"
            );
            state.sessions.picker = None;

            state.reasoning.picker = Some(7);
            let screen = draw_board(&mut state, width, height);
            assert!(
                screen.contains("> max") && screen.contains("esc") && !screen.contains("Esc close"),
                "{screen}"
            );
            state.reasoning.picker = None;
        }
    }

    #[test]
    fn modal_hides_composer_caret() {
        let mut state = state();
        let mut layout = TranscriptLayout::default();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(48, 14)).unwrap();

        for modal in 0..4 {
            state.help = modal == 0;
            state.catalog.picker = (modal == 1).then_some(0);
            state.login.modal = (modal == 2).then(crate::state::LoginModal::default);
            terminal
                .draw(|frame| super::render(frame, &mut state, &mut layout))
                .unwrap();
            assert_eq!(
                terminal.backend().cursor_visible(),
                modal == 3,
                "modal {modal}"
            );
        }
    }

    #[test]
    fn compact_panel_keeps_question_and_plan_actions() {
        use super::{PlanChoice, QuestionProgress};
        use dx_core::question::{Question, QuestionOption, QuestionRequest};

        let mut state = state();
        let question = Question {
            header: "Scope".to_owned(),
            question: "Which scope should we use?".to_owned(),
            options: (1..=4)
                .map(|i| QuestionOption {
                    label: format!("Scope {i}"),
                    description:
                        "A long explanation of this option that wraps on short terminals. "
                            .repeat(4),
                    preview: None,
                })
                .collect(),
            multi_select: true,
        };
        let mut progress = QuestionProgress::begin(QuestionRequest {
            questions: vec![question.clone(), question],
        });
        progress.highlight = 5;
        progress.checked.push(0);
        state.overlays.question = Some(progress);
        let screen = draw_board(&mut state, 48, 14);
        assert!(
            screen.contains("Which scope")
                && screen.contains("→ Done")
                && screen.contains("Enter Done"),
            "{screen}"
        );

        let progress = state.overlays.question.as_mut().unwrap();
        progress.custom_mode = true;
        progress
            .custom
            .set_text(format!("{}answer-tail", "long answer ".repeat(48)));
        let terminal = draw_dashboard(&mut state, 48, 14);
        let screen = buffer_text(terminal.backend().buffer());
        assert!(
            screen.contains("answer-tail") && terminal.backend().cursor_visible(),
            "{screen}"
        );

        state.overlays.question = None;
        state.overlays.plan_choice = Some(PlanChoice {
            plan: "Plan body".to_owned(),
            highlight: 1,
        });
        let screen = draw_board(&mut state, 48, 14);
        for label in [
            "Plan ready",
            "Implement here",
            "Implement in a new session",
            "Stay in plan mode",
            "Esc stay",
        ] {
            assert!(screen.contains(label), "missing {label}: {screen}");
        }
    }

    #[test]
    fn board_drawer_roster_shows_member_details() {
        let mut state = state();
        state.agents.views = vec![member("a1", "verifier", ChildStatus::Working, 12000)];
        // A future publish anchor freezes the live working clock at 12.0s.
        state.agents.published_at = std::time::Instant::now() + std::time::Duration::from_secs(60);
        crate::board::open_board(&mut state);
        state.board.pane = crate::board::Pane::Roster;
        let screen = draw_board(&mut state, 100, 40);
        let member = screen
            .lines()
            .find(|line| line.contains("◇ @verifier") || line.contains("● @verifier"))
            .expect("member row");
        assert!(
            member.contains("working")
                && member.contains("12.0s")
                && member.contains("vendor/model"),
            "{screen}"
        );
        assert!(
            screen.lines().any(|line| line.contains("@coordinator")
                && line.contains("idle")
                && !line.contains("0.0s")),
            "{screen}"
        );
    }

    #[test]
    fn drawer_lists_align_and_keep_selection_after_resize() {
        use crate::activity::Activity;
        let (commands, _) = crate::bridge::command_channel();
        let mut state = state();
        state.set_input("draft");
        for i in 0..21 {
            let id = if i == 19 {
                "x".into()
            } else {
                format!("item-{i}")
            };
            state
                .processes
                .views
                .push(process(&id, &format!("check-{i}")));
            state
                .agents
                .views
                .push(member(&format!("a{i}"), &id, ChildStatus::Working, 12000));
        }
        for view in [DownView::Agents, DownView::Processes] {
            let processes = view == DownView::Processes;
            Activity::open(&mut state, view);
            for _ in 0..20 {
                Activity::key(&mut state, KeyCode::Down, &commands);
            }
            for (width, height) in [(100, 42), (32, 14)] {
                let screen = draw_board(&mut state, width, height);
                let selected = if processes { "check-20" } else { "item-20" };
                assert!(
                    screen.contains("draft")
                        && screen.contains(selected)
                        && screen.contains(if processes { "s stop" } else { "Enter open" }),
                    "{screen}"
                );
                let status = if processes { "running" } else { "working" };
                let positions: Vec<_> = screen
                    .lines()
                    .filter(|line| line.contains('┃'))
                    .filter_map(|line| display_column(line, status))
                    .collect();
                assert!(
                    positions.len() >= 2 && positions.windows(2).all(|p| p[0] == p[1]),
                    "{screen}"
                );
            }
            if processes {
                Activity::key(&mut state, KeyCode::Char('s'), &commands);
                let screen = draw_board(&mut state, 32, 14);
                assert!(
                    screen.contains("Stop check-20?") && screen.contains("Esc cancel"),
                    "{screen}"
                );
            }
            Activity::key(&mut state, KeyCode::Esc, &commands);
        }
    }

    #[test]
    fn compact_board_renders_the_focused_pane() {
        use crate::board::Pane;

        let mut state = state();
        state.agents.views = vec![member("a1", "reviewer", ChildStatus::Working, 0)];
        state.processes.views = vec![process("process-1", "watch")];
        state.swarm.as_mut().unwrap().posts = vec![post(1, "Review the layout")];
        crate::board::open_board(&mut state);

        for (pane, item) in [(Pane::Roster, "coordinator"), (Pane::Feed, "#1 @parser")] {
            state.board.pane = pane;
            let screen = draw_board(&mut state, 48, 14);
            let area = state.board.area.unwrap();
            let drawer = screen
                .lines()
                .skip(area.y as usize)
                .take(area.height as usize)
                .collect::<Vec<_>>()
                .join("\n");
            assert!(
                drawer.contains(item) && drawer.contains("Esc close"),
                "{screen}"
            );
        }

        state.board.reader = Some(1);
        let screen = draw_board(&mut state, 48, 14);
        assert!(
            screen.contains("#1 @parser")
                && screen.contains("Review the layout")
                && screen.contains("Esc back"),
            "{screen}"
        );
    }

    #[test]
    fn raised_transcript_stays_separate_from_composer() {
        let mut state = state();
        state.swarm = None;
        state.transcript.entries.push(crate::state::Entry::Plan {
            body: (0..20).map(|i| format!("Plan body row {i}\n\n")).collect(),
            mode: Mode::Plan,
            placement: Default::default(),
        });
        state.input.set_text("draft evidence");

        for height in [14, 4] {
            let terminal = draw_dashboard(&mut state, 48, height);
            let screen = buffer_text(terminal.backend().buffer());
            let rows: Vec<_> = screen.lines().collect();
            let input = rows
                .iter()
                .position(|row| row.contains("draft evidence"))
                .unwrap();
            let history = rows[..input]
                .iter()
                .rposition(|row| row.contains("Plan body") || row.contains("proposal"))
                .expect(&screen);
            if height == 14 {
                assert!(
                    rows[history + 1..input]
                        .iter()
                        .any(|row| row.trim().is_empty()),
                    "{screen}"
                );
            }
        }
    }

    #[test]
    fn composer_styles_attachment_not_typed_lookalike() {
        let mut state = state();
        state.swarm = None;
        state
            .input
            .set_text(format!("[image #1]{}", "a".repeat(30)));
        let position = state.input.as_str().chars().count();
        state.input.insert_attachment("/fixture/image.png");
        let terminal = draw_dashboard(&mut state, 48, 14);
        let buffer = terminal.backend().buffer();
        let screen = buffer_text(buffer);
        let y = screen
            .lines()
            .position(|line| line.contains("[image #1]aaaa"))
            .unwrap() as u16;
        let x = (0..48).find(|x| buffer[(*x, y)].symbol() == "[").unwrap();
        let typed = buffer[(x, y)].bg;
        assert_ne!(buffer[(x + position as u16, y)].bg, typed, "{screen}");
        assert_ne!(buffer[(x, y + 1)].bg, typed, "{screen}");
    }

    fn draw_board(state: &mut AppState, width: u16, height: u16) -> String {
        buffer_text(draw_dashboard(state, width, height).backend().buffer())
    }

    fn draw_dashboard(
        state: &mut AppState,
        width: u16,
        height: u16,
    ) -> ratatui::Terminal<ratatui::backend::TestBackend> {
        let mut layout = TranscriptLayout::default();
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");

        terminal
            .draw(|frame| super::render(frame, state, &mut layout))
            .expect("draw succeeds");

        terminal
    }

    fn buffer_text(buffer: &ratatui::buffer::Buffer) -> String {
        let mut screen = String::new();

        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                screen.push_str(buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "));
            }

            screen.push('\n');
        }

        screen
    }

    #[test]
    fn the_drawer_rail_is_the_same_heavy_bar_the_composer_draws() {
        let mut state = state();
        crate::board::open_board(&mut state);

        let screen = draw_board(&mut state, 100, 30);
        let rows: Vec<_> = screen.lines().collect();
        let rail = |index: usize| rows[index].chars().position(|glyph| glyph == '┃');
        let drawer = rows
            .iter()
            .position(|row| row.contains("swarm · live"))
            .expect("the drawer header");
        let composer = rows
            .iter()
            .position(|row| {
                row.contains("Coding ·") || row.contains("Plan ·") || row.contains("Swarm (")
            })
            .expect("the composer identity");

        assert!(rail(drawer).is_some(), "the drawer has no rail: {screen}");
        assert_eq!(
            rail(drawer),
            rail(composer),
            "the two rails are not one column: {screen}"
        );
    }

    /// The drawer follows a live swarm, so it is drawn at least once a second:
    /// the reader's post markdown is parsed once per post, width, and theme, not
    /// once per frame.
    #[test]
    fn the_board_reader_parses_the_post_once_per_post_and_width() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        state.swarm.as_mut().expect("a swarm").posts = vec![
            post(1, "## first\n\nthe parser compiles"),
            post(
                2,
                &format!("## second\n\n{}", "line of detail ".repeat(200)),
            ),
        ];
        crate::board::open_board(&mut state);
        // `Enter`: the reader takes the drawer body, so its rows are on screen.
        crate::board::Board::key(&mut state, KeyCode::Enter, &commands);

        let screen = draw_board(&mut state, 100, 40);

        assert!(
            screen.contains("line of detail"),
            "the reader is empty: {screen}"
        );
        assert_eq!(
            state.board.reader_renders, 1,
            "the first frame renders the reader's markdown"
        );

        for _ in 0..5 {
            draw_board(&mut state, 100, 40);
        }

        assert_eq!(
            state.board.reader_renders, 1,
            "a following frame parsed the same post again"
        );

        draw_board(&mut state, 90, 40);

        assert_eq!(
            state.board.reader_renders, 2,
            "a narrower drawer re-renders the post at its new width"
        );

        // Leave the reader, select the next post, and open its reader: the
        // previous post's cache must not serve it.
        crate::board::Board::key(&mut state, KeyCode::Esc, &commands);
        state
            .swarm
            .as_mut()
            .expect("a swarm")
            .posts
            .push(post(3, "## third\n\nanother post"));
        crate::board::Board::key(&mut state, KeyCode::Char('G'), &commands);
        crate::board::Board::key(&mut state, KeyCode::Enter, &commands);

        let screen = draw_board(&mut state, 90, 40);

        assert_eq!(
            state.board.reader_renders, 3,
            "the new post was served from the previous post's cache"
        );
        assert!(screen.contains("another post"), "{screen}");
    }

    /// A post whose drawn rows are numbered, so the rows a page key moves past can
    /// be read back off the screen.
    fn numbered_post(lines: usize) -> String {
        let mut text = String::from("```\n");

        for line in 1..=lines {
            text.push_str(&format!("line {line:02}\n"));
        }

        text.push_str("```");

        text
    }

    /// The numbers of the numbered post's rows the drawer is showing, in screen
    /// order.
    fn shown_lines(screen: &str) -> Vec<usize> {
        screen
            .lines()
            .filter_map(|row| row.split_once("line "))
            .filter_map(|(_, number)| number.get(..2))
            .filter_map(|number| number.parse().ok())
            .collect()
    }

    /// A page key steps by the rows the reader showed, so a drawer whose body
    /// fills the frame never skips a line of a long post.
    #[test]
    fn a_page_key_shows_the_next_line_of_a_long_post() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        // A full drawer: enough roster rows and posts to fill both panes, and a
        // selected post far longer than the reader.
        state.agents.views = vec![
            member("a1", "parser", ChildStatus::Sleeping, 1_000),
            member("a2", "verifier", ChildStatus::Working, 1_000),
        ];
        state.swarm.as_mut().expect("a swarm").posts = (1..=6u64)
            .map(|id| post(id, "a short post"))
            .chain(std::iter::once(post(7, &numbered_post(40))))
            .collect();
        crate::board::open_board(&mut state);
        // `Enter` on the feed: the newest post opens in the reader.
        crate::board::Board::key(&mut state, KeyCode::Enter, &commands);

        let mut screen = draw_board(&mut state, 100, 40);
        let before = shown_lines(&screen);

        assert_eq!(before.first(), Some(&1), "{screen}");
        assert!(before.len() > 1, "the pane is too small to page: {screen}");

        crate::board::Board::key(&mut state, KeyCode::PageDown, &commands);
        screen = draw_board(&mut state, 100, 40);
        let after = shown_lines(&screen);

        assert_eq!(
            after.first().copied(),
            before.last().map(|line| line + 1),
            "a page skipped the lines after the pane: {screen}"
        );
    }

    /// The keys act on the rect the frame drew, not on the slot the layout asked
    /// for, so the frame publishes it and the first key after `↓` finds it.
    #[test]
    fn the_frame_publishes_the_drawer_rect_the_keys_act_on() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();

        state.agents.views = vec![member("a2", "verifier", ChildStatus::Working, 1_000)];
        state.swarm.as_mut().expect("a swarm").posts = vec![post(1, "own the parser")];
        crate::board::open_board(&mut state);
        assert!(state.board.area.is_none(), "an undrawn drawer held a rect");

        let screen = draw_board(&mut state, 100, 40);
        let area = state.board.area.expect("the frame drew the drawer");
        let rows: Vec<_> = screen.lines().collect();
        let drawer = &rows[area.y as usize..(area.y + area.height) as usize];

        // The rect is exactly the block on screen: the drawer header is its first
        // row and its hint the last.
        assert!(
            drawer[0].contains("Board") && drawer[0].contains("Subagents"),
            "{screen}"
        );
        assert!(drawer[1].contains("swarm · live"), "{screen}");
        assert!(drawer[drawer.len() - 1].contains("Enter read"), "{screen}");
        assert!(state.board.shown(), "the drawn drawer took no keys");

        crate::board::Board::key(&mut state, KeyCode::Tab, &commands);

        let screen = draw_board(&mut state, 100, 40);
        assert!(
            screen.contains("@coordinator") && !screen.contains("own the parser"),
            "{screen}"
        );
    }

    /// A reader is anchored to its post ID, takes the drawer body from the
    /// roster and feed, and returns to the feed on that same post after a
    /// resize and a live post.
    #[test]
    fn focused_post_reader_stays_on_its_post_when_the_board_moves() {
        let mut state = state();
        let (commands, _received) = crate::bridge::command_channel();
        let mut text = String::from("```\n");

        for line in 1..=60 {
            text.push_str(&format!("line {line:02}\n"));
        }

        text.push_str("FINAL-64\n```");

        let mut posts: Vec<_> = (1..64u64)
            .map(|id| post(id, &format!("post {id}")))
            .collect();

        posts.push(post(64, &text));
        state.swarm.as_mut().expect("a swarm").posts = posts;
        crate::board::open_board(&mut state);

        // The newest post is selected; Enter gives it the reader.
        crate::board::Board::key(&mut state, KeyCode::Enter, &commands);

        // A post arrives while the reader is open; it must not replace #64.
        state
            .swarm
            .as_mut()
            .expect("a swarm")
            .posts
            .push(post(65, "newest 65"));

        let screen = draw_board(&mut state, 100, 40);

        assert!(
            screen.contains("reader"),
            "the reader took no focus: {screen}"
        );
        assert!(
            screen.contains("line 01"),
            "the reader is not showing #64: {screen}"
        );
        assert!(
            !screen.contains("newest 65"),
            "a newer post replaced the open reader: {screen}"
        );
        assert!(
            !(screen.contains("▸ roster") || screen.contains("▸ posts")),
            "the roster or feed still took the reader's body: {screen}"
        );

        // A shorter frame lays the same post out in fewer rows; paging still
        // reaches its final line.
        draw_board(&mut state, 100, 24);

        for _ in 0..40 {
            crate::board::Board::key(&mut state, KeyCode::PageDown, &commands);

            if draw_board(&mut state, 100, 24).contains("FINAL-64") {
                break;
            }
        }

        let screen = draw_board(&mut state, 100, 24);

        assert!(
            screen.contains("FINAL-64"),
            "the reader stopped short of the final line: {screen}"
        );

        // Escape closes the reader, not the drawer, and the feed returns to
        // the post that was read rather than the newest one.
        crate::board::Board::key(&mut state, KeyCode::Esc, &commands);

        assert!(
            state.board.open,
            "escape closed the drawer instead of the reader"
        );

        let swarm = state.swarm.as_ref().expect("the swarm");
        let posts = state.board.posts(swarm);

        assert_eq!(
            state.board.selected_post(&posts).map(|post| post.id),
            Some(64)
        );
    }

    /// Managed processes have their own labeled section and selection, reached
    /// with Tab; stopping one still asks before it sends the command.
    #[test]
    fn board_tabs_only_show_the_selected_body() {
        for width in [32, 100] {
            let mut state = state();
            let (commands, mut rx) = crate::bridge::command_channel();
            state.processes.views = vec![process("proc-id", "cargo test")];
            state.swarm.as_mut().unwrap().posts = vec![post(1, "TOKEN")];
            crate::board::open_board(&mut state);
            for key in [KeyCode::Char('p'), KeyCode::Right, KeyCode::Esc] {
                crate::board::Board::key(&mut state, key, &commands);
            }
            let posts = draw_board(&mut state, width, 40);
            assert!(
                posts.contains("TOKEN") && !posts.contains("@coordinator"),
                "{posts}"
            );
            let area = state.board.area;
            crate::board::Board::key(&mut state, KeyCode::Enter, &commands);
            assert_eq!(state.board.reader, Some(1));
            crate::board::Board::key(&mut state, KeyCode::Tab, &commands);
            assert!(state.board.reader.is_none());
            let members = draw_board(&mut state, width, 40);
            assert!(
                !members.contains("TOKEN") && members.contains("@coordinator"),
                "{members}"
            );
            assert_eq!(state.board.area, area);
            crate::board::Board::key(&mut state, KeyCode::Right, &commands);
            let processes = draw_board(&mut state, width, 40);
            assert!(
                processes.contains("cargo test") && !processes.contains("@coordinator"),
                "{processes}"
            );
            assert_eq!(state.activity.area, area);
            assert!(matches!(
                rx.try_recv(),
                Ok(crate::bridge::TuiCommand::ProcessList)
            ));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn inline_validation_colors_only_invalid_token() {
        let mut state = state();
        state.swarm = None;
        state.set_input("/process list");
        state.refresh_completions();

        let terminal = draw_dashboard(&mut state, 100, 24);
        let buffer = terminal.backend().buffer();
        let theme = state.theme;
        let row = (0..buffer.area.height)
            .find(|&y| test_row_text(buffer, y).contains("/process list"))
            .expect("composer row");
        let text = test_row_text(buffer, row);
        let byte = text.find("/process list").expect("draft");
        let start = text[..byte].chars().count() as u16;

        for (offset, character) in "/process list".chars().enumerate() {
            if character.is_whitespace() {
                continue;
            }
            let fg = buffer
                .cell((start + offset as u16, row))
                .expect("draft cell")
                .fg;

            if offset < "/process".len() {
                assert_ne!(fg, theme.error, "valid prefix was colored: {text:?}");
            } else {
                assert_eq!(fg, theme.error, "invalid token was not red: {text:?}");
            }
        }

        // A matching prefix stays neutral while its suggestion is offered.
        let mut prefix = state.clone();
        prefix.set_input("/mo");
        prefix.refresh_completions();
        let terminal = draw_dashboard(&mut prefix, 100, 24);
        let buffer = terminal.backend().buffer();
        let row = (0..buffer.area.height)
            .find(|&y| {
                let text = test_row_text(buffer, y);
                text.contains("/mo") && !text.contains("/model")
            })
            .expect("partial command row");
        let text = test_row_text(buffer, row);
        let byte = text.find("/mo").expect("partial command");
        let start = text[..byte].chars().count() as u16;
        for offset in 0.."/mo".len() as u16 {
            let fg = buffer.cell((start + offset, row)).expect("prefix cell").fg;
            assert_ne!(fg, theme.error, "matching prefix was red: {text:?}");
        }

        // A missing argument is neutral until Enter explains it. The
        // completion popup above the composer also shows `/swarm budget`; the
        // draft is the last matching row.
        let mut missing = state.clone();
        missing.set_input("/swarm budget");
        missing.refresh_completions();
        let terminal = draw_dashboard(&mut missing, 100, 24);
        let buffer = terminal.backend().buffer();
        let row = (0..buffer.area.height)
            .rfind(|&y| test_row_text(buffer, y).contains("/swarm budget"))
            .expect("missing-argument row");
        let text = test_row_text(buffer, row);
        assert!(
            !text.contains("raise the swarm's budget"),
            "inspected the completion popup instead of the draft: {text:?}"
        );
        let byte = text.find("/swarm budget").expect("missing argument");
        let start = text[..byte].chars().count() as u16;
        for offset in 0.."/swarm budget".len() as u16 {
            let fg = buffer.cell((start + offset, row)).expect("draft cell").fg;
            assert_ne!(fg, theme.error, "missing argument was red: {text:?}");
        }

        // A multibyte invalid token maps byte offsets to displayed characters
        // before coloring its cells.
        let mut multibyte = state.clone();
        multibyte.set_input("/plan éé");
        multibyte.refresh_completions();
        assert_eq!(draft_invalid_char_range(&multibyte), Some(6..8));
        let terminal = draw_dashboard(&mut multibyte, 100, 24);
        let buffer = terminal.backend().buffer();
        let row = (0..buffer.area.height)
            .rfind(|&y| test_row_text(buffer, y).contains("/plan éé"))
            .expect("multibyte draft row");
        let text = test_row_text(buffer, row);
        let byte = text.find("/plan éé").expect("multibyte draft");
        let start = text[..byte].chars().count() as u16;
        for offset in 0.."/plan ".chars().count() as u16 {
            let fg = buffer.cell((start + offset, row)).expect("prefix cell").fg;
            assert_ne!(fg, theme.error, "valid multibyte prefix was red: {text:?}");
        }
        for offset in 6..8u16 {
            let fg = buffer.cell((start + offset, row)).expect("draft cell").fg;
            assert_eq!(fg, theme.error, "multibyte token was not red: {text:?}");
        }

        // An inline image token inside the draft shifts the displayed range
        // without changing the typed byte offsets the resolver reports.
        let mut interleaved = state.clone();
        interleaved.set_input("/plan éé");
        interleaved.input.set_cursor(3);
        interleaved.input.insert_attachment("/state/one.png");
        interleaved.refresh_completions();
        let editor = interleaved.input_editor();
        assert_eq!(editor.as_str(), "/pl[image #1]an éé");
        assert_eq!(editor.typed_text(), "/plan éé");
        assert_eq!(draft_invalid_char_range(&interleaved), Some(16..18));
        assert_eq!(display_char_index(editor, 0), 0);
        assert_eq!(display_char_index(editor, 3), 13);
        assert_eq!(display_char_index(editor, 6), 16);
        let terminal = draw_dashboard(&mut interleaved, 100, 24);
        let buffer = terminal.backend().buffer();
        let row = (0..buffer.area.height)
            .rfind(|&y| test_row_text(buffer, y).contains("/pl[image #1]an éé"))
            .expect("interleaved draft row");
        let text = test_row_text(buffer, row);
        let byte = text.find("/pl[image #1]an éé").expect("interleaved draft");
        let start = text[..byte].chars().count() as u16;
        for offset in 16..18u16 {
            let fg = buffer.cell((start + offset, row)).expect("draft cell").fg;
            assert_eq!(fg, theme.error, "interleaved token was not red: {text:?}");
        }

        // A token before the whole command shifts the same range too.
        let mut leading = state.clone();
        leading.set_input("/plan éé");
        leading.input.set_cursor(0);
        leading.input.insert_attachment("/state/two.png");
        leading.refresh_completions();
        assert_eq!(draft_invalid_char_range(&leading), Some(16..18));
    }

    #[test]
    fn completion_labels_start_at_the_composer_text_column() {
        // Full and narrow composers: the member target may be elided, but the
        // label, the destination and the draft still share one measured origin.
        for width in [120u16, 100, 40, 28] {
            for member_view in [false, true] {
                let mut state = state();

                if member_view {
                    let planner = member("a2", "planner", ChildStatus::Sleeping, 1_000);

                    state.agents.views = vec![planner.clone()];
                    state.open_member(&planner);
                }

                state.set_input("/pl");
                state.refresh_completions();

                let screen = draw_board(&mut state, width, 30);
                let rows = screen.lines().collect::<Vec<_>>();
                let composer = rows
                    .iter()
                    .find(|row| row.contains("/pl") && !row.contains("/plan"))
                    .unwrap_or_else(|| panic!("no composer row: {screen}"));
                let label = rows
                    .iter()
                    .find(|row| row.contains("/plan"))
                    .unwrap_or_else(|| panic!("no completion row: {screen}"));

                let column = |row: &&str, needle: &str| {
                    row.find(needle)
                        .map(|byte| row[..byte].chars().count())
                        .expect("the needle is on its row")
                };

                assert_eq!(
                    column(label, "/plan"),
                    column(composer, "/pl"),
                    "width={width} member={member_view}: the label is not at the composer column\n{screen}"
                );
            }
        }
    }

    #[test]
    fn an_image_route_refusal_is_rendered() {
        let mut state = state();

        state.input.insert_attachment("/state/one.png");
        assert!(state.refuse_attachment_route());

        let screen = draw_board(&mut state, 100, 30);

        assert!(
            screen.contains("normal coordinator prompt"),
            "the refusal never reached the screen: {screen}"
        );
    }

    fn test_row_text(buffer: &ratatui::buffer::Buffer, y: u16) -> String {
        (0..buffer.area.width)
            .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
            .collect()
    }

    fn floating_header(
        buffer: &ratatui::buffer::Buffer,
        theme: &crate::theme::Theme,
        title: &str,
    ) -> (u16, u16, u16, String) {
        for y in 0..buffer.area.height {
            let text = test_row_text(buffer, y);
            if !text.contains("esc") || !text.contains(title) {
                continue;
            }
            let esc_x = text
                .find("esc")
                .map(|byte| text[..byte].chars().count() as u16)
                .expect("esc");
            let rail_x = (0..esc_x)
                .find(|&x| {
                    buffer
                        .cell((x, y))
                        .is_some_and(|cell| cell.symbol() == "┃" && cell.fg == theme.border_active)
                })
                .unwrap_or_else(|| panic!("no gray floating rail in {text:?}"));
            let popup_right = (rail_x..buffer.area.width)
                .find(|&x| {
                    buffer
                        .cell((x, y))
                        .is_some_and(|cell| cell.bg != theme.raised)
                })
                .unwrap_or(buffer.area.width);

            return (rail_x, y, popup_right - rail_x, text);
        }
        panic!("no floating header {title:?}:\n{}", buffer_text(buffer));
    }

    fn assert_floating_header(
        buffer: &ratatui::buffer::Buffer,
        theme: &crate::theme::Theme,
        title: &str,
    ) {
        let (rail_x, y, popup_width, text) = floating_header(buffer, theme, title);
        let esc_byte = text.find("esc").expect("esc");
        let esc_x = text[..esc_byte].chars().count();
        let after_esc_byte = esc_byte + 3;
        let title_byte = after_esc_byte + text[after_esc_byte..].find(title).expect("title");
        let title_start = text[..title_byte].chars().count();
        let title_width = title.chars().count();
        let content_left = rail_x as usize + 2;
        let content_width = (popup_width as usize).saturating_sub(3);

        assert_eq!(esc_x, content_left, "esc is not upper left: {text:?}");
        assert!(title_start >= esc_x + 3, "Esc overlaps the title: {text:?}");
        assert_eq!(
            title_start - content_left,
            (content_width - title_width) / 2,
            "title is not centered: {text:?}"
        );
        assert!(
            (title_start - content_left)
                .abs_diff(content_left + content_width - title_start - title_width)
                <= 1,
            "title reserves are not balanced: {text:?}"
        );

        let rail = buffer.cell((rail_x, y)).expect("rail cell");
        assert_eq!(rail.symbol(), "┃");
        assert_eq!(rail.fg, theme.border_active, "floating rail is not gray");
        assert_eq!(rail.bg, theme.raised, "floating background is not raised");
    }

    fn search_body_rows(
        buffer: &ratatui::buffer::Buffer,
        theme: &crate::theme::Theme,
    ) -> Vec<String> {
        let height = buffer.area.height;
        let search_y = (0..height)
            .find(|&y| test_row_text(buffer, y).contains("Search:"))
            .expect("search row");
        let rail_x = (0..buffer.area.width)
            .find(|&x| {
                buffer
                    .cell((x, search_y))
                    .is_some_and(|cell| cell.symbol() == "┃" && cell.fg == theme.border_active)
            })
            .expect("floating rail");
        let popup_right = (rail_x..buffer.area.width)
            .find(|&x| {
                buffer
                    .cell((x, search_y))
                    .is_some_and(|cell| cell.bg != theme.raised)
            })
            .unwrap_or(buffer.area.width);
        let left = rail_x + 2;
        let right = popup_right.saturating_sub(1);
        let mut rows = Vec::new();
        for y in search_y + 1..height {
            let cell = buffer.cell((rail_x, y)).expect("popup row");
            if cell.symbol() != "┃" || cell.fg != theme.border_active {
                break;
            }
            let text = (left..right)
                .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
                .collect::<String>();
            rows.push(text.trim().to_owned());
        }
        rows
    }

    fn assert_completion_tinted(
        buffer: &ratatui::buffer::Buffer,
        needle: &str,
        expected: ratatui::style::Color,
        composer_x: u16,
    ) {
        let screen = buffer_text(buffer);
        let y = (0..buffer.area.height)
            .find(|&y| test_row_text(buffer, y).contains(needle))
            .unwrap_or_else(|| panic!("no completion row {needle:?}:\n{screen}"));
        let text = test_row_text(buffer, y);
        let label_col = text
            .find(needle)
            .map(|byte| text[..byte].chars().count() as u16)
            .expect("completion label column");
        let rail = buffer.cell((composer_x, y)).expect("completion rail");
        assert_eq!(rail.symbol(), "┃", "completion rail missing:\n{screen}");
        assert_eq!(
            rail.fg, expected,
            "completion rail is not composer-tinted:\n{screen}"
        );
        let marker = buffer.cell((composer_x + 1, y)).expect("completion marker");
        assert_eq!(marker.symbol(), ">", "completion marker missing:\n{screen}");
        assert_eq!(
            marker.fg, expected,
            "selected completion marker is not composer-tinted:\n{screen}"
        );
        assert_eq!(
            label_col,
            composer_x + 2,
            "completion label left the composer column:\n{screen}"
        );
        let label = buffer.cell((label_col, y)).expect("completion label");
        assert_eq!(
            label.fg, expected,
            "selected completion label is not composer-tinted:\n{screen}"
        );
        assert!(
            label.modifier.contains(ratatui::style::Modifier::BOLD),
            "selected completion is not bold:\n{screen}"
        );
    }

    #[test]
    fn floating_picker_window_bounds_and_selection() {
        use crate::bridge::ModelRow;
        use dx_core::provider::ReasoningEffort::*;

        let mut picker_state = state();
        picker_state.swarm = None;
        picker_state.header.model = "vendor/item-11".to_owned();
        picker_state.catalog.model_route = None;
        let mut models = (0..30)
            .map(|i| ModelRow::new(format!("vendor/item-{i:02}"), None))
            .collect::<Vec<_>>();
        models[10] = ModelRow::new("vendor/target-one", None);
        models[12] = ModelRow::new("vendor/target-two", None);
        picker_state.catalog.models = models;
        picker_state.catalog.picker = Some(13);

        let terminal = draw_dashboard(&mut picker_state, 80, 30);
        let screen = buffer_text(terminal.backend().buffer());
        let rows = search_body_rows(terminal.backend().buffer(), &picker_state.theme);
        let visible = rows
            .iter()
            .filter(|row| !row.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(visible.len(), 8, "visible models:\n{screen}");
        assert!(
            visible.iter().any(|row| row.contains("> vendor/item-13")),
            "selected model scrolled away:\n{screen}"
        );
        let current = visible
            .iter()
            .find(|row| row.contains("vendor/item-11"))
            .unwrap_or_else(|| panic!("current model not visible:\n{screen}"));
        assert!(
            current.contains('✓') && !current.contains("> "),
            "current marker is not distinct: {current:?}"
        );
        let selected = visible
            .iter()
            .find(|row| row.contains("vendor/item-13"))
            .expect("selected row");
        assert!(
            selected.contains("> ") && !selected.contains('✓'),
            "selection marker is not distinct: {selected:?}"
        );

        picker_state.catalog.picker = Some(11);
        let terminal = draw_dashboard(&mut picker_state, 80, 30);
        let rows = search_body_rows(terminal.backend().buffer(), &picker_state.theme);
        let selected_current = rows
            .iter()
            .find(|row| row.contains("vendor/item-11"))
            .expect("selected current row");
        assert!(
            selected_current.contains("> ") && selected_current.contains('✓'),
            "selected current row lost one marker: {selected_current:?}"
        );

        // Growing a short terminal never hides rows: unfiltered selection
        // beyond row eight keeps itself visible and fills the available body.
        picker_state.catalog.picker = Some(13);
        let mut previous = 0usize;
        for (height, capacity) in [(7_u16, 5usize), (8, 6), (9, 7), (10, 8)] {
            let terminal = draw_dashboard(&mut picker_state, 30, height);
            let buffer = terminal.backend().buffer();
            let screen = buffer_text(buffer);
            let rows = search_body_rows(buffer, &picker_state.theme);
            let visible = rows
                .iter()
                .filter(|row| !row.is_empty())
                .collect::<Vec<_>>();
            assert_eq!(visible.len(), capacity, "height={height}:\n{screen}");
            assert!(
                visible.len() >= previous && visible.len() <= 8,
                "height={height} hid rows:\n{screen}"
            );
            assert!(
                rows.iter().all(|row| !row.trim().is_empty()),
                "height={height} reserved a blank model row: {rows:?}\n{screen}"
            );
            assert!(
                visible.iter().any(|row| row.contains("> vendor/item-13")),
                "height={height} lost the selection:\n{screen}"
            );
            previous = visible.len();
        }
        picker_state.catalog.picker = Some(0);

        for ch in "target".chars() {
            picker_state.picker_push_char(ch);
        }
        let terminal = draw_dashboard(&mut picker_state, 80, 30);
        let buffer = terminal.backend().buffer();
        let screen = buffer_text(buffer);
        let rows = search_body_rows(buffer, &picker_state.theme);
        assert_eq!(
            rows.iter().filter(|row| !row.is_empty()).count(),
            2,
            "filtered models:\n{screen}"
        );
        assert!(screen.contains("Search: target"), "{screen}");
        assert!(
            screen.contains("vendor/target-one") && screen.contains("vendor/target-two"),
            "{screen}"
        );
        assert!(
            rows.iter().all(|row| !row.contains("vendor/item-")),
            "unfiltered model in body:\n{screen}"
        );

        let terminal = draw_dashboard(&mut picker_state, 30, 7);
        let buffer = terminal.backend().buffer();
        let screen = buffer_text(buffer);
        let rows = search_body_rows(buffer, &picker_state.theme);
        assert!(screen.contains("Search: target"), "{screen}");
        assert!(
            rows.iter().all(|row| !row.trim().is_empty()),
            "reserved a blank model row: {rows:?}\n{screen}"
        );
        assert_eq!(
            rows.iter().filter(|row| !row.is_empty()).count(),
            2,
            "30x7 models:\n{screen}"
        );
        assert!(
            rows.iter().any(|row| row.contains("> vendor/target-one")),
            "selected model lost at 30x7:\n{screen}"
        );

        // Reasoning keeps its own search, eight-row cap, and distinct markers.
        let mut reasoning_state = state();
        reasoning_state.swarm = None;
        reasoning_state.reasoning.supports = Some(true);
        reasoning_state.reasoning.levels =
            vec![Default, Off, Minimal, Low, Medium, High, XHigh, Max];
        reasoning_state.reasoning.effort = High;
        reasoning_state.reasoning.picker = Some(0);
        let terminal = draw_dashboard(&mut reasoning_state, 80, 30);
        let buffer = terminal.backend().buffer();
        let screen = buffer_text(buffer);
        let rows = search_body_rows(buffer, &reasoning_state.theme);
        let visible = rows
            .iter()
            .filter(|row| !row.is_empty())
            .collect::<Vec<_>>();
        assert_eq!(visible.len(), 8, "reasoning rows:\n{screen}");
        let selected = visible
            .iter()
            .find(|row| row.contains("> default"))
            .expect("selected reasoning row");
        assert!(!selected.contains('✓'), "{selected:?}");
        assert!(
            visible.iter().any(|row| row.contains("high ✓")),
            "current reasoning marker missing:\n{screen}"
        );

        reasoning_state.reasoning.filter.set_text("hig");
        reasoning_state.reasoning.picker = Some(0);
        let terminal = draw_dashboard(&mut reasoning_state, 80, 30);
        let buffer = terminal.backend().buffer();
        let screen = buffer_text(buffer);
        assert!(screen.contains("Search: hig"), "{screen}");
        let rows = search_body_rows(buffer, &reasoning_state.theme);
        let visible = rows
            .iter()
            .filter(|row| !row.is_empty())
            .collect::<Vec<_>>();
        assert!(!visible.is_empty() && visible.len() < 8, "{screen}");
        assert!(
            visible.iter().all(|row| row.to_lowercase().contains("hi")),
            "unfiltered reasoning row:\n{screen}"
        );
        assert!(
            visible.iter().any(|row| row.contains("> ")),
            "selected reasoning row missing:\n{screen}"
        );

        let terminal = draw_dashboard(&mut reasoning_state, 30, 7);
        let buffer = terminal.backend().buffer();
        let screen = buffer_text(buffer);
        assert!(screen.contains("Search: hig"), "{screen}");
        let rows = search_body_rows(buffer, &reasoning_state.theme);
        assert!(
            rows.iter().all(|row| !row.trim().is_empty()),
            "reserved a blank reasoning row: {rows:?}\n{screen}"
        );
        assert!(
            rows.iter().any(|row| row.contains("> ")),
            "selected reasoning row lost at 30x7:\n{screen}"
        );
    }

    #[test]
    fn floating_rail_header_and_composer_tint() {
        use crate::bridge::command_channel;
        use crate::state::{LitellmLoginStage, LoginModal, PlanChoice};
        use crate::theme::Theme as UiTheme;
        use ratatui::style::Modifier;

        type Setup = fn(&mut AppState);
        let floating: [(&str, Setup); 8] = [
            ("Commands", |state| state.help = true),
            ("Model", |state| {
                state.catalog.models = vec![crate::bridge::ModelRow::new("vendor/one", None)];
                state.catalog.picker = Some(0);
            }),
            ("Reasoning", |state| state.reasoning.picker = Some(0)),
            ("Login", |state| {
                state.login.picker = Some(Default::default())
            }),
            ("ChatGPT", |state| {
                state.login.modal = Some(LoginModal::default());
            }),
            ("LiteLLM", |state| {
                state.login.modal = Some(LoginModal {
                    api_key_provider: Some("litellm"),
                    litellm_stage: Some(LitellmLoginStage::Url),
                    ..Default::default()
                });
            }),
            ("OpenCode Go", |state| {
                state.login.modal = Some(LoginModal {
                    api_key_provider: Some("opencode-go"),
                    ..Default::default()
                });
            }),
            ("OpenRouter", |state| {
                state.login.modal = Some(LoginModal {
                    api_key_provider: Some("openrouter"),
                    ..Default::default()
                });
            }),
        ];

        for width in [20_u16, 40, 80] {
            for (title, setup) in floating {
                let mut state = state();
                state.swarm = None;
                setup(&mut state);
                let terminal = draw_dashboard(&mut state, width, 24);
                assert_floating_header(terminal.backend().buffer(), &state.theme, title);
            }
        }

        let theme = UiTheme::fixed();
        let cases = [
            ("coding", Mode::Coding, None, theme.accent),
            ("plan", Mode::Plan, None, theme.warning),
            (
                "swarm coding",
                Mode::Coding,
                Some(SwarmPhase::Live),
                theme.title,
            ),
            (
                "swarm plan",
                Mode::Plan,
                Some(SwarmPhase::Live),
                theme.title,
            ),
            (
                "done coding",
                Mode::Coding,
                Some(SwarmPhase::Done),
                theme.title,
            ),
            (
                "finished coding",
                Mode::Coding,
                Some(SwarmPhase::Finished),
                theme.accent,
            ),
        ];

        for (label, mode, phase, expected) in cases {
            let mut state = state();
            state.header.mode = mode;
            state.swarm = phase.map(|phase| SwarmView {
                name: "audit".to_owned(),
                phase,
                budget_usd: "5.00".to_owned(),
                spent_usd: "0".to_owned(),
                posts: Vec::new(),
                integration_branch: None,
            });
            state.set_input("draft");
            assert_eq!(super::composer_tint(&state), expected, "{label}");

            let terminal = draw_dashboard(&mut state, 100, 34);
            let buffer = terminal.backend().buffer();
            let text = buffer_text(buffer);
            let identity_y = (0..buffer.area.height)
                .find(|&y| {
                    let row = test_row_text(buffer, y);
                    row.contains("Coding ·") || row.contains("Plan ·") || row.contains("Swarm (")
                })
                .unwrap_or_else(|| panic!("no composer identity for {label}:\n{text}"));
            let composer_x = (0..buffer.area.width)
                .find(|&x| {
                    buffer
                        .cell((x, identity_y))
                        .is_some_and(|cell| cell.symbol() == "┃")
                })
                .expect("composer rail");
            assert_eq!(
                buffer.cell((composer_x, identity_y)).expect("rail").fg,
                expected,
                "{label}: composer rail"
            );
            let edge_y = (0..buffer.area.height)
                .rev()
                .find(|&y| test_row_text(buffer, y).contains('▀'))
                .expect("composer bottom edge");
            let edge_x = (0..buffer.area.width)
                .find(|&x| {
                    buffer
                        .cell((x, edge_y))
                        .is_some_and(|cell| cell.symbol() == "╹")
                })
                .expect("composer edge");
            assert_eq!(
                buffer.cell((edge_x, edge_y)).expect("edge").fg,
                expected,
                "{label}: composer edge"
            );

            // Floating rail stays gray in every mode and swarm phase.
            state.catalog.models = vec![crate::bridge::ModelRow::new("vendor/one", None)];
            state.catalog.picker = Some(0);
            let terminal = draw_dashboard(&mut state, 100, 34);
            assert_floating_header(terminal.backend().buffer(), &state.theme, "Model");
            state.catalog.picker = None;

            // Slash and mention completions share the composer's tinted rail.
            state.set_input("/re");
            state.refresh_completions();
            let terminal = draw_dashboard(&mut state, 100, 34);
            assert_completion_tinted(
                terminal.backend().buffer(),
                "/reasoning",
                expected,
                composer_x,
            );

            state.apply_files(crate::bridge::ProjectFilesSnapshot {
                loaded: true,
                files: vec!["src/main.rs".to_owned()],
            });
            state.set_input("look at @src/ma");
            state.refresh_completions();
            let terminal = draw_dashboard(&mut state, 100, 34);
            assert_completion_tinted(
                terminal.backend().buffer(),
                "src/main.rs",
                expected,
                composer_x,
            );

            state.set_input("draft");
            state.refresh_completions();
            let (commands, _received) = command_channel();
            state.open_usage_panel(&commands);
            let terminal = draw_dashboard(&mut state, 100, 34);
            let buffer = terminal.backend().buffer();
            let text = buffer_text(buffer);
            let usage_y = (0..buffer.area.height)
                .find(|&y| test_row_text(buffer, y).contains("Usage"))
                .unwrap_or_else(|| panic!("no usage panel for {label}:\n{text}"));
            let usage_x = (0..buffer.area.width)
                .find(|&x| {
                    buffer
                        .cell((x, usage_y))
                        .is_some_and(|cell| cell.symbol() == "┃")
                })
                .unwrap_or_else(|| panic!("no usage rail for {label}:\n{text}"));
            assert_eq!(usage_x, composer_x, "{label}: usage rail column");
            assert_eq!(
                buffer.cell((usage_x, usage_y)).expect("usage rail").fg,
                expected,
                "{label}: usage rail"
            );
            let identity_y = (0..buffer.area.height)
                .find(|&y| {
                    let row = test_row_text(buffer, y);
                    row.contains("Coding ·") || row.contains("Plan ·") || row.contains("Swarm (")
                })
                .expect("composer identity");
            assert!(usage_y < identity_y, "{label}: usage is attached above");

            if label == "coding" {
                let row = test_row_text(buffer, usage_y);
                let session_col = row.find("Session").expect("Session tab") as u16;
                assert_eq!(
                    buffer.cell((session_col - 1, usage_y)).unwrap().bg,
                    theme.element,
                    "active tab padding"
                );
                let session = buffer.cell((session_col, usage_y)).unwrap();
                assert_eq!(session.fg, theme.accent);
                assert_eq!(session.bg, theme.element);
                assert!(session.modifier.contains(Modifier::BOLD));
                let all_col = row.find("All time").expect("All time tab") as u16;
                let inactive = buffer.cell((all_col, usage_y)).unwrap();
                assert_eq!(inactive.fg, theme.dim);
                assert_eq!(inactive.bg, theme.raised);
            }
        }

        // Board and activity drawers, including stop confirmation, share the
        // composer tint.
        let mut board_state = state();
        board_state.header.mode = Mode::Coding;
        crate::board::open_board(&mut board_state);
        let terminal = draw_dashboard(&mut board_state, 100, 34);
        let buffer = terminal.backend().buffer();
        let text = buffer_text(buffer);
        let board_y = (0..buffer.area.height)
            .find(|&y| test_row_text(buffer, y).contains("swarm · live"))
            .unwrap_or_else(|| panic!("no board header:\n{text}"));
        let board_x = (0..buffer.area.width)
            .find(|&x| {
                buffer
                    .cell((x, board_y))
                    .is_some_and(|cell| cell.symbol() == "┃")
            })
            .expect("board rail");
        assert_eq!(
            buffer.cell((board_x, board_y)).expect("board rail").fg,
            theme.title
        );

        let mut activity_state = state();
        activity_state.header.mode = Mode::Coding;
        activity_state.swarm = None;
        activity_state.processes.views = vec![ProcessView {
            session_generation: 0,
            name: None,
            id: "process-1".to_owned(),
            command: "watch".to_owned(),
            state: ProcessState::Running,
            exit_code: None,
            signal: None,
            elapsed_ms: 0,
            total_bytes: 0,
            truncated: false,
            output_incomplete: false,
            cleanup_error: None,
        }];
        crate::activity::Activity::open(&mut activity_state, DownView::Processes);
        activity_state.activity.confirm = Some("process-1".to_owned());
        let terminal = draw_dashboard(&mut activity_state, 100, 34);
        let buffer = terminal.backend().buffer();
        let text = buffer_text(buffer);
        let confirm_y = (0..buffer.area.height)
            .find(|&y| test_row_text(buffer, y).contains("Stop watch?"))
            .unwrap_or_else(|| panic!("no confirmation:\n{text}"));
        let confirm_x = (0..buffer.area.width)
            .find(|&x| {
                buffer
                    .cell((x, confirm_y))
                    .is_some_and(|cell| cell.symbol() == "┃")
            })
            .expect("activity rail");
        assert_eq!(
            buffer
                .cell((confirm_x, confirm_y))
                .expect("activity rail")
                .fg,
            theme.accent
        );

        let mut plan_state = state();
        plan_state.header.mode = Mode::Plan;
        plan_state.swarm = None;
        plan_state.overlays.plan_choice = Some(PlanChoice {
            plan: "ship it".to_owned(),
            highlight: 0,
        });
        let terminal = draw_dashboard(&mut plan_state, 100, 34);
        let buffer = terminal.backend().buffer();
        let text = buffer_text(buffer);
        let plan_y = (0..buffer.area.height)
            .find(|&y| test_row_text(buffer, y).contains("Plan ready"))
            .unwrap_or_else(|| panic!("no plan panel:\n{text}"));
        let plan_x = (0..buffer.area.width)
            .find(|&x| {
                buffer
                    .cell((x, plan_y))
                    .is_some_and(|cell| cell.symbol() == "┃")
            })
            .expect("plan rail");
        assert_eq!(
            buffer.cell((plan_x, plan_y)).expect("plan rail").fg,
            theme.warning
        );

        use crate::question::QuestionProgress;
        use dx_core::question::{Question, QuestionOption, QuestionRequest};

        let mut question_state = state();
        question_state.header.mode = Mode::Plan;
        question_state.swarm = None;
        question_state.overlays.question = Some(QuestionProgress::begin(QuestionRequest {
            questions: vec![Question {
                header: "Scope".to_owned(),
                question: "Which file?".to_owned(),
                options: vec![QuestionOption {
                    label: "a.rs".to_owned(),
                    description: "the first one".to_owned(),
                    preview: None,
                }],
                multi_select: false,
            }],
        }));
        let terminal = draw_dashboard(&mut question_state, 100, 34);
        let buffer = terminal.backend().buffer();
        let text = buffer_text(buffer);
        let question_y = (0..buffer.area.height)
            .find(|&y| test_row_text(buffer, y).contains("Which file?"))
            .unwrap_or_else(|| panic!("no question panel:\n{text}"));
        let question_x = (0..buffer.area.width)
            .find(|&x| {
                buffer
                    .cell((x, question_y))
                    .is_some_and(|cell| cell.symbol() == "┃")
            })
            .expect("question rail");
        assert_eq!(
            buffer
                .cell((question_x, question_y))
                .expect("question rail")
                .fg,
            theme.warning
        );

        let mut btw_state = state();
        btw_state.header.mode = Mode::Coding;
        let btw_id = btw_state.open_btw("is the sandbox still on?");
        btw_state.apply_btw(crate::bridge::BtwUpdate::Finished {
            id: btw_id,
            answer: "No".to_owned(),
        });
        let terminal = draw_dashboard(&mut btw_state, 100, 34);
        let buffer = terminal.backend().buffer();
        let text = buffer_text(buffer);
        let btw_y = (0..buffer.area.height)
            .find(|&y| test_row_text(buffer, y).contains("⚑ btw"))
            .unwrap_or_else(|| panic!("no btw panel:\n{text}"));
        let btw_x = (0..buffer.area.width)
            .find(|&x| {
                buffer
                    .cell((x, btw_y))
                    .is_some_and(|cell| cell.symbol() == "┃")
            })
            .expect("btw rail");
        assert_eq!(
            buffer.cell((btw_x, btw_y)).expect("btw rail").fg,
            theme.title
        );
    }

    #[test]
    fn the_composer_text_origin_includes_the_destination_width() {
        let bounds = ratatui::layout::Rect::new(2, 10, 80, 12);

        assert_eq!(composer_text_column(bounds, 0), 4);
        assert_eq!(composer_text_width(bounds, 0), 77);
        // The visible destination sits before the draft; both the input and
        // the completion labels must consume this one origin.
        assert_eq!(composer_text_column(bounds, 4), 8);
        assert_eq!(composer_text_width(bounds, 4), 73);
    }

    fn drawer_rail_color(
        state: &mut AppState,
        expected: ratatui::style::Color,
        marker: &str,
        label: &str,
    ) {
        let terminal = draw_dashboard(state, 80, 34);
        let buffer = terminal.backend().buffer();
        let text = buffer_text(buffer);
        let y = (0..buffer.area.height)
            .find(|&y| test_row_text(buffer, y).contains(marker))
            .unwrap_or_else(|| panic!("{label}: no {marker:?} row:\n{text}"));
        let x = (0..buffer.area.width)
            .find(|&x| buffer.cell((x, y)).is_some_and(|cell| cell.symbol() == "┃"))
            .unwrap_or_else(|| panic!("{label}: no drawer rail on {marker:?}:\n{text}"));
        assert_eq!(
            buffer.cell((x, y)).expect("rail cell").fg,
            expected,
            "{label}: {marker:?} rail"
        );
    }

    #[test]
    fn drawer_status_columns_stay_stable_under_updates() {
        use crate::activity::Activity;

        let (commands, _received) = crate::bridge::command_channel();

        for width in [80_u16, 36] {
            let mut drawer_state = state();
            drawer_state.processes.views = (0..24)
                .map(|i| process(&format!("proc-{i:02}"), &format!("command-{i:02}")))
                .collect();
            drawer_state.processes.views[0].elapsed_ms = 1_000;
            drawer_state.processes.views[1].elapsed_ms = 64_000;
            Activity::open(&mut drawer_state, DownView::Processes);
            let screen = draw_board(&mut drawer_state, width, 34);
            if width < 44 {
                assert!(
                    !screen.contains("1.0s") && !screen.contains("1m04s"),
                    "width {width} kept elapsed before dropping it:\n{screen}"
                );
            }
            let positions: Vec<_> = screen
                .lines()
                .filter_map(|line| display_column(line, "running"))
                .collect();
            assert!(
                positions.len() >= 2 && positions.windows(2).all(|pair| pair[0] == pair[1]),
                "width {width}: {screen}"
            );
            let baseline = positions[0];

            // Selecting another row and updating the timers keep the status
            // column fixed.
            for _ in 0..12 {
                Activity::key(&mut drawer_state, KeyCode::Down, &commands);
            }
            drawer_state.processes.views[0].elapsed_ms = 99_000;
            let rows = drawer_state.activity.rows(&drawer_state);
            let selected = drawer_state.activity.selected(&rows);
            assert_eq!(rows[selected].id, "proc-12", "selection moved on tick");
            let mut reordered = drawer_state.processes.views.clone();
            reordered.rotate_left(5);
            drawer_state.processes.views = reordered;
            let rows = drawer_state.activity.rows(&drawer_state);
            let selected = drawer_state.activity.selected(&rows);
            assert_eq!(
                rows[selected].id, "proc-12",
                "selection was not kept by ID across a snapshot update"
            );
            let screen = draw_board(&mut drawer_state, width, 34);
            let positions: Vec<_> = screen
                .lines()
                .filter_map(|line| display_column(line, "running"))
                .collect();
            assert!(
                positions.len() >= 2 && positions.iter().all(|p| *p == baseline),
                "width {width}: selection or ticking moved the status column:\n{screen}"
            );

            // Opening and scrolling details does not shift the list columns
            // after returning.
            Activity::key(&mut drawer_state, KeyCode::Enter, &commands);
            Activity::key(&mut drawer_state, KeyCode::Down, &commands);
            Activity::key(&mut drawer_state, KeyCode::Esc, &commands);
            let screen = draw_board(&mut drawer_state, width, 34);
            for line in screen.lines() {
                if let Some(position) = display_column(line, "running") {
                    assert_eq!(position, baseline, "width {width}:\n{screen}");
                }
            }
        }

        // Right-aligned elapsed values end in the same display column even
        // when their widths differ.
        let mut tick = state();
        tick.swarm = None;
        tick.processes.views = vec![process("a", "first"), process("b", "second")];
        tick.processes.views[0].elapsed_ms = 1_000;
        tick.processes.views[1].elapsed_ms = 64_000;
        Activity::open(&mut tick, DownView::Processes);
        let screen = draw_board(&mut tick, 80, 34);
        let short = screen
            .lines()
            .find(|line| line.contains("1.0s"))
            .and_then(|line| display_column(line, "1.0s").map(|p| p + "1.0s".len()));
        let long = screen
            .lines()
            .find(|line| line.contains("1m04s"))
            .and_then(|line| display_column(line, "1m04s").map(|p| p + "1m04s".len()));
        assert_eq!(
            short, long,
            "elapsed cells are not right-aligned:\n{screen}"
        );
    }

    #[test]
    fn drawer_rails_follow_mode_tint_in_every_state() {
        use crate::activity::Activity;
        use crate::bridge::{McpSnapshot, TaskView};
        use crate::state::DownView;

        let (commands, _received) = crate::bridge::command_channel();

        for (label, mode, phase, expected) in [
            (
                "coding",
                Mode::Coding,
                None,
                crate::theme::Theme::fixed().accent,
            ),
            (
                "plan",
                Mode::Plan,
                None,
                crate::theme::Theme::fixed().warning,
            ),
            (
                "swarm",
                Mode::Coding,
                Some(SwarmPhase::Live),
                crate::theme::Theme::fixed().title,
            ),
        ] {
            let swarm = phase.map(|phase| SwarmView {
                name: "audit".to_owned(),
                phase,
                budget_usd: "5.00".to_owned(),
                spent_usd: "0".to_owned(),
                posts: Vec::new(),
                integration_branch: None,
            });

            // Process list, MCP loading, empty agents, task details and stop
            // confirmation all use the attached composer tint.
            let mut list = state();
            list.header.mode = mode;
            list.swarm = swarm.clone();
            list.processes.views = vec![process("proc-1", "cargo test")];
            Activity::open(&mut list, DownView::Processes);
            drawer_rail_color(
                &mut list,
                expected,
                "Processes",
                &format!("{label} process list"),
            );

            let mut loading = state();
            loading.header.mode = mode;
            loading.swarm = swarm.clone();
            loading.apply_mcp(McpSnapshot::Pending);
            Activity::open(&mut loading, DownView::Mcp);
            drawer_rail_color(
                &mut loading,
                expected,
                "MCP servers",
                &format!("{label} MCP loading"),
            );

            let mut empty = state();
            empty.header.mode = mode;
            empty.swarm = swarm.clone();
            empty.agents.views.clear();
            empty.open_drawer(DownView::Agents, &commands);
            drawer_rail_color(
                &mut empty,
                expected,
                "Subagents",
                &format!("{label} empty agents"),
            );

            let mut detail = state();
            detail.header.mode = mode;
            detail.swarm = swarm.clone();
            detail.agents.tasks = vec![TaskView {
                id: "#1".to_owned(),
                title: "Inspect the drawer".to_owned(),
                state: dx_core::task::TaskState::Pending,
                blocked: false,
                deps: Vec::new(),
            }];
            Activity::open(&mut detail, DownView::Tasks);
            Activity::key(&mut detail, KeyCode::Enter, &commands);
            drawer_rail_color(
                &mut detail,
                expected,
                "#1",
                &format!("{label} task details"),
            );

            let mut confirm = state();
            confirm.header.mode = mode;
            confirm.swarm = swarm;
            confirm.processes.views = vec![process("proc-1", "cargo test")];
            Activity::open(&mut confirm, DownView::Processes);
            Activity::key(&mut confirm, KeyCode::Char('s'), &commands);
            drawer_rail_color(
                &mut confirm,
                expected,
                "Processes",
                &format!("{label} stop confirmation"),
            );
        }
    }

    #[test]
    fn narrow_focus_and_rewind_footers_drop_usage_and_keep_compact_hints() {
        for with_usage in [false, true] {
            let mut focused = state();
            focused.swarm = None;
            focused.transcript.entries = vec![crate::state::Entry::Tool {
                call_id: "c1".to_owned(),
                name: "bash".to_owned(),
                status: "ok".to_owned(),
                content: "ok".to_owned(),
                truncated: false,
                title: "cargo check".to_owned(),
                preview: Default::default(),
                duration: None,
                placement: Default::default(),
                images: Vec::new(),
                facts: None,
            }];
            focused.transcript.focus = Some(crate::state::RowKey::Local(0));
            if with_usage {
                focused.catalog.context_limit = Some(1_000_000);
                focused.usage.context_used = Some(8_000);
            }
            let screen = draw_board(&mut focused, 36, 12);
            let footer = screen.trim_end().lines().last().expect("focus footer");
            assert!(
                footer.contains("↑↓ move · enter toggle · esc"),
                "usage={with_usage}: focus hint was clipped: {footer:?}\n{screen}"
            );
            assert!(
                !footer.contains('…') && !footer.contains("0.8%"),
                "usage={with_usage}: focus footer kept a usage fragment: {footer:?}"
            );

            let mut rewinding = state();
            rewinding.swarm = None;
            rewinding.transcript.entries = vec![
                crate::state::Entry::User("first".to_owned(), Mode::Coding),
                crate::state::Entry::Assistant("reply".to_owned()),
            ];
            if with_usage {
                rewinding.catalog.context_limit = Some(1_000_000);
                rewinding.usage.context_used = Some(8_000);
            }
            rewinding.enter_rewind();
            let screen = draw_board(&mut rewinding, 36, 12);
            let footer = screen.trim_end().lines().last().expect("rewind footer");
            assert!(
                footer.contains("↑↓ choose · Enter rewind · Esc"),
                "usage={with_usage}: rewind hint was clipped: {footer:?}\n{screen}"
            );
            assert!(
                !footer.contains('…') && !footer.contains("0.8%"),
                "usage={with_usage}: rewind footer kept a usage fragment: {footer:?}"
            );
        }
    }

    #[test]
    fn attached_panels_and_limits_follow_the_mode_tint() {
        use crate::bridge::{
            LimitStatus, LimitUnit, LimitWindow, LimitsSnapshot, LimitsView, TuiCommand,
        };
        use crate::question::QuestionProgress;
        use dx_core::question::{Question, QuestionOption, QuestionRequest};
        use ratatui::style::Modifier;

        let theme = crate::theme::Theme::fixed();

        for (label, mode, phase, accent) in [
            ("plan", Mode::Plan, None, theme.warning),
            ("swarm", Mode::Coding, Some(SwarmPhase::Live), theme.title),
        ] {
            let make = || {
                let mut app = state();
                app.header.mode = mode;
                app.swarm = phase.map(|phase| SwarmView {
                    name: "audit".to_owned(),
                    phase,
                    budget_usd: "5.00".to_owned(),
                    spent_usd: "0".to_owned(),
                    posts: Vec::new(),
                    integration_branch: None,
                });
                app
            };
            let cell_at =
                |buffer: &ratatui::buffer::Buffer, y: u16, needle: &str| -> ratatui::buffer::Cell {
                    let row = test_row_text(buffer, y);
                    let column = display_column(&row, needle)
                        .unwrap_or_else(|| panic!("{label}: missing {needle:?} in {row:?}"))
                        as u16;
                    buffer.cell((column, y)).expect("needle cell").clone()
                };

            // Plan hand-off: title, selected marker and label use the tint.
            let mut app = make();
            app.overlays.plan_choice = Some(crate::state::PlanChoice {
                plan: "ship it".to_owned(),
                highlight: 1,
            });
            let terminal = draw_dashboard(&mut app, 100, 34);
            let buffer = terminal.backend().buffer();
            let y = (0..buffer.area.height)
                .find(|&y| test_row_text(buffer, y).contains("Plan ready"))
                .expect("plan panel");
            let title = cell_at(buffer, y, "Plan ready");
            assert_eq!(title.fg, accent, "{label}: Plan ready");
            assert!(
                title.modifier.contains(Modifier::BOLD),
                "{label}: Plan ready bold"
            );
            let y = (0..buffer.area.height)
                .find(|&y| test_row_text(buffer, y).contains("Implement in a new session"))
                .expect("selected plan option");
            let marker = cell_at(buffer, y, "→");
            assert_eq!(marker.fg, accent, "{label}: selected option marker");
            assert!(
                marker.modifier.contains(Modifier::BOLD),
                "{label}: selected option marker bold"
            );
            let option = cell_at(buffer, y, "Implement in a new session");
            assert_eq!(option.fg, accent, "{label}: selected option label");
            assert!(
                option.modifier.contains(Modifier::BOLD),
                "{label}: selected option label bold"
            );

            // Question: tab, prompt, selected marker, checkbox and label.
            let mut app = make();
            let mut progress = QuestionProgress::begin(QuestionRequest {
                questions: vec![
                    Question {
                        header: "Scope".to_owned(),
                        question: "Which files?".to_owned(),
                        options: vec![
                            QuestionOption {
                                label: "a.rs".to_owned(),
                                description: "first".to_owned(),
                                preview: None,
                            },
                            QuestionOption {
                                label: "b.rs".to_owned(),
                                description: "second".to_owned(),
                                preview: None,
                            },
                        ],
                        multi_select: true,
                    },
                    Question {
                        header: "Tests".to_owned(),
                        question: "Which suite?".to_owned(),
                        options: vec![QuestionOption {
                            label: "Fast".to_owned(),
                            description: "unit only".to_owned(),
                            preview: None,
                        }],
                        multi_select: false,
                    },
                ],
            });
            progress.toggle_option(0);
            progress.highlight = 0;
            app.overlays.question = Some(progress);
            let terminal = draw_dashboard(&mut app, 100, 34);
            let buffer = terminal.backend().buffer();
            let tab_y = (0..buffer.area.height)
                .find(|&y| test_row_text(buffer, y).contains("[Scope]"))
                .expect("question tabs");
            let tab = cell_at(buffer, tab_y, "Scope");
            assert_eq!(tab.fg, accent, "{label}: question tab");
            assert!(
                tab.modifier.contains(Modifier::BOLD),
                "{label}: question tab bold"
            );
            let prompt_y = (0..buffer.area.height)
                .find(|&y| test_row_text(buffer, y).contains("Which files?"))
                .expect("question prompt");
            let prompt = cell_at(buffer, prompt_y, "Which files?");
            assert_eq!(prompt.fg, accent, "{label}: question prompt");
            assert!(
                prompt.modifier.contains(Modifier::BOLD),
                "{label}: question prompt bold"
            );
            let option_y = (0..buffer.area.height)
                .find(|&y| test_row_text(buffer, y).contains("a.rs"))
                .expect("question option");
            let marker = cell_at(buffer, option_y, "→");
            assert_eq!(marker.fg, accent, "{label}: question option marker");
            assert!(
                marker.modifier.contains(Modifier::BOLD),
                "{label}: question option marker bold"
            );
            let checkbox = cell_at(buffer, option_y, "[✓]");
            assert_eq!(checkbox.fg, accent, "{label}: question checkbox");
            let option = cell_at(buffer, option_y, "a.rs");
            assert_eq!(option.fg, accent, "{label}: question option label");
            assert!(
                option.modifier.contains(Modifier::BOLD),
                "{label}: question option label bold"
            );

            // Composer attachment tokens use the tint while the destination
            // chrome keeps its intentional blue.
            let mut app = make();
            app.input.set_text("look ");
            app.input.insert_attachment("/fixture/image.png");
            let terminal = draw_dashboard(&mut app, 100, 34);
            let buffer = terminal.backend().buffer();
            let y = (0..buffer.area.height)
                .find(|&y| test_row_text(buffer, y).contains("[image #1]"))
                .expect("attachment token row");
            let token = cell_at(buffer, y, "[image #1]");
            assert_eq!(token.fg, accent, "{label}: attachment token tint");
            assert_eq!(token.bg, theme.element, "{label}: attachment token bg");

            // Side-answer header uses the tint.
            let mut app = make();
            let id = app.open_btw("is the sandbox still on?");
            app.apply_btw(crate::bridge::BtwUpdate::Finished {
                id,
                answer: "No".to_owned(),
            });
            let terminal = draw_dashboard(&mut app, 100, 34);
            let buffer = terminal.backend().buffer();
            let y = (0..buffer.area.height)
                .find(|&y| test_row_text(buffer, y).contains("⚑ btw"))
                .expect("btw header");
            let header = cell_at(buffer, y, "⚑");
            assert_eq!(header.fg, accent, "{label}: btw header");
            assert!(
                header.modifier.contains(Modifier::BOLD),
                "{label}: btw header bold"
            );

            // Available provider-limit meters use the tint while their
            // surrounding figures keep fg/warning.
            let mut app = make();
            let (commands, mut received) = crate::bridge::command_channel();
            app.open_usage_panel(&commands);
            let mut panel_generation = 0;
            while let Ok(command) = received.try_recv() {
                if let TuiCommand::UsageLimits {
                    panel_generation: id,
                } = command
                {
                    panel_generation = id;
                }
            }
            app.apply_usage_limits(LimitsSnapshot {
                request_id: panel_generation,
                route: Some("opencode-go".to_owned()),
                view: LimitsView::Available {
                    windows: vec![
                        LimitWindow {
                            name: "rolling".to_owned(),
                            unit: LimitUnit::Percent,
                            used_percent: Some(30),
                            remaining_percent: Some(70),
                            amount_used: None,
                            amount_limit: None,
                            status: LimitStatus::Ok,
                            reset_at: Some(1_795_273_200),
                            fetched_at: 1_795_270_000,
                        },
                        LimitWindow {
                            name: "weekly".to_owned(),
                            unit: LimitUnit::Percent,
                            used_percent: Some(100),
                            remaining_percent: Some(0),
                            amount_used: None,
                            amount_limit: None,
                            status: LimitStatus::RateLimited,
                            reset_at: None,
                            fetched_at: 1_795_270_000,
                        },
                    ],
                },
            });
            let terminal = draw_dashboard(&mut app, 140, 40);
            let buffer = terminal.backend().buffer();
            let meter_row = |needle: &str| -> u16 {
                (0..buffer.area.height)
                    .find(|&y| test_row_text(buffer, y).contains(needle))
                    .unwrap_or_else(|| {
                        panic!("{label}: no limit row {needle:?}:\n{}", buffer_text(buffer))
                    })
            };
            for (needle, amount_word, expected_amount, warning_word) in [
                ("30% used", "30%", " 30% used", None),
                ("100% used", "100%", "100% used", Some("rate limited")),
            ] {
                let y = meter_row(needle);
                let row = test_row_text(buffer, y);
                let (x, cell) = (0..buffer.area.width)
                    .find_map(|x| {
                        let cell = buffer.cell((x, y))?;
                        matches!(cell.symbol(), "█" | "▓" | "▒" | "░").then_some((x, cell))
                    })
                    .unwrap_or_else(|| panic!("{label}: no meter in {row:?}"));
                assert_eq!(cell.fg, accent, "{label}: limit meter at {x}");
                let separator = format!("  {expected_amount}");
                let amount_at = row
                    .find(&separator)
                    .unwrap_or_else(|| panic!("{label}: meter spacing missing in {row:?}"));
                assert_eq!(
                    &row[amount_at..amount_at + separator.len()],
                    separator,
                    "{label}: meter needs two separating spaces: {row:?}"
                );
                assert!(
                    matches!(row[..amount_at].chars().last(), Some('█' | '▓' | '▒' | '░')),
                    "{label}: meter did not reach the separator: {row:?}"
                );
                let amount = cell_at(buffer, y, amount_word);
                let text_color = if warning_word.is_some() {
                    theme.warning
                } else {
                    theme.fg
                };
                assert_eq!(amount.fg, text_color, "{label}: limit amount");
                if let Some(warning_word) = warning_word {
                    let warning = cell_at(buffer, y, warning_word);
                    assert_eq!(warning.fg, theme.warning, "{label}: limit warning");
                }
            }
        }
    }
}
