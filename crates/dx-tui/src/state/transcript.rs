use ratatui::layout::Rect;

use super::{AppState, Entry};

/// One cell in the rendered transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Point {
    pub line: usize,
    pub column: usize,
}

impl Point {
    pub fn new(line: usize, column: usize) -> Self {
        Self { line, column }
    }
}

impl PartialOrd for Point {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Point {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.line
            .cmp(&other.line)
            .then_with(|| self.column.cmp(&other.column))
    }
}

/// An in-app drag selection over rendered transcript lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Selection {
    pub anchor: Point,
    pub focus: Point,
    pub dragging: bool,
    /// Arrival time of the last click, for double-click detection.
    pub click_ms: u64,
    pub clicks: u8,
}

impl Selection {
    /// Anchor and focus in reading order.
    pub fn ordered(&self) -> (Point, Point) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    /// A selection that covers no text.
    pub fn is_empty(&self) -> bool {
        self.anchor == self.focus
    }
}

/// The entry list, its scroll and selection, and the geometry the renderer
/// publishes so mouse positions map back to transcript lines.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    pub entries: Vec<Entry>,
    /// Revision of the complete entry list. Appending is detected by length;
    /// replacing history increments this counter.
    pub(crate) generation: u64,
    /// Lines between the bottom of the transcript and the viewport.
    pub scroll: usize,
    pub(crate) detached_at_tail: bool,
    /// Largest useful value for [`Transcript::scroll`], set by the renderer.
    pub max_scroll: usize,
    /// Interior height of the viewport, set by the renderer.
    pub height: usize,
    /// Screen area of the transcript, set by the renderer.
    pub area: Rect,
    /// First rendered line of the transcript, set by the renderer.
    pub start: usize,
    /// Mouse drag selection over the transcript.
    pub(crate) selection: Option<Selection>,
    pub(crate) jump_area: Rect,
    pub(crate) jump_mouse_down: bool,
    /// Tool outputs are collapsed by default; `ctrl+o` shows every line.
    pub expanded: bool,
}

impl AppState {
    /// Append one informational line and scroll to it.
    pub fn push_info(&mut self, text: impl Into<String>) {
        self.transcript.entries.push(Entry::Info(text.into()));
        self.transcript.generation = self.transcript.generation.wrapping_add(1);
        self.jump_to_latest();
    }

    /// Show or hide full tool output.
    ///
    /// The renderer rebuilds only tool entries when this flips, so a toggle
    /// never re-parses a long transcript.
    pub fn toggle_expanded(&mut self) {
        self.transcript.expanded = !self.transcript.expanded;
    }

    /// One transcript viewport, with a minimum step for tiny terminals.
    pub fn page_step(&self) -> usize {
        self.transcript.height.max(1)
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.transcript.scroll = self
            .transcript
            .scroll
            .saturating_add(lines)
            .min(self.transcript.max_scroll);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.transcript.scroll = self
            .transcript
            .scroll
            .min(self.transcript.max_scroll)
            .saturating_sub(lines);

        if self.transcript.scroll == 0 {
            self.jump_to_latest();
        }
    }

    pub(crate) fn jump_to_latest(&mut self) {
        self.transcript.scroll = 0;
        self.transcript.detached_at_tail = false;
    }

    pub(crate) fn detached(&self) -> bool {
        self.transcript.scroll > 0 || self.transcript.detached_at_tail
    }

    /// Revision of the complete entry list. Appending is detected by length;
    /// replacing history increments this counter.
    pub fn entries_generation(&self) -> u64 {
        self.transcript.generation
    }
}
