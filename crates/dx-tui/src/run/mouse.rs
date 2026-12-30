//! Transcript mouse handling: scrolling, click-drag selection, and copying.

use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

use crate::bridge::TuiCommandSender;
use crate::state::{AppState, RowKey};
use crate::transcript::{RowHit, RowPress, cell_at_char, char_at_cell, visible_chars};
use crate::ui::TranscriptLayout;

const MOUSE_SCROLL_STEP: usize = 3;

/// Double-click window for selecting a word.
const DOUBLE_CLICK_MS: u64 = 400;

/// Route mouse events over the command palette before transcript selection.
///
/// Returns whether the palette owned the event, including blank-area clicks,
/// drags and stale confirmations that dispatch nothing.
fn handle_palette_mouse(
    state: &mut AppState,
    mouse: MouseEvent,
    commands: &TuiCommandSender,
) -> bool {
    if !state.help {
        return false;
    }

    match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
            state.arm_palette_click(mouse.column, mouse.row);
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            state.cancel_palette_press();
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if let Some(row) = state.take_palette_click(mouse.column, mouse.row) {
                super::modals::activate_palette_row(state, commands, row);
            }
        }
        _ => {}
    }

    true
}

pub(super) fn handle_mouse_with_commands(
    state: &mut AppState,
    mouse: MouseEvent,
    layout: &TranscriptLayout,
    commands: &TuiCommandSender,
    enqueue: &mut dyn FnMut(String),
) {
    if state.help {
        state.active_transcript_mut().cancel_row_press();

        if state.overlays.question.is_some() || state.overlays.plan_choice.is_some() {
            state.cancel_palette_press();
            return;
        }

        if let Some(commands) = state.palette_commands() {
            handle_palette_mouse(state, mouse, &commands);
        }

        return;
    }

    // The layout is the session transcript's; a member's own layout is cached
    // with its view, so it is taken out for the call and put back after.
    match state.member.as_mut() {
        Some(member) => {
            let member_layout = std::mem::take(&mut member.layout);

            handle_active_view(state, mouse, &member_layout, commands, enqueue);

            if let Some(member) = state.member.as_mut() {
                member.layout = member_layout;
            }
        }
        None => handle_active_view(state, mouse, layout, commands, enqueue),
    }
}

/// Existing unit-test entry point without an attached command channel.
#[cfg(test)]
pub(super) fn handle_mouse(
    state: &mut AppState,
    mouse: MouseEvent,
    layout: &TranscriptLayout,
    enqueue: &mut dyn FnMut(String),
) {
    let (commands, _received) = crate::bridge::command_channel();

    handle_mouse_with_commands(state, mouse, layout, &commands, enqueue);
}

/// A pressed row target under `column`/`row`, preferring an inline `@name`
/// mention over the parent row action on the same line.
fn hit_at(layout: &TranscriptLayout, column: u16, row: u16) -> Option<RowHit> {
    let position = ratatui::layout::Position::new(column, row);
    let mut fallback = None;

    for hit in layout.hits() {
        if !hit.rect.contains(position) {
            continue;
        }
        if matches!(hit.row, RowKey::Agent(_)) {
            return Some(hit.clone());
        }
        if fallback.is_none() {
            fallback = Some(hit.clone());
        }
    }

    fallback
}

/// Whether a higher-priority surface or popup owns the pointer area now.
fn row_action_blocked(state: &AppState, column: u16, row: u16) -> bool {
    state.help
        || state.board.shown()
        || state.activity.shown()
        || state.login.modal.is_some()
        || state.login.picker.is_some()
        || state.onboarding.is_some()
        || state.catalog.picker.is_some()
        || state.sessions.picker.is_some()
        || state.reasoning.picker.is_some()
        || state.overlays.question.is_some()
        || state.overlays.plan_choice.is_some()
        || state.completion_popup_contains(column, row)
}

/// Revalidate a pressed row at release: same view, frame revision, pointer
/// target and background, with no drag or higher surface in front.
fn release_matches(
    state: &AppState,
    layout: &TranscriptLayout,
    press: &RowPress,
    mouse: MouseEvent,
) -> bool {
    let view = state.view_key();
    if press.view != view {
        return false;
    }
    if layout.hit_view() != Some(&view) || layout.hit_revision() != press.revision {
        return false;
    }
    let transcript = state.active_transcript();
    if transcript.hit_view.as_ref() != Some(&view)
        || transcript.hit_revision != press.revision
        || transcript.generation != press.generation
        || row_action_blocked(state, mouse.column, mouse.row)
    {
        return false;
    }
    let position = ratatui::layout::Position::new(mouse.column, mouse.row);
    if !press.rect.contains(position) {
        return false;
    }
    let Some(hit) = hit_at(layout, mouse.column, mouse.row) else {
        return false;
    };

    hit.row == press.row && hit.rect.contains(position)
}

/// Scroll, select, and copy in whichever transcript is on screen.
fn handle_active_view(
    state: &mut AppState,
    mouse: MouseEvent,
    layout: &TranscriptLayout,
    commands: &TuiCommandSender,
    enqueue: &mut dyn FnMut(String),
) {
    if state.onboarding.is_some()
        || state.catalog.picker.is_some()
        || state.sessions.picker.is_some()
        || state.reasoning.picker.is_some()
        || state.overlays.question.is_some()
        || state.overlays.plan_choice.is_some()
    {
        state.active_transcript_mut().cancel_row_press();

        return;
    }

    if matches!(
        mouse.kind,
        MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
    ) {
        state.active_transcript_mut().cancel_row_press();
    }

    let dragging = state
        .active_transcript()
        .selection
        .is_some_and(|selection| selection.dragging);
    let over_completion_popup = state.completion_popup_contains(mouse.column, mouse.row)
        && match mouse.kind {
            MouseEventKind::Down(_) | MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => true,
            MouseEventKind::Drag(_) | MouseEventKind::Up(_) => !dragging,
            _ => false,
        };

    if over_completion_popup {
        if mouse.kind == MouseEventKind::Up(MouseButton::Left) {
            state.active_transcript_mut().cancel_row_press();
        }

        return;
    }

    let drawer_area = if state.board.open {
        state.board.area
    } else {
        state.activity.area
    };
    if state.drawer_view().is_some()
        && let Some(area) = drawer_area
        && area.contains(ratatui::layout::Position::new(mouse.column, mouse.row))
    {
        match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) if mouse.row == area.y => {
                if let Some(&(_, view)) = state
                    .activity
                    .tab_hits
                    .iter()
                    .find(|(range, _)| range.contains(&(mouse.column - area.x)))
                    && state.drawer_tabs().contains(&view)
                {
                    state.switch_drawer(view, commands);
                }
                return;
            }
            MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                let up = mouse.kind == MouseEventKind::ScrollUp;
                if state.board.open {
                    crate::board::Board::wheel(state, up);
                } else {
                    use ratatui::crossterm::event::KeyCode;
                    crate::activity::Activity::key(
                        state,
                        if up { KeyCode::Up } else { KeyCode::Down },
                        commands,
                    );
                }
                return;
            }
            _ => {}
        }
    }

    match mouse.kind {
        MouseEventKind::ScrollUp => {
            state.active_transcript_mut().selection = None;
            state.scroll_up(MOUSE_SCROLL_STEP);
        }
        MouseEventKind::ScrollDown => {
            state.active_transcript_mut().selection = None;
            state.scroll_down(MOUSE_SCROLL_STEP);
        }
        MouseEventKind::Down(MouseButton::Left) => {
            let position = ratatui::layout::Position::new(mouse.column, mouse.row);
            if state.detached() && state.active_transcript().jump_area.contains(position) {
                state.jump_to_latest();
                state.active_transcript_mut().jump_mouse_down = true;
                return;
            }
            state.active_transcript_mut().jump_mouse_down = false;
            let Some(point) = point_at(state.active_transcript(), mouse.column, mouse.row) else {
                state.active_transcript_mut().selection = None;

                return;
            };
            let now = now_millis();
            let previous = state.active_transcript().selection;
            let repeat = previous.is_some_and(|selection| {
                selection.clicks >= 1
                    && now.saturating_sub(selection.click_ms) <= DOUBLE_CLICK_MS
                    && selection.anchor.line == point.line
            });
            let clicks = if repeat { 2 } else { 1 };
            let mut focus = point;

            let mut anchor = point;

            if clicks == 2
                && let Some(text) = layout.line_text(point.line)
            {
                let (start, end) = word_at(&text, point.line, point.column);

                anchor = start;
                focus = end;
            }

            state.active_transcript_mut().selection = Some(crate::state::Selection {
                anchor,
                focus,
                dragging: clicks != 2,
                click_ms: now,
                clicks,
            });

            if clicks == 1 && !row_action_blocked(state, mouse.column, mouse.row) {
                let view = state.view_key();
                let transcript = state.active_transcript();
                if layout.hit_view() == Some(&view)
                    && transcript.hit_view.as_ref() == Some(&view)
                    && transcript.hit_revision == layout.hit_revision()
                    && let Some(hit) = hit_at(layout, mouse.column, mouse.row)
                {
                    let generation = transcript.generation;

                    state.active_transcript_mut().arm_row_press(RowPress {
                        row: hit.row,
                        view,
                        revision: layout.hit_revision(),
                        generation,
                        rect: hit.rect,
                        position: (mouse.column, mouse.row),
                    });
                }
            }
        }
        MouseEventKind::Drag(MouseButton::Left) if !state.active_transcript().jump_mouse_down => {
            state.active_transcript_mut().cancel_row_press();

            let Some(mut selection) = state.active_transcript().selection else {
                return;
            };
            let area = state.active_transcript().area;

            if area.height == 0 {
                return;
            }

            if mouse.row < area.y {
                state.scroll_up(1);
            } else if mouse.row >= area.y + area.height {
                state.scroll_down(1);
            }

            let column = mouse
                .column
                .clamp(area.x, area.x + area.width.saturating_sub(1));
            let row = mouse
                .row
                .clamp(area.y, area.y + area.height.saturating_sub(1));
            let line = state.active_transcript().start + (row - area.y) as usize;

            selection.focus = crate::state::Point::new(line, (column - area.x) as usize);
            selection.dragging = true;
            state.active_transcript_mut().selection = Some(selection);
        }
        MouseEventKind::Up(MouseButton::Left) => {
            let jump_pressed = std::mem::take(&mut state.active_transcript_mut().jump_mouse_down);
            let row_press = state.active_transcript_mut().take_row_press();

            if jump_pressed {
                return;
            }
            let Some(mut selection) = state.active_transcript().selection else {
                return;
            };

            selection.dragging = false;
            state.active_transcript_mut().selection = Some(selection);

            if let Some(press) = row_press {
                if selection.is_empty() && release_matches(state, layout, &press, mouse) {
                    state.activate_row(press.row, commands);
                }

                return;
            }

            if selection.is_empty() {
                return;
            }

            let (start, end) = selection.ordered();
            let text = layout.selection_text(start, end);

            if text.trim().is_empty() {
                return;
            }

            enqueue(text);
            state.set_status("copying…".to_owned());
        }
        _ => {}
    }
}

fn now_millis() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Transcript point under a screen cell, excluding the vertical padding.
fn point_at(
    transcript: &crate::state::Transcript,
    column: u16,
    row: u16,
) -> Option<crate::state::Point> {
    let area = transcript.area;

    if area.width == 0 || area.height == 0 {
        return None;
    }

    if column < area.x || column >= area.x + area.width {
        return None;
    }

    if row < area.y || row >= area.y + area.height {
        return None;
    }

    Some(crate::state::Point::new(
        transcript.start + (row - area.y) as usize,
        (column - area.x) as usize,
    ))
}

/// Extend a double-click to the whitespace-delimited word around `column`.
fn word_at(text: &str, line: usize, column: usize) -> (crate::state::Point, crate::state::Point) {
    let chars = visible_chars(text);
    let column = char_at_cell(&chars, column);
    let mut start = column;
    let mut end = column;

    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }

    while end < chars.len() && !chars[end].is_whitespace() {
        end += 1;
    }

    (
        crate::state::Point::new(line, cell_at_char(&chars, start)),
        crate::state::Point::new(line, cell_at_char(&chars, end)),
    )
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::{
        KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::layout::Rect;

    use super::{handle_mouse, handle_mouse_with_commands};
    use crate::bridge::{TuiCommand, UiControl};
    use crate::question::QuestionProgress;
    use crate::run::commands::run_command;
    use crate::run::test_support::{
        load_skills, press, question_request, row, skill, state, type_text,
    };
    use crate::state::{
        AppState, CardPlacement, Entry, PlanChoice, PreviewKind, RowKey, ToolPreview,
    };
    use dx_core::event::AgentEvent;
    use dx_core::subagent::ChildStatus;
    use tokio::sync::mpsc;

    #[derive(Default)]
    struct RecordingClipboard {
        copied: std::sync::Mutex<Vec<String>>,
    }

    impl RecordingClipboard {
        fn enqueue(&self, text: String) {
            self.copied.lock().unwrap().push(text);
        }
    }

    fn mouse(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    fn transcript_state(entries: Vec<Entry>) -> (AppState, crate::ui::TranscriptLayout) {
        let mut state = state();

        state.transcript.entries = entries;

        let mut layout = crate::ui::TranscriptLayout::default();

        layout.sync_root(&mut state, 40);
        state.transcript.area = Rect::new(0, 2, 40, 6);
        state.transcript.max_scroll = 20;

        (state, layout)
    }

    #[test]
    fn jump_to_latest_reattaches_without_copying_the_selection() {
        let (mut state, layout) = transcript_state(vec![Entry::User(
            "first line".to_owned(),
            dx_core::policy::Mode::Coding,
        )]);
        let (commands, mut sent) = crate::bridge::command_channel();
        let clipboard = RecordingClipboard::default();
        state.scroll_up(10);
        run_command(&mut state, &commands, "/latest");
        assert!(!state.detached());
        assert!(sent.try_recv().is_err());

        state.scroll_up(10);
        state.transcript.jump_area = Rect::new(20, 8, 14, 1);
        let prior = crate::state::Selection {
            anchor: crate::state::Point::new(0, 1),
            focus: crate::state::Point::new(0, 5),
            dragging: false,
            click_ms: 0,
            clicks: 1,
        };
        state.transcript.selection = Some(prior);
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            handle_mouse(&mut state, mouse(kind, 22, 8), &layout, &mut |text| {
                clipboard.enqueue(text)
            });
        }
        assert!(!state.detached());
        assert_eq!(
            state.transcript.selection.unwrap().ordered(),
            prior.ordered()
        );
        assert!(clipboard.copied.lock().unwrap().is_empty());
    }

    /// Render the member view once so its own layout publishes the geometry the
    /// mouse maps back to lines.
    fn draw_member(state: &mut AppState) {
        let theme = state.theme;
        let show_reasoning = state.reasoning.show_reasoning;
        let session_id = state.header.session_id.clone();
        let spinner_phase = state.turn.spinner_phase;
        let member = state.member.as_mut().expect("a member view");
        let mut layout = std::mem::take(&mut member.layout);

        {
            let mut view = member.view(theme, show_reasoning, &session_id, spinner_phase);

            layout.sync(&mut view, 40);
        }

        member.layout = layout;
    }

    fn viewing_member() -> (AppState, crate::ui::TranscriptLayout) {
        let (mut state, layout) = transcript_state(vec![Entry::User(
            "the session's own line".to_owned(),
            dx_core::policy::Mode::Coding,
        )]);

        state.open_member(&crate::bridge::AgentView {
            id: "a1".to_owned(),
            name: Some("verifier".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status: dx_core::subagent::ChildStatus::Working,
            elapsed_ms: 1_000,
            steps: 1,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        });

        let member = state.member.as_mut().expect("a member view");

        member.transcript.entries = vec![Entry::Assistant("the member's own line".to_owned())];
        member.transcript.generation = 1;

        draw_member(&mut state);

        let member = state.member.as_mut().expect("a member view");

        member.transcript.area = Rect::new(0, 2, 40, 6);
        member.transcript.max_scroll = 20;

        // The session transcript sits scrolled, so the assertions below can tell
        // the two viewports apart.
        state.transcript.scroll = 2;

        (state, layout)
    }

    #[test]
    fn a_member_view_scrolls_and_selects_its_own_transcript() {
        let (mut state, layout) = viewing_member();
        let clipboard = RecordingClipboard::default();

        let before = state.transcript.scroll;

        assert!(before > 0, "the fixture did not scroll");

        for kind in [MouseEventKind::ScrollUp, MouseEventKind::ScrollDown] {
            let (member_before, root_before) = (
                state
                    .member
                    .as_ref()
                    .expect("a member view")
                    .transcript
                    .scroll,
                state.transcript.scroll,
            );

            handle_mouse(&mut state, mouse(kind, 5, 3), &layout, &mut |text| {
                clipboard.enqueue(text)
            });

            assert_ne!(
                state
                    .member
                    .as_ref()
                    .expect("a member view")
                    .transcript
                    .scroll,
                member_before,
                "{kind:?} did not scroll the member view"
            );
            assert_eq!(
                state.transcript.scroll, root_before,
                "{kind:?} moved the session transcript"
            );
        }

        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
        ] {
            handle_mouse(&mut state, mouse(kind, 5, 3), &layout, &mut |text| {
                clipboard.enqueue(text)
            });
        }

        assert!(
            state.transcript.selection.is_none(),
            "a selection landed on the session transcript"
        );
        assert!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .transcript
                .selection
                .is_some(),
            "the drag selected nothing in the member view"
        );

        // The jump affordance under a scrolled member view reattaches it, and
        // still leaves the session transcript where it was.
        let root_before = state.transcript.scroll;

        state
            .member
            .as_mut()
            .expect("a member view")
            .transcript
            .max_scroll = 20;
        state.scroll_up(5);

        assert!(state.detached(), "the member view is scrolled up");

        let jump_area = Rect::new(20, 8, 14, 1);

        state
            .member
            .as_mut()
            .expect("a member view")
            .transcript
            .jump_area = jump_area;

        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), 22, 8),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .transcript
                .scroll,
            0,
            "jump to latest did not reattach the member view"
        );
        assert_eq!(
            state.transcript.scroll, root_before,
            "jump to latest moved the session transcript"
        );
    }

    /// A live swarm with three posts and the drawer open over the transcript:
    /// the wheel has a board to act on and a transcript it must leave alone.
    fn board_state() -> (AppState, crate::ui::TranscriptLayout) {
        let (mut state, layout) =
            transcript_state(vec![Entry::Assistant("the session's own line".to_owned())]);

        state.apply_event(AgentEvent::SwarmStarted {
            name: "audit".to_owned(),
            budget_usd: "5".to_owned(),
        });

        for (id, from, text) in [
            (1, "coordinator", "own the parser"),
            (2, "parser", "the parser compiles"),
            (3, "verifier", "looks good"),
        ] {
            state.apply_event(AgentEvent::BoardPosted {
                swarm: "audit".to_owned(),
                id,
                at_ms: 1_000,
                from: from.to_owned(),
                to: vec!["coordinator".to_owned()],
                text: text.to_owned(),
                done: false,
            });
        }

        crate::board::open_board(&mut state);
        state.transcript.scroll = 4;
        // The frame that last drew the drawer put it over rows 10..16.
        state.board.area = Some(Rect::new(0, 10, 40, 6));

        (state, layout)
    }

    /// The post number the feed has selected.
    fn feed_selection(state: &AppState) -> Option<u64> {
        let swarm = state.swarm.as_ref().expect("the swarm");

        state
            .board
            .selected_post(&state.board.posts(swarm))
            .map(|post| post.id)
    }

    #[test]
    fn drawer_mouse_switches_tabs_without_moving_the_composer() {
        let (mut state, _) = board_state();
        let (rows, layout) = draw_screen(&mut state, 90, 30);
        let before = state.board.area.unwrap();
        let y = row_in_screen(&rows, "Subagents");
        let (prefix, _) = rows[y as usize].split_once("Subagents").unwrap();
        let x = ratatui::text::Span::raw(prefix).width() as u16;
        let clipboard = RecordingClipboard::default();
        state.board.filtering = true;
        send_click(&mut state, &layout, &clipboard, x, y);
        assert_eq!(state.drawer_view(), Some(crate::state::DownView::Board));
        state.board.filtering = false;
        send_click(&mut state, &layout, &clipboard, x, y);
        assert_eq!(state.drawer_view(), Some(crate::state::DownView::Agents));
        draw_screen(&mut state, 90, 30);
        assert_eq!(state.board.area.unwrap(), before);
        assert_eq!(before.height, 10);
    }

    #[test]
    fn the_wheel_over_the_drawer_moves_the_feed_and_leaves_the_transcript_alone() {
        let (mut state, layout) = board_state();
        let clipboard = RecordingClipboard::default();
        let scrolled = state.transcript.scroll;

        assert_eq!(feed_selection(&state), Some(3));

        handle_mouse(
            &mut state,
            mouse(MouseEventKind::ScrollUp, 5, 12),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        assert_eq!(
            feed_selection(&state),
            Some(2),
            "the wheel did not move the feed"
        );
        assert_eq!(
            state.transcript.scroll, scrolled,
            "the transcript scrolled behind the drawer"
        );
    }

    #[test]
    fn the_wheel_over_the_open_reader_scrolls_it_and_leaves_the_feed() {
        let (mut state, layout) = board_state();
        let clipboard = RecordingClipboard::default();
        let selected = feed_selection(&state);

        state.board.reader = Some(3);
        state.board.reader_rows = 3;
        state
            .board
            .cache_reader(3, 40, state.theme, vec![ratatui::text::Line::default(); 12]);

        handle_mouse(
            &mut state,
            mouse(MouseEventKind::ScrollDown, 5, 12),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        assert_eq!(state.board.reader_offset, 3, "the reader did not scroll");
        assert_eq!(
            feed_selection(&state),
            selected,
            "the wheel moved the feed under the reader"
        );
    }

    #[test]
    fn the_wheel_above_the_drawer_still_scrolls_the_transcript() {
        let (mut state, layout) = board_state();
        let clipboard = RecordingClipboard::default();
        let scrolled = state.transcript.scroll;

        // Row 3 is the transcript; the drawer was drawn from row 10 down.
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::ScrollUp, 5, 3),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        assert!(
            state.transcript.scroll > scrolled,
            "the transcript did not scroll"
        );
        assert_eq!(feed_selection(&state), Some(3), "the feed moved");
    }

    #[test]
    fn dragging_over_the_transcript_copies_the_selected_text() {
        let (mut state, layout) = transcript_state(vec![Entry::User(
            "first line".to_owned(),
            dx_core::policy::Mode::Coding,
        )]);
        let clipboard = RecordingClipboard::default();

        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), 5, 3),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Drag(MouseButton::Left), 15, 3),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Up(MouseButton::Left), 15, 3),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        assert_eq!(
            clipboard
                .copied
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .as_slice(),
            ["first line"]
        );
        assert_eq!(state.status, "copying…");
        assert!(
            state
                .transcript
                .selection
                .is_some_and(|selection| !selection.dragging)
        );
    }

    #[test]
    fn a_press_outside_the_transcript_cannot_recopy_or_extend_a_selection() {
        let (mut state, layout) = transcript_state(vec![Entry::User(
            "first line".to_owned(),
            dx_core::policy::Mode::Coding,
        )]);
        let mut copied = Vec::new();
        let left = MouseButton::Left;
        for (kind, column, row) in [
            (MouseEventKind::Down(left), 5, 3),
            (MouseEventKind::Drag(left), 10, 3),
            (MouseEventKind::Up(left), 10, 3),
            (MouseEventKind::Down(left), 5, 8),
            (MouseEventKind::Up(left), 5, 8),
            (MouseEventKind::Down(left), 5, 8),
            (MouseEventKind::Drag(left), 15, 3),
            (MouseEventKind::Up(left), 15, 3),
        ] {
            handle_mouse(&mut state, mouse(kind, column, row), &layout, &mut |text| {
                copied.push(text)
            });
        }
        assert_eq!(copied, ["first"]);
    }

    #[test]
    fn a_click_without_a_drag_copies_nothing() {
        let (mut state, layout) = transcript_state(vec![Entry::User(
            "first line".to_owned(),
            dx_core::policy::Mode::Coding,
        )]);
        let clipboard = RecordingClipboard::default();

        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), 3, 2),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Up(MouseButton::Left), 3, 2),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        assert!(clipboard.copied.lock().unwrap().is_empty());
    }

    #[test]
    fn double_click_word_bounds_use_display_cells() {
        for (text, column, start, end, word) in [
            ("界界 beta", 10, 10, 14, "beta"),
            ("e\u{301} beta", 7, 7, 11, "beta"),
            ("界界 beta", 8, 5, 9, "界界"),
            ("e\u{301} beta", 5, 5, 6, "e\u{301}"),
        ] {
            let (mut state, layout) = transcript_state(vec![Entry::User(
                text.to_owned(),
                dx_core::policy::Mode::Coding,
            )]);
            let mut copied = Vec::new();

            for _ in 0..2 {
                handle_mouse(
                    &mut state,
                    mouse(MouseEventKind::Down(MouseButton::Left), column, 3),
                    &layout,
                    &mut |text| copied.push(text),
                );
            }

            let selection = state.transcript.selection.expect("selection");
            assert_eq!(
                (selection.anchor.column, selection.focus.column),
                (start, end),
                "{text:?}"
            );

            handle_mouse(
                &mut state,
                mouse(MouseEventKind::Up(MouseButton::Left), column, 3),
                &layout,
                &mut |text| copied.push(text),
            );
            assert_eq!(copied, [word], "{text:?}");
        }
    }

    #[test]
    fn dragging_copies_display_cells_for_wide_and_combining_text() {
        for (text, start, end, copied_text) in [
            ("界abc", 7, 10, "abc"),
            ("e\u{301}xyz", 5, 9, "e\u{301}xyz"),
        ] {
            let (mut state, layout) = transcript_state(vec![Entry::User(
                text.to_owned(),
                dx_core::policy::Mode::Coding,
            )]);
            let mut copied = Vec::new();

            for (kind, column) in [
                (MouseEventKind::Down(MouseButton::Left), start),
                (MouseEventKind::Drag(MouseButton::Left), end),
                (MouseEventKind::Up(MouseButton::Left), end),
            ] {
                handle_mouse(&mut state, mouse(kind, column, 3), &layout, &mut |text| {
                    copied.push(text)
                });
            }

            assert_eq!(copied, [copied_text], "{text:?}");
        }
    }

    #[test]
    fn a_double_click_selects_the_word_under_the_cursor() {
        let (mut state, layout) = transcript_state(vec![Entry::User(
            "alpha beta".to_owned(),
            dx_core::policy::Mode::Coding,
        )]);
        let clipboard = RecordingClipboard::default();

        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), 8, 3),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), 8, 3),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        let selection = state.transcript.selection.expect("selection");

        assert_eq!(selection.clicks, 2);
        assert_eq!((selection.anchor.column, selection.focus.column), (5, 10));

        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Up(MouseButton::Left), 8, 3),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        assert_eq!(
            clipboard
                .copied
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .as_slice(),
            ["alpha"]
        );
    }

    #[test]
    fn dragging_past_the_transcript_edges_scrolls_one_line() {
        let (mut state, layout) = transcript_state(vec![Entry::User(
            "first line".to_owned(),
            dx_core::policy::Mode::Coding,
        )]);

        state.transcript.scroll = 5;

        let clipboard = RecordingClipboard::default();

        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), 3, 3),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        state.transcript.scroll = 5;
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Drag(MouseButton::Left), 3, 1),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        assert_eq!(
            state.transcript.scroll, 6,
            "dragging above the viewport scrolls up"
        );

        state.transcript.scroll = 5;
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Drag(MouseButton::Left), 3, 90),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        assert_eq!(
            state.transcript.scroll, 4,
            "dragging below the viewport scrolls down"
        );
    }

    #[test]
    fn esc_clears_a_selection_before_it_cancels() {
        let (mut state, layout) = transcript_state(vec![Entry::User(
            "first line".to_owned(),
            dx_core::policy::Mode::Coding,
        )]);
        let clipboard = RecordingClipboard::default();

        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), 3, 2),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        assert!(state.transcript.selection.is_some());
        state.busy = true;

        let (commands, mut received) = crate::bridge::command_channel();

        press(&mut state, &commands, KeyCode::Esc);

        assert!(state.transcript.selection.is_none());
        assert!(received.try_recv().is_err(), "a selection is not a cancel");
    }

    fn draw_screen(
        state: &mut AppState,
        width: u16,
        height: u16,
    ) -> (Vec<String>, crate::ui::TranscriptLayout) {
        let mut layout = crate::ui::TranscriptLayout::default();
        let backend = ratatui::backend::TestBackend::new(width, height);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");

        terminal
            .draw(|frame| crate::ui::render(frame, state, &mut layout))
            .expect("draw succeeds");

        let buffer = terminal.backend().buffer();
        let rows = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
                    .collect()
            })
            .collect();

        (rows, layout)
    }

    fn row_in_screen(rows: &[String], needle: &str) -> u16 {
        rows.iter()
            .position(|row| row.contains(needle) && !row.contains("Search:"))
            .unwrap_or_else(|| panic!("no row containing {needle:?}:\n{}", rows.join("\n")))
            as u16
    }

    fn send_click(
        state: &mut AppState,
        layout: &crate::ui::TranscriptLayout,
        clipboard: &RecordingClipboard,
        column: u16,
        row: u16,
    ) {
        handle_mouse(
            state,
            mouse(MouseEventKind::Down(MouseButton::Left), column, row),
            layout,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse(
            state,
            mouse(MouseEventKind::Up(MouseButton::Left), column, row),
            layout,
            &mut |text| clipboard.enqueue(text),
        );
    }

    fn palette_state(
        draft: &str,
    ) -> (
        AppState,
        crate::bridge::TuiCommandSender,
        mpsc::Receiver<crate::bridge::TuiCommand>,
    ) {
        let mut state = state();
        state.transcript.entries = vec![Entry::User(
            "selectable transcript line".to_owned(),
            dx_core::policy::Mode::Coding,
        )];
        state.set_input(draft.to_owned());
        let (commands, received) = crate::bridge::command_channel();

        if draft.is_empty() {
            press(&mut state, &commands, KeyCode::Char('?'));
        } else {
            run_command(&mut state, &commands, "/help");
        }

        assert!(state.help);
        assert_eq!(state.input(), draft);

        (state, commands, received)
    }

    #[test]
    fn palette_click_dispatches_visible_row_once() {
        let clipboard = RecordingClipboard::default();

        // Filter and scroll the palette, then click the visible /model row.
        let (mut state, commands, mut received) = palette_state("");
        state.catalog.models = vec![row("vendor/model")];
        type_text(&mut state, &commands, "mod");
        let (rows, layout) = draw_screen(&mut state, 100, 30);
        let y = row_in_screen(&rows, "/model");
        send_click(&mut state, &layout, &clipboard, 50, y);
        assert!(!state.help, "the palette closed");
        assert_eq!(
            state.catalog.picker,
            Some(0),
            "the model picker opened once"
        );
        assert!(
            state.transcript.selection.is_none(),
            "palette click selected transcript text"
        );
        assert!(clipboard.copied.lock().unwrap().is_empty());
        assert!(received.try_recv().is_err());

        // Keyboard Enter on the same highlighted row produces the same result.
        let (mut keyboard, keyboard_commands, mut keyboard_received) = palette_state("");
        keyboard.catalog.models = vec![row("vendor/model")];
        type_text(&mut keyboard, &keyboard_commands, "mod");
        let _ = draw_screen(&mut keyboard, 100, 30);
        press(&mut keyboard, &keyboard_commands, KeyCode::Enter);
        assert!(!keyboard.help);
        assert_eq!(keyboard.catalog.picker, state.catalog.picker);
        assert_eq!(keyboard.input(), state.input());
        assert!(keyboard.transcript.selection.is_none());
        assert!(keyboard_received.try_recv().is_err());

        // Arrow movement scrolls the visible window; clicking a visible scrolled
        // row uses the rectangles the same frame published.
        let (mut scrolled, scrolled_commands, mut scrolled_received) = palette_state("");
        for _ in 0..12 {
            press(&mut scrolled, &scrolled_commands, KeyCode::Down);
        }
        let (rows, scrolled_layout) = draw_screen(&mut scrolled, 100, 12);
        let y = row_in_screen(&rows, "/process");
        send_click(&mut scrolled, &scrolled_layout, &clipboard, 50, y);
        assert!(scrolled.activity.open);
        assert!(!scrolled.help);
        let sent = std::iter::from_fn(|| scrolled_received.try_recv().ok()).collect::<Vec<_>>();
        assert_eq!(sent, vec![crate::bridge::TuiCommand::ProcessList]);

        // Click /attach inserts the canonical prefix with the cursor at the end.
        let (mut attach, attach_commands, mut attach_received) = palette_state("");
        type_text(&mut attach, &attach_commands, "attach");
        let (rows, attach_layout) = draw_screen(&mut attach, 100, 30);
        let y = row_in_screen(&rows, "/attach");
        send_click(&mut attach, &attach_layout, &clipboard, 50, y);
        assert!(!attach.help);
        assert_eq!(attach.input(), "/attach ");
        assert_eq!(attach.input_editor().cursor(), attach.input_editor().len());
        assert!(attach.catalog.picker.is_none());
        assert!(attach.transcript.selection.is_none());
        assert!(attach_received.try_recv().is_err());

        let (mut key_attach, key_commands, mut key_received) = palette_state("");
        type_text(&mut key_attach, &key_commands, "attach");
        press(&mut key_attach, &key_commands, KeyCode::Enter);
        assert_eq!(key_attach.input(), attach.input());
        assert_eq!(
            key_attach.input_editor().cursor(),
            attach.input_editor().cursor()
        );
        assert_eq!(key_attach.help, attach.help);
        assert!(key_received.try_recv().is_err());

        // Blank popup and outside-popup clicks dispatch nothing and select nothing.
        let (mut blank, blank_commands, mut blank_received) = palette_state("keep this draft");
        type_text(&mut blank, &blank_commands, "attach");
        let (rows, blank_layout) = draw_screen(&mut blank, 100, 30);
        let search_y = rows
            .iter()
            .position(|row| row.contains("Search:"))
            .expect("palette search row") as u16;
        send_click(&mut blank, &blank_layout, &clipboard, 50, search_y);
        send_click(&mut blank, &blank_layout, &clipboard, 1, 1);
        assert_eq!(blank.input(), "keep this draft");
        assert!(blank.help);
        assert!(blank.catalog.picker.is_none());
        assert!(blank.transcript.selection.is_none());
        assert!(blank_received.try_recv().is_err());

        // Dragging off a pressed row cancels the click.
        let (mut drag, drag_commands, mut drag_received) = palette_state("");
        type_text(&mut drag, &drag_commands, "attach");
        let (rows, drag_layout) = draw_screen(&mut drag, 100, 30);
        let y = row_in_screen(&rows, "/attach");
        handle_mouse(
            &mut drag,
            mouse(MouseEventKind::Down(MouseButton::Left), 50, y),
            &drag_layout,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse(
            &mut drag,
            mouse(MouseEventKind::Drag(MouseButton::Left), 55, y),
            &drag_layout,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse(
            &mut drag,
            mouse(MouseEventKind::Up(MouseButton::Left), 55, y),
            &drag_layout,
            &mut |text| clipboard.enqueue(text),
        );
        assert_eq!(drag.input(), "");
        assert!(drag.help);
        assert!(drag.transcript.selection.is_none());
        assert!(drag_received.try_recv().is_err());

        // Stale releases after filter, session or frame changes dispatch nothing.
        for stale in ["filter", "session", "frame"] {
            let (mut state, commands, mut received) = palette_state("keep this draft");
            type_text(&mut state, &commands, "attach");
            let (rows, stale_layout) = draw_screen(&mut state, 100, 30);
            let y = row_in_screen(&rows, "/attach");
            handle_mouse(
                &mut state,
                mouse(MouseEventKind::Down(MouseButton::Left), 50, y),
                &stale_layout,
                &mut |text| clipboard.enqueue(text),
            );
            match stale {
                "filter" => {
                    state.palette_filter.set_text("model");
                    let _ = draw_screen(&mut state, 100, 30);
                }
                "session" => {
                    state.apply_event(UiControl::SessionChanged {
                        session_id: "session-2".to_owned(),
                    });
                    let _ = draw_screen(&mut state, 100, 30);
                }
                _ => {
                    let _ = draw_screen(&mut state, 60, 18);
                }
            }
            handle_mouse(
                &mut state,
                mouse(MouseEventKind::Up(MouseButton::Left), 50, y),
                &stale_layout,
                &mut |text| clipboard.enqueue(text),
            );
            assert_eq!(state.input(), "keep this draft", "{stale}");
            assert!(state.catalog.picker.is_none(), "{stale}");
            assert!(state.login.modal.is_none(), "{stale}");
            assert!(state.transcript.selection.is_none(), "{stale}");
            assert!(received.try_recv().is_err(), "{stale}");
        }
    }

    fn install_overlay(state: &mut AppState, kind: &str) {
        match kind {
            "question" => {
                state.overlays.question = Some(QuestionProgress::begin(question_request()));
            }
            _ => {
                state.overlays.plan_choice = Some(PlanChoice {
                    plan: "ship it".to_owned(),
                    highlight: 0,
                });
            }
        }
    }

    fn dismiss_overlay(
        state: &mut AppState,
        commands: &crate::bridge::TuiCommandSender,
        kind: &str,
    ) {
        press(state, commands, KeyCode::Esc);

        match kind {
            "question" => assert!(state.overlays.question.is_none(), "{kind}"),
            _ => assert!(state.overlays.plan_choice.is_none(), "{kind}"),
        }
    }

    #[test]
    fn palette_overlay_blocks_transcript_click() {
        let clipboard = RecordingClipboard::default();

        for kind in ["question", "plan"] {
            let (mut state, commands, mut received) = palette_state("");
            state.catalog.models = vec![row("vendor/model")];
            type_text(&mut state, &commands, "mod");
            let (rows, layout) = draw_screen(&mut state, 100, 30);
            let y = row_in_screen(&rows, "/model");

            install_overlay(&mut state, kind);
            let _ = draw_screen(&mut state, 100, 30);
            send_click(&mut state, &layout, &clipboard, 50, y);

            assert!(state.help, "{kind}");
            assert_eq!(state.catalog.picker, None, "{kind}");
            assert!(state.transcript.selection.is_none(), "{kind}");
            assert!(received.try_recv().is_err(), "{kind}");

            dismiss_overlay(&mut state, &commands, kind);
            assert!(state.help, "{kind}");

            let (rows, layout) = draw_screen(&mut state, 100, 30);
            let y = row_in_screen(&rows, "/model");
            send_click(&mut state, &layout, &clipboard, 50, y);
            assert_eq!(state.catalog.picker, Some(0), "{kind}");
        }
    }

    #[test]
    fn palette_press_dismiss_release_dispatches_nothing() {
        let clipboard = RecordingClipboard::default();

        for kind in ["question", "plan"] {
            let (mut state, commands, mut received) = palette_state("");
            state.catalog.models = vec![row("vendor/model")];
            type_text(&mut state, &commands, "mod");
            let (rows, layout) = draw_screen(&mut state, 100, 30);
            let y = row_in_screen(&rows, "/model");

            handle_mouse(
                &mut state,
                mouse(MouseEventKind::Down(MouseButton::Left), 50, y),
                &layout,
                &mut |text| clipboard.enqueue(text),
            );
            install_overlay(&mut state, kind);
            dismiss_overlay(&mut state, &commands, kind);
            assert!(state.help, "{kind}");

            let (rows, layout) = draw_screen(&mut state, 100, 30);
            let y = row_in_screen(&rows, "/model");
            handle_mouse(
                &mut state,
                mouse(MouseEventKind::Up(MouseButton::Left), 50, y),
                &layout,
                &mut |text| clipboard.enqueue(text),
            );

            assert_eq!(state.catalog.picker, None, "{kind}");
            assert!(state.help, "{kind}");
            assert!(received.try_recv().is_err(), "{kind}");
            assert!(state.transcript.selection.is_none(), "{kind}");
        }
    }

    #[test]
    fn drag_release_over_completion_popup_copies_selection() {
        let mut state = state();
        state.transcript.entries = vec![Entry::User(
            "first line".to_owned(),
            dx_core::policy::Mode::Coding,
        )];
        state.set_input("/mo".to_owned());
        state.refresh_completions();
        let (rows, layout) = draw_screen(&mut state, 100, 30);
        let line_y = rows
            .iter()
            .position(|row| row.contains("first line"))
            .expect("transcript line") as u16;
        let popup_y = rows
            .iter()
            .position(|row| row.contains("Tab complete"))
            .expect("completion hint") as u16;
        let clipboard = RecordingClipboard::default();

        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), 5, line_y),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );
        assert!(state.transcript.selection.is_some_and(|s| s.dragging));

        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Drag(MouseButton::Left), 55, popup_y),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Up(MouseButton::Left), 55, popup_y),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );

        assert!(state.transcript.selection.is_some_and(|s| !s.dragging));
        let copied = clipboard.copied.lock().unwrap().clone();
        assert!(!copied.is_empty(), "drag release over popup did not copy");
        let completed = state.transcript.selection.expect("completed selection");

        // A popup click/release after completion does not copy the same selection again.
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), 55, popup_y),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Up(MouseButton::Left), 55, popup_y),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );
        assert_eq!(state.transcript.selection, Some(completed));
        assert_eq!(clipboard.copied.lock().unwrap().len(), copied.len());

        // A stray drag over the popup cannot extend the completed selection.
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Drag(MouseButton::Left), 10, popup_y),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );
        assert_eq!(state.transcript.selection, Some(completed));
        assert_eq!(clipboard.copied.lock().unwrap().len(), copied.len());
    }

    #[test]
    fn mention_completion_popup_hit_region_matches_layout() {
        let mut state = state();
        let member = crate::bridge::AgentView {
            id: "a1".to_owned(),
            name: Some("测试".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: Some(400_000),
            turns: 1,
            queued: false,
            status: dx_core::subagent::ChildStatus::Sleeping,
            elapsed_ms: 0,
            steps: 0,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        };
        state.open_member(&member);
        state.apply_files(crate::bridge::ProjectFilesSnapshot {
            loaded: true,
            files: vec!["src/main.rs".to_owned()],
        });
        state.set_input("look at @src/ma");
        state.refresh_completions();

        let mut layout = crate::ui::TranscriptLayout::default();
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");
        terminal
            .draw(|frame| crate::ui::render(frame, &mut state, &mut layout))
            .expect("draw succeeds");
        let buffer = terminal.backend().buffer().clone();
        let rows = (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer.cell((x, y)).map(|cell| cell.symbol()).unwrap_or(" "))
                    .collect::<String>()
            })
            .collect::<Vec<_>>();
        let draft_y = row_in_screen(&rows, "look at @src/ma");
        let label_y = row_in_screen(&rows, "src/main.rs");
        let hint_y = row_in_screen(&rows, "Tab complete");
        let screen = rows.join("\n");
        let cell_column = |y: u16, symbol: &str| -> u16 {
            (0..buffer.area.width)
                .find(|&x| {
                    buffer
                        .cell((x, y))
                        .is_some_and(|cell| cell.symbol() == symbol)
                })
                .unwrap_or_else(|| panic!("no {symbol:?} on row {y}: {screen}"))
        };
        let draft_col = cell_column(draft_y, "l");
        let label_col = cell_column(label_y, "s");

        assert_eq!(draft_col, 10, "{screen}");
        assert_eq!(label_col, draft_col, "{screen}");
        assert!(
            state.completion_popup_contains(label_col, label_y),
            "the popup did not cover its measured label row: {screen}"
        );
        assert!(
            state.completion_popup_contains(label_col, hint_y),
            "the popup did not cover its hint row: {screen}"
        );
        assert!(
            !state.completion_popup_contains(label_col, draft_y),
            "the popup hit region extended over the composer: {screen}"
        );
        assert!(
            !state.completion_popup_contains(1, label_y),
            "the popup hit region started before its inset left edge: {screen}"
        );

        let clipboard = RecordingClipboard::default();
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), label_col, label_y),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse(
            &mut state,
            mouse(MouseEventKind::Up(MouseButton::Left), label_col, label_y),
            &layout,
            &mut |text| clipboard.enqueue(text),
        );
        assert!(state.transcript.selection.is_none());
        assert!(state.completion_visible());
        assert!(clipboard.copied.lock().unwrap().is_empty());
    }

    fn set_entries(state: &mut AppState, entries: Vec<Entry>) {
        state.transcript.entries = entries;
        state.transcript.row_keys = (0..state.transcript.entries.len())
            .map(|index| RowKey::Local(index as u64))
            .collect();
    }

    fn tool_entry(call_id: &str, name: &str, title: &str, content: &str) -> Entry {
        tool_entry_with(call_id, name, title, content, ToolPreview::default())
    }

    fn tool_entry_with(
        call_id: &str,
        name: &str,
        title: &str,
        content: &str,
        preview: ToolPreview,
    ) -> Entry {
        Entry::Tool {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            status: "ok".to_owned(),
            content: content.to_owned(),
            truncated: false,
            title: title.to_owned(),
            preview,
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts: None,
        }
    }

    fn hit_for(layout: &crate::ui::TranscriptLayout, row: &RowKey) -> crate::transcript::RowHit {
        layout
            .hits()
            .iter()
            .find(|hit| &hit.row == row)
            .unwrap_or_else(|| panic!("no hit for {row:?}: {:?}", layout.hits()))
            .clone()
    }

    fn click_at(
        state: &mut AppState,
        layout: &crate::ui::TranscriptLayout,
        commands: &crate::bridge::TuiCommandSender,
        clipboard: &RecordingClipboard,
        column: u16,
        row: u16,
    ) {
        // Distinct test clicks are spaced beyond the double-click window.
        state.active_transcript_mut().selection = None;
        handle_mouse_with_commands(
            state,
            mouse(MouseEventKind::Down(MouseButton::Left), column, row),
            layout,
            commands,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse_with_commands(
            state,
            mouse(MouseEventKind::Up(MouseButton::Left), column, row),
            layout,
            commands,
            &mut |text| clipboard.enqueue(text),
        );
    }

    #[test]
    fn click_focus_toggles_rows_and_routes_mentions() {
        let clipboard = RecordingClipboard::default();

        // A clipped single-call summary row is a click target across its
        // visible cells; press/release on its rightmost clipped cell toggles it.
        let mut state = crate::run::test_support::state();
        set_entries(
            &mut state,
            vec![
                tool_entry("c1", "bash", "cargo check", "checks passed"),
                Entry::Assistant("between".to_owned()),
            ],
        );
        let (commands, mut received) = crate::bridge::command_channel();
        let (_, layout) = draw_screen(&mut state, 32, 16);
        let summary = hit_for(&layout, &RowKey::Local(0));
        assert!(
            summary.rect.width < state.transcript.area.width,
            "the summary hit was not clipped to the transcript width: {:?}",
            summary.rect
        );
        assert_eq!(summary.rect.right(), state.transcript.area.right() - 2);
        click_at(
            &mut state,
            &layout,
            &commands,
            &clipboard,
            summary.rect.right() - 1,
            summary.rect.y,
        );
        assert!(state.transcript.open_rows.contains(&RowKey::Local(0)));
        let (rows, layout) = draw_screen(&mut state, 60, 20);
        assert!(rows.join("\n").contains("cargo check"));
        let header = hit_for(&layout, &RowKey::Local(0));
        click_at(
            &mut state,
            &layout,
            &commands,
            &clipboard,
            header.rect.x + 1,
            header.rect.y,
        );
        assert!(!state.transcript.open_rows.contains(&RowKey::Local(0)));
        assert!(received.try_recv().is_err());

        // A multi-call summary opens the list first, then each individual call
        // row is its own click target.
        let mut state = crate::run::test_support::state();
        set_entries(
            &mut state,
            vec![
                tool_entry("c1", "bash", "cargo check", "checks passed"),
                tool_entry("c2", "read_file", "src/a.rs", "fn a() {}"),
            ],
        );
        let (_, layout) = draw_screen(&mut state, 70, 20);
        let group = layout
            .hits()
            .iter()
            .find(|hit| matches!(hit.row, RowKey::Group(_)))
            .expect("multi-call group summary hit")
            .clone();
        click_at(
            &mut state,
            &layout,
            &commands,
            &clipboard,
            group.rect.x + 2,
            group.rect.y,
        );
        assert!(
            state
                .transcript
                .open_rows
                .iter()
                .any(|key| matches!(key, RowKey::Group(_)))
        );
        let (_, layout) = draw_screen(&mut state, 70, 20);
        let child = hit_for(&layout, &RowKey::Local(1));
        click_at(
            &mut state,
            &layout,
            &commands,
            &clipboard,
            child.rect.x + 3,
            child.rect.y,
        );
        assert!(state.transcript.open_rows.contains(&RowKey::Local(1)));
        let (rows, layout) = draw_screen(&mut state, 70, 20);
        assert!(rows.join("\n").contains("fn a() {}"));
        let child = hit_for(&layout, &RowKey::Local(1));
        click_at(
            &mut state,
            &layout,
            &commands,
            &clipboard,
            child.rect.x + 3,
            child.rect.y,
        );
        assert!(!state.transcript.open_rows.contains(&RowKey::Local(1)));

        // A script source row inside an expanded codemode call toggles alone.
        let mut state = crate::run::test_support::state();
        let mut preview = ToolPreview {
            kind: PreviewKind::Code,
            language: Some("javascript".to_owned()),
            source: Some("const value = 7;".to_owned()),
            ..ToolPreview::default()
        };
        preview.nested.clear();
        set_entries(
            &mut state,
            vec![
                tool_entry_with(
                    "c1",
                    dx_core::codemode::NAME,
                    "script",
                    "worker stopped",
                    preview,
                ),
                Entry::Assistant("after".to_owned()),
            ],
        );
        let (_, layout) = draw_screen(&mut state, 70, 24);
        let summary = hit_for(&layout, &RowKey::Local(0));
        click_at(
            &mut state,
            &layout,
            &commands,
            &clipboard,
            summary.rect.x + 2,
            summary.rect.y,
        );
        let (_, layout) = draw_screen(&mut state, 70, 24);
        let source_key = RowKey::Source(Box::new(RowKey::Local(0)));
        let source = hit_for(&layout, &source_key);
        assert!(
            !state.transcript.open_rows.contains(&source_key),
            "the source row opened without a click"
        );
        click_at(
            &mut state,
            &layout,
            &commands,
            &clipboard,
            source.rect.x + 2,
            source.rect.y,
        );
        assert!(state.transcript.open_rows.contains(&source_key));
        let (rows, _) = draw_screen(&mut state, 70, 24);
        assert!(rows.join("\n").contains("const value = 7;"));

        // An inline @name mention on a spawn header resolves ahead of the
        // parent row action and opens that member view.
        let mut state = crate::run::test_support::state();
        state.agents.views = vec![crate::bridge::AgentView {
            id: "worker".to_owned(),
            name: Some("worker".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status: ChildStatus::Sleeping,
            elapsed_ms: 0,
            steps: 0,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        }];
        let (spawn_commands, mut spawn_received) = crate::bridge::command_channel();
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "sp1".to_owned(),
            tool: "spawn_agents".to_owned(),
            arguments: serde_json::json!({
                "agents": [{ "name": "worker", "role": "worker", "prompt": "do work" }]
            }),
        });
        let (_, layout) = draw_screen(&mut state, 80, 24);
        let spawn_key = RowKey::CallId("sp1".to_owned());
        let summary = hit_for(&layout, &spawn_key);
        click_at(
            &mut state,
            &layout,
            &spawn_commands,
            &clipboard,
            summary.rect.x + 3,
            summary.rect.y,
        );
        let (rows, layout) = draw_screen(&mut state, 80, 24);
        let parent = layout
            .hits()
            .iter()
            .find(|hit| hit.row == spawn_key && hit.rect.width > 10)
            .expect("parent spawn header hit")
            .clone();
        let mention = layout
            .hits()
            .iter()
            .find(|hit| {
                hit.row == RowKey::Agent("worker".to_owned())
                    && hit.line == parent.line
                    && hit.rect.width < parent.rect.width
            })
            .unwrap_or_else(|| {
                panic!(
                    "no inline mention hit: {:?}\n{}",
                    layout.hits(),
                    rows.join("\n")
                )
            })
            .clone();
        click_at(
            &mut state,
            &layout,
            &spawn_commands,
            &clipboard,
            mention.rect.x + 1,
            mention.rect.y,
        );
        assert_eq!(
            state.member.as_ref().map(|member| member.agent.as_str()),
            Some("worker"),
            "the @name mention did not open the member ahead of the parent row"
        );
        assert!(
            matches!(
                spawn_received.try_recv(),
                Ok(crate::bridge::TuiCommand::OpenMember { view, .. })
                    if view.agent.as_deref() == Some("worker")
            ),
            "no OpenMember command was sent for the mention"
        );
        // The parent row itself stayed open; the mention did not toggle it.
        assert!(state.transcript.open_rows.contains(&spawn_key));

        // Dragging suppresses a pressed row action while preserving selection
        // and copy semantics.
        let mut state = crate::run::test_support::state();
        set_entries(
            &mut state,
            vec![
                tool_entry("c1", "bash", "cargo check", "checks passed"),
                Entry::Assistant("after".to_owned()),
            ],
        );
        let (_, layout) = draw_screen(&mut state, 70, 20);
        let summary = hit_for(&layout, &RowKey::Local(0));
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                summary.rect.x + 2,
                summary.rect.y,
            ),
            &layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Drag(MouseButton::Left),
                summary.rect.x + 12,
                summary.rect.y,
            ),
            &layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                summary.rect.x + 12,
                summary.rect.y,
            ),
            &layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        assert!(
            !state.transcript.open_rows.contains(&RowKey::Local(0)),
            "a drag triggered the row action"
        );
        assert!(
            !clipboard.copied.lock().unwrap().is_empty(),
            "a drag over the summary stopped copying selection text"
        );

        // Double-click word selection and copy still work on ordinary text.
        let mut state = crate::run::test_support::state();
        set_entries(&mut state, vec![Entry::Assistant("alpha beta".to_owned())]);
        let (_, layout) = draw_screen(&mut state, 60, 16);
        let word_line = state.transcript.start as u16 + state.transcript.area.y;
        let word_row = layout
            .hits()
            .iter()
            .find(|hit| hit.line >= state.transcript.start)
            .map(|hit| hit.rect.y)
            .unwrap_or(word_line);
        let column = 7;
        let double = RecordingClipboard::default();
        for _ in 0..2 {
            handle_mouse_with_commands(
                &mut state,
                mouse(MouseEventKind::Down(MouseButton::Left), column, word_row),
                &layout,
                &commands,
                &mut |text| double.enqueue(text),
            );
        }
        handle_mouse_with_commands(
            &mut state,
            mouse(MouseEventKind::Up(MouseButton::Left), column, word_row),
            &layout,
            &commands,
            &mut |text| double.enqueue(text),
        );
        let selection = state.transcript.selection.expect("word selection");
        assert_eq!(selection.clicks, 2);
        assert!(!double.copied.lock().unwrap().is_empty());
        let _ = layout;

        // Stale frame revisions reject a release after a redraw/resize.
        let mut state = crate::run::test_support::state();
        set_entries(
            &mut state,
            vec![
                tool_entry("c1", "bash", "cargo check", "checks passed"),
                Entry::Assistant("after".to_owned()),
            ],
        );
        let (_, layout_old) = draw_screen(&mut state, 80, 20);
        let summary = hit_for(&layout_old, &RowKey::Local(0));
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                summary.rect.x + 2,
                summary.rect.y,
            ),
            &layout_old,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        let (_, layout_new) = draw_screen(&mut state, 50, 20);
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                summary.rect.x + 2,
                summary.rect.y,
            ),
            &layout_new,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        assert!(
            !state.transcript.open_rows.contains(&RowKey::Local(0)),
            "a release against a stale frame revision dispatched a row action"
        );

        // Releasing with the old layout after the state rendered a newer
        // revision is rejected too.
        let mut state = crate::run::test_support::state();
        set_entries(
            &mut state,
            vec![
                tool_entry("c1", "bash", "cargo check", "checks passed"),
                Entry::Assistant("after".to_owned()),
            ],
        );
        let (_, layout_old) = draw_screen(&mut state, 80, 20);
        let summary = hit_for(&layout_old, &RowKey::Local(0));
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                summary.rect.x + 2,
                summary.rect.y,
            ),
            &layout_old,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        let _ = draw_screen(&mut state, 50, 20);
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                summary.rect.x + 2,
                summary.rect.y,
            ),
            &layout_old,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        assert!(
            !state.transcript.open_rows.contains(&RowKey::Local(0)),
            "a stale layout release dispatched a row action"
        );

        // A view switch or a higher-priority background surface between press
        // and release suppresses the action.
        let mut state = crate::run::test_support::state();
        state.agents.views = vec![crate::bridge::AgentView {
            id: "worker".to_owned(),
            name: Some("worker".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status: ChildStatus::Sleeping,
            elapsed_ms: 0,
            steps: 0,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        }];
        set_entries(
            &mut state,
            vec![
                tool_entry("c1", "bash", "cargo check", "checks passed"),
                Entry::Assistant("after".to_owned()),
            ],
        );
        let (_, layout) = draw_screen(&mut state, 80, 20);
        let summary = hit_for(&layout, &RowKey::Local(0));
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                summary.rect.x + 2,
                summary.rect.y,
            ),
            &layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        state.show_member("worker", &commands);
        let _ = draw_screen(&mut state, 80, 20);
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                summary.rect.x + 2,
                summary.rect.y,
            ),
            &layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        assert!(
            !state.transcript.open_rows.contains(&RowKey::Local(0)),
            "a stale-view release toggled the root transcript"
        );
        assert!(
            state
                .member
                .as_ref()
                .is_some_and(|member| member.transcript.open_rows.is_empty()),
            "a stale-view release toggled the member transcript"
        );
        state.back(&commands);
        assert!(state.member.is_none());
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                summary.rect.x + 2,
                summary.rect.y,
            ),
            &layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        assert!(
            !state.transcript.open_rows.contains(&RowKey::Local(0)),
            "a stale-view press survived returning to the root view"
        );

        let mut state = crate::run::test_support::state();
        set_entries(
            &mut state,
            vec![
                tool_entry("c1", "bash", "cargo check", "checks passed"),
                Entry::Assistant("after".to_owned()),
            ],
        );
        let (_, layout) = draw_screen(&mut state, 80, 20);
        let summary = hit_for(&layout, &RowKey::Local(0));
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                summary.rect.x + 2,
                summary.rect.y,
            ),
            &layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        state.overlays.plan_choice = Some(PlanChoice {
            plan: "ship it".to_owned(),
            highlight: 0,
        });
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                summary.rect.x + 2,
                summary.rect.y,
            ),
            &layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        assert!(
            !state.transcript.open_rows.contains(&RowKey::Local(0)),
            "a background overlay release toggled the transcript"
        );

        // Releasing away from the pressed target is background mismatch.
        let mut state = crate::run::test_support::state();
        set_entries(
            &mut state,
            vec![
                tool_entry("c1", "bash", "cargo check", "checks passed"),
                Entry::Assistant("after".to_owned()),
            ],
        );
        let (_, layout) = draw_screen(&mut state, 80, 20);
        let summary = hit_for(&layout, &RowKey::Local(0));
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                summary.rect.x + 2,
                summary.rect.y,
            ),
            &layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        let release_x = state.transcript.area.right() - 1;
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                release_x,
                summary.rect.y,
            ),
            &layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        assert!(
            !state.transcript.open_rows.contains(&RowKey::Local(0)),
            "an off-target release toggled the transcript"
        );
    }

    #[test]
    fn stale_history_press_does_not_toggle_replaced_row() {
        let clipboard = RecordingClipboard::default();
        let mut state = crate::run::test_support::state();
        let (commands, _received) = crate::bridge::command_channel();
        let agent = crate::bridge::AgentView {
            id: "a".to_owned(),
            name: Some("alpha".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status: ChildStatus::Working,
            elapsed_ms: 0,
            steps: 0,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        };
        state.agents.views = vec![agent.clone()];
        state.open_member(&agent);
        {
            let member = state.member.as_mut().expect("member view");
            member.loading = false;
            member.transcript.entries = vec![tool_entry("old", "bash", "cargo old", "old output")];
            member.transcript.row_keys = vec![RowKey::Local(0)];
        }
        let (_, layout) = draw_screen(&mut state, 70, 20);
        let hit = state
            .member
            .as_ref()
            .expect("member view")
            .layout
            .hits()
            .iter()
            .find(|hit| hit.row == RowKey::Local(0))
            .expect("member summary hit")
            .clone();

        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Down(MouseButton::Left),
                hit.rect.x + 2,
                hit.rect.y,
            ),
            &layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        assert!(
            state
                .member
                .as_ref()
                .expect("member view")
                .transcript
                .row_press
                .is_some()
        );

        // History replacement runs between the press and release, before the
        // next frame, with the same row key installed in the new snapshot.
        {
            let member = state.member.as_mut().expect("member view");
            member.transcript.clear_for_history();
            member.transcript.push_row(
                tool_entry("new", "bash", "cargo new", "new output"),
                Some(RowKey::Local(0)),
            );
        }
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                hit.rect.x + 2,
                hit.rect.y,
            ),
            &layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        let transcript = &state.member.as_ref().expect("member view").transcript;
        assert!(
            transcript.open_rows.is_empty(),
            "a stale press toggled a row in the replaced history"
        );
        assert!(
            transcript.row_press.is_none(),
            "the stale press survived the history replacement"
        );
    }

    #[test]
    fn model_completion_tab_and_enter_dispatch_selected_model() {
        use crate::bridge::{CatalogSnapshot, ModelRow};

        let models = vec![
            ModelRow::new("vendor/alpha", Some("litellm".to_owned()))
                .with_name(Some("Alpha Model".to_owned())),
            ModelRow::new("vendor/beta", Some("openrouter".to_owned())),
        ];

        let mut state = crate::run::test_support::state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.apply_catalog(CatalogSnapshot::Loaded { models });
        type_text(&mut state, &commands, "/model ven");
        assert!(state.completion_visible());
        press(&mut state, &commands, KeyCode::Enter);
        let commands_sent: Vec<_> = std::iter::from_fn(|| received.try_recv().ok()).collect();
        assert!(
            matches!(
                commands_sent.as_slice(),
                [crate::bridge::TuiCommand::SelectModel(model)] if model.id == "vendor/alpha"
            ),
            "{commands_sent:?}"
        );
        assert_eq!(state.input(), "");

        // Tab only completes the invocation; a second Enter runs it.
        let mut state = crate::run::test_support::state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.apply_catalog(CatalogSnapshot::Loaded {
            models: vec![
                ModelRow::new("vendor/alpha", Some("litellm".to_owned())),
                ModelRow::new("vendor/beta", Some("openrouter".to_owned())),
            ],
        });
        type_text(&mut state, &commands, "/model ");
        assert!(state.completion_visible());
        press(&mut state, &commands, KeyCode::Tab);
        assert_eq!(state.input(), "/model vendor/alpha");
        assert!(received.try_recv().is_err());
        press(&mut state, &commands, KeyCode::Enter);
        assert!(matches!(
            received.try_recv(),
            Ok(crate::bridge::TuiCommand::SelectModel(model)) if model.id == "vendor/alpha"
        ));

        // No rows while the catalog is loading, and stale rows disappear.
        let mut state = crate::run::test_support::state();
        let (commands, mut received) = crate::bridge::command_channel();
        state.apply_catalog(CatalogSnapshot::Pending);
        type_text(&mut state, &commands, "/model ");
        assert!(!state.completion_visible());
        press(&mut state, &commands, KeyCode::Enter);
        assert!(
            !matches!(
                received.try_recv(),
                Ok(crate::bridge::TuiCommand::SelectModel(_))
            ),
            "a loading catalog dispatched a model"
        );
    }

    #[test]
    fn integrated_workflow_redraws_without_stale_cells() {
        use dx_core::TurnFinishReason;
        use dx_core::event::{HistoryEntry, ProcessState, UsageKind, UserMessageSource};
        use dx_core::task::TaskState;
        use dx_core::tool::ToolStatus;
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        use crate::bridge::{
            McpActions, McpLifecycle, McpServerRow, McpSnapshot, ProcessSnapshot, ProcessView,
            TuiCommand, Versioned,
        };
        use crate::state::{DownView, PreviewNestedCall};
        use crate::ui::TranscriptLayout;

        struct WorkflowScreen {
            terminal: Terminal<TestBackend>,
            layout: TranscriptLayout,
        }

        impl WorkflowScreen {
            fn new(width: u16, height: u16) -> Self {
                Self {
                    terminal: Terminal::new(TestBackend::new(width, height))
                        .expect("test terminal"),
                    layout: TranscriptLayout::default(),
                }
            }

            fn draw(
                &mut self,
                app: &mut AppState,
                width: u16,
                height: u16,
            ) -> ratatui::buffer::Buffer {
                self.terminal.backend_mut().resize(width, height);
                let layout = &mut self.layout;

                self.terminal
                    .draw(|frame| crate::ui::render(frame, app, layout))
                    .expect("draw succeeds");

                self.terminal.backend().buffer().clone()
            }
        }

        fn fresh_buffer(app: &AppState, width: u16, height: u16) -> ratatui::buffer::Buffer {
            let mut fresh = app.clone();

            if let Some(member) = fresh.member.as_mut() {
                member.layout = TranscriptLayout::default();
            }

            let mut layout = TranscriptLayout::default();
            let backend = TestBackend::new(width, height);
            let mut terminal = Terminal::new(backend).expect("test terminal");

            terminal
                .draw(|frame| crate::ui::render(frame, &mut fresh, &mut layout))
                .expect("draw succeeds");

            terminal.backend().buffer().clone()
        }

        fn grid_difference(
            reused: &ratatui::buffer::Buffer,
            fresh: &ratatui::buffer::Buffer,
        ) -> Option<String> {
            if reused.area != fresh.area {
                return Some(format!(
                    "area differs: reused {:?}, fresh {:?}",
                    reused.area, fresh.area
                ));
            }

            for y in 0..reused.area.height {
                let mut skip_reused = 0_u16;
                let mut skip_fresh = 0_u16;

                for x in 0..reused.area.width {
                    let hidden_reused = skip_reused > 0;
                    let hidden_fresh = skip_fresh > 0;
                    skip_reused = skip_reused.saturating_sub(1);
                    skip_fresh = skip_fresh.saturating_sub(1);
                    let (Some(left), Some(right)) = (reused.cell((x, y)), fresh.cell((x, y)))
                    else {
                        continue;
                    };

                    if hidden_reused && hidden_fresh {
                        continue;
                    }

                    if hidden_reused != hidden_fresh || left != right {
                        return Some(format!(
                            "cell ({x}, {y}) differs: reused {left:?}, fresh {right:?}\n  reused row: {:?}\n  fresh row:  {:?}",
                            row_text(reused, y),
                            row_text(fresh, y)
                        ));
                    }

                    let width = ratatui::text::Span::raw(left.symbol()).width().clamp(1, 2) as u16;
                    skip_reused = width.saturating_sub(1);
                    skip_fresh = width.saturating_sub(1);
                }
            }

            None
        }

        fn screen_text(buffer: &ratatui::buffer::Buffer) -> String {
            (0..buffer.area.height)
                .map(|y| row_text(buffer, y))
                .collect::<Vec<_>>()
                .join("\n")
        }

        fn row_text(buffer: &ratatui::buffer::Buffer, y: u16) -> String {
            (0..buffer.area.width)
                .map(|x| buffer.cell((x, y)).map_or(" ", |cell| cell.symbol()))
                .collect()
        }

        fn assert_frame(
            screen: &mut WorkflowScreen,
            app: &mut AppState,
            width: u16,
            height: u16,
            step: &str,
        ) -> String {
            let reused = screen.draw(app, width, height);
            let fresh = fresh_buffer(app, width, height);

            if let Some(difference) = grid_difference(&reused, &fresh) {
                panic!("{step} ({width}x{height}) left a differing cell: {difference}");
            }

            screen_text(&reused)
        }

        fn click_hit(
            state: &mut AppState,
            layout: &TranscriptLayout,
            commands: &crate::bridge::TuiCommandSender,
            clipboard: &RecordingClipboard,
            key: &RowKey,
        ) {
            let hit = hit_for(layout, key);
            click_at(
                state,
                layout,
                commands,
                clipboard,
                hit.rect.x + hit.rect.width.min(3) / 2,
                hit.rect.y,
            );
        }

        let mut state = state();
        let (commands, mut received) = crate::bridge::command_channel();
        let clipboard = RecordingClipboard::default();
        let mut screen = WorkflowScreen::new(120, 40);
        let draft = format!("secret-{} keep", "e\u{301}".repeat(30));
        state.set_input(draft.clone());
        state.reasoning.show_reasoning = false;

        state.apply_event(AgentEvent::UserMessage {
            text: "check the footer".to_owned(),
            source: UserMessageSource::Submitted,
            delivery_id: None,
            images: Vec::new(),
            skill: None,
            skill_truncated: false,
        });
        state.apply_event(AgentEvent::TurnStarted { turn: 1 });
        state.turn.started = None;
        state.apply_event(AgentEvent::ReasoningDelta {
            text: "HIDDEN-REASONING-BOUNDARY".to_owned(),
        });
        state.apply_event(AgentEvent::TextDelta {
            text: "Streaming answer preface 漢字 🚀".to_owned(),
        });

        let script_source = (0..60)
            .map(|line| format!("const scriptLine{line} = 'SOURCE-MARKER';"))
            .collect::<Vec<_>>()
            .join("\n");
        state.transcript.entries.push(Entry::Tool {
            call_id: "call-script".to_owned(),
            name: dx_core::codemode::NAME.to_owned(),
            status: "ok".to_owned(),
            content: "script result".to_owned(),
            truncated: false,
            title: "codemode".to_owned(),
            preview: ToolPreview {
                text: String::new(),
                kind: PreviewKind::Code,
                language: Some("javascript".to_owned()),
                source: Some(script_source),
                nested: vec![PreviewNestedCall {
                    id: "nested-1".to_owned(),
                    tool: "read_file".to_owned(),
                    arguments: Some(r#"{"path":"src/ui.rs"}"#.to_owned()),
                    status: Some("ok".to_owned()),
                    content: "SAFE-NESTED-OUTPUT".to_owned(),
                    truncated: false,
                    progress: String::new(),
                }],
            },
            duration: None,
            placement: CardPlacement::INLINE,
            images: Vec::new(),
            facts: None,
        });

        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-read".to_owned(),
            tool: "read_file".to_owned(),
            arguments: serde_json::json!({ "path": "src/ui.rs" }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-read".to_owned(),
            tool: "read_file".to_owned(),
            status: ToolStatus::Ok,
            content: "SAFE-\u{1b}[31mRED\u{1b}[0m-\u{1b}]0;title\u{7}PLAIN".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-edit".to_owned(),
            tool: "edit_file".to_owned(),
            arguments: serde_json::json!({ "path": "src/ui.rs", "edits": [] }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-edit".to_owned(),
            tool: "edit_file".to_owned(),
            status: ToolStatus::Ok,
            content: "applied".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-run".to_owned(),
            tool: "read_file".to_owned(),
            arguments: serde_json::json!({ "path": "src/live.rs" }),
        });

        for (request_id, cost) in [("r1", Some("0.51")), ("r2", None)] {
            state.apply_event(AgentEvent::UsageRecorded {
                request_id: request_id.to_owned(),
                model: "vendor/model".to_owned(),
                agent: "root".to_owned(),
                kind: UsageKind::Turn,
                input_tokens: Some(1_000),
                output_tokens: Some(200),
                cost_usd: cost.map(str::to_owned),
                generation_id: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
            });
        }

        state.apply_event(AgentEvent::AgentSpawned {
            agent: "a1".to_owned(),
            role: "worker".to_owned(),
            isolation: "shared".to_owned(),
            worktree: None,
        });
        state.apply_event(AgentEvent::AgentFinished {
            agent: "a1".to_owned(),
            role: "worker".to_owned(),
            status: ChildStatus::Failed,
            summary: "failed".to_owned(),
            steps: 1,
            worktree: None,
            branch: None,
            elapsed_ms: 50,
        });
        let failure = format!(
            "provider request timed out while waiting for the model response {}DIAGNOSTIC-TAIL",
            "detail ".repeat(20)
        );
        state.apply_event(AgentEvent::MemberFailure {
            agent: "a1".to_owned(),
            turn: 1,
            message: failure.clone(),
            position: 0,
            launch: false,
        });
        state.apply_event(AgentEvent::TaskChanged {
            id: "#1".to_owned(),
            title: "Check footer".to_owned(),
            state: TaskState::InProgress,
            blocked: false,
        });
        state.apply_processes(Versioned::new(
            0,
            ProcessSnapshot::Loaded {
                processes: vec![ProcessView {
                    session_generation: 0,
                    name: None,
                    id: "process-1".to_owned(),
                    command: "sleep 30".to_owned(),
                    state: ProcessState::Running,
                    exit_code: None,
                    signal: None,
                    elapsed_ms: 2_000,
                    total_bytes: 12,
                    truncated: false,
                    output_incomplete: false,
                    cleanup_error: None,
                }],
            },
        ));
        state.apply_mcp(McpSnapshot::Ready {
            servers: vec![McpServerRow {
                name: "docs".to_owned(),
                state: McpLifecycle::Running,
                tools: vec!["lookup".to_owned()],
                detail: String::new(),
                generation: 1,
                actions: McpActions {
                    stop: true,
                    resume: false,
                },
            }],
        });

        // 120x40: mixed streaming turn, partial costs, hidden reasoning, draft.
        let mixed = assert_frame(&mut screen, &mut state, 120, 40, "mixed streaming turn");
        assert!(mixed.contains("check the footer"), "{mixed}");
        assert!(mixed.contains("Streaming answer preface"), "{mixed}");
        assert!(!mixed.contains("HIDDEN-REASONING-BOUNDARY"), "{mixed}");
        assert!(
            mixed.contains("Ran 1 script, read 1 file, edited 1 file"),
            "{mixed}"
        );
        assert!(mixed.contains("$0.51+"), "{mixed}");
        assert!(
            mixed.contains("🚀")
                && mixed.contains('漢')
                && mixed.contains('字')
                && mixed.contains("e\u{301}"),
            "{mixed}"
        );
        assert!(
            mixed.contains("@worker failed") && !mixed.contains("Agent a1"),
            "{mixed}"
        );
        assert!(!mixed.contains("DIAGNOSTI"), "{mixed}");

        // Clipboard drag over the user row.
        let user_row = (0..40)
            .find(|&y| row_text(screen.terminal.backend().buffer(), y).contains("check the footer"))
            .expect("user row");
        handle_mouse_with_commands(
            &mut state,
            mouse(MouseEventKind::Down(MouseButton::Left), 5, user_row),
            &screen.layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Drag(MouseButton::Left),
                5 + "check the footer".len() as u16,
                user_row,
            ),
            &screen.layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        handle_mouse_with_commands(
            &mut state,
            mouse(
                MouseEventKind::Up(MouseButton::Left),
                5 + "check the footer".len() as u16,
                user_row,
            ),
            &screen.layout,
            &commands,
            &mut |text| clipboard.enqueue(text),
        );
        assert_eq!(
            clipboard
                .copied
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .as_slice(),
            ["check the footer"]
        );
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.active_transcript().selection.is_none());

        // Tool focus via F2, draft untouched, then Esc returns to editing.
        press(&mut state, &commands, KeyCode::F(2));
        assert!(state.active_transcript().focus.is_some());
        let focused = assert_frame(&mut screen, &mut state, 120, 40, "tool focus");
        assert!(
            focused.contains("↑↓ move · enter toggle · esc back"),
            "{focused}"
        );
        assert_eq!(state.input(), draft);
        press(&mut state, &commands, KeyCode::Esc);
        assert!(state.active_transcript().focus.is_none());
        assert_eq!(state.input(), draft);
        let unfocused = assert_frame(&mut screen, &mut state, 120, 40, "focus exited");
        assert!(!unfocused.contains("↑↓ move"), "{unfocused}");

        // Open the mixed group, then its script call, source fold and nested row.
        let group = screen
            .layout
            .hits()
            .iter()
            .find(|hit| matches!(hit.row, RowKey::Group(_)))
            .cloned()
            .expect("group summary hit");
        click_at(
            &mut state,
            &screen.layout,
            &commands,
            &clipboard,
            group.rect.x + 2,
            group.rect.y,
        );
        let opened = assert_frame(&mut screen, &mut state, 120, 40, "group opened");
        assert!(opened.contains("Reading src/live.rs"), "{opened}");
        click_hit(
            &mut state,
            &screen.layout,
            &commands,
            &clipboard,
            &RowKey::Local(2),
        );
        let script_opened = assert_frame(&mut screen, &mut state, 120, 40, "script call opened");
        assert!(
            script_opened.contains("Script · JavaScript · 60 lines"),
            "{script_opened}"
        );
        click_hit(
            &mut state,
            &screen.layout,
            &commands,
            &clipboard,
            &RowKey::Source(Box::new(RowKey::Local(2))),
        );
        let source_open = assert_frame(&mut screen, &mut state, 120, 40, "script source opened");
        let source_lines = source_open
            .lines()
            .filter(|line| line.contains("SOURCE-MARKER"))
            .count();
        assert!(source_lines >= 1, "{source_open}");
        assert_eq!(
            source_open
                .matches("const scriptLine59 = 'SOURCE-MARKER';")
                .count(),
            1,
            "{source_open}"
        );
        click_hit(
            &mut state,
            &screen.layout,
            &commands,
            &clipboard,
            &RowKey::Nested(Box::new(RowKey::Local(2)), "nested-1".to_owned()),
        );
        let nested = assert_frame(&mut screen, &mut state, 120, 40, "nested call opened");
        assert!(nested.contains("SAFE-NESTED-OUTPUT"), "{nested}");
        assert_eq!(nested.matches("SAFE-NESTED-OUTPUT").count(), 1, "{nested}");

        // Inspect the read call: safe ANSI remains as text, never as controls.
        click_hit(
            &mut state,
            &screen.layout,
            &commands,
            &clipboard,
            &RowKey::CallId("call-read".to_owned()),
        );
        let safe = assert_frame(&mut screen, &mut state, 120, 40, "read call opened");
        assert!(safe.contains("SAFE-RED-PLAIN"), "{safe}");
        assert!(
            !safe.contains('\u{1b}'),
            "raw escape reached the screen: {safe}"
        );
        assert!(
            !safe.contains("]0;title"),
            "OSC payload reached the screen: {safe}"
        );

        // Navigate to the failed member and back to the root transcript.
        let agent = state.agents.views[0].clone();
        state.open_member(&agent);
        state.apply_event(UiControl::MemberHistory {
            agent: "a1".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![HistoryEntry::member_failure(failure)],
            usage: Vec::new(),
            context: Default::default(),
        });
        let member = assert_frame(&mut screen, &mut state, 120, 40, "failed member");
        assert!(member.contains("DIAGNOSTI"), "{member}");
        assert!(
            member.contains("failed") && !member.contains("@a1"),
            "{member}"
        );
        assert!(!member.contains("Streaming answer preface"), "{member}");
        assert_eq!(state.input(), draft);

        state.back(&commands);
        assert!(state.member.is_none());
        let root = assert_frame(&mut screen, &mut state, 120, 40, "root restored");
        assert!(root.contains("Streaming answer preface"), "{root}");
        assert_eq!(
            state
                .transcript
                .entries
                .iter()
                .filter(|entry| matches!(entry, Entry::User(text, _) if text == "check the footer"))
                .count(),
            1
        );

        // Command palette and every activity drawer.
        run_command(&mut state, &commands, "/help");
        assert!(state.help);
        let palette = assert_frame(&mut screen, &mut state, 120, 40, "palette");
        assert!(palette.contains("Commands"), "{palette}");
        assert_eq!(state.input(), draft);
        press(&mut state, &commands, KeyCode::Esc);
        assert!(!state.help);

        for (command, view, title, needle) in [
            ("/agents", DownView::Agents, "Subagents", "worker"),
            ("/process", DownView::Processes, "Processes", "sleep 30"),
            ("/tasks", DownView::Tasks, "Tasks", "Check footer"),
            ("/mcp", DownView::Mcp, "MCP servers", "docs"),
        ] {
            run_command(&mut state, &commands, command);
            assert!(
                state.activity.open && state.activity.view == view,
                "{command}"
            );
            let wide = assert_frame(&mut screen, &mut state, 120, 40, command);
            assert!(wide.contains(title), "{command}: {wide}");
            assert!(wide.contains(needle), "{command}: {wide}");
            assert_eq!(state.input(), draft);

            let narrow = assert_frame(&mut screen, &mut state, 80, 24, command);
            assert!(narrow.contains(title), "{command} at 80x24: {narrow}");
            assert!(narrow.contains(needle), "{command} at 80x24: {narrow}");

            if view == DownView::Mcp {
                press(&mut state, &commands, KeyCode::Enter);
                let detail = assert_frame(&mut screen, &mut state, 120, 40, "mcp details");
                assert!(detail.contains("Tools:"), "{detail}");
                assert!(detail.contains("lookup"), "{detail}");
                press(&mut state, &commands, KeyCode::Esc);
            }

            press(&mut state, &commands, KeyCode::Esc);
            assert!(!state.activity.shown(), "{command} did not close");
            let closed = assert_frame(&mut screen, &mut state, 80, 24, "drawer closed");
            assert!(!closed.contains(title), "{command} stayed visible");
            assert_eq!(state.input(), draft);
        }

        // Resize through the representative sizes.
        let medium = assert_frame(&mut screen, &mut state, 120, 40, "before resize");
        assert!(medium.contains("Streaming answer preface"), "{medium}");
        let medium = assert_frame(&mut screen, &mut state, 80, 24, "80x24");
        assert!(medium.contains("Streaming answer preface"), "{medium}");
        assert!(medium.contains("Coding ·"), "{medium}");
        let tiny = assert_frame(&mut screen, &mut state, 36, 12, "36x12");
        assert!(tiny.contains("Coding ·"), "{tiny}");
        assert!(state.transcript.area.height > 0, "{tiny}");
        assert_eq!(state.input(), draft);

        // Cancel the streaming turn at 80x24; partial work stays and no
        // synthetic cancellation line appears.
        let _ = assert_frame(&mut screen, &mut state, 80, 24, "back to 80x24");
        while received.try_recv().is_ok() {}
        if state.active_transcript().selection.is_some() {
            press(&mut state, &commands, KeyCode::Esc);
            assert_eq!(state.status, "selection cleared");
            assert!(received.try_recv().is_err());
        }
        press(&mut state, &commands, KeyCode::Esc);
        assert_eq!(state.status, "cancelling…");
        assert!(matches!(received.try_recv(), Ok(TuiCommand::Cancel)));
        state.apply_event(AgentEvent::TurnFinished {
            turn: 1,
            reason: TurnFinishReason::Cancelled,
        });
        assert!(!state.busy);
        assert_eq!(state.input(), draft);
        state.active_transcript_mut().open_rows.clear();
        state.active_transcript_mut().closed_groups.clear();
        let cancelled = assert_frame(&mut screen, &mut state, 80, 24, "cancelled");
        assert_eq!(
            cancelled.matches("Streaming answer preface").count(),
            1,
            "{cancelled}"
        );
        assert!(
            cancelled.contains("✓ Ran 1 script, read 1 file, edited 1 file"),
            "{cancelled}"
        );
        assert!(
            !cancelled.contains("cancelled while waiting for the model"),
            "{cancelled}"
        );
        assert!(!cancelled.contains("turn cancelled"), "{cancelled}");
    }

    #[test]
    fn palette_skill_click_activates_invocation() {
        let clipboard = RecordingClipboard::default();
        let (mut state, commands, mut received) = palette_state("");
        load_skills(&mut state, vec![skill("review", "Review a change.", None)]);
        type_text(&mut state, &commands, "skill");
        let (rows, layout) = draw_screen(&mut state, 100, 30);
        let y = row_in_screen(&rows, "/skill:review");
        send_click(&mut state, &layout, &clipboard, 50, y);
        assert!(!state.help, "the palette closed");
        assert!(clipboard.copied.lock().unwrap().is_empty());
        assert!(state.busy, "the root skill started its idle turn");
        assert!(matches!(
            received.try_recv(),
            Ok(TuiCommand::ActivateSkill { invocation, delivery, .. })
                if invocation == dx_core::event::SkillInvocation::new("review", None)
                    && delivery == dx_session::runtime::SkillDelivery::Enter
        ));
    }
}
