use std::time::Instant;

use ratatui::layout::Rect;

use crate::theme::Theme;

use super::{AppState, Entry, Streams, ToolRuns};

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
    /// Entries rewritten in place since the layout last rebuilt them. Rebuilding
    /// the whole transcript would re-render every markdown block and tool body
    /// for one card that changed.
    pub(crate) dirty_entries: std::collections::BTreeSet<usize>,
    /// Revision of [`Self::dirty_entries`], so a layout can tell it has already
    /// rebuilt them.
    pub(crate) dirty_generation: u64,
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

impl Transcript {
    /// Follow the tail again, so new content stays on screen.
    pub(crate) fn jump_to_latest(&mut self) {
        self.scroll = 0;
        self.detached_at_tail = false;
    }

    /// Mark one entry rewritten in place, so a layout rebuilds that entry alone.
    ///
    /// An append is already detected by length, and bumping the whole-transcript
    /// revision instead would lay out every markdown block and tool body again.
    pub(crate) fn mark_entry(&mut self, index: usize) {
        self.dirty_entries.insert(index);
        self.dirty_generation = self.dirty_generation.wrapping_add(1);
    }

    /// Whether the view is not following the tail.
    pub(crate) fn detached(&self) -> bool {
        self.scroll > 0 || self.detached_at_tail
    }

    /// Scroll up one page, with a minimum step for tiny terminals.
    pub(crate) fn page_step(&self) -> usize {
        self.height.max(1)
    }

    pub(crate) fn scroll_up(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_add(lines).min(self.max_scroll);
    }

    pub(crate) fn scroll_down(&mut self, lines: usize) {
        self.scroll = self.scroll.min(self.max_scroll).saturating_sub(lines);

        if self.scroll == 0 {
            self.jump_to_latest();
        }
    }
}

impl AppState {
    /// The transcript on screen: the member's conversation while one is open,
    /// the session's own otherwise.
    pub fn active_transcript(&self) -> &Transcript {
        match &self.member {
            Some(member) => &member.transcript,
            None => &self.transcript,
        }
    }

    pub fn active_transcript_mut(&mut self) -> &mut Transcript {
        match &mut self.member {
            Some(member) => &mut member.transcript,
            None => &mut self.transcript,
        }
    }

    /// Append one informational line and scroll to it.
    ///
    /// The line belongs to the session's transcript, so that is the one that
    /// follows it: a member on screen keeps the reading position the user left.
    pub fn push_info(&mut self, text: impl Into<String>) {
        self.transcript.entries.push(Entry::Info(text.into()));
        self.transcript.jump_to_latest();
    }

    /// Mark one committed entry rewritten in place.
    ///
    /// The layout rebuilds that entry alone: an append is already detected by
    /// length, and bumping the whole-transcript revision instead would lay out
    /// every markdown block and tool body again.
    pub(crate) fn touch_entry(&mut self, index: usize) {
        self.transcript.mark_entry(index);
    }

    /// Show or hide full tool output in the transcript on screen.
    ///
    /// The renderer rebuilds only tool entries when this flips, so a toggle
    /// never re-parses a long transcript.
    pub fn toggle_expanded(&mut self) {
        let expanded = self.active_transcript().expanded;
        self.active_transcript_mut().expanded = !expanded;
    }

    /// One transcript viewport, with a minimum step for tiny terminals.
    pub fn page_step(&self) -> usize {
        self.active_transcript().page_step()
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.active_transcript_mut().scroll_up(lines);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        self.active_transcript_mut().scroll_down(lines);
    }

    pub(crate) fn jump_to_latest(&mut self) {
        self.active_transcript_mut().jump_to_latest();
    }

    /// The clock the spinner glyph follows: the root's own turn while it runs,
    /// the viewed member's work otherwise.
    ///
    /// A member is watched at an idle prompt as often as mid-turn, and its live
    /// tool cards have to keep moving then: the run loop advances the frame from
    /// this clock.
    pub(crate) fn spinner_anchor(&self) -> Option<Instant> {
        self.turn
            .started
            .or_else(|| self.member.as_ref().and_then(|member| member.working_since))
    }

    pub(crate) fn detached(&self) -> bool {
        self.active_transcript().detached()
    }

    /// Revision of the complete entry list. Appending is detected by length;
    /// replacing history increments this counter.
    pub fn entries_generation(&self) -> u64 {
        self.transcript.generation
    }
}

/// One transcript's render inputs: the entries, the calls still running in it,
/// and the streams that feed its live blocks.
///
/// The session's own transcript and a member's are different entry lists, but
/// they draw through the same renderer and cache, so both hand it this shape.
pub struct TranscriptView<'a> {
    /// The entry list, its scroll and selection, and the geometry it publishes.
    pub transcript: &'a mut Transcript,
    /// Tool calls that have started and not finished in this view.
    pub tools: &'a ToolRuns,
    /// Assistant text and reasoning still arriving.
    pub streams: &'a Streams,
    /// The turn this view draws as in flight, if it tracks one.
    pub busy: Option<BusyTurn>,
    pub show_reasoning: bool,
    pub theme: Theme,
    /// The session that owns the journal and the cached image previews.
    pub session_id: &'a str,
    pub spinner_phase: usize,
    /// Entry the rewind highlight is on, when rewind selection is open.
    pub highlighted: Option<usize>,
}

/// The turn a view draws as in flight, below its committed entries.
#[derive(Debug, Clone, Copy)]
pub struct BusyTurn {
    pub started: Option<Instant>,
    /// Chooses the verb, so it does not change on every frame.
    pub seed: u64,
}

impl AppState {
    /// The session transcript's render inputs.
    pub fn view(&mut self) -> TranscriptView<'_> {
        let busy = self.busy.then_some(BusyTurn {
            started: self.turn.started,
            seed: self.turn.seed,
        });
        let highlighted = self.rewind_highlight();

        TranscriptView {
            transcript: &mut self.transcript,
            tools: &self.tools,
            streams: &self.streams,
            busy,
            show_reasoning: self.reasoning.show_reasoning,
            theme: self.theme,
            session_id: &self.header.session_id,
            spinner_phase: self.turn.spinner_phase,
            highlighted,
        }
    }
}
