//! Rendering. Everything here is a pure function of [`AppState`] so it can be
//! exercised with ratatui's `TestBackend`.

use crate::bridge::ModelRowExt;
use crate::bridge::{AuthKindExt, AuthSnapshotExt};
use std::path::{Path, PathBuf};

use ratatui::Frame;
use ratatui::layout::{Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Paragraph};

use dx_core::question::Question;
use dx_core::task::TaskState;
use dx_core::usage::Decimal;

use crate::question::QuestionProgress;
use crate::state::{AppState, Entry, PlanChoice};
use crate::theme::Theme;
use crate::transcript::{
    CARD_GUTTER, TRANSCRIPT_RIGHT_INSET, mode_tint, mode_title, render_transcript,
};

pub use crate::transcript::{TranscriptLayout, WrapCache, wrap_ranges};

mod tabs;
mod usage;

pub fn render(frame: &mut Frame, state: &mut AppState, layout: &mut TranscriptLayout) {
    let screen = frame.area();
    let sidebar_width = if state.sidebar_visible && screen.width >= 110 && screen.height >= 20 {
        30
    } else {
        0
    };
    let area = Rect {
        width: screen.width - sidebar_width,
        ..screen
    };
    let sidebar = Rect {
        x: area.right(),
        width: sidebar_width,
        ..screen
    };

    if let Some(bg) = state.theme.bg {
        frame.render_widget(Block::default().style(Style::default().bg(bg)), screen);
    }

    if sidebar_width > 0 {
        render_sidebar(frame, sidebar, state);
    }

    let history_loading = match state.member.as_ref() {
        Some(member) => member.loading,
        None => state.banner_pending && state.transcript.entries.is_empty(),
    };
    // The member view draws no busy line of its own: its banner carries state.
    let busy_spacing = u16::from(state.busy && state.member.is_none() && !state.detached());
    let jump_height = u16::from(state.detached() || history_loading);
    let menu_open = state.overlays.question.is_some() || state.overlays.plan_choice.is_some();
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
    // A live swarm owns the row under the composer: its name and its post count,
    // plus the members that are working. Without one the old activity notice
    // stands.
    let compact_drawer =
        area.height <= 16 && (state.board.open || state.activity.open) && !menu_open;
    let mut status_rows = swarm_status_rows(state, row_width);
    if compact_drawer {
        status_rows.truncate(1);
    }
    // A rejected command or refused composer send is the only feedback it
    // gives, so it gets a row of its own rather than being dropped while a swarm
    // or member view owns the other status rows.
    let notice = if status_keeps_its_row(state) {
        Some(state.status.clone())
    } else if status_rows.is_empty() {
        queue_notice(state, row_width)
    } else {
        None
    };
    let follow_ups = follow_up_lines(state, row_width);

    // The member banner and the swarm rows are chrome under the transcript, not
    // its last line, so they keep one blank row between themselves and it. The
    // busy line already reserves that gap for itself; whichever applies is drawn
    // once, never twice.
    let status_spacing = u16::from(!status_rows.is_empty() || state.member.is_some());
    let gap = busy_spacing.max(status_spacing);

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
    let notice_height = (status_rows.len() as u16).saturating_add(u16::from(notice.is_some()));
    let banner_height = u16::from(state.member.is_some());
    let follow_up_height = follow_ups.len() as u16;
    let reserved = 1_u16
        .saturating_add(gap)
        .saturating_add(banner_height)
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
    // The board drawer sits under the composer instead, so the transcript above
    // it stays readable while the swarm is steered; every other panel keeps the
    // slot above the composer. A third of the screen is its share: the
    // transcript is where the swarm's work is read.
    let drawer_max = panel_max.min((area.height as usize / 3).max(4));
    let drawer = (state.board.open && !menu_open && drawer_max >= 3)
        .then(|| board_panel(state, panel_width, drawer_max));
    let activity = state.activity.open && !menu_open && !state.board.open && panel_max >= 3;
    let menu = if drawer.is_some() {
        None
    } else if activity {
        Some(activity_panel(state, panel_width, panel_max.min(14)))
    } else if let Some(progress) = &state.overlays.question {
        Some(question_panel(
            progress,
            &state.theme,
            panel_width,
            panel_max,
        ))
    } else if let Some(choice) = &state.overlays.plan_choice {
        Some(plan_panel(choice, &state.theme, panel_width, panel_max))
    } else if state.overlays.usage.open && panel_max >= 1 {
        Some(usage::panel(state, panel_width, panel_max))
    } else {
        // The side answer is not part of the conversation, so it sits in the
        // panel slot above the composer rather than in the transcript.
        state.btw.panel.as_ref().map(|btw| {
            let rows = layout.sync_btw(btw, panel_width as usize, &state.theme);

            btw_panel(btw, rows, &state.theme, panel_width, panel_max)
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
    allocate(1, banner_height);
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
    match state.member.as_mut() {
        Some(member) => {
            let mut member_layout = std::mem::take(&mut member.layout);
            let theme = state.theme;
            let show_reasoning = state.reasoning.show_reasoning;
            let session_id = &state.header.session_id;
            let spinner_phase = state.turn.spinner_phase;
            let mut view = member.view(theme, show_reasoning, session_id, spinner_phase);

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

    render_member_banner(frame, composer_row(chunks[1]), state);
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
                Style::default().fg(state.theme.accent).bold(),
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

    render_status_rows(
        frame,
        composer_row(chunks[3]),
        state,
        status_rows,
        notice.as_deref(),
    );

    if !follow_ups.is_empty() {
        render_follow_ups(frame, composer_row(chunks[4]), state, &follow_ups);
    }

    if let Some(menu) = &menu {
        render_menu_panel(frame, composer_row(chunks[5]), &state.theme, menu);
    }

    state.board.area = state.board.open.then_some(if drawer.is_some() {
        composer_row(chunks[8])
    } else {
        Rect::default()
    });
    state.activity.area = state.activity.open.then_some(if activity {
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
        render_menu_panel(frame, area, &state.theme, drawer);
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
        render_help(frame, area, state);
    }

    if !menu_open && let Some(picker) = &state.login.picker {
        let rows = picker.rows();
        let popup = picker_popup(area, rows.len(), 5);
        render_picker_panel(
            frame,
            &state.theme,
            popup,
            Picker {
                title: "Sign in",
                search: Some(picker.search.as_str()),
                hint: "↑↓ choose · Enter sign in · Esc close",
                total: rows.len(),
                selected: picker.selected,
            },
            |window, width, _| {
                if rows.is_empty() {
                    return vec![hint_line(&state.theme, "No matches")];
                }
                window
                    .map(|i| {
                        Line::styled(
                            elide(rows[i].1, width),
                            row_style(&state.theme, i == picker.selected),
                        )
                    })
                    .collect()
            },
        );
    }

    if !menu_open && let Some(login) = &state.login.modal {
        render_login(frame, area, state, login);
    }
}

fn session_title(state: &AppState) -> &str {
    state
        .sessions
        .items
        .iter()
        .find(|session| session.id == state.header.session_id)
        .map(|session| session.title.trim())
        .filter(|title| !title.is_empty())
        .or_else(|| {
            state
                .transcript
                .entries
                .iter()
                .find_map(|entry| match entry {
                    Entry::User(text, _) => {
                        text.lines().map(str::trim).find(|line| !line.is_empty())
                    }
                    Entry::MemberCard { heading, body, .. } if heading.starts_with("▸ swarm ") => {
                        body.lines().map(str::trim).find(|line| !line.is_empty())
                    }
                    _ => None,
                })
        })
        .unwrap_or("New session")
}

fn render_sidebar(frame: &mut Frame, area: Rect, state: &AppState) {
    let theme = &state.theme;
    let heading = Style::default().fg(theme.fg).bold();
    let dim = Style::default().fg(theme.dim);
    frame.render_widget(
        Block::default().style(Style::default().bg(theme.raised).fg(theme.fg)),
        area,
    );

    let inner = area.inner(ratatui::layout::Margin {
        horizontal: 1,
        vertical: 1,
    });
    let width = inner.width as usize;
    let mut lines = vec![Line::styled(elide(session_title(state), width), heading)];
    let used = state.active_usage().context_used;
    let limit = state
        .catalog
        .context_limit
        .filter(|limit| *limit != 0 && state.member.is_none());
    let cost = usage_cost(state);
    if used.is_some() || limit.is_some() || cost.is_some() {
        lines.extend([Line::default(), Line::styled("Context", heading)]);
    }
    if let Some(used) = used {
        lines.push(Line::styled(
            format!("{} tokens", crate::state::grouped_tokens(used)),
            dim,
        ));
        if let Some(percent) = context_percent(state) {
            lines.push(Line::styled(format!("{percent:.0}% used"), dim));
        }
    } else if let Some(limit) = limit {
        lines.push(Line::styled(
            format!("{} limit", format_tokens(Some(limit))),
            dim,
        ));
    }
    if let Some(cost) = cost {
        lines.push(Line::styled(format!("{cost} spent"), dim));
    }
    lines.extend([
        Line::default(),
        Line::styled(format!("Tasks ({})", state.agents.tasks.len()), heading),
    ]);
    let budget = (inner.height as usize).saturating_sub(lines.len());
    let shown = if state.agents.tasks.len() <= budget {
        state.agents.tasks.len()
    } else {
        budget.saturating_sub(1)
    };
    let open = state
        .agents
        .tasks
        .iter()
        .filter(|task| task.state != TaskState::Completed);
    let completed = state
        .agents
        .tasks
        .iter()
        .filter(|task| task.state == TaskState::Completed);

    for task in open.chain(completed).take(shown) {
        lines.push(task_row(task, theme, width));
    }
    if shown < state.agents.tasks.len() && budget > shown {
        lines.push(Line::styled(
            format!("+{} more", state.agents.tasks.len() - shown),
            Style::default().fg(theme.dim),
        ));
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

/// One sidebar row: state glyph, task id, prerequisites, then the title.
///
/// The link comes before the title so the fixed-width column elides prose
/// rather than what a blocked task waits on.
fn task_row(task: &crate::bridge::TaskView, theme: &Theme, width: usize) -> Line<'static> {
    let (icon, color) = task_icon(task, theme);
    let link = task_link(task);
    let link_width = Span::raw(&link).width();
    let room = width.saturating_sub(2);

    let label = if link_width >= room {
        elide(&link, room)
    } else {
        let title = elide(&task.title, room - link_width - 1);

        if title.is_empty() {
            link
        } else {
            format!("{link} {title}")
        }
    };

    Line::from(vec![
        Span::styled(icon, Style::default().fg(color)),
        Span::raw(" "),
        Span::raw(label),
    ])
}

/// The task id and the ids it waits on, as one compact link: `t4 ← t2,t3`.
fn task_link(task: &crate::bridge::TaskView) -> String {
    if task.deps.is_empty() {
        task.id.clone()
    } else {
        format!("{} ← {}", task.id, task.deps.join(","))
    }
}

/// The icon and colour a task leads with, wherever the interface lists tasks.
///
/// The glyphs are the ones the rest of the interface already uses for the same
/// states: done, failed, blocked, working, waiting. A blocked task is the one
/// thing a person has to act on, so it wins over the state it is waiting in.
pub(crate) fn task_icon(task: &crate::bridge::TaskView, theme: &Theme) -> (&'static str, Color) {
    match (task.state, task.blocked) {
        (TaskState::Completed, _) => ("✓", theme.success),
        (TaskState::Cancelled, _) => ("✗", theme.dim),
        (_, true) => ("⊘", theme.warning),
        (TaskState::InProgress, false) => ("●", theme.accent),
        (TaskState::Pending, false) => ("○", theme.dim),
    }
}

fn context_percent(state: &AppState) -> Option<f64> {
    // A member runs on its own model and its own journal, and the catalog limit
    // belongs to the session's selected model. Showing a percentage against it
    // would invent a measurement the member never had.
    if state.member.is_some() {
        return None;
    }

    let used = state.active_usage().context_used?;
    let limit = state.catalog.context_limit.filter(|limit| *limit > 0)?;

    Some(used as f64 / limit as f64 * 100.0)
}

fn usage_cost(state: &AppState) -> Option<String> {
    let usage = state.active_usage();
    let cost = usage
        .cost_usd
        .value()
        .filter(|cost| *cost > Decimal::zero())?;
    // Keep sub-cent charges visible without printing a redundant trailing zero.
    let digits = if cost < Decimal::CENT { 3 } else { 2 };
    let marker = partial_marker(usage.cost_usd.is_partial());

    Some(format!("${}{marker}", cost.render_fixed(digits)))
}

/// Mark a total that could not count every reading.
///
/// A trailing `+` matches the ledger's own `12k+` labels: the shown part is
/// exact, and something it should include is unknown.
fn partial_marker(partial: bool) -> &'static str {
    if partial { "+" } else { "" }
}

fn panel_style(theme: &Theme) -> Style {
    match theme.bg {
        Some(bg) => Style::default().bg(bg),
        None => Style::default(),
    }
}

/// The row under the composer while a swarm is live.
///
/// One row names the swarm and counts its posts; every working member gets a row
/// of its own with the tool it is running. Without a swarm the caller falls back
/// to the plain activity notice.
fn swarm_status_rows(state: &AppState, width: usize) -> Vec<Line<'static>> {
    let Some(swarm) = state.swarm.as_ref().filter(|swarm| swarm.is_active()) else {
        return Vec::new();
    };

    let theme = &state.theme;
    let width = width.max(1);
    let suffix = format!(" · {} posts · ↓ board", swarm.post_count());
    let prefix = format!("swarm {}", swarm.name);
    let short_suffix = " · ↓ board";
    let suffix = if width.saturating_sub(Span::raw(&suffix).width()) < 8 {
        short_suffix
    } else {
        &suffix
    };
    let room = width.saturating_sub(Span::raw(suffix).width());
    let row = if room >= 8 {
        format!("{}{suffix}", elide(&prefix, room))
    } else {
        "↓ board".to_owned()
    };

    let mut rows = vec![Line::styled(
        elide(&row, width),
        Style::default()
            .fg(theme.title)
            .add_modifier(Modifier::BOLD),
    )];

    for agent in state
        .agents
        .views
        .iter()
        .filter(|agent| agent.status.is_working())
    {
        let name = agent.name.clone().unwrap_or_else(|| agent.id.clone());
        let tool = state
            .agents
            .current
            .get(&agent.id)
            .map_or("thinking", String::as_str);
        let steps = state.agent_steps(agent);
        let row = format!(
            "@{name} · {} · {steps} step{} · {tool}",
            crate::state::format_elapsed(state.agent_elapsed(agent).as_millis()),
            if steps == 1 { "" } else { "s" }
        );

        rows.push(Line::styled(
            elide(&row, width),
            Style::default().fg(theme.dim),
        ));
    }

    rows
}

/// The member banner: `viewing @name · <state> · <elapsed> · esc back`.
fn render_member_banner(frame: &mut Frame, area: Rect, state: &AppState) {
    if area.height == 0 {
        return;
    }

    let Some(member) = state.member.as_ref() else {
        return;
    };

    let elapsed = state
        .member_elapsed(&member.agent)
        .map_or(member.elapsed_ms, |elapsed| elapsed.as_millis());

    let width = area.width as usize;
    let banner = member.banner_at(elapsed);
    let banner = if Span::raw(&banner).width() <= width {
        banner
    } else {
        let suffix = " · esc back";
        let target = banner.split(" · ").next().unwrap_or(&banner);

        format!(
            "{}{suffix}",
            elide(target, width.saturating_sub(Span::raw(suffix).width()))
        )
    };

    frame.render_widget(
        Paragraph::new(Line::styled(
            banner,
            Style::default()
                .fg(state.theme.accent)
                .add_modifier(Modifier::BOLD),
        )),
        area,
    );
}

fn padded_cell(text: &str, width: usize) -> String {
    let mut cell = elide(text, width);
    let padding = width.saturating_sub(Span::raw(&cell).width());
    cell.push_str(&" ".repeat(padding));
    cell
}

fn drawer_row(
    width: usize,
    name: &str,
    status: &str,
    elapsed: Option<u128>,
    detail: &str,
) -> String {
    let name_width = (width / 3).clamp(14, 26);
    let status_width = if width >= 56 { 18 } else { 9 };
    let gap = if width >= 56 { "   " } else { " " };
    let time = elapsed
        .map(crate::state::format_elapsed)
        .unwrap_or_default();
    elide(
        &format!(
            "{}{gap}{}{gap}{time:>6}{gap}{detail}",
            padded_cell(name, name_width),
            padded_cell(status, status_width)
        ),
        width,
    )
}

fn board_panel(state: &mut AppState, width: u16, max_rows: usize) -> MenuPanel {
    let theme = &state.theme;
    let width = width.saturating_sub(1).max(1) as usize;
    let max_rows = max_rows.max(3);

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
    if max_rows >= 10 {
        body.push(Line::default());
    }
    body.push(tabs::strip(
        theme,
        &["Posts", "Members"],
        usize::from(board.pane == Pane::Roster),
        width,
    ));
    if max_rows >= 7 {
        body.push(Line::default());
    }
    let height = max_rows.saturating_sub(body.len() + 1);
    let hint = match board.pane {
        Pane::Roster => {
            let rows = Board::roster(state);
            let selected = board.roster_index(&rows);
            let first = (selected + 1).saturating_sub(height);
            for (i, row) in rows.iter().enumerate().skip(first).take(height) {
                let model = state.model_display_name(&row.model);
                body.push(Line::styled(
                    drawer_row(
                        width,
                        &format!("{} {}", row.glyph(), row.label()),
                        &row.status,
                        row.elapsed_ms,
                        &model,
                    ),
                    row_style(theme, i == selected),
                ));
            }
            fitted_hint(
                width,
                "↑↓ move   Enter open   Tab posts   Esc close",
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
                    row_style(theme, Some(i) == selected),
                ));
            }
            if board.filtering {
                format!("filter: {}▏ · Enter keep · Esc clear", board.filter)
            } else if !board.filter.is_empty() {
                format!("filter: {} · Esc clear · Enter read", board.filter)
            } else {
                fitted_hint(
                    width,
                    "Enter read   Tab members   f follow   p filter   Esc close",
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

    let total = board
        .cached_reader(post.id, width, *theme)
        .map_or(0, |lines| lines.len());
    let offset = board.reader_offset.min(total.saturating_sub(height.max(1)));

    board.reader_offset = offset;

    let visible = board
        .cached_reader(post.id, width, *theme)
        .expect("the reader was just cached")
        .iter()
        .skip(offset)
        .take(height)
        .cloned()
        .collect();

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

fn activity_panel(state: &AppState, width: u16, max_rows: usize) -> MenuPanel {
    let drawer = &state.activity;
    let theme = &state.theme;
    let width = width.saturating_sub(1) as usize;
    let mut body = vec![Line::styled(
        if drawer.processes {
            "Processes"
        } else {
            "Subagents"
        },
        Style::default().fg(theme.title).bold(),
    )];
    let listing = drawer.detail.is_none() && drawer.output.is_none() && drawer.confirm.is_none();
    if listing && max_rows >= 6 {
        body.push(Line::default());
    }
    let hint = if let Some(id) = &drawer.confirm {
        body.push(Line::from(format!("Stop {id}?")));
        "Enter stop · Esc cancel"
    } else if drawer.detail.is_some() || drawer.output.is_some() {
        let text = drawer
            .output
            .as_deref()
            .unwrap_or("Loading process output…");
        let rows: Vec<_> = text
            .lines()
            .flat_map(|line| composer_lines(line, width.max(1)))
            .collect();
        let limit = max_rows.saturating_sub(2);
        let first = drawer.detail_scroll.min(rows.len().saturating_sub(limit));
        body.extend(rows.into_iter().skip(first).take(limit).map(Line::from));
        "↑↓ scroll · Esc back"
    } else {
        let rows = drawer.rows(state);
        let selected = drawer.selected(&rows);
        let message = drawer
            .processes
            .then(|| {
                drawer
                    .pending
                    .as_ref()
                    .map(|id| format!("Stopping {id}…"))
                    .or_else(|| drawer.stop_message.clone())
            })
            .flatten();
        let limit = max_rows.saturating_sub(body.len() + 1 + usize::from(message.is_some()));
        let first = selected.saturating_sub(limit.saturating_sub(1));
        if rows.is_empty() {
            body.push(Line::from(if drawer.processes {
                "No processes"
            } else {
                "No subagents"
            }));
        }
        for (index, row) in rows.iter().enumerate().skip(first).take(limit) {
            let line = drawer_row(
                width,
                row.id,
                row.status,
                Some(row.elapsed_ms),
                &row.description,
            );
            body.push(Line::styled(line, row_style(theme, index == selected)));
        }
        if let Some(message) = message {
            body.push(Line::styled(
                elide(&message, width),
                Style::default().fg(theme.warning),
            ));
        }
        if drawer.processes {
            "↑↓ select · Enter details · s stop · Esc close"
        } else {
            "↑↓ select · Enter open · m steer · Esc close"
        }
    };
    if max_rows >= 6 && body.len() + 1 < max_rows {
        body.push(Line::default());
    }
    MenuPanel {
        body,
        hint: hint_line(
            theme,
            fitted_hint(
                width,
                hint,
                if drawer.detail.is_some() || drawer.output.is_some() || drawer.confirm.is_some() {
                    hint
                } else if drawer.processes {
                    "Enter view · s stop · Esc"
                } else {
                    "Enter open · m steer · Esc"
                },
            ),
        ),
        cursor: None,
    }
    .clipped(max_rows, theme)
}

/// Window a result list around its selected item without changing result indices.
fn picker_window(total: usize, selected: usize, capacity: usize) -> std::ops::Range<usize> {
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

struct Picker<'a> {
    title: &'a str,
    search: Option<&'a str>,
    hint: &'a str,
    total: usize,
    selected: usize,
}

fn render_picker_panel(
    frame: &mut Frame,
    theme: &Theme,
    popup: Rect,
    picker: Picker<'_>,
    rows: impl FnOnce(std::ops::Range<usize>, usize, usize) -> Vec<Line<'static>>,
) {
    frame.render_widget(ratatui::widgets::Clear, popup);
    frame.render_widget(
        Block::default().style(Style::default().bg(theme.raised).fg(theme.fg)),
        popup,
    );
    let inner = popup;
    let margin = ratatui::layout::Margin {
        horizontal: u16::from(inner.width >= 4),
        vertical: u16::from(inner.height >= 8),
    };
    let inner = inner.inner(margin);
    let width = inner.width as usize;
    let height = inner.height as usize;
    let dim = Style::default().fg(theme.dim);
    let filter = picker.search.filter(|_| height >= 4);
    let header = usize::from(height >= 3);
    let capacity = height.saturating_sub(header + usize::from(filter.is_some()) + 1);
    let mut lines = Vec::new();

    if header != 0 {
        let title = elide(picker.title, width.saturating_sub(5));
        let gap = width.saturating_sub(Span::raw(&title).width() + 3);
        lines.push(Line::from(vec![
            Span::styled(title, Style::default().fg(theme.title).bold()),
            Span::styled(format!("{:gap$}Esc", ""), dim),
        ]));
    }
    if let Some(filter) = filter {
        lines.push(Line::styled(
            elide(&format!("Search: {filter}▏"), width),
            dim,
        ));
    }

    let window = picker_window(picker.total, picker.selected, capacity);
    lines.extend(rows(window, width, capacity).into_iter().take(capacity));
    lines.push(Line::styled(elide(picker.hint, width), dim));
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_help(frame: &mut Frame, area: Rect, state: &AppState) {
    let theme = &state.theme;
    let results: Vec<_> = crate::commands::palette_rows(state.palette_filter.as_str()).collect();
    let popup = picker_popup(area, results.len() + 5, 5);

    render_picker_panel(
        frame,
        theme,
        popup,
        Picker {
            title: "Command palette",
            search: Some(state.palette_filter.as_str()),
            hint: "Esc close · Enter activate · ↑↓ choose",
            total: results.len(),
            selected: state.palette_index,
        },
        |window, width, capacity| {
            if results.is_empty() {
                return vec![hint_line(theme, "No matches")];
            }

            // Budget headings before drawing. Compact panes show the active group
            // once rather than sacrificing the selected command to group chrome.
            let mut window = window;
            let mut grouped = false;
            if capacity >= 7 {
                let headings = results[window.clone()]
                    .chunk_by(|a, b| a.group() == b.group())
                    .count();
                if headings < capacity {
                    window = picker_window(results.len(), state.palette_index, capacity - headings);
                    grouped = window.len()
                        + results[window.clone()]
                            .chunk_by(|a, b| a.group() == b.group())
                            .count()
                        <= capacity;
                }
            }
            let mut lines = Vec::new();
            if !grouped && capacity >= 2 {
                if let Some(spec) = results.get(state.palette_index) {
                    lines.push(hint_line(
                        theme,
                        &format!("Selected group: {}", spec.group()),
                    ));
                }
                window = picker_window(results.len(), state.palette_index, capacity - lines.len());
            }

            let mut previous = None;
            for index in window {
                let spec = results[index];
                if grouped && previous != Some(spec.group()) {
                    lines.push(hint_line(theme, spec.group()));
                    previous = Some(spec.group());
                }

                let selected = index == state.palette_index;
                let marker = if selected { '›' } else { ' ' };
                let shortcut = spec.shortcut();
                let shortcut = if shortcut.is_empty() {
                    String::new()
                } else {
                    format!(" [{shortcut}]")
                };
                let row = format!("{marker} {}{shortcut} — {}", spec.name, spec.description);

                lines.push(Line::styled(elide(&row, width), row_style(theme, selected)));
            }

            lines
        },
    );
}

fn picker_popup(area: Rect, rows: usize, chrome: usize) -> Rect {
    let width = area.width.saturating_sub(4).clamp(28, 64);
    let height = (rows.max(1).saturating_add(chrome)).min(u16::MAX as usize) as u16;
    let available = if area.height >= 8 {
        area.height - 2
    } else {
        area.height
    };

    centered(area, width, height.min(available))
}

fn render_picker(frame: &mut Frame, area: Rect, state: &AppState, selected: usize) {
    let theme = &state.theme;
    let rows = state.picker_rows();
    let filter = state.picker_filter();
    let popup = picker_popup(area, rows.len(), 5);
    let hint = if popup.width >= 63 {
        "type to filter · Enter apply next turn · Esc close"
    } else {
        "Esc close · Enter apply · ↑↓ choose"
    };

    render_picker_panel(
        frame,
        theme,
        popup,
        Picker {
            title: "model picker",
            search: Some(filter),
            hint,
            total: rows.len(),
            selected,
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
                    let marker = if applied {
                        "✓ "
                    } else if chosen {
                        "> "
                    } else {
                        "  "
                    };
                    let style = row_style(theme, chosen);
                    let dim = Style::default().fg(theme.dim);
                    let suffix = model
                        .provider_label()
                        .map_or_else(String::new, |provider| format!(" [{provider}]"));
                    let suffix = elide(&suffix, width.saturating_sub(3));
                    let suffix_width = Span::raw(&suffix).width();
                    let room = width.saturating_sub(2 + suffix_width);
                    let name = model.display_name();

                    if name == model.id {
                        Line::from(vec![
                            Span::styled(marker, style),
                            Span::styled(elide_model_id(&model.id, room), style),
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
    let popup = picker_popup(area, rows.len(), 5);

    render_picker_panel(
        frame,
        theme,
        popup,
        Picker {
            title: "resume session",
            search: Some(filter),
            hint: if popup.width >= 56 {
                "type to filter · ↑↓ choose · Enter resume · Esc close"
            } else {
                "Esc close · Enter resume · ↑↓ choose"
            },
            total: rows.len(),
            selected,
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

            let now = crate::state::now_seconds();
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
                        elide(&session.id, title_width)
                    } else if Span::raw(title).width() + 2 + Span::raw(&session.id).width()
                        <= title_width
                    {
                        format!("{title}  {}", session.id)
                    } else {
                        elide(title, title_width)
                    };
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
    let popup = picker_popup(area, levels.len(), 5 + usize::from(unsupported));

    render_picker_panel(
        frame,
        theme,
        popup,
        Picker {
            title: "reasoning level",
            search: Some(state.reasoning.filter.as_str()),
            hint: "Esc close · Enter apply · ↑↓ choose",
            total: levels.len(),
            selected,
        },
        |window, width, capacity| {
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
            if unsupported && rows.len() < capacity {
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

fn panel_frame(frame: &mut Frame, area: Rect, theme: &Theme, background: Color) -> Rect {
    let mut block = Block::default().style(Style::default().bg(background).fg(theme.fg));
    if area.width > 1 {
        // The heavy rail the composer draws down its own left edge, so the two
        // bars line up as one column instead of a thin line beside a thick one.
        block = block
            .borders(Borders::LEFT)
            .border_type(BorderType::Thick)
            .border_style(Style::default().fg(theme.accent));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

fn render_menu_panel(frame: &mut Frame, area: Rect, theme: &Theme, panel: &MenuPanel) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    let inner = panel_frame(frame, area, theme, theme.bg.unwrap_or(Color::Reset));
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
    render_menu_panel(frame, area, theme, &panel);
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

fn render_completions(frame: &mut Frame, area: Rect, composer_bounds: Rect, state: &AppState) {
    if area.height == 0 || area.width == 0 || !state.completion_visible() {
        return;
    }

    let theme = &state.theme;
    let available_width = composer_text_width(composer_bounds, 0).max(1);
    let text_column = composer_text_column(
        composer_bounds,
        composer_destination_width(state, available_width),
    );
    let inset = text_column.saturating_sub(area.x) as usize;
    let width = area.width.saturating_sub(2) as usize;
    let selected = state.completions.selected.unwrap_or(0);
    let capacity = (area.height.saturating_sub(1) as usize).clamp(1, COMPLETION_ROWS);
    let start = selected.saturating_sub(capacity - 1);
    let end = (start + capacity).min(state.completions.items.len());
    let mut lines = Vec::new();

    for (position, completion) in state.completions.items[start..end].iter().enumerate() {
        let label = completion.label();
        let hint = completion.hint();
        let chosen = start + position == selected;
        let name_style = if chosen {
            Style::default()
                .fg(theme.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.fg)
        };
        let description_style = Style::default().fg(theme.dim);
        // The selection marker and the gaps up to the composer's text column
        // are one prefix, so every label starts where the draft does.
        let marker = if chosen { '>' } else { ' ' };
        let prefix = if inset == 0 {
            String::new()
        } else {
            format!("{marker}{}", " ".repeat(inset.saturating_sub(1)))
        };
        let hint_width = hint.chars().count() + usize::from(!hint.is_empty());
        let description_width = width
            .saturating_sub(prefix.chars().count())
            .saturating_sub(label.chars().count())
            .saturating_sub(hint_width)
            .saturating_sub(2);

        let row = Line::from(vec![
            Span::styled(prefix, Style::default().fg(theme.dim)),
            Span::styled(label, name_style),
            Span::styled(
                if hint.is_empty() {
                    String::new()
                } else {
                    format!(" {hint}")
                },
                description_style,
            ),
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
                "Tab complete · Enter runs typed command · Esc dismiss"
            },
            area.width as usize,
        ),
        Style::default().fg(theme.dim),
    )));

    frame.render_widget(Block::default().style(panel_style(theme)), area);
    frame.render_widget(Paragraph::new(lines), area);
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

/// Map the editor's character ranges to spans after wrapping, without treating
/// typed lookalikes as attachments or shifting a cell of the draft.
fn draft_spans<'a>(
    composer: &'a ComposerLayout,
    state: &AppState,
    first: usize,
    height: usize,
) -> Vec<Line<'a>> {
    let editor = state.input_editor();
    if editor.attachments().is_empty() {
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
        .fg(state.theme.accent)
        .bg(state.theme.element);
    let mut visible = Vec::new();

    for (row, line) in composer.lines.iter().take(first + height).enumerate() {
        let mut spans = Vec::new();
        let mut start = 0;
        let mut attached = false;
        for (byte, _) in line.char_indices() {
            while ranges.peek().is_some_and(|range| range.end <= offset) {
                ranges.next();
            }
            let inside = ranges.peek().is_some_and(|range| range.contains(&offset));
            if inside != attached {
                if row >= first && start < byte {
                    let style = if attached {
                        token_style
                    } else {
                        Style::default()
                    };
                    spans.push(Span::styled(&line[start..byte], style));
                }
                start = byte;
                attached = inside;
            }
            remaining.next();
            offset += 1;
        }
        if remaining.next_if_eq(&'\n').is_some() {
            offset += 1;
        }

        if row >= first {
            let style = if attached {
                token_style
            } else {
                Style::default()
            };
            spans.push(Span::styled(&line[start..], style));
            visible.push(Line::from(spans));
        }
    }

    visible
}

/// Cells the visible member-target chrome occupies before the draft.
///
/// Task 3 integration call site: Task 3's composer-text renderer
/// (`render_composer_text`) returns the visible destination chrome width here,
/// and draws that chrome within the same width. Both `render_composer` and
/// `render_completions` derive their origin and text width from
/// [`composer_text_column`] and [`composer_text_width`], so implementing this
/// one function is all that keeps suggestion labels aligned.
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
/// whole name; the member banner above still names the view.
fn composer_destination(state: &AppState, width: u16) -> Option<Line<'static>> {
    let member = state.member.as_ref()?;
    let width = width as usize;

    if width < 2 {
        return None;
    }

    Some(Line::styled(
        elide(&member.destination(), width - 1),
        Style::default().fg(state.theme.accent),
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
            && state.login.picker.is_none()
            && !state.help
            && state.catalog.picker.is_none()
            && state.sessions.picker.is_none()
            && state.reasoning.picker.is_none()
            && !state.board.shown()
            && !state.activity.shown(),
    );
}

fn render_composer(frame: &mut Frame, area: Rect, state: &AppState, composer: &ComposerLayout) {
    if area.is_empty() {
        return;
    }

    let theme = &state.theme;
    let mode = mode_tint(theme, state.header.mode);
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

fn composer_identity(state: &AppState, width: usize) -> Line<'static> {
    let theme = &state.theme;
    let dim = Style::default().fg(theme.dim);
    let mode = mode_title(state.header.mode);
    let raw_model = state.header.model.trim();
    let (model, style) = if raw_model.is_empty() {
        ("no model".to_owned(), dim)
    } else {
        (
            state.model_display_name(raw_model),
            Style::default().fg(theme.fg),
        )
    };
    let model_room = width.saturating_sub(mode.len() + 3);
    let mut provider = state.catalog.model_route.map_or_else(String::new, |route| {
        format!(" · {}", dx_core::route::display_name(route))
    });
    let mut effort = if state.reasoning.effort == dx_core::provider::ReasoningEffort::Default {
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
        mode,
        Style::default().fg(mode_tint(theme, state.header.mode)),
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

/// Draw the swarm rows and, under them, a command rejection when there is one.
fn render_status_rows(
    frame: &mut Frame,
    area: Rect,
    state: &AppState,
    rows: Vec<Line<'static>>,
    notice: Option<&str>,
) {
    if area.height == 0 || area.width == 0 {
        return;
    }

    let rows_height = (rows.len() as u16).min(area.height);

    if !rows.is_empty() {
        frame.render_widget(
            Paragraph::new(rows),
            Rect {
                height: rows_height,
                ..area
            },
        );
    }

    if let Some(notice) = notice {
        render_notice(
            frame,
            Rect {
                y: area.y + rows_height,
                height: area.height.saturating_sub(rows_height),
                ..area
            },
            state,
            notice,
        );
    }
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

/// Whether the status line is a rejection the user has to see.
///
/// Command errors and refused composer sends are the only statuses that reach
/// the screen, so they keep their row even when a swarm owns the others.
fn status_keeps_its_row(state: &AppState) -> bool {
    state.status.starts_with("unknown command")
        || state.status.starts_with("usage:")
        || state.status.starts_with("cannot send: ")
        || state.status.starts_with("no model selected")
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

fn render_login(frame: &mut Frame, area: Rect, state: &AppState, login: &crate::state::LoginModal) {
    let theme = &state.theme;
    let width = area.width.saturating_sub(6).clamp(30, 72).min(area.width);
    let margin = ratatui::layout::Margin {
        horizontal: u16::from(width >= 4),
        vertical: u16::from(area.height >= 8),
    };
    let inner_width = width.saturating_sub(1 + 2 * margin.horizontal).max(1) as usize;
    let hidden_field = |label: &str| {
        let room = inner_width.saturating_sub(Span::raw(label).width() + 1);
        let mask: String = login.masked().chars().take(room).collect();

        Line::from(format!("{label}{mask}▏"))
    };
    let title = Style::default().fg(theme.title).bold();
    let mut lines;
    if let Some(stage) = login.litellm_stage {
        lines = litellm_login_lines(state, login, stage, inner_width);
    } else if let Some(provider) = login.api_key_provider {
        lines = vec![
            Line::styled(format!("Sign in to {}", provider_name(provider)), title),
            Line::from("Enter: save · Esc: cancel"),
            hidden_field("API key (hidden): "),
        ];
        for detail in [
            format!(
                "Credential: {}",
                state.login.auth.for_provider(provider).label()
            ),
            "An environment key, if set, takes precedence.".to_owned(),
        ] {
            lines.extend(wrap_words(&detail, inner_width).into_iter().map(Line::from));
        }
    } else {
        lines = vec![
            Line::styled("Continue with ChatGPT", title),
            Line::from("Ctrl+O: open browser · Esc: cancel"),
            Line::from("Enter: submit callback"),
            hidden_field("Callback (hidden): "),
        ];
        if let Some(url) = &login.authorization_url {
            let help = wrap_words(
                "SSH: open the link locally, then paste the full callback URL.",
                inner_width,
            );
            let url = composer_lines(url.expose(), inner_width);
            let room =
                (area.height as usize).saturating_sub(2 * margin.vertical as usize + lines.len());
            if help.len() + url.len() <= room {
                lines.extend(help.into_iter().chain(url).map(Line::from));
            } else if room != 0 {
                lines.push(hint_line(theme, "Resize to see the full sign-in link"));
                lines.extend(url.into_iter().take(room - 1).map(Line::from));
            }
        } else {
            lines.push(Line::from("Preparing a sign-in link…"));
        }
    }

    let popup = centered(
        area,
        width,
        (lines.len() as u16).saturating_add(2 * margin.vertical),
    );
    frame.render_widget(ratatui::widgets::Clear, popup);
    let inner = panel_frame(frame, popup, theme, theme.raised);
    let inner = inner.inner(margin);
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The LiteLLM sign-in rows: gateway URL first, then the masked key.
fn litellm_login_lines(
    state: &AppState,
    login: &crate::state::LoginModal,
    stage: crate::state::LitellmLoginStage,
    inner_width: usize,
) -> Vec<Line<'static>> {
    use crate::state::LitellmLoginStage;

    let theme = &state.theme;
    let title = Style::default().fg(theme.title).bold();
    let auth = &state.login.auth;
    let endpoint = auth.effective_litellm_endpoint();
    let env_override = auth.litellm_env_override();
    match stage {
        LitellmLoginStage::Url => {
            let mut lines = vec![
                Line::styled("Sign in to LiteLLM", title),
                Line::from("Enter: next · Esc: cancel"),
            ];
            let input = format!("Gateway URL: {}▏", login.litellm_url_input);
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
            let typed_input = login.litellm_url_input.trim();
            let mut details = vec![format!("Effective URL: {endpoint}")];
            if let Some(saved) = auth.saved_litellm_url() {
                details.push(format!("Saved URL in auth.json: {saved}"));
            }
            if env_override {
                details.push("LITELLM_BASE_URL overrides the saved or typed URL.".to_owned());
            }
            if !typed_input.is_empty() {
                details.push(if env_override {
                    format!(
                        "{typed_input} would be saved, but LITELLM_BASE_URL keeps the active gateway at {endpoint}."
                    )
                } else {
                    format!("{typed_input} will be the gateway once saved.")
                });
            }
            if env_override {
                details.push(
                    "When LITELLM_BASE_URL is set, that URL is used instead of a saved or configured one."
                        .to_owned(),
                );
            } else {
                details.push("Leave blank to keep the current URL.".to_owned());
            }
            for detail in details {
                lines.extend(wrap_words(&detail, inner_width).into_iter().map(Line::from));
            }
            lines
        }
        LitellmLoginStage::Key => {
            let room = inner_width.saturating_sub("API key (hidden): ".len() + 1);
            let mask: String = login.masked().chars().take(room).collect();
            let mut lines = vec![
                Line::styled("Sign in to LiteLLM", title),
                Line::from("Enter: save · Esc: cancel"),
                Line::from(format!("API key (hidden): {mask}▏")),
            ];
            if let Some(error) = &login.litellm_error {
                for line in wrap_words(error, inner_width) {
                    lines.push(Line::styled(line, Style::default().fg(theme.error)));
                }
            }
            let gateway = match &login.litellm_url {
                Some(url) if env_override => {
                    format!(
                        "Gateway: {endpoint} (LITELLM_BASE_URL; {url} will be saved but not used)"
                    )
                }
                Some(url) => format!("Gateway: {url} (will be saved)"),
                None => format!("Gateway: {endpoint}"),
            };
            let mut details = vec![gateway];
            if env_override {
                details.push("LITELLM_BASE_URL overrides the saved URL.".to_owned());
            }
            details.extend([
                format!(
                    "Credential: {}",
                    state.login.auth.for_provider("litellm").label()
                ),
                "An environment key, if set, takes precedence.".to_owned(),
            ]);
            for detail in details {
                lines.extend(wrap_words(&detail, inner_width).into_iter().map(Line::from));
            }
            lines
        }
    }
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
    // The window belongs to the session's selected model. A member view has its
    // own conversation, so it shows its own context tokens without borrowing a
    // limit it does not have.
    if state.member.is_some() {
        return String::new();
    }

    match state.catalog.context_limit.filter(|limit| *limit > 0) {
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
        return elide_usage(&context, width);
    }

    let tokens = [
        ("↑", &state.active_usage().input_tokens),
        ("↓", &state.active_usage().output_tokens),
    ]
    .into_iter()
    .filter_map(|(glyph, total)| {
        let count = total.value().filter(|tokens| *tokens > 0)?;
        let marker = partial_marker(total.is_partial());

        Some(format!("{glyph}{}{marker}", format_tokens(Some(count))))
    })
    .collect::<Vec<_>>()
    .join(" ");
    let cache = state
        .active_usage()
        .cache_hit_rate
        .filter(|rate| *rate > 0.0)
        .map_or_else(String::new, |rate| format!("CH{:.1}%", rate * 100.0));
    let used = match (state.active_usage().context_used, context_percent(state)) {
        (Some(used), Some(percent)) => format!("{} ({percent:.1}%)", format_context_tokens(used)),
        (Some(used), None) => format_tokens(Some(used)),
        _ => context,
    };
    let cost = usage_cost(state).unwrap_or_default();
    let candidates = [tokens.as_str(), &cache, &used, &cost];
    let join = |skip_tokens, skip_cache, skip_cost| {
        candidates
            .iter()
            .enumerate()
            .filter_map(|(i, part)| {
                let skipped =
                    (i == 0 && skip_tokens) || (i == 1 && skip_cache) || (i == 3 && skip_cost);

                (!part.is_empty() && !skipped).then_some(*part)
            })
            .collect::<Vec<_>>()
            .join(" ")
    };
    let all = join(false, false, false);
    let with_hint = if all.is_empty() {
        "? commands".to_owned()
    } else {
        format!("{all} · ? commands")
    };
    for candidate in [
        with_hint,
        all,
        join(false, false, true),
        join(false, true, true),
        join(true, true, true),
    ] {
        if Span::raw(&candidate).width() <= width {
            return candidate;
        }
    }
    elide_usage(&used, width)
}

fn elide_usage(text: &str, width: usize) -> String {
    if text.len() <= width {
        return text.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    // Compact token, percent and currency formats are ASCII; retain the
    // significant right-hand side rather than clipping its window size.
    let start = text.len().saturating_sub(width - 1);
    format!("…{}", &text[start..])
}

/// Key hint that replaces the location while rewind selection owns the keyboard.
const REWIND_FOOTER_HINT: &str = "↑↓ choose · Enter rewind · Esc cancel";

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
    let status_width = if rewind_hint {
        Span::raw(REWIND_FOOTER_HINT).width()
    } else if state.busy {
        "esc interrupt".len()
    } else {
        Span::raw(&location).width()
    };
    let right_budget = width.saturating_sub(status_width.min(width / 2) + 1);
    let usage = usage_summary(state, right_budget, width < 40);
    let right_width = Span::raw(&usage).width().min(width) as u16;
    let left_width = area
        .width
        .saturating_sub(right_width.saturating_add(u16::from(right_width != 0)));
    let left = Rect {
        width: left_width,
        ..area
    };
    let right = Rect {
        x: area.right() - right_width,
        width: right_width,
        ..area
    };

    let status = if rewind_hint {
        Line::from(vec![
            Span::styled("↑↓", Style::default().fg(theme.fg)),
            Span::styled(" choose · ", dim),
            Span::styled("Enter", Style::default().fg(theme.fg)),
            Span::styled(" rewind · ", dim),
            Span::styled("Esc", Style::default().fg(theme.fg)),
            Span::styled(" cancel", dim),
        ])
    } else if state.busy {
        Line::from(vec![
            Span::styled("esc", Style::default().fg(theme.fg)),
            Span::styled(" interrupt", dim),
        ])
    } else {
        Line::styled(elide(&location, left_width as usize), dim)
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
            break;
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
    use std::time::{Duration, Instant};

    use dx_core::event::ProcessState;
    use dx_core::policy::Mode;
    use dx_core::subagent::ChildStatus;
    use dx_core::swarm::SwarmPhase;
    use ratatui::crossterm::event::KeyCode;

    use super::{
        composer_layout, composer_lines, composer_rows, composer_text_column, composer_text_width,
        cursor_offset, cursor_offset_at, swarm_status_rows,
    };
    use crate::bridge::{AgentView, ProcessView};
    use crate::state::{AppState, Header, PostView, SwarmView};
    use crate::transcript::TranscriptLayout;

    #[test]
    fn composer_wrapping_is_linear_and_agrees_with_the_cursor_row() {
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

    /// Both clock tests below assert the minute the row reads, not the second:
    /// the row recomputes from `Instant::now()`, so a stall of one second between
    /// the publish and the draw would roll `15m00s` to `15m01s` and fail a test
    /// that pinned the second.
    #[test]
    fn the_status_rows_keep_a_working_members_clock_running() {
        let mut state = state();

        state.agents.views = vec![
            member("a2", "planner", ChildStatus::Working, 780_000),
            member("a4", "scribe", ChildStatus::Sleeping, 780_000),
        ];
        state.agents.published_at = Instant::now() - Duration::from_secs(120);

        let rows = swarm_status_rows(&state, 80)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();

        // Only a working member gets a row; its clock counts from the publish.
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows[1].contains("@planner · 15m"), "{}", rows[1]);
        assert!(!rows[1].contains("scribe"), "{}", rows[1]);
    }

    #[test]
    fn the_member_banner_keeps_the_members_clock_running() {
        let mut state = state();
        let planner = member("a2", "planner", ChildStatus::Working, 780_000);

        state.agents.views = vec![planner.clone()];
        state.agents.published_at = Instant::now() - Duration::from_secs(120);
        state.open_member(&planner);

        let backend = ratatui::backend::TestBackend::new(80, 1);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");

        terminal
            .draw(|frame| super::render_member_banner(frame, frame.area(), &state))
            .expect("draw succeeds");

        let banner = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();

        // The view was opened from a 13m snapshot; the banner counts on.
        assert!(
            banner.contains("viewing @planner · working · 15m"),
            "{banner}"
        );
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
            assert!(screen.contains("Esc close"), "{screen}");
            state.catalog.picker = None;

            state.sessions.picker = Some(15);
            let screen = draw_board(&mut state, width, height);
            assert!(
                screen.lines().any(|row| row.contains("> Task 15:")
                    && row.contains(&crate::state::format_age(1, crate::state::now_seconds()))),
                "{screen}"
            );
            assert!(screen.contains("Esc close"), "{screen}");
            state.sessions.picker = None;

            state.reasoning.picker = Some(7);
            let screen = draw_board(&mut state, width, height);
            assert!(
                screen.contains("> max") && screen.contains("Esc close"),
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
            state.processes.views.push(process(&id, "check"));
            state
                .agents
                .views
                .push(member(&id, &id, ChildStatus::Working, 12000));
        }
        for processes in [false, true] {
            Activity::open(&mut state, processes);
            for _ in 0..20 {
                Activity::key(&mut state, KeyCode::Down, &commands);
            }
            for (width, height) in [(100, 42), (32, 14)] {
                let screen = draw_board(&mut state, width, height);
                assert!(
                    screen.contains("draft")
                        && screen.contains("item-20")
                        && screen.contains(if processes { "s stop" } else { "Enter open" }),
                    "{screen}"
                );
                let positions: Vec<_> = screen
                    .lines()
                    .filter_map(|line| line.find(if processes { "running" } else { "working" }))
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
                    screen.contains("Stop item-20?") && screen.contains("Esc cancel"),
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
    fn sidebar_uses_readable_empty_state() {
        let mut state = state();
        state.swarm = None;
        let screen = draw_board(&mut state, 128, 35);
        assert!(
            screen.contains("New session") && !screen.contains("Context"),
            "{screen}"
        );

        state.catalog.context_limit = Some(128_000);
        let screen = draw_board(&mut state, 128, 35);
        assert!(
            screen.contains("Context") && screen.contains("128k limit"),
            "{screen}"
        );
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
    fn a_status_row_names_the_swarm_and_counts_its_posts() {
        let mut state = state();

        state.swarm.as_mut().expect("a swarm").posts =
            vec![post(1, "own the parser"), post(2, "the parser compiles")];

        let rows = swarm_status_rows(&state, 80)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();

        // The posts themselves are the drawer's job: this row only counts them.
        assert_eq!(rows, vec!["swarm auth-fix · 2 posts · ↓ board"]);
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
            .position(|row| row.contains("swarm auth-fix · live"))
            .expect("the drawer header");
        let composer = rows
            .iter()
            .position(|row| row.contains("Coding ·"))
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
        assert!(drawer[0].contains("swarm auth-fix · live"), "{screen}");
        assert!(drawer[drawer.len() - 1].contains("Enter read"), "{screen}");
        assert!(state.board.shown(), "the drawn drawer took no keys");

        crate::board::Board::key(&mut state, KeyCode::Tab, &commands);

        let screen = draw_board(&mut state, 100, 40);
        assert!(
            screen.contains("@coordinator") && !screen.contains("own the parser"),
            "{screen}"
        );
    }

    #[test]
    fn a_status_row_names_the_tool_and_steps_a_member_has_now() {
        let mut state = state();

        // The snapshot was read before either request, and the clock is pinned
        // so only the live count can move.
        state.agents.views = vec![member("a2", "planner", ChildStatus::Working, 0)];
        state.agents.views[0].steps = 1;

        for (step, tool) in [(1, "read_file"), (2, "bash")] {
            for event in [
                dx_core::event::AgentEvent::ModelStarted {
                    model: "vendor/model".to_owned(),
                    step,
                },
                dx_core::event::AgentEvent::ToolCallStarted {
                    parent_call_id: None,
                    call_id: format!("call-{step}"),
                    tool: tool.to_owned(),
                    arguments: serde_json::json!({ "command": "cargo test" }),
                },
            ] {
                state.apply_event(dx_core::event::AgentEvent::AgentEvent {
                    agent: "a2".to_owned(),
                    event: Box::new(event),
                });
            }
        }

        state.agents.published_at = Instant::now();

        let rows = swarm_status_rows(&state, 80)
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();

        // Two model requests since the publish, so the snapshot's 1 is stale.
        assert!(rows[1].contains("· 0.0s · 3 steps · Bash"), "{}", rows[1]);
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
            for key in [
                KeyCode::Char('p'),
                KeyCode::Right,
                KeyCode::Esc,
                KeyCode::Enter,
                KeyCode::Tab,
                KeyCode::Esc,
            ] {
                crate::board::Board::key(&mut state, key, &commands);
            }
            for key in [KeyCode::Tab, KeyCode::Left] {
                let posts = draw_board(&mut state, width, 40);
                assert!(
                    posts.contains("TOKEN")
                        && !posts.contains("@coordinator")
                        && !posts.contains("proc-id"),
                    "{posts}"
                );
                crate::board::Board::key(&mut state, key, &commands);
                let members = draw_board(&mut state, width, 40);
                assert!(
                    !members.contains("TOKEN")
                        && members.contains("@coordinator")
                        && !members.contains("proc-id"),
                    "{members}"
                );
                crate::board::Board::key(&mut state, KeyCode::Char('s'), &commands);
                crate::board::Board::key(&mut state, KeyCode::Right, &commands);
            }
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn completion_labels_start_at_the_composer_text_column() {
        // Full and narrow composers: the member target may be elided, but the
        // label, the destination and the draft still share one measured origin.
        for width in [120u16, 100, 40, 28] {
            for member_view in [false, true] {
                let mut state = state();
                let sidebar = width >= 110;

                state.sidebar_visible = sidebar;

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

    #[test]
    fn the_composer_text_origin_includes_the_destination_width() {
        let bounds = ratatui::layout::Rect::new(2, 10, 80, 12);

        assert_eq!(composer_text_column(bounds, 0), 4);
        assert_eq!(composer_text_width(bounds, 0), 77);
        // Task 3's visible destination sits before the draft; both the input
        // and the completion labels must consume this one origin.
        assert_eq!(composer_text_column(bounds, 4), 8);
        assert_eq!(composer_text_width(bounds, 4), 73);
    }
}
