//! Transcript mouse handling: scrolling, click-drag selection, and copying.

use ratatui::crossterm::event::{MouseButton, MouseEvent, MouseEventKind};

use crate::state::AppState;
use crate::ui::TranscriptLayout;

const MOUSE_SCROLL_STEP: usize = 3;

/// Double-click window for selecting a word.
const DOUBLE_CLICK_MS: u64 = 400;

pub(super) fn handle_mouse(
    state: &mut AppState,
    mouse: MouseEvent,
    layout: &TranscriptLayout,
    enqueue: &mut dyn FnMut(String),
) {
    // The layout is the session transcript's; a member's own layout is cached
    // with its view, so it is taken out for the call and put back after.
    match state.member.as_mut() {
        Some(member) => {
            let member_layout = std::mem::take(&mut member.layout);

            handle_active_view(state, mouse, &member_layout, enqueue);

            if let Some(member) = state.member.as_mut() {
                member.layout = member_layout;
            }
        }
        None => handle_active_view(state, mouse, layout, enqueue),
    }
}

/// Scroll, select, and copy in whichever transcript is on screen.
fn handle_active_view(
    state: &mut AppState,
    mouse: MouseEvent,
    layout: &TranscriptLayout,
    enqueue: &mut dyn FnMut(String),
) {
    if state.catalog.picker.is_some()
        || state.sessions.picker.is_some()
        || state.reasoning.picker.is_some()
        || state.overlays.question.is_some()
    {
        return;
    }

    match mouse.kind {
        // A drawer on screen owns the wheel over its own rows: scrolling the
        // transcript behind a panel the pointer is over is never what the user
        // meant. Anywhere else the wheel stays with the transcript.
        MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            if state.board.shown()
                && state.board.area.is_some_and(|area| {
                    area.contains(ratatui::layout::Position::new(mouse.column, mouse.row))
                }) =>
        {
            crate::board::Board::wheel(state, mouse.kind == MouseEventKind::ScrollUp);
        }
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
        }
        MouseEventKind::Drag(MouseButton::Left) if !state.active_transcript().jump_mouse_down => {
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

            if jump_pressed {
                return;
            }
            let Some(mut selection) = state.active_transcript().selection else {
                return;
            };

            selection.dragging = false;
            state.active_transcript_mut().selection = Some(selection);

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
    let chars = text.chars().collect::<Vec<_>>();
    let column = column.min(chars.len());
    let mut start = column;
    let mut end = column;

    while start > 0 && !chars[start - 1].is_whitespace() {
        start -= 1;
    }

    while end < chars.len() && !chars[end].is_whitespace() {
        end += 1;
    }

    (
        crate::state::Point::new(line, start),
        crate::state::Point::new(line, end),
    )
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::{
        KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
    };
    use ratatui::layout::Rect;
    use tokio::sync::mpsc;

    use super::handle_mouse;
    use crate::run::commands::run_command;
    use crate::run::test_support::{press, state};
    use crate::state::{AppState, Entry};
    use dx_core::event::AgentEvent;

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
        let (commands, mut sent) = mpsc::unbounded_channel();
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
            let view = member.view(theme, show_reasoning, &session_id, spinner_phase);

            layout.sync(&view, 40);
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

        let (commands, mut received) = mpsc::unbounded_channel();

        press(&mut state, &commands, KeyCode::Esc);

        assert!(state.transcript.selection.is_none());
        assert!(received.try_recv().is_err(), "a selection is not a cancel");
    }
}
