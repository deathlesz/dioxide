//! Transcript rendering: committed entries, live blocks, and the cached
//! layout that places them.

pub mod ansi;
pub mod details;
pub(crate) mod groups;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;

use dx_core::policy::Mode;
use dx_core::subagent::ChildStatus;

use crate::images::{ImagePreviews, PreviewKey, PreviewOutcome};
use crate::markdown::StreamRow;
use crate::state::{BusyTurn, CardPlacement, Entry, Point, RowKey, TranscriptView};
use crate::theme::Theme;
use crate::ui::{character_width, elide};

use ansi::AnsiCache;
use details::{DetailCtx, ToolCall};

use groups::{CallKey, GroupKey, GroupMember, MemberHandle, MemberReport, MemberState, ToolGroup};

/// Mark the focused row with the mode accent and a raised band.
fn mark_focus_row(mut line: Line<'static>, theme: &Theme, accent: Color) -> Line<'static> {
    let base = Style::default()
        .bg(theme.element)
        .add_modifier(Modifier::BOLD);
    for span in &mut line.spans {
        span.style = span.style.patch(base);
    }
    for span in &mut line.spans {
        if span.content.starts_with(' ') {
            let content = span.content.to_string();
            span.content = content[1..].to_string().into();
            break;
        }
    }
    line.spans.insert(
        0,
        Span::styled("▌", Style::default().fg(accent).patch(base)),
    );
    line
}

/// One clipped interactive row rectangle published by a rendered frame.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowHit {
    pub row: RowKey,
    /// Absolute rendered transcript line (viewport-relative through `rect`).
    pub line: usize,
    /// Clipped cell rectangle in screen coordinates.
    pub rect: Rect,
}

impl RowHit {
    pub fn contains(&self, column: u16, row: u16) -> bool {
        self.rect
            .contains(ratatui::layout::Position::new(column, row))
    }
}

/// Press state captured between a mouse down and its matching release.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowPress {
    pub row: RowKey,
    pub view: crate::state::ViewKey,
    pub revision: u64,
    pub generation: u64,
    pub rect: Rect,
    pub position: (u16, u16),
}

/// A clickable sub-row span such as an inline `@name` mention.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MentionSpan {
    pub row: RowKey,
    /// Cell columns inside the rendered line, including the gutter.
    pub columns: std::ops::Range<usize>,
}

/// Reading state saved when focus mode starts and restored when it ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FocusRestore {
    pub follow: bool,
    pub scroll: usize,
    pub detached_at_tail: bool,
}

fn nearest_hit_target(hits: &[RowHit], line: Option<usize>) -> Option<RowKey> {
    hits.iter()
        .min_by_key(|hit| line.map_or(0, |line| line.abs_diff(hit.line)))
        .map(|hit| hit.row.clone())
}

pub(crate) fn render_transcript(
    frame: &mut Frame,
    area: Rect,
    view: &mut TranscriptView<'_>,
    layout: &mut TranscriptLayout,
) {
    view.transcript.area = area;
    if area.height == 0 || area.width == 0 {
        let empty = layout.publish_hits(
            view.view.clone(),
            0,
            0,
            Rect::default(),
            view.transcript.hit_revision,
        );
        view.transcript.hits = empty;
        view.transcript.hit_view = Some(view.view.clone());
        view.transcript.hit_revision = layout.hit_revision();
        view.transcript.default_focus = None;

        return;
    }

    let previous = layout.previous_total();
    let previous_height = view.transcript.height;
    let pending = view
        .transcript
        .pending_anchor_ready
        .then(|| view.transcript.pending_anchor.clone())
        .flatten();
    // Capture the block under the top row before the layout changes, so a
    // toggle that removes or adds rows keeps that text in place.
    let anchor = if pending.is_some() {
        None
    } else if view.transcript.detached_at_tail && view.transcript.scroll == 0 {
        layout.retained_anchor.take()
    } else if view.transcript.scroll > 0 {
        let top = previous.saturating_sub(view.transcript.scroll.saturating_add(previous_height));

        layout.anchor_at(top)
    } else {
        None
    };

    layout.sync(view, area.width as usize);
    // Every entry the layout was told about is now rebuilt, so the work set is
    // retired here: left to grow, the next rewrite would lay out every card any
    // rewrite ever touched.
    view.transcript.dirty_entries.clear();

    let total = layout.total_lines();
    let height = area.height as usize;
    let max_scroll = total.saturating_sub(height);

    view.transcript.height = height;
    view.transcript.max_scroll = max_scroll;

    let mut restored_from_memory = false;
    if let Some((key, offset)) = pending
        && let Some(line) = layout.line_of_row_anchor(&key, offset)
    {
        let scroll = total
            .saturating_sub(line.saturating_add(height))
            .min(max_scroll);
        view.transcript.scroll = scroll;
        view.transcript.detached_at_tail = scroll == 0;
        view.transcript.pending_anchor = None;
        view.transcript.pending_anchor_ready = false;
        layout.retained_anchor = if scroll == 0 {
            layout.anchor_at(line)
        } else {
            None
        };
        restored_from_memory = true;
    }

    // While the user is scrolled up, keep the anchored row at the top as lines
    // arrive or a display toggle changes the transcript height. Following the
    // tail (`scroll == 0`) keeps tracking new content.
    if restored_from_memory {
        // The memory anchor already fixed this frame's reading position.
    } else if view.transcript.detached() {
        let moved = anchor
            .as_ref()
            .and_then(|anchor| layout.line_of_anchor(anchor))
            .map(|line| total.saturating_sub(line.saturating_add(height)))
            .unwrap_or_else(|| {
                view.transcript
                    .scroll
                    .saturating_add(total.saturating_sub(previous))
            });

        view.transcript.scroll = moved.min(max_scroll);
        view.transcript.detached_at_tail = view.transcript.scroll == 0 && anchor.is_some();
        layout.retained_anchor = if view.transcript.detached_at_tail {
            anchor
        } else {
            None
        };
    } else {
        layout.retained_anchor = None;
        view.transcript.jump_to_latest();
    }

    layout.record_total(total);

    let mut end = total - view.transcript.scroll;
    // A one-row viewport should show the card, not only its bottom padding.
    if height == 1
        && end > 1
        && !view.transcript.detached()
        && layout.tail_has_band()
        && layout.line_text(end - 1).is_some_and(|text| {
            text.trim_matches(|ch: char| ch.is_whitespace() || ch == '┃')
                .is_empty()
        })
    {
        end -= 1;
    }

    let start = end.saturating_sub(height);

    // While rewind selection is open, the highlighted prompt has to be on
    // screen: walking older prompts moves the viewport with it.
    if let Some(entry) = view.highlighted
        && let Some((first, last)) = layout.entry_line_range(entry)
        && (first < start || last >= end)
    {
        let scroll = if last < start {
            total.saturating_sub(last.saturating_add(1))
        } else {
            total.saturating_sub(first.saturating_add(height))
        };

        view.transcript.scroll = scroll.min(max_scroll);
        end = total - view.transcript.scroll;
    }

    if let Some(focus) = view.transcript.focus.clone()
        && let Some(line) = layout.line_of_row_anchor(&focus, 0)
    {
        let visible_start = end.saturating_sub(height);
        if line < visible_start || line >= end {
            let scroll = if line < visible_start {
                total.saturating_sub(line.saturating_add(height))
            } else {
                total.saturating_sub(line.saturating_add(1))
            };
            view.transcript.scroll = scroll.min(max_scroll);
            view.transcript.detached_at_tail = false;
            end = total - view.transcript.scroll;
        }
    }

    let mut start = end.saturating_sub(height);
    let mut published = layout.publish_hits(
        view.view.clone(),
        start,
        end,
        area,
        view.transcript.hit_revision,
    );
    let default_focus = layout.default_focus_target(start, end);
    view.transcript.hits = published.clone();
    view.transcript.hit_view = Some(view.view.clone());
    view.transcript.hit_revision = layout.hit_revision();
    view.transcript.default_focus = default_focus;

    if view.loading {
        // While a member's history is still loading the transcript is
        // intentionally empty; keep restored focus and its line untouched so
        // the missing-row fallback only runs once history has arrived.
    } else if let Some(focus) = view.transcript.focus.clone() {
        if published.iter().any(|hit| hit.row == focus) {
            view.transcript.focus_line = published
                .iter()
                .find(|hit| hit.row == focus)
                .map(|hit| hit.line);
        } else {
            let old_line = view.transcript.focus_line;
            let anchor_line = layout.line_of_row_anchor(&focus, 0);
            let candidate = anchor_line
                .and_then(|line| layout.focus_key_at_line(line))
                .filter(|key| published.iter().any(|hit| &hit.row == key));

            if let Some(candidate) = candidate {
                view.transcript.focus_line = published
                    .iter()
                    .find(|hit| hit.row == candidate)
                    .map(|hit| hit.line);
                view.transcript.focus = Some(candidate);
            } else if let Some(line) = anchor_line {
                // The focused logical row is still laid out even though it has
                // no clickable action (a restored non-tool row keeps its key).
                view.transcript.focus_line = Some(line);
            } else if let Some(candidate) = nearest_hit_target(&published, old_line) {
                view.transcript.focus_line = published
                    .iter()
                    .find(|hit| hit.row == candidate)
                    .map(|hit| hit.line);
                view.transcript.focus = Some(candidate);
            } else {
                view.transcript.exit_focus();
                let restored_end = total - view.transcript.scroll;
                let restored_start = restored_end.saturating_sub(height);
                if restored_start != start || restored_end != end {
                    end = restored_end;
                    start = restored_start;
                    published = layout.publish_hits(
                        view.view.clone(),
                        start,
                        end,
                        area,
                        view.transcript.hit_revision,
                    );
                    let default_focus = layout.default_focus_target(start, end);
                    view.transcript.hits = published.clone();
                    view.transcript.hit_view = Some(view.view.clone());
                    view.transcript.hit_revision = layout.hit_revision();
                    view.transcript.default_focus = default_focus;
                }
            }
        }
    } else {
        view.transcript.focus_line = None;
    }

    let (mut lines, bands): (Vec<_>, Vec<_>) = layout.visible_lines(start, end).into_iter().unzip();

    if let Some(focus_line) = view
        .transcript
        .focus_line
        .filter(|line| *line >= start && *line < end)
        && let Some(line) = lines.get_mut(focus_line - start)
    {
        let previous = std::mem::take(line);
        *line = mark_focus_row(previous, &view.theme, view.focus_accent);
    }

    view.transcript.start = start;
    view.transcript.top_anchor = layout.row_anchor_at(start);

    frame.render_widget(
        Paragraph::new(lines),
        Rect {
            width: area.width.saturating_sub(TRANSCRIPT_RIGHT_INSET),
            ..area
        },
    );

    // Preview pixels are drawn over their reserved blank rows. The cached
    // protocol already has the target cell size; a viewport edge clips it.
    for placement in &layout.image_placements {
        let Some(image_start) = layout.image_start(placement) else {
            continue;
        };
        let image_end = image_start.saturating_add(placement.rows as usize);

        if image_start >= end || image_end <= start {
            continue;
        }

        let visible_start = image_start.max(start);
        let visible_end = image_end.min(end);
        let height = (visible_end - visible_start) as u16;
        let indent = layout.group_child_indent_at(image_start) as u16;
        let left = CONTENT_GUTTER as u16 + indent;
        let width = placement
            .columns
            .min(area.width.saturating_sub(left + TRANSCRIPT_RIGHT_INSET));

        if height == 0 || width == 0 {
            continue;
        }

        let Some(PreviewOutcome::Ready { protocol, .. }) = layout.previews.outcome(&placement.key)
        else {
            continue;
        };

        // The image starts at the content column, shifted with the child rows
        // when it belongs to an open multi-call group.
        let rect = Rect::new(
            area.x + left,
            area.y + (visible_start - start) as u16,
            width,
            height,
        );

        frame.render_widget(
            ratatui_image::Image::new(protocol).allow_clipping(true),
            rect,
        );
    }

    let selected = view
        .transcript
        .selection
        .map(|selection| selection.ordered());
    let highlighted = view
        .highlighted
        .and_then(|entry| layout.entry_line_range(entry));

    // Paint inset message and tool bands after the text so both styled and
    // padding cells share the color, then reverse the selection on top.
    for (offset, band) in bands.into_iter().enumerate() {
        let y = area.y + offset as u16;
        let line_index = start + offset;

        if let Some(bg) = band {
            let left = area.x.saturating_add(CARD_GUTTER.len() as u16);
            for x in left..area.right().saturating_sub(TRANSCRIPT_RIGHT_INSET) {
                if let Some(cell) = frame.buffer_mut().cell_mut((x, y))
                    && (cell.bg == Color::Reset || Some(cell.bg) == view.theme.bg)
                {
                    cell.set_bg(bg);
                }
            }
        }

        if let Some((from, to)) = selected
            && line_index >= from.line
            && line_index <= to.line
        {
            let width = area.width as usize;
            let begin = if line_index == from.line {
                from.column
            } else {
                0
            };
            let finish = if line_index == to.line {
                to.column
            } else {
                width
            };

            for column in begin.min(width)..finish.min(width) {
                if let Some(cell) = frame.buffer_mut().cell_mut((area.x + column as u16, y)) {
                    cell.modifier |= Modifier::REVERSED;
                }
            }
        }

        if let Some((first, last)) = highlighted
            && (first..=last).contains(&line_index)
        {
            paint_rewind_highlight(frame, area, y, view.theme.accent);
        }
    }
}

/// Gutter glyph marking the rewind target on its first rendered row.
const REWIND_MARKER: &str = "▸";

/// Mark one row of the highlighted rewind target: a gutter glyph in the accent
/// color over a reversed band, so the row reads as selected against both the
/// plain transcript and a card's raised band.
fn paint_rewind_highlight(frame: &mut Frame, area: Rect, y: u16, accent: Color) {
    for x in area.x..area.right() {
        if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
            cell.modifier |= Modifier::REVERSED;
        }
    }

    for (offset, glyph) in REWIND_MARKER.chars().enumerate() {
        let x = area.x.saturating_add(offset as u16);
        if x >= area.right() {
            break;
        }
        if let Some(cell) = frame.buffer_mut().cell_mut((x, y)) {
            cell.set_char(glyph);
            cell.set_fg(accent);
            cell.modifier |= Modifier::BOLD;
        }
    }
}

/// Tagline shown in the two-row startup banner on fresh sessions.
pub const BANNER_DESCRIPTION: &str = "Breathe out code.";

#[derive(Debug, Default)]
pub(crate) struct EntryLayout {
    lines: Vec<Line<'static>>,
    bands: Vec<Option<Color>>,
    /// Columns of leading gutter that are not transcript text.
    gutter: usize,
    /// Interactive row action key for each line, separate from decoration.
    actions: Vec<Option<RowKey>>,
    /// Clickable mentions per line, resolved before the row action.
    mentions: Vec<Vec<MentionSpan>>,
}

/// One image reserved inside the committed transcript.
#[derive(Debug, Clone)]
struct ImagePlacement {
    /// Index of the entry that owns the image, in commit order.
    entry: usize,
    /// Row offset inside that entry's rendered lines.
    offset: usize,
    columns: u16,
    rows: u16,
    key: PreviewKey,
}

/// Identity of one block that is still growing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum LiveKey {
    Busy,
    Reasoning,
    Assistant,
    Tool(CallKey),
}

/// One rendered block that is not committed to the transcript yet.
#[derive(Debug)]
struct LiveBlock {
    /// Detail header rows, or all rows of a collapsed summary.
    lines: Vec<Line<'static>>,
    bands: Vec<Option<Color>>,
    actions: Vec<Option<RowKey>>,
    mentions: Vec<Vec<MentionSpan>>,
    gutter: usize,
    /// Cached detail body under the header, reused across spinner/elapsed ticks.
    body: Option<Arc<LiveDetailBody>>,
    generation: u64,
    width: usize,
    elapsed_seconds: u64,
    spinner_phase: usize,
    detail_open: bool,
}

/// Layout inputs for a cached live detail body. Spinner phase and elapsed time
/// are deliberately absent: the header rebuilds on every clock tick, while
/// running nested rows in the cached body keep the frame from when it was
/// built.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DetailBodyKey {
    generation: u64,
    width: usize,
    theme: Theme,
    expanded: bool,
    open_revision: u64,
}

#[derive(Debug)]
struct LiveDetailBody {
    layout: EntryLayout,
    key: DetailBodyKey,
    content: Arc<str>,
}

struct PreviousLiveBlock {
    body: Option<Arc<LiveDetailBody>>,
    body_key: Option<DetailBodyKey>,
    generation: u64,
    width: usize,
    detail_open: bool,
    elapsed_seconds: u64,
    spinner_phase: usize,
    header_rows: usize,
}

impl LiveBlock {
    fn row_count(&self) -> usize {
        self.lines.len() + self.body.as_ref().map_or(0, |body| body.layout.lines.len())
    }

    fn line(&self, offset: usize) -> Option<&Line<'static>> {
        if offset < self.lines.len() {
            return self.lines.get(offset);
        }
        self.body
            .as_ref()?
            .layout
            .lines
            .get(offset - self.lines.len())
    }

    fn band(&self, offset: usize) -> Option<Color> {
        if offset < self.lines.len() {
            return self.bands.get(offset).copied().flatten();
        }
        self.body
            .as_ref()?
            .layout
            .bands
            .get(offset - self.lines.len())
            .copied()
            .flatten()
    }

    fn action(&self, offset: usize) -> Option<&RowKey> {
        if offset < self.lines.len() {
            return self.actions.get(offset).and_then(Option::as_ref);
        }
        self.body
            .as_ref()?
            .layout
            .actions
            .get(offset - self.lines.len())
            .and_then(Option::as_ref)
    }

    fn mentions(&self, offset: usize) -> &[MentionSpan] {
        let row_mentions = if offset < self.lines.len() {
            self.mentions.get(offset)
        } else {
            self.body
                .as_ref()
                .and_then(|body| body.layout.mentions.get(offset - self.lines.len()))
        };
        row_mentions.map_or(&[], Vec::as_slice)
    }

    fn has_actions(&self) -> bool {
        self.actions.iter().any(Option::is_some)
            || self
                .body
                .as_ref()
                .is_some_and(|body| body.layout.actions.iter().any(Option::is_some))
    }
}

/// A member row's current placement within its segment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OwnerSlot {
    segment: usize,
    /// First rendered row of the owner inside the segment.
    row: usize,
    /// Number of rows this owner contributes inside the segment.
    rows: usize,
    /// Whether the owner exposes its detail rows (open and not folded).
    open: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DetailOwner {
    Entry(usize),
    Live(LiveKey),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DetailSection {
    Layout,
    Header,
    Body,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct DetailTarget {
    owner: DetailOwner,
    section: DetailSection,
    row: usize,
}

#[derive(Default)]
struct GroupSlotUpdates {
    entries: Vec<(usize, OwnerSlot)>,
    live: Vec<(usize, OwnerSlot)>,
}

/// One live block placed in the transcript.
///
/// A tool card carries the dispatch position of its call; the reasoning and
/// assistant streams have none and always follow the committed transcript.
#[derive(Debug)]
struct LiveSpan {
    key: LiveKey,
    placement: Option<crate::state::CardPlacement>,
    /// Stable call identity when this span is a top-level tool run.
    call: Option<CallKey>,
    rows: usize,
    /// First line of the span, including its separator.
    start: usize,
    /// Whether a blank separator precedes the span.
    gap: bool,
}

/// What one segment of the display order renders.
#[derive(Debug, Clone, Copy)]
enum SegmentKind {
    Entry(usize),
    Live(usize),
    Group(usize),
}

/// One block in display order: a committed entry or a live span.
#[derive(Debug, Clone, Copy)]
struct Segment {
    kind: SegmentKind,
    /// First line of the segment, including its separator.
    start: usize,
    gap: bool,
    rows: usize,
}

impl Segment {
    fn end(&self) -> usize {
        self.start + usize::from(self.gap) + self.rows
    }

    fn content_start(&self) -> usize {
        self.start + usize::from(self.gap)
    }
}

/// What a rendered line index resolves to.
#[derive(Debug, Clone, Copy)]
enum ResolvedLine {
    Blank,
    Entry { index: usize, offset: usize },
    Live { index: usize, offset: usize },
    Group { index: usize, offset: usize },
}

/// A stable point in the transcript, used to keep the viewport in place while
/// the transcript grows or a display toggle changes its height.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Anchor {
    Entry { index: usize, offset: usize },
    Live { key: LiveKey, offset: usize },
    Row { key: RowKey, offset: usize },
}

/// The shape of one live span, as far as the display index is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SpanShape {
    key: LiveKey,
    placement: Option<CardPlacement>,
    call: Option<CallKey>,
    rows: usize,
}

/// One slot in the dispatch-ordered display plan.
#[derive(Debug, Clone, Copy)]
enum Slot {
    Entry(usize),
    Live(usize),
}

/// One item in the final segment order after grouping.
#[derive(Debug, Clone, Copy)]
enum PlanItem {
    Group(usize),
    Entry(usize),
    Live(usize),
}

/// One group collected before its aggregate is refreshed.
#[derive(Debug)]
struct PendingGroup {
    key: GroupKey,
    members: Vec<GroupMember>,
}

/// One growing markdown block, rendered incrementally while text arrives.
#[derive(Debug)]
struct StreamingBlock {
    renderer: crate::markdown::StreamingRenderer,
    generation: u64,
    width: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct HitSignature {
    view: crate::state::ViewKey,
    entries_revision: u64,
    index_entries_revision: u64,
    total: usize,
    start: usize,
    end: usize,
    area: Rect,
}

#[derive(Clone, Debug)]
struct RowAnchorCache {
    key: RowKey,
    offset: usize,
    revision: u64,
    line: Option<usize>,
}

#[derive(Clone, Debug)]
struct AnchorLineCache {
    anchor: Anchor,
    revision: u64,
    line: Option<usize>,
}

/// Cached transcript layout. Committed entries and live blocks are rebuilt only
/// when their generation, the width, or the palette changes; a display-only
/// toggle rebuilds just the entries it affects, and tool bodies are wrapped
/// once and reused while scrolling.
#[derive(Debug)]
pub struct TranscriptLayout {
    width: usize,
    retained_anchor: Option<Anchor>,
    /// View whose transcript this layout renders.
    view: crate::state::ViewKey,
    /// Stable row key for each committed entry, parallel to `entries`.
    entry_keys: Vec<RowKey>,
    /// Stable call key for each committed tool entry.
    entry_calls: Vec<Option<CallKey>>,
    /// Group containing a folded entry, parallel to `entries`.
    entry_group: Vec<Option<usize>>,
    /// Group containing a folded live span, parallel to `live_spans`.
    live_group: Vec<Option<usize>>,
    /// Segment of each group, parallel to `groups`.
    group_segments: Vec<usize>,
    /// Group index by key, rebuilt with the display order.
    group_positions: HashMap<GroupKey, usize>,
    /// Open group keys, derived from `open_rows` when it changes.
    open_group_keys: HashSet<GroupKey>,
    /// Closed group keys, derived from `closed_groups` when it changes.
    closed_group_keys: HashSet<GroupKey>,
    /// Resolved slot of each committed entry, parallel to `entries`.
    entry_slots: Vec<Option<OwnerSlot>>,
    /// Resolved slot of each live span, parallel to `live_spans`.
    live_slots: Vec<Option<OwnerSlot>>,
    /// Primary row key of each committed entry to its index.
    entry_primary: HashMap<RowKey, usize>,
    /// Primary row key of each live span to its span index.
    live_primary: HashMap<RowKey, usize>,
    /// Interactive child keys inside open blocks, resolved without row scans.
    detail_keys: HashMap<RowKey, Vec<DetailTarget>>,
    /// Detail keys registered for each entry, for targeted invalidation.
    entry_detail_keys: Vec<Vec<RowKey>>,
    /// Header keys registered for each live block.
    live_header_keys: HashMap<LiveKey, Vec<RowKey>>,
    /// Body keys registered for each live block.
    live_body_keys: HashMap<LiveKey, Vec<RowKey>>,
    /// Live span index by key, rebuilt with the live spans.
    live_span_by_key: HashMap<LiveKey, usize>,
    /// Live span indices whose rendered rows changed in this sync.
    live_row_changed_spans: Vec<usize>,
    /// Bumped whenever the reading/source row-open set changes.
    open_revision: u64,
    /// Bumped whenever key line geometry can change.
    geometry_revision: u64,
    row_anchor_cache: RefCell<Option<RowAnchorCache>>,
    anchor_line_cache: RefCell<Option<AnchorLineCache>>,
    /// Cache access clock and dirty flag for bounded cache maintenance.
    ansi_tick: u64,
    ansi_dirty: bool,
    /// Current live span index for each live tool call key.
    live_calls: std::collections::HashMap<CallKey, usize>,
    /// Live tool calls whose cached card changed in this sync.
    live_changed: Vec<CallKey>,
    /// Entries appended or rewritten in this sync.
    changed_entries: std::collections::HashSet<usize>,
    /// Stable key of each live span currently laid out.
    live_keys: std::collections::HashMap<LiveKey, RowKey>,
    /// Background image decoder and its bounded preview cache.
    previews: ImagePreviews,
    /// Absolute transcript rows reserved by image blocks.
    image_placements: Vec<ImagePlacement>,
    /// Session that owns the cached previews.
    image_session: String,
    content_width: usize,
    entries_generation: u64,
    entries_len: usize,
    /// Revision of the in-place entry changes already rebuilt.
    entries_dirty: u64,
    show_reasoning: bool,
    expanded: bool,
    theme: Theme,
    entries: Vec<EntryLayout>,
    /// Rendered blocks in display order. Committed cards are hoisted to the
    /// transcript position where their call started; everything else stays at
    /// its commit position.
    segments: Vec<Segment>,
    /// Grouped tool runs, in first-dispatch order.
    groups: Vec<ToolGroup>,
    /// Segment of each cached entry, in commit order.
    entry_segments: Vec<usize>,
    /// Live blocks still growing, in the order they were collected.
    live_spans: Vec<LiveSpan>,
    /// Segment of each live span.
    live_segments: Vec<usize>,
    live_cache: std::collections::HashMap<LiveKey, LiveBlock>,
    /// Per-row expansion keys and explicit group collapses observed in the
    /// transcript currently being laid out.
    open_rows: HashSet<RowKey>,
    closed_groups: HashSet<RowKey>,
    /// Incremental safe ANSI parse cache for captured output, keyed by row.
    ansi: HashMap<RowKey, AnsiCache>,
    /// Bounded syntax-highlight cache shared by detail builds.
    highlights: crate::markdown::HighlightCache,
    /// Clipped interactive row rectangles published by the last render.
    hits: Arc<Vec<RowHit>>,
    /// View key the published rectangles belong to.
    hit_view: Option<crate::state::ViewKey>,
    /// Revision bumped whenever published hit geometry changes.
    hit_revision: u64,
    /// Signature of the last published hit geometry.
    hit_signature: Option<HitSignature>,
    /// The streaming assistant message and the live reasoning block. Their rows
    /// live in an incremental markdown renderer rather than the block cache, so
    /// a delta re-renders only the block that is still growing.
    assistant: Option<StreamingBlock>,
    reasoning_stream: Option<StreamingBlock>,
    thinking_header: Line<'static>,
    /// The `/btw` answer, rendered incrementally. Rebuilt only when the panel
    /// width changes, so a delta costs the growing tail alone.
    btw: Option<(usize, crate::markdown::StreamingRenderer)>,
    /// Total lines from the previous render, for scroll anchoring.
    previous_total: usize,
    /// Revision of the cached committed entries. Bumped whenever an entry
    /// layout is pushed, rebuilt, or dropped, so the display index can tell an
    /// entry edit from a live-tail delta.
    entries_revision: u64,
    /// Entry revision the display index was built against.
    index_entries_revision: u64,
    /// Live spans the display index was built from.
    index_spans: Vec<SpanShape>,
    #[cfg(test)]
    entry_builds: usize,
    #[cfg(test)]
    live_builds: usize,
    #[cfg(test)]
    index_builds: usize,
    #[cfg(test)]
    group_builds: usize,
    #[cfg(test)]
    group_updates: usize,
    #[cfg(test)]
    group_row_scans: std::cell::Cell<usize>,
    #[cfg(test)]
    live_body_builds: usize,
    #[cfg(test)]
    live_content_builds: usize,
}

impl Default for TranscriptLayout {
    fn default() -> Self {
        Self {
            width: 0,
            retained_anchor: None,
            view: crate::state::ViewKey::root(0),
            entry_keys: Vec::new(),
            entry_calls: Vec::new(),
            entry_group: Vec::new(),
            live_group: Vec::new(),
            group_segments: Vec::new(),
            group_positions: HashMap::new(),
            open_group_keys: HashSet::new(),
            closed_group_keys: HashSet::new(),
            entry_slots: Vec::new(),
            live_slots: Vec::new(),
            entry_primary: HashMap::new(),
            live_primary: HashMap::new(),
            detail_keys: HashMap::new(),
            entry_detail_keys: Vec::new(),
            live_header_keys: HashMap::new(),
            live_body_keys: HashMap::new(),
            live_span_by_key: HashMap::new(),
            live_row_changed_spans: Vec::new(),
            open_revision: 0,
            geometry_revision: 0,
            row_anchor_cache: RefCell::new(None),
            anchor_line_cache: RefCell::new(None),
            ansi_tick: 0,
            ansi_dirty: false,
            live_calls: std::collections::HashMap::new(),
            live_changed: Vec::new(),
            changed_entries: std::collections::HashSet::new(),
            live_keys: std::collections::HashMap::new(),
            previews: ImagePreviews::new(),
            image_placements: Vec::new(),
            image_session: String::new(),
            content_width: 0,
            entries_generation: 0,
            entries_len: 0,
            entries_dirty: 0,
            show_reasoning: false,
            expanded: false,
            theme: Theme::fixed(),
            entries: Vec::new(),
            segments: Vec::new(),
            groups: Vec::new(),
            entry_segments: Vec::new(),
            live_spans: Vec::new(),
            live_segments: Vec::new(),
            live_cache: std::collections::HashMap::new(),
            open_rows: HashSet::new(),
            closed_groups: HashSet::new(),
            ansi: HashMap::new(),
            highlights: crate::markdown::HighlightCache::default(),
            hits: Arc::new(Vec::new()),
            hit_view: None,
            hit_revision: 0,
            hit_signature: None,
            assistant: None,
            reasoning_stream: None,
            thinking_header: Line::default(),
            btw: None,
            previous_total: 0,
            entries_revision: 0,
            index_entries_revision: 0,
            index_spans: Vec::new(),
            #[cfg(test)]
            entry_builds: 0,
            #[cfg(test)]
            live_builds: 0,
            #[cfg(test)]
            index_builds: 0,
            #[cfg(test)]
            group_builds: 0,
            #[cfg(test)]
            group_updates: 0,
            #[cfg(test)]
            group_row_scans: std::cell::Cell::new(0),
            #[cfg(test)]
            live_body_builds: 0,
            #[cfg(test)]
            live_content_builds: 0,
        }
    }
}

impl TranscriptLayout {
    /// The cached rendering of a `/btw` answer at `width`.
    ///
    /// A delta replaces the whole answer string, and `StreamingRenderer::render`
    /// reuses every finished block, so this costs the growing tail only.
    pub(crate) fn sync_btw(
        &mut self,
        panel: &crate::state::BtwPanel,
        width: usize,
        theme: &Theme,
    ) -> &[crate::markdown::StreamRow] {
        // One column is reserved for the panel gutter, as in `markdown_entry`.
        let width = width.saturating_sub(1).max(1);

        if self.btw.as_ref().is_none_or(|(cached, _)| *cached != width) {
            self.btw = Some((
                width,
                crate::markdown::StreamingRenderer::new(width, *theme),
            ));
        }

        let (_, renderer) = self.btw.as_mut().expect("the cache was just built");

        renderer.render(&panel.answer)
    }

    /// Bring the cached layout in line with the current state and width.
    pub fn sync(&mut self, view: &mut TranscriptView<'_>, width: usize) {
        view.transcript.ensure_row_keys();
        let width = width.max(1);
        let content_width = width
            .saturating_sub(CONTENT_GUTTER + usize::from(TRANSCRIPT_RIGHT_INSET))
            .max(1);
        let generation = view.transcript.generation;
        let session_changed = self.image_session != view.session_id;
        let view_changed = self.view != view.view;
        self.view = view.view.clone();
        self.changed_entries.clear();

        if session_changed {
            self.image_session = view.session_id.to_owned();
            self.previews.invalidate();
        }

        let invalidate = session_changed
            || view_changed
            || self.width != width
            || self.entries_generation != generation
            || view.transcript.entries.len() < self.entries_len
            || self.theme != view.theme;

        if invalidate {
            self.entries_revision = self.entries_revision.wrapping_add(1);
            self.width = width;
            self.content_width = content_width;
            self.entries.clear();
            self.entry_keys.clear();
            self.entry_calls.clear();
            self.entry_group.clear();
            self.live_group.clear();
            self.live_calls.clear();
            self.segments.clear();
            self.groups.clear();
            self.entry_segments.clear();
            self.live_segments.clear();
            self.group_segments.clear();
            self.group_positions.clear();
            self.entry_slots.clear();
            self.live_slots.clear();
            self.entry_primary.clear();
            self.live_primary.clear();
            self.detail_keys.clear();
            self.entry_detail_keys.clear();
            self.live_header_keys.clear();
            self.live_body_keys.clear();
            self.live_span_by_key.clear();
            self.live_row_changed_spans.clear();
            self.entries_len = 0;
            self.entries_generation = generation;
            self.entries_dirty = view.transcript.dirty_generation;
            self.show_reasoning = view.show_reasoning;
            self.expanded = view.transcript.expanded;
            self.theme = view.theme;
            self.live_cache.clear();
            self.ansi.clear();
            self.ansi_dirty = false;
            self.highlights.clear();
            self.assistant = None;
            self.reasoning_stream = None;
            self.image_placements.clear();
            self.live_changed.clear();
            self.geometry_revision = self.geometry_revision.wrapping_add(1);
            self.open_revision = self.open_revision.wrapping_add(1);
        }

        self.ansi_tick = self.ansi_tick.wrapping_add(1);
        let open_changed = !invalidate && self.open_rows != view.transcript.open_rows;
        let closed_changed = !invalidate && self.closed_groups != view.transcript.closed_groups;
        let open_diff = if open_changed {
            self.open_rows
                .symmetric_difference(&view.transcript.open_rows)
                .cloned()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        let closed_diff = if closed_changed {
            self.closed_groups
                .symmetric_difference(&view.transcript.closed_groups)
                .cloned()
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        if invalidate || open_changed {
            self.open_rows = view.transcript.open_rows.clone();
            self.rebuild_open_group_keys();
            self.open_revision = self.open_revision.wrapping_add(1);
            self.ansi_dirty = true;
        }
        if invalidate || closed_changed {
            self.closed_groups = view.transcript.closed_groups.clone();
            self.rebuild_closed_group_keys();
            self.ansi_dirty = true;
        }

        let start_index = self.entries_len;
        let appended = view
            .transcript
            .entries
            .len()
            .saturating_sub(self.entries_len);
        if appended > 0 {
            self.ansi_dirty = true;
        }
        for (offset, entry) in view.transcript.entries[self.entries_len..]
            .iter()
            .enumerate()
        {
            let index = start_index + offset;
            let key = view
                .transcript
                .row_keys
                .get(index)
                .cloned()
                .unwrap_or(RowKey::Local(index as u64));
            self.entry_keys.push(key.clone());
            self.entry_primary.entry(key.clone()).or_insert(index);
            self.entry_slots.push(None);
            self.entry_detail_keys.push(Vec::new());
            self.entry_calls
                .push(entry_call_key(entry, &key, &self.view));
            self.changed_entries.insert(index);
            if let Entry::Images(images) = entry {
                self.push_images_entry(images);
            } else {
                self.push_entry_layout(entry, &key);
            }
        }

        self.entries_len = view.transcript.entries.len();

        // An entry rewritten in place (a member card taking its report) is laid
        // out again on its own; nothing else in the transcript changed.
        if self.entries_dirty != view.transcript.dirty_generation {
            self.entries_dirty = view.transcript.dirty_generation;

            if !view.transcript.dirty_entries.is_empty() {
                self.ansi_dirty = true;
            }
            for index in view.transcript.dirty_entries.iter().copied() {
                let Some(entry) = view.transcript.entries.get(index) else {
                    continue;
                };
                let key = self
                    .entry_keys
                    .get(index)
                    .cloned()
                    .unwrap_or(RowKey::Local(index as u64));

                self.changed_entries.insert(index);
                self.rebuild_entry(entry, index, &key);
            }
        }

        if open_changed {
            let mut rebuild = Vec::new();
            for index in 0..self.entries_len {
                let Some(entry) = view.transcript.entries.get(index) else {
                    continue;
                };
                if !matches!(
                    entry,
                    Entry::Tool { .. } | Entry::Skill { .. } | Entry::Compaction { .. }
                ) {
                    continue;
                }
                let Some(key) = self.entry_keys.get(index) else {
                    continue;
                };
                if open_diff.iter().any(|changed| changed.belongs_to(key)) {
                    rebuild.push(index);
                }
            }
            for index in rebuild {
                let Some(entry) = view.transcript.entries.get(index) else {
                    continue;
                };
                let key = self
                    .entry_keys
                    .get(index)
                    .cloned()
                    .unwrap_or(RowKey::Local(index as u64));
                self.rebuild_entry(entry, index, &key);
            }
            self.entries_revision = self.entries_revision.wrapping_add(1);
        }
        if closed_changed {
            let changed_groups = closed_diff
                .iter()
                .filter_map(|key| match key {
                    RowKey::Group(group) => Some(group.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let mut rebuild = Vec::new();
            for group in &self.groups {
                if !changed_groups.contains(&group.key) {
                    continue;
                }
                for member in &group.members {
                    if let MemberHandle::Entry(index) = member.handle
                        && !rebuild.contains(&index)
                    {
                        rebuild.push(index);
                    }
                }
            }
            rebuild.sort_unstable();
            for index in rebuild {
                let Some(entry) = view.transcript.entries.get(index) else {
                    continue;
                };
                let key = self
                    .entry_keys
                    .get(index)
                    .cloned()
                    .unwrap_or(RowKey::Local(index as u64));
                self.rebuild_entry(entry, index, &key);
            }
            self.entries_revision = self.entries_revision.wrapping_add(1);
        }

        // A display-only toggle changes how a subset of entries render. Rebuild
        // only that subset; the line index is rebuilt once at the end of the
        // sync, so ctrl-o and ctrl-r stay cheap on a long transcript.
        if self.expanded != view.transcript.expanded {
            self.expanded = view.transcript.expanded;
            self.rebuild_entries(&view.transcript.entries, expanded_affects);
            self.entries_revision = self.entries_revision.wrapping_add(1);
            self.ansi_dirty = true;
            // Running tool cards are detail-open by the same overlay.
            self.live_cache
                .retain(|key, _| !matches!(key, LiveKey::Tool(_)));
        }

        if self.show_reasoning != view.show_reasoning {
            self.show_reasoning = view.show_reasoning;
            self.rebuild_entries(&view.transcript.entries, |entry| {
                matches!(entry, Entry::Reasoning { .. })
            });
            self.entries_revision = self.entries_revision.wrapping_add(1);
        }

        self.sync_live(view);
        self.promote_open_groups(view);
        self.prune_ansi_cache();
    }

    fn rebuild_open_group_keys(&mut self) {
        self.open_group_keys = self
            .open_rows
            .iter()
            .filter_map(|key| match key {
                RowKey::Group(group) => Some(group.clone()),
                _ => None,
            })
            .collect();
    }

    fn rebuild_closed_group_keys(&mut self) {
        self.closed_group_keys = self
            .closed_groups
            .iter()
            .filter_map(|key| match key {
                RowKey::Group(group) => Some(group.clone()),
                _ => None,
            })
            .collect();
    }

    /// Keep the ANSI parse cache bounded to current, open rows. Closed and
    /// removed rows are dropped immediately; entry byte and count budgets bound
    /// memory even while expand-all is active.
    fn prune_ansi_cache(&mut self) {
        if self.ansi.is_empty() {
            self.ansi_dirty = false;

            return;
        }
        if !self.ansi_dirty {
            return;
        }
        self.ansi_dirty = false;

        let stale = self
            .ansi
            .iter()
            .filter(|(key, cache)| !self.ansi_entry_kept(key, cache))
            .map(|(key, _)| key.clone())
            .collect::<Vec<_>>();
        for key in stale {
            self.ansi.remove(&key);
        }
        if self.ansi.is_empty() {
            return;
        }

        let mut total = self
            .ansi
            .values()
            .map(AnsiCache::estimated_bytes)
            .sum::<usize>();
        if self.ansi.len() <= ANSI_CACHE_CAP && total <= ANSI_CACHE_BYTES {
            return;
        }

        let mut candidates = self
            .ansi
            .iter()
            .map(|(key, cache)| {
                (
                    key.clone(),
                    self.open_rows.contains(key),
                    cache.last_used(),
                    cache.estimated_bytes(),
                )
            })
            .collect::<Vec<_>>();
        candidates.sort_by_key(|(_, open, last_used, _)| (*open, *last_used));
        let mut count = self.ansi.len();
        for (key, _, _, bytes) in candidates {
            if count <= ANSI_CACHE_CAP && total <= ANSI_CACHE_BYTES {
                break;
            }
            if self.ansi.remove(&key).is_some() {
                count -= 1;
                total = total.saturating_sub(bytes);
            }
        }
    }

    /// Whether one cached ANSI body still belongs to a current, open row.
    /// Owner metadata makes the membership check constant instead of scanning
    /// every transcript key for every cached entry.
    fn ansi_entry_kept(&self, key: &RowKey, cache: &AnsiCache) -> bool {
        let Some(owner) = cache.owner() else {
            return false;
        };

        if self.expanded {
            return self.entry_primary.contains_key(owner) || self.live_primary.contains_key(owner);
        }

        let visible = if let Some(&entry) = self.entry_primary.get(owner) {
            self.entry_group
                .get(entry)
                .copied()
                .flatten()
                .is_none_or(|group| self.group_list_visible(group))
        } else if let Some(&span) = self.live_primary.get(owner) {
            self.live_group
                .get(span)
                .copied()
                .flatten()
                .is_none_or(|group| self.group_list_visible(group))
        } else {
            false
        };
        if !visible || !self.open_rows.contains(key) {
            return false;
        }

        match key {
            RowKey::Source(parent) | RowKey::Nested(parent, _) => self.open_rows.contains(parent),
            _ => true,
        }
    }

    /// Carry a directly opened single call into a multi-call group as an
    /// explicit group-open key, so the first click on the summary closes the
    /// list and reopening restores each child's own flag.
    fn promote_open_groups(&mut self, view: &mut TranscriptView<'_>) {
        if self.expanded || self.open_rows.is_empty() {
            return;
        }
        if self.open_rows.iter().all(|key| {
            matches!(
                key,
                RowKey::Group(_)
                    | RowKey::Source(_)
                    | RowKey::Nested(..)
                    | RowKey::Agent(_)
                    | RowKey::Skill(_)
            )
        }) {
            return;
        }

        let mut promote = Vec::new();
        for group in &self.groups {
            if group.members.len() <= 1 {
                continue;
            }
            if self.open_group_keys.contains(&group.key)
                || self.closed_group_keys.contains(&group.key)
            {
                continue;
            }
            if group
                .members
                .iter()
                .any(|member| self.group_member_open(member))
            {
                promote.push(group.key.clone());
            }
        }

        for group_key in promote {
            let key = RowKey::Group(group_key.clone());
            self.open_group_keys.insert(group_key);
            self.open_rows.insert(key.clone());
            view.transcript.open_rows.insert(key);
        }
    }

    /// Append an image block, reserving its rows and registering the widget
    /// rectangles for the renderer.
    fn push_images_entry(&mut self, images: &[dx_core::content::ImageInput]) {
        let entry = self.entries.len();
        let (layout, placements) =
            images_layout(images, self.content_width, &self.theme, &mut self.previews);

        self.push_entry(layout);

        for (offset, key, columns, rows) in placements {
            self.image_placements.push(ImagePlacement {
                entry,
                offset,
                columns,
                rows,
                key,
            });
        }
    }

    /// Apply finished decodes and rebuild entry layouts when one became ready.
    pub fn apply_image_results(&mut self) -> bool {
        if !self.previews.apply_results() {
            return false;
        }

        self.entries.clear();
        self.entry_keys.clear();
        self.entry_calls.clear();
        self.entry_group.clear();
        self.live_group.clear();
        self.segments.clear();
        self.groups.clear();
        self.entry_segments.clear();
        self.live_segments.clear();
        self.group_segments.clear();
        self.group_positions.clear();
        self.entry_slots.clear();
        self.entry_primary.clear();
        self.entry_detail_keys.clear();
        self.detail_keys.retain(|_, targets| {
            targets.retain(|target| !matches!(target.owner, DetailOwner::Entry(_)));
            !targets.is_empty()
        });
        self.entries_len = 0;
        self.image_placements.clear();
        self.entries_revision = self.entries_revision.wrapping_add(1);
        self.geometry_revision = self.geometry_revision.wrapping_add(1);
        self.ansi_dirty = true;

        true
    }

    pub fn has_pending_previews(&self) -> bool {
        self.previews.has_pending()
    }

    /// Select a graphics protocol before the event reader starts reading stdin.
    pub fn detect_picker(&mut self) {
        self.previews
            .set_picker(crate::images::picker_from_terminal());
    }

    /// Append one committed entry's layout. Its position in the transcript is
    /// decided later, when the display order is rebuilt.
    fn push_entry(&mut self, layout: EntryLayout) {
        self.entries.push(layout);
        self.entries_revision = self.entries_revision.wrapping_add(1);

        #[cfg(test)]
        {
            self.entry_builds += 1;
        }
    }

    /// Append one committed entry, registering any image rows it carries.
    ///
    /// A tool card that returned images keeps them inside its own entry, so the
    /// same layout code that renders a submitted image block reserves the rows.
    fn push_entry_layout(&mut self, entry: &Entry, key: &RowKey) {
        let index = self.entries.len();
        let detail_hidden = self.entry_detail_hidden(index);
        let tick = self.ansi_tick;
        let (layout, placements) = build_entry_with_images(
            entry,
            Some(key),
            &mut EntryBuildCtx {
                width: self.content_width,
                theme: &self.theme,
                show_reasoning: self.show_reasoning,
                expanded: self.expanded,
                detail_hidden,
                open_rows: &self.open_rows,
                ansi: &mut self.ansi,
                highlights: &mut self.highlights,
                previews: &mut self.previews,
                tick,
            },
        );

        self.push_entry(layout);
        self.register_entry_detail_keys(index);

        for (offset, key, columns, rows) in placements {
            self.image_placements.push(ImagePlacement {
                entry: index,
                offset,
                columns,
                rows,
                key,
            });
        }
    }

    /// Re-render the entries a display toggle affects.
    ///
    /// A card that returned images carries preview rows, so it is rebuilt with
    /// its placements in one pass: rebuilding it without them would store a
    /// layout whose lines no longer match the row offsets the renderer paints.
    fn rebuild_entries(&mut self, entries: &[Entry], rebuild: impl Fn(&Entry) -> bool) {
        for (index, entry) in entries.iter().enumerate() {
            if rebuild(entry) {
                let key = self
                    .entry_keys
                    .get(index)
                    .cloned()
                    .unwrap_or(RowKey::Local(index as u64));
                self.rebuild_entry(entry, index, &key);
            }
        }
    }

    /// Lay one committed entry out again, with whatever image rows it carries.
    fn rebuild_entry(&mut self, entry: &Entry, index: usize, key: &RowKey) {
        let detail_hidden = self.entry_detail_hidden(index);
        let tick = self.ansi_tick;
        let (built, placements) = build_entry_with_images(
            entry,
            Some(key),
            &mut EntryBuildCtx {
                width: self.content_width,
                theme: &self.theme,
                show_reasoning: self.show_reasoning,
                expanded: self.expanded,
                detail_hidden,
                open_rows: &self.open_rows,
                ansi: &mut self.ansi,
                highlights: &mut self.highlights,
                previews: &mut self.previews,
                tick,
            },
        );

        if let Some(layout) = self.entries.get_mut(index) {
            *layout = built;
        }
        self.entries_revision = self.entries_revision.wrapping_add(1);
        self.ansi_dirty = true;
        self.register_entry_detail_keys(index);

        #[cfg(test)]
        {
            self.entry_builds += 1;
        }

        // Stale placements would paint over line numbers the rebuild moved.
        self.image_placements
            .retain(|placement| placement.entry != index);

        for (offset, key, columns, rows) in placements {
            self.image_placements.push(ImagePlacement {
                entry: index,
                offset,
                columns,
                rows,
                key,
            });
        }
    }

    fn register_entry_detail_keys(&mut self, index: usize) {
        let old_keys = self
            .entry_detail_keys
            .get_mut(index)
            .map(std::mem::take)
            .unwrap_or_default();
        let owner = DetailOwner::Entry(index);
        if !old_keys.is_empty() {
            remove_detail_targets(
                &mut self.detail_keys,
                &old_keys,
                &owner,
                DetailSection::Layout,
            );
        }
        let Some(layout) = self.entries.get(index) else {
            return;
        };
        let keys = register_layout_keys(
            &mut self.detail_keys,
            &owner,
            DetailSection::Layout,
            &layout.actions,
            &layout.mentions,
        );
        if self.entry_detail_keys.len() <= index {
            self.entry_detail_keys.resize_with(index + 1, Vec::new);
        }
        self.entry_detail_keys[index] = keys;
    }

    /// Rebuild the live blocks and the display order that places every card
    /// where its call started.
    fn sync_live(&mut self, view: &TranscriptView<'_>) {
        let content_width = self.content_width;
        let theme = self.theme;
        let expanded = self.expanded;
        let open_rows = std::mem::take(&mut self.open_rows);
        let mut spans = Vec::new();
        let mut live_keys = HashMap::new();
        let mut live_calls = HashMap::new();
        let mut live_changed = Vec::new();
        let mut changed_spans = Vec::new();
        let mut geometry_dirty = false;

        for (index, run) in view.tools.runs.iter().enumerate() {
            let key = match &run.scope {
                Some(scope) => RowKey::Call(scope.clone()),
                None => RowKey::CallId(run.call_id.clone()),
            };
            let call = CallKey::from_run(&self.view, run);
            live_keys.insert(LiveKey::Tool(call.clone()), key);
            live_calls.insert(call, index);
        }
        if let Some(occurrence) = view.streams.text_occurrence {
            live_keys.insert(LiveKey::Assistant, RowKey::Message(occurrence));
        }
        if let Some(occurrence) = view.streams.reasoning_occurrence {
            live_keys.insert(LiveKey::Reasoning, RowKey::Message(occurrence));
        }
        self.live_keys = live_keys;
        self.live_calls = live_calls;

        let tool_width = content_width.saturating_sub(2).max(1);
        for (index, run) in view.tools.runs.iter().enumerate() {
            let call = CallKey::from_run(&self.view, run);
            let key = LiveKey::Tool(call.clone());
            let row_key = match &run.scope {
                Some(scope) => RowKey::Call(scope.clone()),
                None => RowKey::CallId(run.call_id.clone()),
            };
            let hidden = self
                .live_group
                .get(index)
                .copied()
                .flatten()
                .is_some_and(|group| self.group_closed_for_detail(group));
            let detail_open = expanded || (open_rows.contains(&row_key) && !hidden);
            let known_start = view.tools.has_known_start(run);
            let elapsed = known_start.then(|| run.started.elapsed());
            let elapsed_seconds = elapsed.map_or(0, |elapsed| elapsed.as_secs());
            let body_key = if detail_open {
                Some(DetailBodyKey {
                    generation: run.generation,
                    width: tool_width,
                    theme,
                    expanded,
                    open_revision: self.open_revision,
                })
            } else {
                None
            };
            let old = self.live_cache.get(&key).map(|block| PreviousLiveBlock {
                body: block.body.as_ref().map(Arc::clone),
                body_key: block.body.as_ref().map(|body| body.key.clone()),
                generation: block.generation,
                width: block.width,
                detail_open: block.detail_open,
                elapsed_seconds: block.elapsed_seconds,
                spinner_phase: block.spinner_phase,
                header_rows: block.lines.len(),
            });
            let running_like = run.result.is_none() || run.process_id.is_some();
            let stale = match &old {
                None => true,
                Some(block) => {
                    block.generation != run.generation
                        || block.width != tool_width
                        || block.detail_open != detail_open
                        || block.body_key != body_key
                        || (running_like
                            && (block.elapsed_seconds != elapsed_seconds
                                || block.spinner_phase != view.spinner_phase))
                }
            };

            if stale {
                live_changed.push(call.clone());
                changed_spans.push(index);
                let status = run
                    .result
                    .as_ref()
                    .map(|result| result.status.as_str())
                    .unwrap_or("running");
                let running_process = status == "ok" && run.process_id.is_some();
                let effective_status = if running_process { "running" } else { status };
                let title = run.title.clone();
                let truncated =
                    run.truncated || run.result.as_ref().is_some_and(|result| result.truncated);

                let body = if let Some(body_key) = body_key {
                    if let Some(existing) = old
                        .as_ref()
                        .and_then(|block| block.body.as_ref())
                        .filter(|body| body.key == body_key)
                    {
                        Some(Arc::clone(existing))
                    } else {
                        let content: Arc<str> = match old
                            .as_ref()
                            .and_then(|block| block.body.as_ref())
                            .filter(|body| body.key.generation == run.generation)
                        {
                            Some(previous) => Arc::clone(&previous.content),
                            None => {
                                #[cfg(test)]
                                {
                                    self.live_content_builds += 1;
                                }
                                Arc::from(live_content(run))
                            }
                        };
                        let call_view = ToolCall {
                            name: &run.tool,
                            status: effective_status,
                            content: &content,
                            truncated,
                            title: &title,
                            preview: &run.preview,
                            duration: elapsed,
                            facts: run.facts.as_ref(),
                            arguments: Some(&run.arguments),
                            row_key: row_key.clone(),
                        };
                        let layout = {
                            let mut ctx = DetailCtx {
                                width: tool_width,
                                theme: &theme,
                                spinner: crate::spinner::frame(view.spinner_phase),
                                expanded,
                                open: &open_rows,
                                ansi: &mut self.ansi,
                                highlights: &mut self.highlights,
                                tick: self.ansi_tick,
                            };
                            details::detail_body(&call_view, &mut ctx)
                        };
                        #[cfg(test)]
                        {
                            self.live_body_builds += 1;
                        }
                        self.ansi_dirty = true;
                        Some(Arc::new(LiveDetailBody {
                            layout,
                            key: body_key,
                            content,
                        }))
                    }
                } else {
                    None
                };

                let content_for_header: &str = if let Some(body) = body.as_ref() {
                    &body.content
                } else if detail_open {
                    ""
                } else {
                    run.result
                        .as_ref()
                        .map_or("", |result| result.content.as_str())
                };
                let layout = {
                    let call_view = ToolCall {
                        name: &run.tool,
                        status: effective_status,
                        content: content_for_header,
                        truncated,
                        title: &title,
                        preview: &run.preview,
                        duration: elapsed,
                        facts: run.facts.as_ref(),
                        arguments: Some(&run.arguments),
                        row_key: row_key.clone(),
                    };
                    let mut ctx = DetailCtx {
                        width: tool_width,
                        theme: &theme,
                        spinner: crate::spinner::frame(view.spinner_phase),
                        expanded,
                        open: &open_rows,
                        ansi: &mut self.ansi,
                        highlights: &mut self.highlights,
                        tick: self.ansi_tick,
                    };
                    if detail_open {
                        details::detail_header(&call_view, &mut ctx)
                    } else {
                        details::summary_entry(&call_view, &ctx)
                    }
                };

                let block = LiveBlock {
                    lines: layout.lines,
                    bands: layout.bands,
                    actions: layout.actions,
                    mentions: layout.mentions,
                    gutter: layout.gutter,
                    body,
                    generation: run.generation,
                    width: tool_width,
                    elapsed_seconds,
                    spinner_phase: view.spinner_phase,
                    detail_open,
                };
                let body_replaced = match (
                    old.as_ref().and_then(|block| block.body.as_ref()),
                    block.body.as_ref(),
                ) {
                    (Some(previous), Some(current)) => !Arc::ptr_eq(previous, current),
                    (None, None) => false,
                    _ => true,
                };
                let owner = DetailOwner::Live(key.clone());
                if let Some(old_keys) = self.live_header_keys.remove(&key) {
                    remove_detail_targets(
                        &mut self.detail_keys,
                        &old_keys,
                        &owner,
                        DetailSection::Header,
                    );
                }
                if body_replaced && let Some(old_keys) = self.live_body_keys.remove(&key) {
                    remove_detail_targets(
                        &mut self.detail_keys,
                        &old_keys,
                        &owner,
                        DetailSection::Body,
                    );
                }
                let header_keys = register_layout_keys(
                    &mut self.detail_keys,
                    &owner,
                    DetailSection::Header,
                    &block.actions,
                    &block.mentions,
                );
                self.live_header_keys.insert(key.clone(), header_keys);
                if body_replaced && let Some(body) = block.body.as_ref() {
                    let body_keys = register_layout_keys(
                        &mut self.detail_keys,
                        &owner,
                        DetailSection::Body,
                        &body.layout.actions,
                        &body.layout.mentions,
                    );
                    self.live_body_keys.insert(key.clone(), body_keys);
                }
                if body_replaced {
                    geometry_dirty = true;
                }
                if old
                    .as_ref()
                    .is_none_or(|previous| previous.header_rows != block.lines.len())
                {
                    geometry_dirty = true;
                }
                #[cfg(test)]
                {
                    let substantive = old.as_ref().is_none_or(|previous| {
                        previous.generation != run.generation
                            || previous.width != tool_width
                            || previous.detail_open != detail_open
                            || previous.header_rows != block.lines.len()
                            || body_replaced
                    });
                    if substantive {
                        self.live_builds += 1;
                    }
                }
                self.live_cache.insert(key.clone(), block);
            }

            spans.push(LiveSpan {
                key,
                placement: Some(run.placement),
                call: Some(call),
                rows: 0,
                start: 0,
                gap: false,
            });
        }

        let runs_len = view.tools.runs.len();
        let reasoning_present = !view.streams.reasoning.is_empty();
        if !reasoning_present {
            self.reasoning_stream = None;
        } else {
            self.thinking_header = inset(
                Line::styled(
                    format!("{} Thinking", crate::spinner::frame(view.spinner_phase)),
                    Style::default().fg(theme.warning),
                ),
                None,
            );
            if self.show_reasoning
                && sync_stream(
                    &mut self.reasoning_stream,
                    &view.streams.reasoning,
                    view.streams.reasoning_generation,
                    content_width,
                    theme,
                )
            {
                changed_spans.push(runs_len);
                #[cfg(test)]
                {
                    self.live_builds += 1;
                }
            }

            // Reasoning is a stream, not a card: it follows the transcript.
            spans.push(LiveSpan {
                key: LiveKey::Reasoning,
                placement: None,
                call: None,
                rows: 0,
                start: 0,
                gap: false,
            });
        }

        if view.streams.text.is_empty() {
            self.assistant = None;
        } else {
            if sync_stream(
                &mut self.assistant,
                &view.streams.text,
                view.streams.text_generation,
                content_width,
                theme,
            ) {
                changed_spans.push(runs_len + usize::from(reasoning_present));
                #[cfg(test)]
                {
                    self.live_builds += 1;
                }
            }

            spans.push(LiveSpan {
                key: LiveKey::Assistant,
                placement: None,
                call: None,
                rows: 0,
                start: 0,
                gap: false,
            });
        }

        if let Some(busy) = view.busy {
            let line = busy_line(busy, view.spinner_phase, &view.theme, content_width);
            let busy = part_entry(vec![line]);
            self.live_cache.insert(
                LiveKey::Busy,
                LiveBlock {
                    lines: busy.lines,
                    bands: busy.bands,
                    actions: busy.actions,
                    mentions: busy.mentions,
                    gutter: busy.gutter,
                    body: None,
                    generation: 0,
                    width: content_width,
                    elapsed_seconds: 0,
                    spinner_phase: view.spinner_phase,
                    detail_open: false,
                },
            );
            spans.push(LiveSpan {
                key: LiveKey::Busy,
                placement: None,
                call: None,
                rows: 0,
                start: 0,
                gap: false,
            });
        }

        self.live_cache
            .retain(|key, _| spans.iter().any(|span| &span.key == key));
        self.prune_live_detail_keys();

        let rows = spans
            .iter()
            .map(|span| self.live_row_count(&span.key).unwrap_or(0))
            .collect::<Vec<_>>();

        for (span, rows) in spans.iter_mut().zip(rows) {
            span.rows = rows;
        }

        let mut live_span_by_key = HashMap::with_capacity(spans.len());
        let mut live_primary = HashMap::new();
        for (index, span) in spans.iter().enumerate() {
            live_span_by_key.insert(span.key.clone(), index);
            if let Some(row_key) = self.live_keys.get(&span.key) {
                live_primary.entry(row_key.clone()).or_insert(index);
            }
        }
        self.live_span_by_key = live_span_by_key;
        self.live_primary = live_primary;

        self.live_spans = spans;
        self.live_changed = live_changed;
        self.live_row_changed_spans = changed_spans;
        self.open_rows = open_rows;
        if geometry_dirty {
            self.geometry_revision = self.geometry_revision.wrapping_add(1);
        }
        self.sync_segments(view);
    }

    fn prune_live_detail_keys(&mut self) {
        let stale_headers = self
            .live_header_keys
            .keys()
            .filter(|key| !self.live_cache.contains_key(*key))
            .cloned()
            .collect::<Vec<_>>();
        for key in stale_headers {
            if let Some(old_keys) = self.live_header_keys.remove(&key) {
                remove_detail_targets(
                    &mut self.detail_keys,
                    &old_keys,
                    &DetailOwner::Live(key),
                    DetailSection::Header,
                );
            }
        }
        let stale_bodies = self
            .live_body_keys
            .keys()
            .filter(|key| !self.live_cache.contains_key(*key))
            .cloned()
            .collect::<Vec<_>>();
        for key in stale_bodies {
            if let Some(old_keys) = self.live_body_keys.remove(&key) {
                remove_detail_targets(
                    &mut self.detail_keys,
                    &old_keys,
                    &DetailOwner::Live(key),
                    DetailSection::Body,
                );
            }
        }
    }

    /// Bring the display index in line with the live blocks.
    ///
    /// A streaming delta only grows a block near the end of the transcript, so
    /// the committed part of the index is reused and only the rows after the
    /// first changed block are recomputed. An entry edit, a reordering, or a
    /// width or palette change still rebuilds the whole index.
    fn sync_segments(&mut self, view: &TranscriptView<'_>) {
        let spans = self
            .live_spans
            .iter()
            .map(|span| SpanShape {
                key: span.key.clone(),
                placement: span.placement,
                call: span.call.clone(),
                rows: span.rows,
            })
            .collect::<Vec<_>>();

        let same_structure = self.index_entries_revision == self.entries_revision
            && self.index_spans.len() == spans.len()
            && self.index_spans.iter().zip(&spans).all(|(cached, span)| {
                cached.key == span.key
                    && cached.placement == span.placement
                    && cached.call == span.call
            });

        if !same_structure {
            self.rebuild_segments(view);
            self.index_entries_revision = self.entries_revision;
            self.index_spans = spans;

            return;
        }

        let mut changed = std::mem::take(&mut self.live_row_changed_spans);
        if changed.is_empty() {
            for (index, (cached, span)) in self.index_spans.iter().zip(&spans).enumerate() {
                if cached.rows != span.rows {
                    changed.push(index);
                }
            }
        }
        if changed.is_empty() && self.live_changed.is_empty() {
            self.index_spans = spans;

            return;
        }

        self.refresh_live_rows(view, &changed);
        self.index_spans = spans;
    }

    /// Recompute line offsets after live blocks grew or shrank.
    ///
    /// Only the changed blocks and the groups containing them can move later
    /// lines, so offsets are adjusted from the first changed segment onward and
    /// the summaries of just those groups are refreshed.
    fn refresh_live_rows(&mut self, view: &TranscriptView<'_>, changed_spans: &[usize]) {
        let mut changed_groups = Vec::new();
        let mut ungrouped = Vec::new();
        for &index in changed_spans {
            if index >= self.live_spans.len() {
                continue;
            }
            match self.live_group.get(index).copied().flatten() {
                Some(group) => {
                    if !changed_groups.contains(&group) {
                        changed_groups.push(group);
                    }
                }
                None => ungrouped.push(index),
            }
        }

        let mut first: Option<usize> = None;
        let mut slots_changed = false;
        for index in ungrouped {
            let Some(span) = self.live_spans.get(index) else {
                continue;
            };
            let Some(segment_index) = self.live_segments.get(index).copied() else {
                continue;
            };
            if segment_index == usize::MAX {
                continue;
            }
            let rows = span.rows;
            let slot = OwnerSlot {
                segment: segment_index,
                row: 0,
                rows,
                open: true,
            };
            if self.live_slots.get(index).copied().flatten() != Some(slot)
                && let Some(place) = self.live_slots.get_mut(index)
            {
                *place = Some(slot);
                slots_changed = true;
            }
            if let Some(segment) = self.segments.get_mut(segment_index)
                && segment.rows != rows
            {
                segment.rows = rows;
                first = Some(first.map_or(segment_index, |current| current.min(segment_index)));
            }
        }

        for group_index in changed_groups {
            let Some(segment_index) = self.group_segments.get(group_index).copied() else {
                continue;
            };
            if segment_index == usize::MAX {
                continue;
            }
            let rows = self.group_rows(group_index);
            if let Some(segment) = self.segments.get_mut(segment_index)
                && segment.rows != rows
            {
                segment.rows = rows;
                first = Some(first.map_or(segment_index, |current| current.min(segment_index)));
            }
            if self.replace_group_slots(group_index, segment_index) {
                slots_changed = true;
            }
        }

        if let Some(first) = first
            && let Some(start) = self.segments.get(first).map(|segment| segment.start)
        {
            let mut total = start;
            let mut any = total > 0;

            for segment in &mut self.segments[first..] {
                let rows = segment.rows;
                let gap = any && rows > 0;

                segment.start = total;
                segment.gap = gap;
                total += usize::from(gap) + rows;
                any |= rows > 0;
            }

            for (index, span) in self.live_spans.iter_mut().enumerate() {
                let Some(segment) = self.live_segments.get(index).copied() else {
                    continue;
                };
                if segment == usize::MAX {
                    continue;
                }
                let Some(entry) = self.segments.get(segment) else {
                    continue;
                };

                span.start = entry.start;
                span.gap = entry.gap;
            }
        }

        if first.is_some() || slots_changed {
            self.geometry_revision = self.geometry_revision.wrapping_add(1);
        }

        let live_changed = std::mem::take(&mut self.live_changed);
        self.refresh_groups(view, &live_changed);
        self.live_changed = live_changed;
    }

    /// Recompute the display order and the line index.
    ///
    /// A card renders before the entry at its anchor, the transcript position
    /// where its call was dispatched. Entries without a card placement keep
    /// their commit position, and the reasoning and assistant streams follow
    /// everything else. Consecutive top-level tool slots in one turn fold into
    /// a single summary row before segments are indexed.
    fn rebuild_segments(&mut self, view: &TranscriptView<'_>) {
        #[cfg(test)]
        {
            self.index_builds += 1;
        }

        let entries = view.transcript.entries.len();
        let mut cards = Vec::new();

        for (index, entry) in view.transcript.entries.iter().enumerate() {
            if let Some(placement) = entry.placement() {
                // An inline card has no dispatch anchor; it stays where it was
                // committed, which is its own index.
                let anchor = if placement.anchor == usize::MAX {
                    index
                } else {
                    placement.anchor.min(entries)
                };

                cards.push((anchor, placement.seq, false, index));
            }
        }

        for (index, span) in self.live_spans.iter().enumerate() {
            if let Some(placement) = span.placement {
                cards.push((placement.anchor.min(entries), placement.seq, true, index));
            }
        }

        cards.sort_by_key(|(anchor, seq, _, _)| (*anchor, *seq));

        let mut ordered = Vec::with_capacity(entries + self.live_spans.len());
        let mut cursor = 0;

        let mut position = 0;
        loop {
            while let Some((anchor, _, live, index)) = cards.get(cursor) {
                if *anchor != position {
                    break;
                }

                ordered.push(if *live {
                    Slot::Live(*index)
                } else {
                    Slot::Entry(*index)
                });
                cursor += 1;
            }

            if position < entries && view.transcript.entries[position].placement().is_none() {
                ordered.push(Slot::Entry(position));
            }

            if position == entries {
                break;
            }
            position += 1;
        }

        for (index, span) in self.live_spans.iter().enumerate() {
            if span.placement.is_none() {
                ordered.push(Slot::Live(index));
            }
        }

        let grouping = !self.expanded;
        let mut plan = Vec::with_capacity(ordered.len());
        let mut pending = Vec::<PendingGroup>::new();
        let mut current: Option<usize> = None;

        for slot in ordered {
            let rows = match slot {
                Slot::Entry(index) => self.entries.get(index).map_or(0, |entry| entry.lines.len()),
                Slot::Live(index) => self.live_spans.get(index).map_or(0, |span| span.rows),
            };
            let visible = rows > 0;
            let groupable = if grouping && visible {
                self.groupable_call(slot, view)
            } else {
                None
            };

            match groupable {
                Some(call) => {
                    let handle = match slot {
                        Slot::Entry(index) => MemberHandle::Entry(index),
                        Slot::Live(_) => MemberHandle::Live(call.clone()),
                    };
                    let start_new = match current {
                        Some(index) => {
                            let first = &pending[index].key.0;
                            first.turn != call.turn || first.view != call.view
                        }
                        None => true,
                    };

                    if start_new {
                        pending.push(PendingGroup {
                            key: GroupKey(call.clone()),
                            members: vec![GroupMember { call, handle }],
                        });
                        let index = pending.len() - 1;
                        plan.push(PlanItem::Group(index));
                        current = Some(index);
                    } else if let Some(index) = current {
                        pending[index].members.push(GroupMember { call, handle });
                    }
                }
                None => {
                    if visible {
                        current = None;
                    }
                    plan.push(match slot {
                        Slot::Entry(index) => PlanItem::Entry(index),
                        Slot::Live(index) => PlanItem::Live(index),
                    });
                }
            }
        }

        let old_groups = std::mem::take(&mut self.groups);
        let mut old_by_key: std::collections::HashMap<GroupKey, ToolGroup> = old_groups
            .into_iter()
            .map(|group| (group.key.clone(), group))
            .collect();
        let changed_live = self.live_changed.iter().collect::<HashSet<_>>();
        let mut new_groups = Vec::with_capacity(pending.len());

        for pending in pending {
            let members = pending.members;
            let key = pending.key;
            let existing = old_by_key.remove(&key);

            let group = match existing {
                Some(mut group)
                    if group
                        .members
                        .iter()
                        .map(|member| &member.call)
                        .eq(members.iter().map(|member| &member.call)) =>
                {
                    let handles_same = group
                        .members
                        .iter()
                        .zip(&members)
                        .all(|(old, new)| old.handle == new.handle);
                    let member_changed = !handles_same
                        || members.iter().any(|member| {
                            changed_live.contains(&member.call)
                                || matches!(
                                    member.handle,
                                    MemberHandle::Entry(index)
                                        if self.changed_entries.contains(&index)
                                )
                        });

                    group.members = members;
                    if member_changed {
                        let reports = self.reports_for_members(&group.members, view);
                        group.refresh(reports, view.theme, view.spinner_phase);
                        #[cfg(test)]
                        {
                            self.group_updates += 1;
                        }
                    }
                    group
                }
                Some(mut group) => {
                    group.members = members;
                    let reports = self.reports_for_members(&group.members, view);
                    group.refresh(reports, view.theme, view.spinner_phase);
                    #[cfg(test)]
                    {
                        self.group_updates += 1;
                    }
                    group
                }
                None => {
                    let mut group = ToolGroup::new(key, members, view.theme, view.spinner_phase);
                    let reports = self.reports_for_members(&group.members, view);
                    group.refresh(reports, view.theme, view.spinner_phase);
                    #[cfg(test)]
                    {
                        self.group_builds += 1;
                        self.group_updates += 1;
                    }
                    group
                }
            };

            new_groups.push(group);
        }

        self.groups = new_groups;

        let mut segments = std::mem::take(&mut self.segments);
        let mut entry_segments = std::mem::take(&mut self.entry_segments);
        let mut live_segments = std::mem::take(&mut self.live_segments);
        let mut entry_group = vec![None; entries];
        let mut live_group = vec![None; self.live_spans.len()];
        let mut group_segments = vec![usize::MAX; self.groups.len()];

        segments.clear();
        entry_segments.clear();
        entry_segments.resize(entries, usize::MAX);
        live_segments.clear();
        live_segments.resize(self.live_spans.len(), usize::MAX);

        let mut total = 0;
        let mut any = false;

        for item in plan {
            let (kind, rows) = match item {
                PlanItem::Entry(index) => (
                    SegmentKind::Entry(index),
                    self.entries.get(index).map_or(0, |entry| entry.lines.len()),
                ),
                PlanItem::Live(index) => (
                    SegmentKind::Live(index),
                    self.live_spans.get(index).map_or(0, |span| span.rows),
                ),
                PlanItem::Group(index) => (SegmentKind::Group(index), self.group_rows(index)),
            };
            let gap = any && rows > 0;
            let start = total;

            total += usize::from(gap) + rows;
            any |= rows > 0;

            let segment = segments.len();
            segments.push(Segment {
                kind,
                start,
                gap,
                rows,
            });

            match kind {
                SegmentKind::Entry(index) => {
                    if let Some(slot) = entry_segments.get_mut(index) {
                        *slot = segment;
                    }
                }
                SegmentKind::Live(index) => {
                    if let Some(slot) = live_segments.get_mut(index) {
                        *slot = segment;
                    }
                }
                SegmentKind::Group(index) => {
                    if let Some(slot) = group_segments.get_mut(index) {
                        *slot = segment;
                    }
                    for member in &self.groups[index].members {
                        match member.handle {
                            MemberHandle::Entry(entry) => {
                                if let Some(slot) = entry_segments.get_mut(entry) {
                                    *slot = segment;
                                }
                                if let Some(group) = entry_group.get_mut(entry) {
                                    *group = Some(index);
                                }
                            }
                            MemberHandle::Live(ref call) => {
                                if let Some(&span) = self.live_calls.get(call)
                                    && let Some(slot) = live_segments.get_mut(span)
                                {
                                    *slot = segment;
                                    if let Some(group) = live_group.get_mut(span) {
                                        *group = Some(index);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        self.segments = segments;
        self.entry_segments = entry_segments;
        self.live_segments = live_segments;
        self.entry_group = entry_group;
        self.live_group = live_group;
        self.group_segments = group_segments;
        self.live_row_changed_spans.clear();

        for (index, span) in self.live_spans.iter_mut().enumerate() {
            let Some(segment) = self.live_segments.get(index).copied() else {
                continue;
            };
            if segment == usize::MAX {
                continue;
            }
            let Some(entry) = self.segments.get(segment) else {
                continue;
            };

            span.start = entry.start;
            span.gap = entry.gap;
        }

        self.rebuild_key_index();
    }

    /// Rebuild group lookup tables, resolved member slots and direct key
    /// positions after the display order changes. This is the only place a
    /// group scan is needed; per-row lookups use the maps and slots it builds.
    fn rebuild_key_index(&mut self) {
        self.group_positions.clear();
        for (index, group) in self.groups.iter().enumerate() {
            self.group_positions
                .entry(group.key.clone())
                .or_insert(index);
        }

        self.entry_slots.clear();
        self.entry_slots.resize(self.entries.len(), None);
        self.live_slots.clear();
        self.live_slots.resize(self.live_spans.len(), None);

        let mut entry_updates = Vec::new();
        let mut live_updates = Vec::new();
        for (segment_index, segment) in self.segments.iter().enumerate() {
            match segment.kind {
                SegmentKind::Entry(index) => {
                    if let Some(slot) = self.entry_slots.get_mut(index) {
                        *slot = Some(OwnerSlot {
                            segment: segment_index,
                            row: 0,
                            rows: segment.rows,
                            open: true,
                        });
                    }
                }
                SegmentKind::Live(index) => {
                    if let Some(slot) = self.live_slots.get_mut(index) {
                        *slot = Some(OwnerSlot {
                            segment: segment_index,
                            row: 0,
                            rows: segment.rows,
                            open: true,
                        });
                    }
                }
                SegmentKind::Group(group_index) => {
                    let updates = self.group_member_slots(group_index, segment_index);
                    entry_updates.extend(updates.entries);
                    live_updates.extend(updates.live);
                }
            }
        }
        for (index, slot) in entry_updates {
            if let Some(place) = self.entry_slots.get_mut(index) {
                *place = Some(slot);
            }
        }
        for (index, slot) in live_updates {
            if let Some(place) = self.live_slots.get_mut(index) {
                *place = Some(slot);
            }
        }
        self.geometry_revision = self.geometry_revision.wrapping_add(1);
    }

    fn group_member_slots(&self, group_index: usize, segment_index: usize) -> GroupSlotUpdates {
        let mut updates = GroupSlotUpdates::default();
        let Some(group) = self.groups.get(group_index) else {
            return updates;
        };

        {
            let mut push = |member: &GroupMember, slot: OwnerSlot| match &member.handle {
                MemberHandle::Entry(index) => updates.entries.push((*index, slot)),
                MemberHandle::Live(call) => {
                    if let Some(&span) = self.live_calls.get(call) {
                        updates.live.push((span, slot));
                    }
                }
            };

            if group.members.len() == 1 {
                let member = &group.members[0];
                let open = self.group_member_open(member);
                let rows = if open {
                    self.group_member_rows(member)
                } else {
                    1
                };
                push(
                    member,
                    OwnerSlot {
                        segment: segment_index,
                        row: 0,
                        rows,
                        open,
                    },
                );
            } else if !self.group_list_visible(group_index) {
                for member in &group.members {
                    push(
                        member,
                        OwnerSlot {
                            segment: segment_index,
                            row: 0,
                            rows: 1,
                            open: false,
                        },
                    );
                }
            } else {
                let mut cursor = 1usize;
                for member in &group.members {
                    let open = self.group_member_open(member);
                    let rows = self.group_member_rows(member);
                    push(
                        member,
                        OwnerSlot {
                            segment: segment_index,
                            row: cursor,
                            rows,
                            open,
                        },
                    );
                    cursor += rows;
                }
            }
        }

        updates
    }

    fn replace_group_slots(&mut self, group_index: usize, segment_index: usize) -> bool {
        let updates = self.group_member_slots(group_index, segment_index);
        let mut changed = false;
        for (index, slot) in updates.entries {
            if let Some(place) = self.entry_slots.get_mut(index)
                && *place != Some(slot)
            {
                *place = Some(slot);
                changed = true;
            }
        }
        for (index, slot) in updates.live {
            if let Some(place) = self.live_slots.get_mut(index)
                && *place != Some(slot)
            {
                *place = Some(slot);
                changed = true;
            }
        }
        changed
    }

    /// The stable call key of a top-level tool slot when it can join a group.
    fn groupable_call(&self, slot: Slot, view: &TranscriptView<'_>) -> Option<CallKey> {
        match slot {
            Slot::Entry(index) => {
                let Entry::Tool { name, .. } = view.transcript.entries.get(index)? else {
                    return None;
                };
                if !groups::tool_is_groupable(name) {
                    return None;
                }
                let call = self.entry_calls.get(index)?.clone()?;
                call.is_top_level().then_some(call)
            }
            Slot::Live(index) => {
                let span = self.live_spans.get(index)?;
                let call = span.call.clone()?;
                if !call.is_top_level() {
                    return None;
                }
                let run = view.tools.runs.get(index)?;
                if !matches!(span.key, LiveKey::Tool(_)) {
                    return None;
                }
                groups::tool_is_groupable(&run.tool).then_some(call)
            }
        }
    }

    fn reports_for_members(
        &self,
        members: &[GroupMember],
        view: &TranscriptView<'_>,
    ) -> Vec<MemberReport> {
        members
            .iter()
            .filter_map(|member| self.member_report(member.handle.clone(), view))
            .collect()
    }

    fn member_report(
        &self,
        handle: MemberHandle,
        view: &TranscriptView<'_>,
    ) -> Option<MemberReport> {
        match handle {
            MemberHandle::Entry(index) => {
                let Entry::Tool {
                    name,
                    status,
                    content,
                    title,
                    facts,
                    ..
                } = view.transcript.entries.get(index)?
                else {
                    return None;
                };

                Some(tool_report(
                    name,
                    title,
                    status,
                    content,
                    facts.as_ref(),
                    None,
                ))
            }
            MemberHandle::Live(ref call) => {
                let &span = self.live_calls.get(call)?;
                let run = view.tools.runs.get(span)?;
                let (status, content) = match &run.result {
                    Some(result) if result.status == "ok" && run.process_id.is_some() => {
                        ("running", result.content.as_str())
                    }
                    Some(result) => (result.status.as_str(), result.content.as_str()),
                    None => ("running", run.progress.as_str()),
                };

                Some(tool_report(
                    &run.tool,
                    &run.title,
                    status,
                    content,
                    run.facts.as_ref(),
                    Some(&run.arguments),
                ))
            }
        }
    }

    /// Refresh only the groups whose member state changed.
    fn refresh_groups(&mut self, view: &TranscriptView<'_>, changed_live: &[CallKey]) {
        if self.groups.is_empty() || changed_live.is_empty() {
            return;
        }

        let mut dirty = Vec::new();
        for call in changed_live {
            let Some(&span) = self.live_calls.get(call) else {
                continue;
            };
            let Some(Some(group)) = self.live_group.get(span).copied() else {
                continue;
            };
            if group < self.groups.len() && !dirty.contains(&group) {
                dirty.push(group);
            }
        }

        for index in dirty {
            let reports = self.reports_for_members(&self.groups[index].members, view);
            self.groups[index].refresh(reports, view.theme, view.spinner_phase);
            #[cfg(test)]
            {
                self.group_updates += 1;
            }
        }
    }

    /// First and last rendered line of one committed entry, for keeping a
    /// highlighted entry on screen.
    pub(crate) fn entry_line_range(&self, entry: usize) -> Option<(usize, usize)> {
        let segment = self.segments.get(*self.entry_segments.get(entry)?)?;
        let first = segment.content_start();

        Some((first, first + segment.rows.saturating_sub(1)))
    }

    /// Displayed rows of one live block, without its trailing blank lines.
    fn live_row_count(&self, key: &LiveKey) -> Option<usize> {
        let rows = match key {
            LiveKey::Assistant => self.assistant.as_ref()?.renderer.rows().len(),
            LiveKey::Reasoning => {
                1 + if self.show_reasoning {
                    self.reasoning_stream
                        .as_ref()
                        .map_or(0, |block| block.renderer.rows().len())
                } else {
                    0
                }
            }
            _ => self.live_cache.get(key)?.row_count(),
        };

        Some(rows)
    }

    /// One displayed row of a live block.
    fn live_row(&self, key: &LiveKey, offset: usize) -> Option<(Line<'static>, Option<Color>)> {
        match key {
            LiveKey::Assistant => {
                let row = self.assistant.as_ref()?.renderer.rows().get(offset)?;

                Some(assistant_row(row.clone()))
            }
            LiveKey::Reasoning => {
                if offset == 0 {
                    return Some((self.thinking_header.clone(), None));
                }
                let row = self
                    .reasoning_stream
                    .as_ref()?
                    .renderer
                    .rows()
                    .get(offset - 1)?;

                Some((reasoning_row(row.clone(), &self.theme), None))
            }
            _ => {
                let block = self.live_cache.get(key)?;

                Some((block.line(offset)?.clone(), block.band(offset)))
            }
        }
    }

    /// Resolve one rendered line to the block and row that produced it.
    fn resolve(&self, index: usize) -> Option<ResolvedLine> {
        let position = self
            .segments
            .partition_point(|segment| segment.end() <= index);
        let segment = self.segments.get(position)?;
        let offset = index.checked_sub(segment.start)?;

        if segment.gap && offset == 0 {
            return Some(ResolvedLine::Blank);
        }

        let offset = offset.saturating_sub(usize::from(segment.gap));

        Some(match segment.kind {
            SegmentKind::Entry(index) => ResolvedLine::Entry { index, offset },
            SegmentKind::Live(index) => ResolvedLine::Live { index, offset },
            SegmentKind::Group(index) => ResolvedLine::Group { index, offset },
        })
    }

    fn group_member_row_key(&self, member: &GroupMember) -> Option<RowKey> {
        self.group_member_row_key_ref(member).cloned()
    }

    fn group_member_row_key_ref(&self, member: &GroupMember) -> Option<&RowKey> {
        match &member.handle {
            MemberHandle::Entry(entry) => self.entry_keys.get(*entry),
            MemberHandle::Live(call) => {
                let span = *self.live_calls.get(call)?;
                let key = &self.live_spans.get(span)?.key;

                self.live_keys.get(key)
            }
        }
    }

    fn live_block_for_call(&self, call: &CallKey) -> Option<&LiveBlock> {
        let span = *self.live_calls.get(call)?;
        let span = self.live_spans.get(span)?;

        self.live_cache.get(&span.key)
    }

    fn group_member_open(&self, member: &GroupMember) -> bool {
        self.expanded
            || self
                .group_member_row_key_ref(member)
                .is_some_and(|key| self.open_rows.contains(key))
    }

    fn group_member_rows(&self, member: &GroupMember) -> usize {
        match &member.handle {
            MemberHandle::Entry(entry) => self.entries.get(*entry).map_or(1, |layout| {
                if self.group_member_open(member) {
                    layout.lines.len().max(1)
                } else {
                    1
                }
            }),
            MemberHandle::Live(call) => self.live_block_for_call(call).map_or(1, |block| {
                if self.group_member_open(member) {
                    block.row_count().max(1)
                } else {
                    1
                }
            }),
        }
    }

    fn group_list_visible(&self, index: usize) -> bool {
        let Some(group) = self.groups.get(index) else {
            return false;
        };
        if group.members.len() == 1 {
            return self
                .members(group)
                .next()
                .is_some_and(|member| self.group_member_open(member));
        }

        self.open_group_keys.contains(&group.key)
            || (!self.closed_group_keys.contains(&group.key)
                && group
                    .members
                    .iter()
                    .any(|member| self.group_member_open(member)))
    }

    fn group_closed_for_detail(&self, index: usize) -> bool {
        self.groups.get(index).is_some_and(|group| {
            group.members.len() > 1 && self.closed_group_keys.contains(&group.key)
        })
    }

    fn entry_detail_hidden(&self, index: usize) -> bool {
        self.entry_group
            .get(index)
            .copied()
            .flatten()
            .is_some_and(|group| self.group_closed_for_detail(group))
    }

    fn members<'a>(&'a self, group: &'a ToolGroup) -> impl Iterator<Item = &'a GroupMember> {
        group.members.iter()
    }

    fn group_rows(&self, index: usize) -> usize {
        #[cfg(test)]
        {
            self.group_row_scans
                .set(self.group_row_scans.get().wrapping_add(1));
        }
        let Some(group) = self.groups.get(index) else {
            return 0;
        };
        if group.members.len() == 1 {
            let member = &group.members[0];
            return if self.group_member_open(member) {
                self.group_member_rows(member)
            } else {
                1
            };
        }
        if !self.group_list_visible(index) {
            return 1;
        }

        1 + group
            .members
            .iter()
            .map(|member| self.group_member_rows(member))
            .sum::<usize>()
    }

    fn group_member_row(
        &self,
        member: &GroupMember,
        offset: usize,
    ) -> Option<(Line<'static>, Option<Color>, Option<RowKey>)> {
        match &member.handle {
            MemberHandle::Entry(entry) => {
                let layout = self.entries.get(*entry)?;
                let line = layout.lines.get(offset)?.clone();
                let band = layout.bands.get(offset).copied().flatten();
                let action = layout.actions.get(offset).cloned().flatten();
                Some((line, band, action))
            }
            MemberHandle::Live(call) => {
                let block = self.live_block_for_call(call)?;
                let line = block.line(offset)?.clone();
                let band = block.band(offset);
                let action = block.action(offset).cloned();
                Some((line, band, action))
            }
        }
    }

    fn group_row(
        &self,
        index: usize,
        offset: usize,
    ) -> Option<(Line<'static>, Option<Color>, Option<RowKey>)> {
        let group = self.groups.get(index)?;
        if group.members.len() == 1 {
            let member = &group.members[0];
            if self.group_member_open(member) {
                return self.group_member_row(member, offset);
            }
            if offset != 0 {
                return None;
            }
            let line = inset(group.summary(self.content_width), None);
            return Some((line, None, self.group_member_row_key(member)));
        }

        if !self.group_list_visible(index) {
            if offset != 0 {
                return None;
            }
            let line = inset(group.summary(self.content_width), None);
            return Some((line, None, Some(RowKey::Group(group.key.clone()))));
        }

        if offset == 0 {
            let line = inset(group.summary(self.content_width), None);
            return Some((line, None, Some(RowKey::Group(group.key.clone()))));
        }

        let mut cursor = 1usize;
        for member in &group.members {
            let rows = self.group_member_rows(member);
            if offset < cursor + rows {
                return self.group_member_row(member, offset - cursor).map(
                    |(mut line, band, action)| {
                        line.spans
                            .insert(0, Span::raw(" ".repeat(GROUP_CHILD_INDENT)));
                        (line, band, action)
                    },
                );
            }
            cursor += rows;
        }
        None
    }

    /// Indentation added to rows rendered inside an open multi-call group.
    fn group_child_indent_at(&self, line: usize) -> usize {
        let Some(resolved) = self.resolve(line) else {
            return 0;
        };
        self.group_child_indent_for(resolved)
    }

    fn group_child_indent_for(&self, resolved: ResolvedLine) -> usize {
        if let ResolvedLine::Group { index, offset } = resolved
            && offset > 0
            && self
                .groups
                .get(index)
                .is_some_and(|group| group.members.len() > 1)
        {
            return GROUP_CHILD_INDENT;
        }

        0
    }

    /// The stable row key and intra-row offset that anchor one rendered row
    /// of a group. Folded rows resolve to the visible summary row; open
    /// member blocks expose offsets relative to their own block start.
    fn group_row_anchor(&self, index: usize, offset: usize) -> Option<(RowKey, usize)> {
        let group = self.groups.get(index)?;
        if group.members.len() == 1 {
            let member = &group.members[0];
            let key = self.group_member_row_key(member)?;
            if self.group_member_open(member) {
                return Some((key, offset));
            }
            return (offset == 0).then_some((key, 0));
        }

        if !self.group_list_visible(index) {
            return (offset == 0).then(|| (RowKey::Group(group.key.clone()), 0));
        }
        if offset == 0 {
            return Some((RowKey::Group(group.key.clone()), 0));
        }

        let mut cursor = 1usize;
        for member in &group.members {
            let rows = self.group_member_rows(member);
            if offset < cursor + rows {
                let key = self.group_member_row_key(member)?;
                return Some((key, offset - cursor));
            }
            cursor += rows;
        }
        None
    }

    fn group_segment(&self, index: usize) -> Option<&Segment> {
        let segment = *self.group_segments.get(index)?;
        if segment == usize::MAX {
            return None;
        }

        self.segments.get(segment)
    }

    fn group_member_start(&self, group_index: usize, entry_index: usize) -> Option<usize> {
        let group = self.groups.get(group_index)?;
        if !group.members.iter().any(
            |member| matches!(member.handle, MemberHandle::Entry(entry) if entry == entry_index),
        ) {
            return None;
        }
        let slot = self.entry_slots.get(entry_index).copied().flatten()?;
        if !slot.open {
            return None;
        }
        let segment = self.segments.get(slot.segment)?;

        Some(segment.content_start() + slot.row)
    }

    /// Absolute line of one image cell row, after any card above it moved it.
    fn image_start(&self, placement: &ImagePlacement) -> Option<usize> {
        if let Some(group) = self.entry_group.get(placement.entry).copied().flatten() {
            let start = self.group_member_start(group, placement.entry)?;
            return Some(start + placement.offset);
        }

        let segment = self
            .segments
            .get(*self.entry_segments.get(placement.entry)?)?;

        Some(segment.content_start() + placement.offset)
    }

    /// The anchor for a rendered line. The busy line and lines past the
    /// transcript have none.
    fn anchor_at(&self, line: usize) -> Option<Anchor> {
        let position = self
            .segments
            .partition_point(|segment| segment.end() <= line);
        let segment = self.segments.get(position)?;
        let offset = line
            .saturating_sub(segment.content_start())
            .min(segment.rows.saturating_sub(1));

        Some(match &segment.kind {
            SegmentKind::Entry(index) => Anchor::Entry {
                index: *index,
                offset,
            },
            SegmentKind::Live(index) => {
                let key = &self.live_spans.get(*index)?.key;
                if matches!(key, LiveKey::Busy) {
                    return None;
                }
                Anchor::Live {
                    key: key.clone(),
                    offset,
                }
            }
            SegmentKind::Group(index) => {
                let (key, row_offset) = self.group_row_anchor(*index, offset)?;
                Anchor::Row {
                    key,
                    offset: row_offset,
                }
            }
        })
    }

    /// The line an anchor resolves to now, or `None` when its block is gone.
    fn line_of_anchor(&self, anchor: &Anchor) -> Option<usize> {
        if let Some(cached) = self.anchor_line_cache.borrow().as_ref()
            && cached.revision == self.geometry_revision
            && &cached.anchor == anchor
        {
            return cached.line;
        }

        let line = if let Anchor::Row { key, offset } = anchor {
            self.line_of_key(key, *offset)
        } else {
            let segment = match anchor {
                Anchor::Entry { index, .. } => {
                    self.segments.get(*self.entry_segments.get(*index)?)?
                }
                Anchor::Live { key, .. } => {
                    let index = *self.live_span_by_key.get(key)?;

                    self.segments.get(*self.live_segments.get(index)?)?
                }
                Anchor::Row { .. } => unreachable!(),
            };
            let offset = match anchor {
                Anchor::Entry { offset, .. } | Anchor::Live { offset, .. } => *offset,
                Anchor::Row { .. } => unreachable!(),
            };

            Some(segment.content_start() + offset.min(segment.rows.saturating_sub(1)))
        };

        *self.anchor_line_cache.borrow_mut() = Some(AnchorLineCache {
            anchor: anchor.clone(),
            revision: self.geometry_revision,
            line,
        });

        line
    }

    /// The stable row key and intra-row offset of one rendered line, when it
    /// resolves to a committed row or an identified live block.
    fn key_anchor_at(&self, line: usize) -> Option<(RowKey, usize)> {
        match self.resolve(line)? {
            ResolvedLine::Blank => None,
            ResolvedLine::Entry { index, offset } => {
                let key = self.entry_keys.get(index)?.clone();
                Some((key, offset))
            }
            ResolvedLine::Live { index, offset } => {
                let span = self.live_spans.get(index)?;
                let key = self.live_keys.get(&span.key)?.clone();
                Some((key, offset))
            }
            ResolvedLine::Group { index, offset } => self.group_row_anchor(index, offset),
        }
    }

    fn row_key_for_resolved(&self, resolved: ResolvedLine) -> Option<RowKey> {
        match resolved {
            ResolvedLine::Blank => None,
            ResolvedLine::Entry { index, offset } => self
                .entries
                .get(index)?
                .actions
                .get(offset)
                .cloned()
                .flatten(),
            ResolvedLine::Live { index, offset } => {
                let key = &self.live_spans.get(index)?.key;
                self.live_cache.get(key)?.action(offset).cloned()
            }
            ResolvedLine::Group { index, offset } => self
                .group_row(index, offset)
                .and_then(|(_, _, action)| action),
        }
    }

    /// The interactive row action at one rendered line, separate from text.
    pub fn row_key_at(&self, line: usize) -> Option<RowKey> {
        self.row_key_for_resolved(self.resolve(line)?)
    }

    fn row_mentions_for(&self, resolved: ResolvedLine) -> &[MentionSpan] {
        match resolved {
            ResolvedLine::Blank => &[],
            ResolvedLine::Entry { index, offset } => self
                .entries
                .get(index)
                .and_then(|layout| layout.mentions.get(offset))
                .map(Vec::as_slice)
                .unwrap_or(&[]),
            ResolvedLine::Live { index, offset } => self
                .live_spans
                .get(index)
                .and_then(|span| self.live_cache.get(&span.key))
                .map_or(&[], |block| block.mentions(offset)),
            ResolvedLine::Group { index, offset } => {
                let Some(group) = self.groups.get(index) else {
                    return &[];
                };
                if group.members.len() == 1 {
                    let member = &group.members[0];
                    if !self.group_member_open(member) {
                        return &[];
                    }
                    return self.group_member_mentions(member, offset).unwrap_or(&[]);
                }
                if !self.group_list_visible(index) || offset == 0 {
                    return &[];
                }
                let mut cursor = 1usize;
                for member in &group.members {
                    let rows = self.group_member_rows(member);
                    if offset < cursor + rows {
                        return self
                            .group_member_mentions(member, offset - cursor)
                            .unwrap_or(&[]);
                    }
                    cursor += rows;
                }
                &[]
            }
        }
    }

    fn group_member_mentions(&self, member: &GroupMember, offset: usize) -> Option<&[MentionSpan]> {
        match &member.handle {
            MemberHandle::Entry(entry) => self
                .entries
                .get(*entry)?
                .mentions
                .get(offset)
                .map(Vec::as_slice),
            MemberHandle::Live(call) => {
                let block = self.live_block_for_call(call)?;

                Some(block.mentions(offset))
            }
        }
    }

    /// The stable logical row key containing a rendered line, even when the
    /// line is body text without its own action.
    fn focus_key_for_line(&self, line: usize) -> Option<RowKey> {
        self.focus_key_for_resolved(self.resolve(line)?)
    }

    fn focus_key_for_resolved(&self, resolved: ResolvedLine) -> Option<RowKey> {
        match resolved {
            ResolvedLine::Blank => None,
            ResolvedLine::Entry { index, .. } => {
                let layout = self.entries.get(index)?;
                layout
                    .actions
                    .iter()
                    .any(Option::is_some)
                    .then(|| self.entry_keys.get(index).cloned())
                    .flatten()
            }
            ResolvedLine::Live { index, .. } => {
                let span = self.live_spans.get(index)?;
                let block = self.live_cache.get(&span.key)?;
                block
                    .has_actions()
                    .then(|| self.live_keys.get(&span.key).cloned())
                    .flatten()
            }
            ResolvedLine::Group { index, .. } => {
                let group = self.groups.get(index)?;
                if group.members.len() > 1 {
                    Some(RowKey::Group(group.key.clone()))
                } else {
                    self.group_member_row_key(&group.members[0])
                }
            }
        }
    }

    /// Whether a line's direct action is the header/summary of its group or
    /// top-level call, rather than a detail child action.
    fn is_summary_action_at(&self, line: usize, key: &RowKey) -> bool {
        match self.resolve(line) {
            Some(ResolvedLine::Group { index, offset }) => {
                offset == 0
                    && self
                        .group_row(index, 0)
                        .and_then(|(_, _, action)| action)
                        .as_ref()
                        == Some(key)
            }
            Some(ResolvedLine::Entry { index, .. }) => {
                self.entry_keys.get(index) == Some(key)
                    && self.row_key_at(line).as_ref() == Some(key)
            }
            Some(ResolvedLine::Live { index, .. }) => {
                let span = self.live_spans.get(index);
                span.is_some_and(|span| self.live_keys.get(&span.key) == Some(key))
                    && self.row_key_at(line).as_ref() == Some(key)
            }
            _ => false,
        }
    }

    /// The nearest bottom visible group summary, or the containing group/call
    /// when the viewport is inside a scrolled-off body.
    pub(crate) fn default_focus_target(&self, start: usize, end: usize) -> Option<RowKey> {
        let end = end.min(self.total_lines());

        for line in (start..end).rev() {
            if let Some(key) = self.row_key_at(line)
                && self.is_summary_action_at(line, &key)
            {
                return Some(key);
            }
        }
        for line in (start..end).rev() {
            if let Some(key) = self.focus_key_for_line(line) {
                return Some(key);
            }
        }

        None
    }

    /// The containing focusable row for a rendered line, used when a focused
    /// child folds under its parent.
    pub(crate) fn focus_key_at_line(&self, line: usize) -> Option<RowKey> {
        self.focus_key_for_line(line)
    }

    /// Publish clipped interactive hit rectangles for one rendered viewport.
    ///
    /// Row geometry comes from the layout's own action metadata; no rendered
    /// text is parsed. Every rectangle is clipped to the rendered transcript
    /// area, and the layout revision bumps whenever the tagged view or visible
    /// geometry changes.
    pub(crate) fn publish_hits(
        &mut self,
        view: crate::state::ViewKey,
        start: usize,
        end: usize,
        area: Rect,
        previous_revision: u64,
    ) -> Arc<Vec<RowHit>> {
        let total = self.total_lines();
        let end = end.min(total);
        let width = area.width.saturating_sub(TRANSCRIPT_RIGHT_INSET);
        let mut hits = Vec::new();

        if width > 0 && area.height > 0 {
            for line in start..end {
                let offset = line.saturating_sub(start);
                if offset >= area.height as usize {
                    break;
                }
                let Some(resolved) = self.resolve(line) else {
                    continue;
                };
                if matches!(resolved, ResolvedLine::Blank) {
                    continue;
                }
                let y = area.y.saturating_add(offset as u16);

                if let Some(row) = self.row_key_for_resolved(resolved) {
                    hits.push(RowHit {
                        row,
                        line,
                        rect: Rect::new(area.x, y, width, 1),
                    });
                }
                let extra = self.group_child_indent_for(resolved);
                for mention in self.row_mentions_for(resolved) {
                    let start_col = mention.columns.start + extra;
                    let width_columns = width as usize;
                    if start_col >= width_columns {
                        continue;
                    }
                    let end_col = (mention.columns.end + extra).min(width_columns);
                    if end_col <= start_col {
                        continue;
                    }
                    let Ok(x_offset) = u16::try_from(start_col) else {
                        continue;
                    };
                    let Some(x) = area.x.checked_add(x_offset) else {
                        continue;
                    };
                    if x >= area.right() {
                        continue;
                    }
                    let cells = u16::try_from(end_col - start_col).unwrap_or(u16::MAX);
                    let cells = cells.min(area.right().saturating_sub(x));
                    if cells == 0 {
                        continue;
                    }
                    hits.push(RowHit {
                        row: mention.row.clone(),
                        line,
                        rect: Rect::new(x, y, cells, 1),
                    });
                }
            }
        }

        let signature = HitSignature {
            view: view.clone(),
            entries_revision: self.entries_revision,
            index_entries_revision: self.index_entries_revision,
            total,
            start,
            end,
            area,
        };
        let same = self.hit_signature.as_ref() == Some(&signature)
            && self.hits.as_slice() == hits.as_slice();
        if !same {
            self.hit_revision = self.hit_revision.max(previous_revision).wrapping_add(1);
            self.hit_signature = Some(signature);
        }
        self.hit_view = Some(view);
        let hits = Arc::new(hits);
        self.hits = Arc::clone(&hits);

        hits
    }

    pub fn hits(&self) -> &[RowHit] {
        self.hits.as_slice()
    }

    pub fn hit_view(&self) -> Option<&crate::state::ViewKey> {
        self.hit_view.as_ref()
    }

    pub fn hit_revision(&self) -> u64 {
        self.hit_revision
    }

    /// The top visible row's logical anchor, scanning past spacer lines.
    pub(crate) fn row_anchor_at(&self, line: usize) -> Option<(RowKey, usize)> {
        let total = self.total_lines();

        for index in line..total {
            if let Some(anchor) = self.key_anchor_at(index) {
                return Some(anchor);
            }
        }
        for index in (0..line.min(total)).rev() {
            if let Some(anchor) = self.key_anchor_at(index) {
                return Some(anchor);
            }
        }

        None
    }

    /// The line of one logical row key at its intra-row offset, or `None` when
    /// the row is folded or no longer present.
    fn line_of_key(&self, key: &RowKey, offset: usize) -> Option<usize> {
        if let RowKey::Group(group_key) = key
            && let Some(&group_index) = self.group_positions.get(group_key)
            && let Some(segment) = self.group_segment(group_index)
            && segment.rows > 0
        {
            return Some(segment.content_start());
        }

        // A member call key resolves through its owner's slot: a folded member
        // lands on its summary row, an open member on its own offset range.
        if let Some(&index) = self.entry_primary.get(key)
            && let Some(line) =
                self.resolve_primary_slot(self.entry_slots.get(index).copied().flatten(), offset)
        {
            return Some(line);
        }
        if let Some(&index) = self.live_primary.get(key)
            && let Some(line) =
                self.resolve_primary_slot(self.live_slots.get(index).copied().flatten(), offset)
        {
            return Some(line);
        }

        // Source, nested, agent and mention keys are indexed by owner row when
        // a layout is built, so a lookup never scans entries, live blocks or
        // groups for the matching action.
        if let Some(targets) = self.detail_keys.get(key) {
            for target in targets {
                if let Some(line) = self.resolve_detail_target(target) {
                    return Some(line);
                }
            }
        }

        None
    }

    fn resolve_primary_slot(&self, slot: Option<OwnerSlot>, offset: usize) -> Option<usize> {
        let slot = slot?;
        let segment = self.segments.get(slot.segment)?;
        if segment.rows == 0 {
            return None;
        }
        let row = if slot.open {
            slot.row + offset.min(slot.rows.saturating_sub(1))
        } else {
            slot.row
        };

        Some(segment.content_start() + row)
    }

    fn resolve_detail_target(&self, target: &DetailTarget) -> Option<usize> {
        match &target.owner {
            DetailOwner::Entry(index) => {
                let slot = self.entry_slots.get(*index).copied().flatten()?;
                if !slot.open {
                    return None;
                }
                let segment = self.segments.get(slot.segment)?;
                if segment.rows == 0 || target.row >= slot.rows {
                    return None;
                }

                Some(segment.content_start() + slot.row + target.row)
            }
            DetailOwner::Live(key) => {
                let span_index = *self.live_span_by_key.get(key)?;
                let slot = self.live_slots.get(span_index).copied().flatten()?;
                if !slot.open {
                    return None;
                }
                let segment = self.segments.get(slot.segment)?;
                if segment.rows == 0 {
                    return None;
                }
                let row_offset = match target.section {
                    DetailSection::Header | DetailSection::Layout => target.row,
                    DetailSection::Body => self.live_cache.get(key)?.lines.len() + target.row,
                };
                if row_offset >= slot.rows {
                    return None;
                }

                Some(segment.content_start() + slot.row + row_offset)
            }
        }
    }

    /// Resolve a row key to a line, falling back to the nearest visible
    /// ancestor when a folded row is hidden.
    pub(crate) fn line_of_row_anchor(&self, key: &RowKey, offset: usize) -> Option<usize> {
        if let Some(cached) = self.row_anchor_cache.borrow().as_ref()
            && cached.revision == self.geometry_revision
            && cached.offset == offset
            && &cached.key == key
        {
            return cached.line;
        }

        let mut current = Some(key.clone());
        let mut line = None;

        for _ in 0..8 {
            let Some(row) = current else {
                break;
            };
            if let Some(found) = self.line_of_key(&row, offset) {
                line = Some(found);

                break;
            }
            current = row.ancestor();
        }

        *self.row_anchor_cache.borrow_mut() = Some(RowAnchorCache {
            key: key.clone(),
            offset,
            revision: self.geometry_revision,
            line,
        });

        line
    }

    /// Total number of rendered transcript lines, including live blocks and the
    /// busy line.
    pub fn total_lines(&self) -> usize {
        self.segments.last().map_or(0, Segment::end)
    }

    /// Total lines produced by the previous sync, before new content arrived.
    pub fn previous_total(&self) -> usize {
        self.previous_total
    }

    /// Committed entries laid out so far.
    ///
    /// Tests read this to pin the performance contract: appending an entry and
    /// rewriting one card each re-render that entry alone, never the whole
    /// transcript.
    #[cfg(test)]
    pub(crate) fn entry_builds(&self) -> usize {
        self.entry_builds
    }

    /// Remember the line count of this render for the next scroll anchor.
    pub fn record_total(&mut self, total: usize) {
        self.previous_total = total;
    }

    fn tail_has_band(&self) -> bool {
        let Some(last) = self.total_lines().checked_sub(1) else {
            return false;
        };

        match self.resolve(last) {
            Some(ResolvedLine::Entry { index, offset }) => {
                self.entries[index].bands[offset].is_some()
            }
            Some(ResolvedLine::Live { index, offset }) => self
                .live_cache
                .get(&self.live_spans[index].key)
                .is_some_and(|block| block.band(offset).is_some()),
            Some(ResolvedLine::Group { index, offset }) => self
                .group_row(index, offset)
                .is_some_and(|(_, band, _)| band.is_some()),
            _ => false,
        }
    }

    /// Build only the requested slice of rendered lines, each with an optional
    /// inset band color.
    pub fn visible_lines(&self, start: usize, end: usize) -> Vec<(Line<'static>, Option<Color>)> {
        let total = self.total_lines();
        let end = end.min(total);
        let start = start.min(end);
        let mut lines = Vec::with_capacity(end - start);

        for index in start..end {
            let line = match self.resolve(index) {
                Some(ResolvedLine::Blank) => (Line::from(""), None),
                Some(ResolvedLine::Entry { index, offset }) => {
                    let layout = &self.entries[index];

                    (layout.lines[offset].clone(), layout.bands[offset])
                }
                Some(ResolvedLine::Live { index, offset }) => self
                    .live_row(&self.live_spans[index].key, offset)
                    .unwrap_or_else(|| (Line::from(""), None)),
                Some(ResolvedLine::Group { index, offset }) => self
                    .group_row(index, offset)
                    .map(|(line, band, _)| (line, band))
                    .unwrap_or_else(|| (Line::default(), None)),
                None => (Line::default(), None),
            };

            lines.push(line);
        }

        lines
    }

    /// The rendered text of one line, gutters included.
    pub fn line_text(&self, index: usize) -> Option<String> {
        self.line_at(index).map(|(line, _)| line.to_string())
    }

    fn line_at(&self, index: usize) -> Option<(Line<'static>, usize)> {
        let child_indent = self.group_child_indent_at(index);

        match self.resolve(index)? {
            ResolvedLine::Blank => Some((Line::from(""), 0)),
            ResolvedLine::Entry { index, offset } => {
                let layout = self.entries.get(index)?;
                let line = layout.lines.get(offset)?;

                Some((line.clone(), layout.gutter))
            }
            ResolvedLine::Live { index, offset } => {
                let key = &self.live_spans.get(index)?.key;
                let gutter = match key {
                    LiveKey::Assistant | LiveKey::Reasoning => CONTENT_GUTTER,
                    _ => self.live_cache.get(key)?.gutter,
                };

                Some((self.live_row(key, offset)?.0, gutter))
            }
            ResolvedLine::Group { index, offset } => {
                let (line, _, _) = self.group_row(index, offset)?;
                let gutter = CONTENT_GUTTER + child_indent;

                Some((line, gutter))
            }
        }
    }

    /// Text covered by a selection, one rendered line per entry, with each
    /// block's gutter removed and trailing spaces trimmed.
    ///
    /// A range that ends at column zero does not include the trailing line: a
    /// drag that ends after the last newline reads as whole lines only.
    pub fn selection_text(&self, start: Point, end: Point) -> String {
        let end = if end.column == 0 && end.line > start.line {
            Point::new(end.line - 1, usize::MAX)
        } else {
            end
        };
        let mut lines = Vec::new();

        for index in start.line..=end.line {
            let Some((line, gutter)) = self.line_at(index) else {
                continue;
            };
            // The cell buffer drops every control character, so the copy
            // must drop the same characters before column offsets are applied.
            let chars = visible_chars(&line.to_string());
            let content_start = char_boundary_at_cell(&chars, gutter);
            let content = &chars[content_start..];
            let from = if index == start.line {
                start.column.saturating_sub(gutter)
            } else {
                0
            };
            let to = if index == end.line {
                end.column.saturating_sub(gutter)
            } else {
                usize::MAX
            };
            let from = char_boundary_at_cell(content, from);
            let to = char_boundary_at_cell(content, to).max(from);

            lines.push(
                content[from..to]
                    .iter()
                    .collect::<String>()
                    .trim_end()
                    .to_owned(),
            );
        }

        lines.join("\n")
    }
}

/// Characters the terminal renders in cells: control characters are dropped.
pub(crate) fn visible_chars(text: &str) -> Vec<char> {
    text.chars()
        .filter(|character| !character.is_control())
        .collect()
}

/// Number of characters that begin before the display cell boundary `cell`.
///
/// Zero-width characters attach to the cell of the visible character before
/// them, so a boundary after a base glyph keeps its combining marks.
fn char_boundary_at_cell(chars: &[char], cell: usize) -> usize {
    let mut cells = 0;
    let mut base_start = 0;
    let mut boundary = 0;

    for &character in chars {
        let width = character_width(character);
        let start = if width == 0 { base_start } else { cells };

        if start >= cell {
            break;
        }

        boundary += 1;

        if width > 0 {
            cells += width;
            base_start = start;
        }
    }

    boundary
}

/// Character whose rendered cells contain `cell`, or the end of the line.
pub(crate) fn char_at_cell(chars: &[char], cell: usize) -> usize {
    let mut cells = 0;

    for (index, &character) in chars.iter().enumerate() {
        let width = character_width(character);

        if width == 0 {
            continue;
        }

        if cell < cells + width {
            return index;
        }

        cells += width;
    }

    chars.len()
}

/// Display cell column where the character at `index` begins.
pub(crate) fn cell_at_char(chars: &[char], index: usize) -> usize {
    chars
        .iter()
        .take(index)
        .map(|&character| character_width(character))
        .sum()
}

fn register_layout_keys(
    detail_keys: &mut HashMap<RowKey, Vec<DetailTarget>>,
    owner: &DetailOwner,
    section: DetailSection,
    actions: &[Option<RowKey>],
    mentions: &[Vec<MentionSpan>],
) -> Vec<RowKey> {
    let mut keys = Vec::new();
    for (row, action) in actions.iter().enumerate() {
        if let Some(key) = action {
            detail_keys
                .entry(key.clone())
                .or_default()
                .push(DetailTarget {
                    owner: owner.clone(),
                    section,
                    row,
                });
            keys.push(key.clone());
        }
    }
    for (row, row_mentions) in mentions.iter().enumerate() {
        for mention in row_mentions {
            detail_keys
                .entry(mention.row.clone())
                .or_default()
                .push(DetailTarget {
                    owner: owner.clone(),
                    section,
                    row,
                });
            keys.push(mention.row.clone());
        }
    }

    keys
}

fn remove_detail_targets(
    detail_keys: &mut HashMap<RowKey, Vec<DetailTarget>>,
    keys: &[RowKey],
    owner: &DetailOwner,
    section: DetailSection,
) {
    for key in keys {
        let empty = {
            let Some(targets) = detail_keys.get_mut(key) else {
                continue;
            };
            targets.retain(|target| !(target.owner == *owner && target.section == section));
            targets.is_empty()
        };
        if empty {
            detail_keys.remove(key);
        }
    }
}

/// Combine a live run's streamed bytes with its result without duplicating a
/// final result that already repeats the streamed text.
fn live_content(run: &crate::state::ToolRun) -> String {
    let mut content = match &run.result {
        Some(result) if run.process_id.is_some() => {
            // A background launch receipt and its process output are separate
            // structural streams; keep both verbatim.
            if run.progress.is_empty() {
                result.content.clone()
            } else if result.content.is_empty() {
                run.progress.clone()
            } else {
                format!("{}\n{}", result.content, run.progress)
            }
        }
        Some(result) => result.content.clone(),
        None => run.progress.clone(),
    };

    if run.truncated && !run.progress.is_empty() {
        content.push_str("\n[streamed output truncated]\n");
    }

    content
}

/// Feed a streaming block its newest text, re-rendering only when it changed.
fn sync_stream(
    block: &mut Option<StreamingBlock>,
    text: &str,
    generation: u64,
    width: usize,
    theme: Theme,
) -> bool {
    let stale = block
        .as_ref()
        .is_none_or(|block| block.generation != generation || block.width != width);

    if !stale {
        return false;
    }

    if block.as_ref().is_none_or(|block| block.width != width) {
        *block = Some(StreamingBlock {
            renderer: crate::markdown::StreamingRenderer::new(width, theme),
            generation,
            width,
        });
    }

    if let Some(block) = block.as_mut() {
        block.renderer.render(text);
        block.generation = generation;
    }

    true
}

pub(crate) const CARD_GUTTER: &str = "  ";
const CONTENT_GUTTER: usize = 5;
const GROUP_CHILD_INDENT: usize = 2;
/// Most per-row ANSI parses retained across a layout lifecycle.
const ANSI_CACHE_CAP: usize = 32;
/// Estimated byte budget for cached ANSI parses and wrapped rows.
const ANSI_CACHE_BYTES: usize = 4 * 1024 * 1024;
pub(crate) const TRANSCRIPT_RIGHT_INSET: u16 = 2;

fn inset(mut line: Line<'static>, ruler: Option<Color>) -> Line<'static> {
    if let Some(color) = ruler {
        line.spans.splice(
            ..0,
            [
                Span::raw(CARD_GUTTER),
                Span::styled("┃", Style::default().fg(color)),
                Span::raw("  "),
            ],
        );
    } else {
        line.spans.insert(0, Span::raw("     "));
    }
    line
}

fn part_entry(lines: Vec<Line<'static>>) -> EntryLayout {
    let bands = vec![None; lines.len()];
    EntryLayout {
        lines: lines.into_iter().map(|line| inset(line, None)).collect(),
        bands,
        gutter: CONTENT_GUTTER,
        actions: Vec::new(),
        mentions: Vec::new(),
    }
}

fn block_entry(
    mut lines: Vec<Line<'static>>,
    theme: &Theme,
    border: Color,
    padded: bool,
) -> EntryLayout {
    if padded {
        lines.insert(0, Line::default());
        lines.push(Line::default());
    }

    let bands = vec![Some(theme.raised); lines.len()];
    EntryLayout {
        lines: lines
            .into_iter()
            .map(|line| inset(line, Some(border)))
            .collect(),
        bands,
        gutter: CONTENT_GUTTER,
        actions: Vec::new(),
        mentions: Vec::new(),
    }
}

fn text_rows(text: &str, width: usize, style: Style) -> impl Iterator<Item = Line<'static>> + '_ {
    visible_ranges(text, width.max(1))
        .into_iter()
        .map(move |(start, end)| Line::styled(text[start..end].to_owned(), style))
}

pub(crate) fn mode_tint(theme: &Theme, mode: Mode) -> Color {
    match mode {
        Mode::Plan => theme.warning,
        Mode::Coding => theme.accent,
    }
}

pub(crate) fn mode_title(mode: Mode) -> &'static str {
    match mode {
        Mode::Plan => "Plan",
        Mode::Coding => "Coding",
    }
}

/// Build one entry's layout, returning the image rows it reserved.
///
/// `previews` receives a decode request for every image the entry renders, so an
/// entry carrying images can report the widget rectangles the renderer paints.
/// Every caller reserves the rows: a layout built without them would disagree
/// with the placements the renderer paints.
struct EntryBuildCtx<'a> {
    width: usize,
    theme: &'a Theme,
    show_reasoning: bool,
    expanded: bool,
    detail_hidden: bool,
    open_rows: &'a HashSet<RowKey>,
    ansi: &'a mut HashMap<RowKey, AnsiCache>,
    highlights: &'a mut crate::markdown::HighlightCache,
    previews: &'a mut ImagePreviews,
    tick: u64,
}

fn build_entry_with_images(
    entry: &Entry,
    key: Option<&RowKey>,
    ctx: &mut EntryBuildCtx<'_>,
) -> (EntryLayout, Vec<(usize, PreviewKey, u16, u16)>) {
    let width = ctx.width;
    let theme = ctx.theme;
    let show_reasoning = ctx.show_reasoning;
    let expanded = ctx.expanded;
    let open_rows = ctx.open_rows;
    let previews = &mut *ctx.previews;
    match entry {
        Entry::User(text, mode) => (
            block_entry(
                text_rows(text, width, Style::default().fg(theme.fg)).collect(),
                theme,
                mode_tint(theme, *mode),
                true,
            ),
            Vec::new(),
        ),
        Entry::Skill {
            invocation,
            content,
            truncated,
        } => (
            detail_entry(invocation.label(), content, *truncated, key, ctx),
            Vec::new(),
        ),
        Entry::Compaction {
            checkpoint,
            covered_messages,
            summary,
        } => {
            let (title, body) = if let Some(meta) = checkpoint {
                let mut title = format!(
                    "Compacted · ~{} → ~{} input tokens",
                    crate::ui::format_tokens(Some(meta.before)),
                    crate::ui::format_tokens(Some(meta.after))
                );
                if meta.before > meta.after {
                    title.push_str(&format!(
                        " · {}% smaller",
                        (u128::from(meta.before - meta.after) * 100) / u128::from(meta.before)
                    ));
                }
                let body = format!(
                    "{} read · {} replaced · {} retained · {} chars · {} ms\n{}\n{summary}",
                    meta.read,
                    meta.replaced,
                    meta.retained,
                    meta.summary_chars,
                    meta.elapsed_ms,
                    meta.label(*covered_messages)
                );
                (title, body)
            } else {
                (
                    format!("Compacted {covered_messages} messages"),
                    summary.clone(),
                )
            };
            (detail_entry(title, &body, false, key, ctx), Vec::new())
        }
        Entry::Images(images) => images_layout(images, width, theme, previews),
        Entry::Assistant(text) => (markdown_entry(text, width, theme), Vec::new()),
        Entry::Reasoning { text, duration } => (
            reasoning_entry(text, *duration, width, theme, show_reasoning),
            Vec::new(),
        ),
        Entry::TurnSummary {
            mode,
            model,
            duration,
            rate,
        } => {
            let dim = Style::default().fg(theme.dim);
            let suffix = format!(
                " · {}{}",
                format_tool_duration(*duration),
                rate.map_or_else(String::new, |rate| format!(" · {rate:.0} tok/s"))
            );
            let model_width =
                width.saturating_sub(mode_title(*mode).len() + 3 + suffix.chars().count());
            (
                part_entry(vec![Line::from(vec![
                    Span::styled(
                        mode_title(*mode),
                        Style::default().fg(mode_tint(theme, *mode)),
                    ),
                    Span::styled(" · ", dim),
                    Span::styled(elide(model, model_width), Style::default().fg(theme.fg)),
                    Span::styled(suffix, dim),
                ])]),
                Vec::new(),
            )
        }

        Entry::Tool {
            call_id,
            name,
            status,
            content,
            title,
            preview,
            duration,
            images,
            truncated,
            facts,
            ..
        } => {
            let tool_width = width.saturating_sub(2).max(1);
            let row_key = key
                .cloned()
                .unwrap_or_else(|| RowKey::CallId(call_id.clone()));
            let detail_open =
                expanded || (key.is_some_and(|key| open_rows.contains(key)) && !ctx.detail_hidden);
            let call = ToolCall {
                name,
                status,
                content,
                truncated: *truncated,
                title,
                preview,
                duration: *duration,
                facts: facts.as_ref(),
                arguments: None,
                row_key: row_key.clone(),
            };

            if !detail_open {
                let detail = DetailCtx {
                    width: tool_width,
                    theme,
                    spinner: tool_glyph(status),
                    expanded,
                    open: open_rows,
                    ansi: ctx.ansi,
                    highlights: ctx.highlights,
                    tick: ctx.tick,
                };
                return (details::summary_entry(&call, &detail), Vec::new());
            }

            let mut layout = details::detail_entry(
                &call,
                &mut DetailCtx {
                    width: tool_width,
                    theme,
                    spinner: tool_glyph(status),
                    expanded,
                    open: open_rows,
                    ansi: ctx.ansi,
                    highlights: ctx.highlights,
                    tick: ctx.tick,
                },
            );
            if images.is_empty() {
                return (layout, Vec::new());
            }

            let (block, placements) = images_layout(images, tool_width, theme, previews);
            let offset = layout.lines.len();
            let image_rows = block.lines.len();
            layout.lines.extend(block.lines);
            layout.bands.extend(block.bands);
            layout.actions.extend(vec![None; image_rows]);
            layout.mentions.extend(vec![Vec::new(); image_rows]);
            let placements = placements
                .into_iter()
                .map(|(at, key, columns, rows)| (offset + at, key, columns, rows))
                .collect();

            (layout, placements)
        }
        Entry::Info(text) => (
            notice_entry(&capitalize_initial(text), "", "info", width, theme),
            Vec::new(),
        ),
        Entry::Warning(text) => (
            notice_entry(
                &format!("Warning: {}", capitalize_initial(text)),
                "",
                "warning",
                width,
                theme,
            ),
            Vec::new(),
        ),
        Entry::Notice {
            title,
            body,
            status,
        } => (notice_entry(title, body, status, width, theme), Vec::new()),
        Entry::Error(text) => (
            notice_entry(
                &format!("Error: {}", capitalize_initial(text)),
                "",
                "error",
                width,
                theme,
            ),
            Vec::new(),
        ),
        Entry::MemberFailure { agent, message } => (
            member_failure_entry(agent, message, width, theme),
            Vec::new(),
        ),

        Entry::Plan { body, mode, .. } => (plan_entry(body, *mode, width, theme), Vec::new()),
        Entry::ModeChange { from, to } => (mode_change_entry(*from, *to, width, theme), Vec::new()),
        Entry::Startup { version } => (startup_entry(version, width, theme), Vec::new()),
        Entry::MemberCard { heading, body, .. } => {
            (member_card_entry(heading, body, width, theme), Vec::new())
        }
        Entry::Agent {
            id: _,
            role,
            status,
            isolation,
            worktree,
            branch,
            prompt,
            report,
        } => (
            agent_entry(
                AgentCard {
                    role,
                    status: *status,
                    isolation,
                    worktree: worktree.as_deref(),
                    branch: branch.as_deref(),
                    prompt,
                    report: report.as_deref(),
                },
                width,
                theme,
                expanded,
            ),
            Vec::new(),
        ),
    }
}

/// Everything an agent card draws.
struct AgentCard<'a> {
    role: &'a str,
    status: ChildStatus,
    isolation: &'a str,
    worktree: Option<&'a str>,
    branch: Option<&'a str>,
    prompt: &'a str,
    report: Option<&'a str>,
}

/// A child agent is one banded card: who it is, what it was asked, and what it
/// reported. Its own transcript stays out of the parent, so this is the only
/// thing a delegating turn adds to the page.
fn agent_entry(card: AgentCard<'_>, width: usize, theme: &Theme, expanded: bool) -> EntryLayout {
    let border = match card.status {
        ChildStatus::Working => theme.accent,
        ChildStatus::Sleeping => theme.success,
        ChildStatus::Paused => theme.warning,
        ChildStatus::Failed => theme.error,
        ChildStatus::Removed => theme.dim,
    };
    let mut heading = format!("Agent · {} · {}", card.role, card.status.as_str());
    if card.isolation == "worktree" {
        heading.push_str(" · worktree");
    }
    if !expanded && card.report.is_some() {
        heading.push_str(" · /agents");
    }

    let dim = Style::default().fg(theme.dim);
    let mut lines = vec![Line::styled(
        elide(&heading, width),
        Style::default().fg(border).bold(),
    )];
    if expanded {
        let body = card.report.map_or_else(
            || card.prompt.to_owned(),
            |report| format!("{}\n\n---\n\n{report}", card.prompt),
        );
        lines.extend(
            crate::markdown::render(&body, width, theme)
                .into_iter()
                .map(|row| Line::from(row.spans)),
        );
        if let (Some(worktree), Some(branch)) = (card.worktree, card.branch) {
            lines.push(Line::styled(
                elide(&format!("git -C {worktree} diff {branch}"), width),
                dim,
            ));
        }
    }

    block_entry(lines, theme, border, expanded)
}

/// A standalone terminal member failure line: one red row (wrapped at the
/// transcript width) that is its own segment, so the shared segment gap puts
/// exactly one blank row between it and a preceding tool group.
fn member_failure_entry(agent: &str, message: &str, width: usize, theme: &Theme) -> EntryLayout {
    let text = if agent.is_empty() || dx_core::subagent::AgentId::from(agent).sequence().is_some() {
        format!("failed · {message}")
    } else {
        format!("@{agent} failed · {message}")
    };

    part_entry(text_rows(&text, width.max(1), Style::default().fg(theme.error)).collect())
}

/// A message to or from a member is a card, the way a skill activation is: the
/// heading names the address, and the body reads as markdown.
fn member_card_entry(heading: &str, body: &str, width: usize, theme: &Theme) -> EntryLayout {
    let mut lines = vec![Line::styled(
        elide(heading, width),
        Style::default()
            .fg(theme.title)
            .add_modifier(Modifier::BOLD),
    )];

    lines.extend(crate::markdown::render(body, width, theme).into_iter().map(
        |row| match row.band {
            Some(band) => Line::from(row.spans).style(Style::default().bg(band)),
            None => Line::from(row.spans),
        },
    ));

    block_entry(lines, theme, theme.accent, true)
}

/// A skill invocation or compaction summary with an expandable body.
fn detail_entry(
    label: String,
    content: &str,
    truncated: bool,
    key: Option<&RowKey>,
    ctx: &mut EntryBuildCtx<'_>,
) -> EntryLayout {
    let detail_open =
        ctx.expanded || (key.is_some_and(|key| ctx.open_rows.contains(key)) && !ctx.detail_hidden);
    let key = key.cloned();
    let width = ctx.width;
    let theme = ctx.theme;
    let ansi = &mut *ctx.ansi;
    let tick = ctx.tick;
    let dim = Style::default().fg(theme.dim);
    let inner = width.saturating_sub(2).max(1);
    let label = ansi::display_safe(&label).replace(['\n', '\r', '\t'], " ");
    let mut lines = vec![Line::from(vec![
        Span::styled("› ", dim),
        Span::styled(
            elide(&label, inner.saturating_sub(2)),
            Style::default().fg(theme.accent).bold(),
        ),
    ])];
    let cache_key = key.clone();
    let mut actions = vec![key];
    let mut mentions = vec![Vec::new()];

    if detail_open {
        let base = Style::default().fg(theme.fg);
        let rows = match cache_key.as_ref() {
            Some(key) => ansi
                .entry(key.clone())
                .or_default()
                .render_for(key, tick, content, truncated, inner, base),
            None => {
                let mut cache = AnsiCache::default();
                cache.render(content, truncated, inner, base)
            }
        };
        for line in rows {
            lines.push(indent_details(line));
            actions.push(None);
            mentions.push(Vec::new());
        }
        if truncated {
            lines.push(Line::styled(
                "(capture truncated)",
                Style::default().fg(theme.dim),
            ));
            actions.push(None);
            mentions.push(Vec::new());
        }
    }

    let bands = vec![Some(theme.raised); lines.len()];
    let border = if detail_open {
        theme.accent
    } else {
        theme.border_subtle
    };

    EntryLayout {
        lines: lines
            .into_iter()
            .map(|line| inset(line, Some(border)))
            .collect(),
        bands,
        gutter: CONTENT_GUTTER,
        actions,
        mentions,
    }
}

fn assistant_row((line, band): StreamRow) -> (Line<'static>, Option<Color>) {
    (inset(Line::from(line.spans), None), band)
}

fn reasoning_row((line, _): StreamRow, theme: &Theme) -> Line<'static> {
    let base = Style::default().fg(theme.dim).italic();
    let kept = Modifier::BOLD | Modifier::ITALIC | Modifier::UNDERLINED | Modifier::CROSSED_OUT;
    let spans: Vec<_> = line
        .spans
        .into_iter()
        .map(|span| {
            Span::styled(
                span.content,
                base.add_modifier(span.style.add_modifier & kept),
            )
        })
        .collect();
    inset(Line::from(spans), Some(theme.border_subtle))
}

fn markdown_entry(text: &str, width: usize, theme: &Theme) -> EntryLayout {
    part_entry(
        crate::markdown::render(text, width, theme)
            .into_iter()
            .map(|row| Line::from(row.spans))
            .collect(),
    )
}

fn notice_entry(title: &str, body: &str, status: &str, width: usize, theme: &Theme) -> EntryLayout {
    let (color, glyph, glyph_color) = match status {
        "error" => (theme.error, "✗ ", theme.error),
        "warning" => (theme.warning, "▲ ", theme.warning),
        _ => (theme.fg, "◆ ", theme.accent),
    };
    let dim = Style::default().fg(theme.dim);
    let inner = width.saturating_sub(2).max(1);
    let mut title_rows = text_rows(title, inner, Style::default().fg(color));
    let mut header = title_rows.next().unwrap_or_default();
    header
        .spans
        .insert(0, Span::styled(glyph, Style::default().fg(glyph_color)));
    let mut lines = vec![header];
    lines.extend(title_rows.map(indent_details));
    if !body.trim().is_empty() {
        lines.extend(text_rows(body, inner, dim).map(indent_details));
    }
    part_entry(lines)
}

fn indent_details(mut line: Line<'static>) -> Line<'static> {
    line.spans.insert(0, Span::raw("  "));
    line
}

fn capitalize_initial(text: &str) -> String {
    let mut chars = text.chars();

    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn reasoning_entry(
    text: &str,
    duration: Option<Duration>,
    width: usize,
    theme: &Theme,
    show: bool,
) -> EntryLayout {
    let title = duration.map_or_else(
        || "Thought".to_owned(),
        |duration| format!("Thought: {}", format_tool_duration(duration)),
    );
    let mut entry = part_entry(vec![Line::styled(
        title,
        Style::default().fg(theme.warning),
    )]);
    if show {
        entry.lines.extend(
            crate::markdown::render(text, width, theme)
                .into_iter()
                .map(|row| reasoning_row((Line::from(row.spans), None), theme)),
        );
        entry.bands.resize(entry.lines.len(), None);
    }
    entry
}

fn startup_entry(version: &str, width: usize, theme: &Theme) -> EntryLayout {
    part_entry(vec![
        Line::styled(
            elide(&format!("█ dx v{version}"), width),
            Style::default().fg(theme.accent).bold(),
        ),
        Line::styled(
            elide(BANNER_DESCRIPTION, width),
            Style::default().fg(theme.dim),
        ),
    ])
}

fn plan_entry(body: &str, mode: Mode, width: usize, theme: &Theme) -> EntryLayout {
    let dim = Style::default().fg(theme.dim);
    let mut lines = vec![Line::from(vec![
        Span::styled("Plan", Style::default().fg(theme.warning).bold()),
        Span::styled(" · presented", dim),
    ])];
    lines.extend(
        crate::markdown::render(body, width, theme)
            .into_iter()
            .map(|row| Line::from(row.spans)),
    );
    let footer = match mode {
        Mode::Plan if width < 47 => "proposal · reply or Tab to switch",
        Mode::Plan => "proposal · reply with changes, or tab to switch",
        Mode::Coding => "proposal · reply to act on it",
    };
    lines.push(Line::styled(elide(footer, width), dim));
    block_entry(lines, theme, theme.warning, true)
}

/// A user-initiated switch reads as a divider: `──── plan → coding ────`.
fn mode_change_entry(from: Mode, to: Mode, width: usize, theme: &Theme) -> EntryLayout {
    let mode_color = |mode: Mode| match mode {
        Mode::Plan => theme.warning,
        Mode::Coding => theme.accent,
    };
    let arrow = " → ";
    let transition = format!("{}{arrow}{}", from.label(), to.label());
    let dim = Style::default().fg(theme.dim);

    if width < transition.chars().count() + 2 {
        return part_entry(vec![Line::styled(elide(&transition, width), dim)]);
    }

    let remaining = width - transition.chars().count();
    let left = (remaining - 2) / 2;
    let right = remaining - 2 - left;
    let line = Line::from(vec![
        Span::styled("─".repeat(left), dim),
        Span::raw(" "),
        Span::styled(
            from.label().to_owned(),
            Style::default().fg(mode_color(from)),
        ),
        Span::styled(arrow, dim),
        Span::styled(to.label().to_owned(), Style::default().fg(mode_color(to))),
        Span::raw(" "),
        Span::styled("─".repeat(right), dim),
    ]);

    part_entry(vec![line])
}

/// Lay out image captions and the cell rows their previews occupy.
fn images_layout(
    images: &[dx_core::content::ImageInput],
    width: usize,
    theme: &Theme,
    previews: &mut ImagePreviews,
) -> (EntryLayout, Vec<(usize, PreviewKey, u16, u16)>) {
    let dim = Style::default().fg(theme.dim);
    let mut lines = Vec::new();
    let mut placements = Vec::new();
    let max_columns = width.clamp(1, crate::images::MAX_PREVIEW_COLUMNS as usize) as u16;

    for (index, image) in images.iter().enumerate() {
        let name = image
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| image.path.display().to_string());
        let caption = format!(
            "[{}] {} · {}x{} · {} · {name}",
            index + 1,
            crate::images::media_label(&image.media_type),
            image.width,
            image.height,
            crate::images::human_bytes(image.bytes),
        );

        lines.push(Line::from(Span::styled(elide(&caption, width.max(1)), dim)));

        let (columns, rows) = crate::images::fit_preview(
            image.width,
            image.height,
            previews.font_size(),
            max_columns,
            crate::images::MAX_PREVIEW_ROWS,
        );
        let key = previews.request(&image.path, columns, rows);
        let placeholder = match previews.outcome(&key) {
            Some(PreviewOutcome::Ready { .. }) => None,
            Some(PreviewOutcome::Failed(message)) => Some(message.clone()),
            None => Some("decoding preview…".to_owned()),
        };
        let offset = lines.len();

        for row in 0..rows {
            let text = if row == 0 {
                placeholder.as_deref().unwrap_or("")
            } else {
                ""
            };

            lines.push(Line::from(Span::styled(text.to_owned(), dim)));
        }

        if placeholder.is_none() {
            placements.push((offset, key, columns, rows));
        }
    }

    (part_entry(lines), placements)
}

fn tool_failed(status: &str, facts: Option<&dx_core::tool::ToolDisplayFacts>) -> bool {
    !matches!(status, "ok" | "running") || shell_failed(facts)
}

fn shell_failed(facts: Option<&dx_core::tool::ToolDisplayFacts>) -> bool {
    facts
        .and_then(|facts| facts.shell.as_deref())
        .is_some_and(|shell| shell.failed())
}

/// Whether the expand toggle can change how this entry renders.
///
/// Agent, tool, skill, and compaction cards show expandable details; every other entry
/// keeps its layout in both modes.
fn expanded_affects(entry: &Entry) -> bool {
    matches!(
        entry,
        Entry::Agent { .. } | Entry::Tool { .. } | Entry::Skill { .. } | Entry::Compaction { .. }
    )
}

/// The stable call key of one committed tool entry, when it has a tool call.
fn entry_call_key(entry: &Entry, key: &RowKey, view: &crate::state::ViewKey) -> Option<CallKey> {
    matches!(entry, Entry::Tool { .. }).then(|| CallKey::from_row(view, key))
}

fn tool_state(status: &str, facts: Option<&dx_core::tool::ToolDisplayFacts>) -> MemberState {
    match status {
        "running" => MemberState::Running,
        "indeterminate" | "not executed" => MemberState::Interrupted,
        "ok" if !shell_failed(facts) => MemberState::Success,
        _ => MemberState::Failure,
    }
}

fn tool_report(
    name: &str,
    title: &str,
    status: &str,
    content: &str,
    facts: Option<&dx_core::tool::ToolDisplayFacts>,
    arguments: Option<&serde_json::Value>,
) -> MemberReport {
    let action = groups::action_kind(name);
    let state = tool_state(status, facts);
    let paths = match action {
        groups::ActionKind::Read | groups::ActionKind::Edit | groups::ActionKind::Write => {
            groups::file_identities(facts)
        }
        _ => Vec::new(),
    };
    let detail = match action {
        groups::ActionKind::Mcp => groups::mcp_detail(name),
        groups::ActionKind::Search => groups::search_detail(arguments, title),
        _ => None,
    };
    let spawn = if matches!(&action, groups::ActionKind::Spawn) {
        facts
            .and_then(|facts| facts.agents)
            .map(|count| usize::try_from(count).unwrap_or(usize::MAX))
            .unwrap_or_else(|| groups::spawn_agents_count(arguments))
    } else {
        0
    };
    let live = groups::live_action(&action, title, detail.as_deref());
    let descriptor = groups::action_descriptor(&action, title, name);
    let cancelled = matches!(status, "indeterminate" | "not executed")
        && content.trim_start().starts_with("cancelled");
    let interrupted_action = if cancelled {
        format!("Interrupted {descriptor}")
    } else {
        descriptor.clone()
    };

    MemberReport {
        action,
        state,
        paths,
        spawn,
        detail,
        live_action: live,
        interrupted_action,
    }
}

fn diff_preview_lines(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    let text = ansi::display_safe(text);
    let mut lines = Vec::new();

    for line in text.lines() {
        let style = if line.starts_with('+') {
            Style::default().fg(theme.diff_added)
        } else if line.starts_with('-') {
            Style::default().fg(theme.diff_removed)
        } else {
            Style::default().fg(theme.diff_context)
        };

        if line.is_empty() {
            lines.push(Line::from(Span::styled(String::new(), style)));

            continue;
        }

        for (start, end) in visible_ranges(line, width) {
            lines.push(Line::from(Span::styled(line[start..end].to_owned(), style)));
        }
    }

    lines
}

fn tool_glyph(status: &str) -> &'static str {
    match status {
        "ok" => "✓",
        "running" => "…",
        "error" => "✗",
        "denied" => "⊘",
        "input required" => "…",
        _ => "?",
    }
}

fn format_tool_duration(duration: Duration) -> String {
    let seconds = duration.as_secs_f64();

    if seconds < 10.0 {
        format!("{seconds:.1}s")
    } else if seconds < 60.0 {
        format!("{}s", seconds.round() as u64)
    } else {
        crate::spinner::format_elapsed(duration)
    }
}

fn busy_line(turn: BusyTurn, spinner_phase: usize, theme: &Theme, width: usize) -> Line<'static> {
    let elapsed = turn
        .started
        .map(|started| started.elapsed())
        .unwrap_or_default();
    let frame = crate::spinner::frame(spinner_phase);
    let verb = if turn.compacting {
        "Compacting"
    } else {
        crate::spinner::verb(turn.seed, crate::spinner::verb_bucket(elapsed))
    };
    let label = format!("{frame} {verb}…");
    let elapsed_text = crate::spinner::format_elapsed(elapsed);
    let wide = format!("{label} · {elapsed_text}");
    let medium = &label;
    let dim = Style::default().fg(theme.dim);
    let accent = Style::default().fg(theme.accent);

    // Shed the elapsed time first, then shorten the label.
    if wide.chars().count() <= width {
        return Line::from(vec![
            Span::styled(frame, dim),
            Span::styled(format!(" {verb}…"), accent),
            Span::styled(format!(" · {elapsed_text}"), dim),
        ]);
    }

    if medium.chars().count() <= width {
        return Line::from(vec![
            Span::styled(frame, dim),
            Span::styled(format!(" {verb}…"), accent),
        ]);
    }

    Line::styled(elide(&label, width), accent)
}

/// Wrap text to `width` characters, preserving explicit newlines.
///
/// Returns byte ranges into the original text, so unchanged entries do not
/// duplicate their content in the layout cache.
pub fn wrap_ranges(text: &str, width: usize) -> Vec<(usize, usize)> {
    let width = width.max(1);
    let mut ranges = Vec::new();

    let start = wrap_completed_lines(text, width, 0, &mut ranges);

    ranges.push((start, text.len()));

    ranges
}

/// [`wrap_ranges`] minus the trailing rows that render nothing.
///
/// A body ending in newline(s) produces empty tail ranges; drawing them paints
/// blank rows under every card, so a tool result ending in `\n` would grow a
/// phantom banded row. Interior blank rows are untouched: they are the paragraph
/// separators inside tool output. One row is always kept, so an empty body still
/// occupies a line.
pub fn visible_ranges(text: &str, width: usize) -> Vec<(usize, usize)> {
    let mut ranges = wrap_ranges(text, width);

    trim_blank_rows(text, &mut ranges);

    ranges
}

/// Drop the trailing blank rows of `ranges`, which index into `text`.
///
/// Shared by every layout path that draws a body, so the rows a card draws and
/// the rows its collapse marker counts always follow one rule.
fn trim_blank_rows(text: &str, ranges: &mut Vec<(usize, usize)>) {
    while ranges.len() > 1 {
        let (start, end) = ranges[ranges.len() - 1];

        if !text[start..end].trim().is_empty() {
            break;
        }

        ranges.pop();
    }
}

/// Start of the line still being written, which is the text after the last
/// newline.
fn last_line_start(text: &str) -> usize {
    text.rfind('\n').map(|index| index + 1).unwrap_or(0)
}

/// Push the ranges of every finished line, without the unfinished last one.
///
/// `base` is added to each offset so a suffix of a larger body can be wrapped
/// into the same coordinate space. Returns the start of the unfinished line.
fn wrap_completed_lines(
    text: &str,
    width: usize,
    base: usize,
    ranges: &mut Vec<(usize, usize)>,
) -> usize {
    let width = width.max(1);
    let mut line_start = 0;
    let mut count = 0;

    for (offset, character) in text.char_indices() {
        if character == '\n' {
            ranges.push((base + line_start, base + offset));
            line_start = offset + 1;
            count = 0;
        } else {
            let cells = character_width(character).min(width);
            if count + cells > width {
                ranges.push((base + line_start, base + offset));
                line_start = offset;
                count = 0;
            }

            count += cells;
        }
    }

    base + line_start
}

/// Wrapping of a tool body that grows while its command runs.
///
/// A finished line never changes its wrapping, so only the bytes after the last
/// newline are wrapped again when the next chunk arrives. The cache is only
/// valid for append-only content; shrinking content resets it.
#[derive(Debug, Default)]
pub struct WrapCache {
    width: usize,
    /// Byte offset just past the last newline covered by `ranges`.
    stable_len: usize,
    ranges: Vec<(usize, usize)>,
}

impl WrapCache {
    pub fn new(width: usize) -> Self {
        Self {
            width: width.max(1),
            stable_len: 0,
            ranges: Vec::new(),
        }
    }

    /// Point the cache at a new width, dropping stale ranges.
    pub fn set_width(&mut self, width: usize) {
        let width = width.max(1);

        if self.width != width {
            self.width = width;
            self.stable_len = 0;
            self.ranges.clear();
        }
    }

    /// Extend the cache to cover `content`, then return the total row count and
    /// the rows to draw.
    ///
    /// `tail` limits the returned rows to the last `tail` rows of the body,
    /// which is what a collapsed card shows; the count is always complete so the
    /// marker can report the hidden lines. Both the count and the rows exclude
    /// the trailing blank rows [`visible_ranges`] drops, so the marker can never
    /// name rows this card does not draw.
    pub fn page(&mut self, content: &str, tail: Option<usize>) -> (usize, Vec<(usize, usize)>) {
        self.sync(content);

        let stable = self.ranges.len();
        let base = self.stable_len;
        let tail_ranges = wrap_ranges(&content[base..], self.width);
        let combined = stable + tail_ranges.len();
        // The cache keeps every range so a later append can extend it, so the
        // trailing blank rows are counted here rather than removed.
        let range = |index: usize| {
            if index < stable {
                self.ranges[index]
            } else {
                let (start, end) = tail_ranges[index - stable];

                (start + base, end + base)
            }
        };
        let mut visible = combined;

        while visible > 1 {
            let (start, end) = range(visible - 1);

            if !content[start..end].trim().is_empty() {
                break;
            }

            visible -= 1;
        }

        let skip = tail.map_or(0, |tail| visible.saturating_sub(tail));
        let rows = (skip..visible).map(range).collect();

        (visible, rows)
    }

    /// Wrap the newly finished lines of `content` into the cache.
    fn sync(&mut self, content: &str) {
        if content.len() < self.stable_len {
            self.stable_len = 0;
            self.ranges.clear();
        }

        let stable = last_line_start(content);

        if stable <= self.stable_len {
            return;
        }

        let start = self.stable_len;

        wrap_completed_lines(&content[start..stable], self.width, start, &mut self.ranges);
        self.stable_len = stable;
    }
}

#[cfg(test)]
impl TranscriptLayout {
    /// Sync against the session transcript, the way the renderer does.
    pub(crate) fn sync_root(&mut self, state: &mut crate::state::AppState, width: usize) {
        let mut view = state.view();

        self.sync(&mut view, width);
    }

    /// Sync against the member view on screen, the way the renderer does.
    pub(crate) fn sync_member(&mut self, state: &mut crate::state::AppState, width: usize) {
        let session_id = state.header.session_id.clone();
        let theme = state.theme;
        let show_reasoning = state.reasoning.show_reasoning;
        let Some(member) = state.member.as_mut() else {
            return;
        };

        let mut view = member.view(theme, show_reasoning, &session_id, 0);

        self.sync(&mut view, width);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use super::{
        TranscriptLayout, WrapCache, busy_line, images_layout, visible_ranges, wrap_ranges,
    };
    use crate::state::ToolPreview;
    use crate::state::{
        AppState, BusyTurn, CardPlacement, Entry, Header, PostView, RowKey, SwarmView,
    };
    use dx_core::event::{AgentEvent, HistoryEntry, HistoryRole, ScopedCallId};
    use dx_core::subagent::ChildStatus;
    use dx_core::tool::ToolStatus;

    fn ranges(text: &str, width: usize) -> Vec<&str> {
        wrap_ranges(text, width)
            .into_iter()
            .map(|(start, end)| &text[start..end])
            .collect()
    }

    fn state(entries: Vec<Entry>) -> AppState {
        let mut state = AppState::new(Header {
            model: "vendor/model".to_owned(),
            mode: dx_core::policy::Mode::Coding,
            session_id: "session-1".to_owned(),
            project_root: PathBuf::from("/work/project"),
            launch_dir: PathBuf::from("/work/project"),
            version: "0.1.0".to_owned(),
            branch: None,
        });

        state.transcript.entries = entries;

        state
    }

    fn render_entries(
        entries: Vec<Entry>,
        width: usize,
        expanded: bool,
    ) -> (
        TranscriptLayout,
        Vec<String>,
        Vec<Option<ratatui::style::Color>>,
    ) {
        let mut state = state(entries);

        if expanded {
            state.toggle_expanded();
        }

        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, width);
        let lines = plain(&layout);
        let bands = layout
            .visible_lines(0, layout.total_lines())
            .into_iter()
            .map(|(_, band)| band)
            .collect();

        (layout, lines, bands)
    }

    fn card(content: &str, title: &str) -> Entry {
        Entry::Tool {
            call_id: "call-1".to_owned(),
            name: "bash".to_owned(),
            status: "ok".to_owned(),
            content: content.to_owned(),
            truncated: false,
            title: title.to_owned(),
            preview: ToolPreview::default(),
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts: None,
        }
    }

    fn shell_facts(
        exit_code: Option<i32>,
        signal: Option<i32>,
        timed_out: bool,
        cancelled: bool,
    ) -> dx_core::tool::ToolDisplayFacts {
        dx_core::tool::ToolDisplayFacts {
            shell: Some(Box::new(dx_core::tool::ShellFacts {
                exit_code,
                signal,
                timed_out,
                cancelled,
            })),
            ..dx_core::tool::ToolDisplayFacts::default()
        }
    }

    #[test]
    fn wraps_long_text_at_the_requested_width() {
        assert_eq!(ranges("abcdef", 3), vec!["abc", "def"]);
        assert_eq!(ranges("ab\n\ncd", 4), vec!["ab", "", "cd"]);
    }

    #[test]
    fn a_card_body_ending_in_newline_adds_no_blank_rows() {
        let base = "line one\nline two is longer than nothing";
        let (_, expected, expected_bands) = render_entries(vec![card(base, "cargo fmt")], 40, true);
        let (_, collapsed, _) = render_entries(vec![card(base, "cargo fmt")], 40, false);

        for body in [
            format!("{base}\n"),
            format!("{base}\n\n"),
            format!("{base}\n\n\n"),
        ] {
            for expanded in [true, false] {
                let (_, lines, bands) =
                    render_entries(vec![card(&body, "cargo fmt")], 40, expanded);

                if expanded {
                    assert_eq!(lines, expected, "{body:?} expanded");
                    assert_eq!(bands, expected_bands, "{body:?} expanded");
                } else {
                    assert_eq!(lines, collapsed, "{body:?} collapsed");
                }
            }

            // Re-rendering a cached card agrees with the fresh layout.
            let mut state = state(vec![card(base, "cargo fmt")]);
            state.toggle_expanded();
            let mut layout = TranscriptLayout::default();
            layout.sync_root(&mut state, 40);
            state.transcript.entries[0] = card(&body, "cargo fmt");
            state.transcript.mark_entry(0);
            layout.sync_root(&mut state, 40);

            assert_eq!(plain(&layout), expected, "{body:?} cached");
        }

        // The same rule covers plain rows: an info line ending in a newline is
        // one row, not two.
        let (_, whole, whole_bands) =
            render_entries(vec![Entry::Info("restored 3 entries".to_owned())], 40, true);
        let (_, newline, newline_bands) = render_entries(
            vec![Entry::Info("restored 3 entries\n".to_owned())],
            40,
            true,
        );

        assert_eq!(newline, whole);
        assert_eq!(newline_bands, whole_bands);
    }

    #[test]
    fn interior_blank_rows_inside_tool_output_are_kept() {
        let (_, lines, _) = render_entries(
            vec![card("first paragraph\n\nsecond paragraph\n", "")],
            40,
            true,
        );
        let text = lines.join("\n");
        let first = lines
            .iter()
            .position(|line| line.contains("first paragraph"))
            .unwrap_or_else(|| panic!("first paragraph missing: {text}"));
        let second = lines
            .iter()
            .position(|line| line.contains("second paragraph"))
            .unwrap_or_else(|| panic!("second paragraph missing: {text}"));

        assert_eq!(second, first + 2, "separator row count: {lines:?}");
        assert!(
            lines[first + 1]
                .chars()
                .all(|character| character.is_whitespace() || character == '┃'),
            "the paragraph separator was dropped: {text}"
        );
    }

    #[test]
    fn the_collapsed_tool_summary_hides_every_visible_row() {
        let body = (1..=12)
            .map(|row| format!("row-{row:02}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\n\n\n";
        let (collapsed_layout, collapsed, _) = render_entries(vec![card(&body, "")], 40, false);
        let (_, header, _) = render_entries(vec![card("", "")], 40, true);
        let (expanded_layout, expanded, _) = render_entries(vec![card(&body, "")], 40, true);
        let hidden = expanded.len() - header.len();

        assert_eq!(collapsed_layout.total_lines(), 1, "{collapsed:?}");
        assert_eq!(collapsed.len(), 1, "{collapsed:?}");
        // The two trailing newlines are rows nobody can see and must not be
        // counted as hidden, while the twelve text rows are all hidden by the
        // collapsed summary and all returned by expansion.
        assert_eq!(hidden, 12, "expanded rows: {expanded:?}");
        assert_eq!(
            expanded_layout.total_lines(),
            header.len() + 12,
            "{expanded:?}"
        );
        for row in 1..=12 {
            let marker = format!("row-{row:02}");
            assert!(
                expanded.iter().any(|line| line.contains(&marker)),
                "missing body row {marker}: {expanded:?}"
            );
        }
    }

    #[test]
    fn a_whitespace_only_assistant_message_occupies_no_rows() {
        let mut state = state(vec![tool("first\n", "ok")]);
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);

        let before = plain(&layout);

        state.apply_event(dx_core::event::AgentEvent::TextCompleted {
            text: "\n\n".to_owned(),
        });
        state.transcript.entries.push(tool("second\n", "ok"));
        layout.sync_root(&mut state, 40);

        let after = plain(&layout);
        // Two cards with exactly one separator row between them.
        assert_eq!(before.len(), 2, "{before:?}");
        assert_eq!(after.len(), before.len() + 2 + 1, "{after:?}",);
        assert!(
            after[2].trim().is_empty(),
            "the only blank row is the separator: {after:?}"
        );
    }

    #[test]
    fn a_whitespace_only_reasoning_message_occupies_no_rows() {
        let mut state = state(vec![tool("first\n", "ok")]);
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();

        state.reasoning.show_reasoning = true;
        layout.sync_root(&mut state, 40);

        let before = plain(&layout);

        state.apply_event(dx_core::event::AgentEvent::ReasoningDelta {
            text: "\n\n".to_owned(),
        });
        state.apply_event(dx_core::event::AgentEvent::TextCompleted {
            text: String::new(),
        });
        state.transcript.entries.push(tool("second\n", "ok"));
        layout.sync_root(&mut state, 40);

        let after = plain(&layout);

        assert_eq!(after.len(), before.len() + 2 + 1, "{after:?}");
        assert!(
            after[2].trim().is_empty(),
            "the only blank row is the separator: {after:?}"
        );
    }

    #[test]
    fn wrapping_preserves_exact_widths_trailing_newlines_and_unicode() {
        assert_eq!(ranges("abcd", 4), vec!["abcd"]);
        assert_eq!(ranges("abc\n", 4), vec!["abc", ""]);
        assert_eq!(
            ranges("", 4),
            vec![""],
            "an empty body still occupies one line"
        );
        assert_eq!(ranges("héllo→", 2), vec!["hé", "ll", "o→"]);
    }

    #[test]
    fn wrap_cache_append_matches_a_fresh_wrap() {
        let corpus = [
            "one\ntwo\nthree",
            "one\r\ntwo\r\n",
            "héllo→\nwörld\n",
            "abcdefghijklmnopqrstuvwxyz\nshort\n\nlong line here",
            "no newline at all",
            "",
        ];

        for text in corpus {
            for width in [1, 2, 7, 20] {
                let mut cache = WrapCache::new(width);

                for end in 1..=text.len() {
                    if !text.is_char_boundary(end) {
                        continue;
                    }

                    let prefix = &text[..end];
                    // The cache feeds the layout, so it has to agree with the
                    // rows a card draws, not with the raw ranges.
                    let expected = visible_ranges(prefix, width);
                    let (total, rows) = cache.page(prefix, None);

                    assert_eq!(total, expected.len(), "{text:?} w{width} @{end}");
                    assert_eq!(rows, expected, "{text:?} w{width} @{end}");
                }

                let fresh = visible_ranges(text, width);
                let (total, tail) = cache.page(text, Some(2));

                assert_eq!(total, fresh.len(), "{text:?} w{width}");
                assert_eq!(
                    tail,
                    fresh[fresh.len().saturating_sub(2)..].to_vec(),
                    "{text:?} w{width}"
                );
            }
        }
    }

    #[test]
    fn wrap_cache_resets_when_the_width_changes() {
        let text = "abcdefgh\nijklmnop";

        let mut cache = WrapCache::new(4);
        cache.page(text, None);
        cache.set_width(3);

        let expected = visible_ranges(text, 3);
        let (total, rows) = cache.page(text, None);

        assert_eq!((total, rows), (expected.len(), expected));
    }

    #[test]
    fn tool_body_rows_match_the_wrapped_visible_rows() {
        let corpus = [
            "",
            "\n",
            "\n\n\n",
            "a",
            "a\n",
            "a\n\n",
            "a\nb\nc\nd\ne",
            "a\nb\nc\nd\ne\n",
            "a\nb\nc\nd\ne\n\n\n",
            "a\n\nb\n\nc\n\nd",
            "  \n \n",
            "1234567890\n",
            "123456789012345678901234567890",
        ];

        for text in corpus {
            for width in [1, 3, 5, 10, 40] {
                let (collapsed_layout, collapsed, _) =
                    render_entries(vec![card(text, "")], width, false);
                let (layout, lines, _) = render_entries(vec![card(text, "")], width, true);
                let (_, header, _) = render_entries(vec![card("", "")], width, true);
                let body_width = layout
                    .content_width
                    .saturating_sub(2)
                    .max(1)
                    .saturating_sub(2)
                    .max(1);
                let expected = if text.trim().is_empty() {
                    0
                } else {
                    visible_ranges(text, body_width).len()
                };

                assert_eq!(
                    collapsed_layout.total_lines(),
                    1,
                    "{text:?} w{width} collapsed"
                );
                assert_eq!(collapsed.len(), 1, "{text:?} w{width} collapsed");
                assert_eq!(
                    lines.len(),
                    header.len() + expected,
                    "{text:?} w{width}: rendered rows disagree with visible_ranges"
                );
            }
        }
    }

    #[test]
    fn a_running_tool_card_built_incrementally_matches_a_fresh_build() {
        let body = "line one\nline two is longer than the card width\n\r\nsecond para\n                    héllo wörld with a wide tail\n";

        for width in [20, 41] {
            for expanded in [false, true] {
                let mut incremental = state(Vec::new());

                if expanded {
                    incremental.toggle_expanded();
                }

                incremental.apply_event(AgentEvent::ToolCallStarted {
                    parent_call_id: None,
                    call_id: "live".to_owned(),
                    tool: "bash".to_owned(),
                    arguments: serde_json::json!({ "command": "cargo test" }),
                });
                // Keep both builds on the same frozen clock so the live elapsed
                // token cannot cross a tenth of a second between them.
                incremental.tools.runs[0].started =
                    std::time::Instant::now() + std::time::Duration::from_secs(60);
                let mut inc_layout = TranscriptLayout::default();
                let mut previous = 0;

                for end in 1..=body.len() {
                    if !body.is_char_boundary(end) {
                        continue;
                    }

                    incremental.apply_event(AgentEvent::ToolProgress {
                        call_id: "live".to_owned(),
                        chunk: body[previous..end].to_owned(),
                        truncated: false,
                    });
                    inc_layout.sync_root(&mut incremental, width);
                    previous = end;
                }

                let mut fresh = state(Vec::new());

                if expanded {
                    fresh.toggle_expanded();
                }

                fresh.apply_event(AgentEvent::ToolCallStarted {
                    parent_call_id: None,
                    call_id: "live".to_owned(),
                    tool: "bash".to_owned(),
                    arguments: serde_json::json!({ "command": "cargo test" }),
                });
                fresh.tools.runs[0].started =
                    std::time::Instant::now() + std::time::Duration::from_secs(60);
                fresh.apply_event(AgentEvent::ToolProgress {
                    call_id: "live".to_owned(),
                    chunk: body.to_owned(),
                    truncated: false,
                });
                let mut fresh_layout = TranscriptLayout::default();
                fresh_layout.sync_root(&mut fresh, width);

                assert_eq!(
                    plain(&inc_layout),
                    plain(&fresh_layout),
                    "w{width} expanded {expanded}"
                );
                let bands = |layout: &TranscriptLayout| {
                    layout
                        .visible_lines(0, layout.total_lines())
                        .into_iter()
                        .map(|(_, band)| band)
                        .collect::<Vec<_>>()
                };
                assert_eq!(
                    bands(&inc_layout),
                    bands(&fresh_layout),
                    "w{width} expanded {expanded}"
                );
            }
        }
    }

    #[test]
    fn the_layout_cache_reuses_unchanged_entries_and_invalidates_on_width_and_history() {
        let mut state = state(vec![
            Entry::User("hello".to_owned(), dx_core::policy::Mode::Coding),
            Entry::Reasoning {
                text: "a thought".to_owned(),
                duration: None,
            },
            tool("one\ntwo\nthree\nfour\nfive\nsix", "ok"),
            tool("one\ntwo", "ok"),
            Entry::Assistant("answer".to_owned()),
        ]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);
        let builds = layout.entry_builds;

        layout.sync_root(&mut state, 40);

        assert_eq!(layout.entry_builds, builds);
        assert_eq!(layout.entries.len(), 5);

        state
            .transcript
            .entries
            .push(Entry::Info("note".to_owned()));
        layout.sync_root(&mut state, 40);

        assert_eq!(layout.entry_builds, builds + 1);

        let before = plain(&layout);
        let builds = layout.entry_builds;

        // Both successful cards have details to expand.
        state.toggle_expanded();
        layout.sync_root(&mut state, 40);

        assert_eq!(
            layout.entry_builds,
            builds + 2,
            "ctrl-o rebuilds the successful tools"
        );

        state.toggle_reasoning();
        layout.sync_root(&mut state, 40);

        assert_eq!(
            layout.entry_builds,
            builds + 3,
            "ctrl-r rebuilds only the reasoning entry"
        );

        state.toggle_expanded();
        state.toggle_reasoning();
        layout.sync_root(&mut state, 40);

        assert_eq!(
            plain(&layout),
            before,
            "toggling back reproduces the original rendering"
        );

        // Width changes rebuild every entry.
        let builds = layout.entry_builds;

        layout.sync_root(&mut state, 20);

        assert_eq!(layout.entry_builds, builds + 6);

        let builds = layout.entry_builds;

        // Restored history replaces the cache instead of reusing stale entries.
        state.apply_event(crate::bridge::UiControl::HistoryRestored {
            entries: Vec::new(),
        });
        state.transcript.entries = vec![Entry::Info("restored".to_owned())];
        layout.sync_root(&mut state, 20);

        assert_eq!(layout.entry_builds, builds + 1);

        let restored = plain(&layout);

        assert_eq!(restored.len(), 1);
        assert!(restored[0].contains("Restored"), "{restored:?}");
    }

    #[test]
    fn streaming_deltas_reuse_the_committed_index() {
        let mut app = state(vec![
            Entry::User("hello".to_owned(), dx_core::policy::Mode::Coding),
            tool("one\ntwo\nthree", "ok"),
            Entry::Assistant("answer".to_owned()),
        ]);
        let mut layout = TranscriptLayout::default();

        // The first delta adds the live block; later deltas only grow it.
        app.apply_event(dx_core::event::AgentEvent::TextDelta {
            text: "stream".to_owned(),
        });
        layout.sync_root(&mut app, 40);

        let builds = layout.index_builds;

        for text in ["ing", " more", "\n\nthree"] {
            app.apply_event(dx_core::event::AgentEvent::TextDelta {
                text: text.to_owned(),
            });
            layout.sync_root(&mut app, 40);

            assert_eq!(layout.index_builds, builds, "delta rebuilt the index");
        }

        // A reasoning block grows the same way while no answer text arrives.
        let mut reasoning = state(vec![
            Entry::User("hello".to_owned(), dx_core::policy::Mode::Coding),
            tool("one\ntwo\nthree", "ok"),
            Entry::Assistant("answer".to_owned()),
        ]);
        let mut reasoning_layout = TranscriptLayout::default();

        reasoning.apply_event(dx_core::event::AgentEvent::ReasoningDelta {
            text: "thinking".to_owned(),
        });
        reasoning.toggle_reasoning();
        reasoning_layout.sync_root(&mut reasoning, 40);

        let reasoning_builds = reasoning_layout.index_builds;

        reasoning.apply_event(dx_core::event::AgentEvent::ReasoningDelta {
            text: "\n\nabout it".to_owned(),
        });
        reasoning_layout.sync_root(&mut reasoning, 40);

        assert_eq!(
            reasoning_layout.index_builds, reasoning_builds,
            "reasoning rebuilt the index"
        );

        layout.sync_root(&mut app, 20);

        assert_eq!(layout.index_builds, builds + 1, "width rebuilds it");

        let builds = layout.index_builds;

        app.transcript
            .entries
            .push(Entry::Info("a note".to_owned()));
        layout.sync_root(&mut app, 20);

        assert_eq!(layout.index_builds, builds + 1, "an entry rebuilds it");
    }

    #[test]
    fn streaming_updates_only_rebuild_the_streaming_layout() {
        let mut state = state(vec![Entry::User(
            "cached entry".to_owned(),
            dx_core::policy::Mode::Coding,
        )]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);
        let builds = layout.entry_builds;

        state.apply_event(dx_core::event::AgentEvent::TextDelta {
            text: "hel".to_owned(),
        });
        layout.sync_root(&mut state, 40);

        assert_eq!(layout.entry_builds, builds);
        // One cached entry, one separator line, one streaming line.
        assert_eq!(layout.total_lines(), 5);

        state.apply_event(dx_core::event::AgentEvent::TextDelta {
            text: "lo".to_owned(),
        });
        layout.sync_root(&mut state, 40);

        assert_eq!(layout.entry_builds, builds);

        let lines = layout.visible_lines(4, 5);

        assert!(
            lines[0].0.to_string().contains("hello"),
            "{:?}",
            lines[0].0.to_string()
        );
    }

    /// Sync the member view's own layout, the way the renderer does, and return
    /// the lines it drew.
    fn sync_member(state: &mut AppState, width: usize) -> Vec<String> {
        let theme = state.theme;
        let show_reasoning = state.reasoning.show_reasoning;
        let session_id = state.header.session_id.clone();
        let spinner_phase = state.turn.spinner_phase;
        let member = state.member.as_mut().expect("a member view");
        let mut layout = std::mem::take(&mut member.layout);
        let lines = {
            let mut view = member.view(theme, show_reasoning, &session_id, spinner_phase);

            layout.sync(&mut view, width);
            plain(&layout)
        };

        member.layout = layout;

        lines
    }

    /// Open a member whose journal has been answered, the state every live event
    /// arrives in.
    fn viewing_member(state: &mut AppState) {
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
        state.apply_event(crate::bridge::UiControl::MemberHistory {
            agent: "a1".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),

            usage: Vec::new(),
            context: Default::default(),
        });
    }

    #[test]
    fn a_member_view_draws_through_the_shared_transcript_layout() {
        let mut state = state(vec![Entry::Assistant(
            "the session's own answer".to_owned(),
        )]);
        let mut layout = TranscriptLayout::default();

        viewing_member(&mut state);

        let member = state.member.as_mut().expect("a member view");

        member.transcript.entries = vec![Entry::Assistant("the first answer".to_owned())];

        assert!(
            sync_member(&mut state, 40)
                .join("\n")
                .contains("the first answer")
        );

        // A streamed delta grows the live tail, and the committed entries are
        // not laid out again.
        let builds = state
            .member
            .as_ref()
            .expect("a member view")
            .layout
            .entry_builds;

        state.apply_event(dx_core::event::AgentEvent::AgentEvent {
            agent: "a1".to_owned(),
            event: Box::new(dx_core::event::AgentEvent::TextDelta {
                text: "and the next".to_owned(),
            }),
        });

        let drawn = sync_member(&mut state, 40).join("\n");

        assert!(drawn.contains("the first answer"), "{drawn}");
        assert!(drawn.contains("and the next"), "{drawn}");
        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .layout
                .entry_builds,
            builds,
            "a delta laid the committed entries out again"
        );

        // The session's own layout is untouched by the member being on screen.
        layout.sync_root(&mut state, 40);

        let root_builds = layout.entry_builds;

        assert!(
            plain(&layout)
                .join("\n")
                .contains("the session's own answer")
        );

        state.close_member();
        layout.sync_root(&mut state, 40);

        assert_eq!(
            layout.entry_builds, root_builds,
            "closing the member rebuilt the session transcript"
        );
    }

    #[test]
    fn a_members_reasoning_renders_from_its_first_character() {
        let mut state = state(Vec::new());

        viewing_member(&mut state);
        state.toggle_reasoning();

        for chunk in ["FIRST-CHUNK", " middle-chunk", " LAST-CHUNK"] {
            state.apply_event(dx_core::event::AgentEvent::AgentEvent {
                agent: "a1".to_owned(),
                event: Box::new(dx_core::event::AgentEvent::ReasoningDelta {
                    text: chunk.to_owned(),
                }),
            });
        }
        state.apply_event(dx_core::event::AgentEvent::AgentEvent {
            agent: "a1".to_owned(),
            event: Box::new(dx_core::event::AgentEvent::TextCompleted {
                text: "answer".to_owned(),
            }),
        });

        let drawn = sync_member(&mut state, 80).join("\n");

        assert!(
            drawn.contains("FIRST-CHUNK middle-chunk LAST-CHUNK"),
            "the member reasoning was clipped: {drawn}"
        );
    }

    #[test]
    fn a_member_opened_mid_call_shows_the_call_running_and_then_its_result() {
        let mut state = state(Vec::new());

        viewing_member(&mut state);
        state.apply_event(crate::bridge::UiControl::MemberHistory {
            agent: "a1".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![dx_core::event::HistoryEntry {
                compaction: None,
                nested_audit: Vec::new(),
                role: dx_core::event::HistoryRole::Tool,
                text: String::new(),
                images: Vec::new(),
                tool: Some("bash".to_owned()),
                arguments: Some(serde_json::json!({ "command": "cargo test" })),
                status: None,
                truncated: false,
                call_id: Some("call-1".to_owned()),
                running: true,
                delivery_id: None,
                identity: dx_core::event::HistoryIdentity::default(),
                facts: None,
                skill: None,
            }],

            usage: Vec::new(),
            context: Default::default(),
        });
        state.toggle_expanded();

        let drawn = sync_member(&mut state, 60).join("\n");

        assert!(drawn.contains("cargo test"), "{drawn}");
        assert!(
            !drawn.contains('✗'),
            "the running call was drawn as a finished failure: {drawn}"
        );
        assert!(
            !drawn.contains("execution evidence"),
            "the view showed the resume classifier's verdict: {drawn}"
        );

        // The member's output arrives while it is still inside the call.
        state.apply_event(dx_core::event::AgentEvent::AgentEvent {
            agent: "a1".to_owned(),
            event: Box::new(dx_core::event::AgentEvent::ToolProgress {
                call_id: "call-1".to_owned(),
                chunk: "test result: ok. 12 passed\n".to_owned(),
                truncated: false,
            }),
        });

        let drawn = sync_member(&mut state, 60).join("\n");

        assert!(drawn.contains("12 passed"), "{drawn}");

        state.apply_event(dx_core::event::AgentEvent::AgentEvent {
            agent: "a1".to_owned(),
            event: Box::new(dx_core::event::AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: "bash".to_owned(),
                status: dx_core::tool::ToolStatus::Ok,
                content: "test result: ok. 12 passed".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            }),
        });

        let drawn = sync_member(&mut state, 60).join("\n");
        let cards = state
            .member
            .as_ref()
            .expect("a member view")
            .transcript
            .entries
            .iter()
            .filter(|entry| matches!(entry, Entry::Tool { .. }))
            .count();

        assert_eq!(cards, 1, "the call drew two cards: {drawn}");
        assert!(drawn.contains("12 passed"), "{drawn}");
    }

    #[test]
    fn a_members_running_tool_streams_its_output_into_its_view() {
        let mut state = state(Vec::new());

        viewing_member(&mut state);
        state.toggle_expanded();

        for event in [
            dx_core::event::AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": "cargo test" }),
            },
            dx_core::event::AgentEvent::ToolProgress {
                call_id: "call-1".to_owned(),
                chunk: "compiling dx-core\nrunning 12 tests\n".to_owned(),
                truncated: false,
            },
        ] {
            state.apply_event(dx_core::event::AgentEvent::AgentEvent {
                agent: "a1".to_owned(),
                event: Box::new(event),
            });
        }

        let drawn = sync_member(&mut state, 60).join("\n");

        assert!(drawn.contains("cargo test"), "{drawn}");
        assert!(
            drawn.contains("compiling dx-core"),
            "the member's tool output did not stream: {drawn}"
        );
        assert!(
            state.transcript.entries.is_empty(),
            "the member's tool call landed in the session transcript"
        );
    }

    #[test]
    fn visible_lines_cross_entry_boundaries() {
        let mut state = state(vec![
            Entry::User("first\nsecond".to_owned(), dx_core::policy::Mode::Coding),
            Entry::Assistant("third".to_owned()),
        ]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 80);

        // Two lines of user text, one separator line, one assistant line.
        assert_eq!(layout.total_lines(), 6);

        let lines = layout.visible_lines(2, 6);
        let text = lines
            .iter()
            .map(|(line, _)| line.to_string())
            .collect::<Vec<_>>();

        assert!(text[0].contains("second"), "{text:?}");
        assert_eq!(text[2], "", "a blank separator precedes the next block");
        assert!(text[3].contains("third"), "{text:?}");
    }

    #[test]
    fn consecutive_tool_cards_are_separated_by_exactly_one_blank_row() {
        let mut state = state(vec![
            tool("first result", "ok"),
            tool("second result", "ok"),
        ]);
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 60);

        let lines = plain(&layout);
        let gaps = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.is_empty())
            .map(|(index, _)| index)
            .collect::<Vec<_>>();

        assert_eq!(lines.len(), layout.total_lines());
        assert!(!lines[0].is_empty(), "no gap before the first block");
        assert!(!lines[lines.len() - 1].is_empty(), "no gap at the end");
        assert_eq!(gaps.len(), 1, "{lines:#?}");
        assert!(!lines[gaps[0] - 1].trim().is_empty(), "{lines:#?}");
        assert!(
            lines[gaps[0] + 1].contains("Read"),
            "the next block starts right after the gap: {lines:#?}"
        );
    }

    #[test]
    fn toggling_reasoning_keeps_one_separator_between_entries() {
        let mut state = state(vec![
            Entry::User("hello".to_owned(), dx_core::policy::Mode::Coding),
            Entry::Reasoning {
                text: "hidden".to_owned(),
                duration: None,
            },
            Entry::Assistant("world".to_owned()),
        ]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);

        let lines = plain(&layout);

        assert_eq!(lines.len(), 7, "{lines:#?}");
        assert!(lines[1].contains("hello"), "{lines:#?}");
        assert_eq!(lines[3], "");
        assert_eq!(lines[4].trim(), "Thought");
        assert_eq!(lines[5], "");
        assert!(lines[6].contains("world"), "{lines:#?}");

        state.toggle_reasoning();
        layout.sync_root(&mut state, 40);

        let lines = plain(&layout);

        assert!(
            lines.iter().any(|line| line.contains("hidden")),
            "{lines:#?}"
        );
        assert_eq!(
            lines.iter().filter(|line| line.is_empty()).count(),
            2,
            "one gap on each side of the reasoning block: {lines:#?}"
        );
    }

    #[test]
    fn image_entries_show_a_caption_and_reserve_preview_rows() {
        let image = dx_core::content::ImageInput::new(
            "image/png",
            PathBuf::from("/state/images/one.png"),
            640,
            480,
            1536,
        );
        let mut previews = crate::images::ImagePreviews::new();
        let (layout, placements) = images_layout(
            std::slice::from_ref(&image),
            70,
            &crate::theme::Theme::fixed(),
            &mut previews,
        );
        let text = layout
            .lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            text.contains("[1] PNG · 640x480 · 1.5 KiB · one.png"),
            "{text}"
        );
        assert!(text.contains("decoding preview…"), "{text}");
        assert!(placements.is_empty(), "a pending preview is not renderable");

        let max_columns = 70_usize.clamp(1, crate::images::MAX_PREVIEW_COLUMNS as usize) as u16;
        let (_, rows) = crate::images::fit_preview(
            640,
            480,
            previews.font_size(),
            max_columns,
            crate::images::MAX_PREVIEW_ROWS,
        );

        assert_eq!(layout.lines.len(), 1 + rows as usize);
    }

    #[test]
    fn the_busy_line_shows_a_verb_then_sheds_detail_when_narrow() {
        let mut state = state(Vec::new());

        state.busy = true;
        state.status = "running Read".to_owned();
        state.turn.started = Some(Instant::now());
        state.turn.seed = crate::spinner::turn_seed(1, "session-1");

        let turn = BusyTurn {
            started: state.turn.started,
            seed: state.turn.seed,
            compacting: false,
        };
        let phase = state.turn.spinner_phase;
        let wide = busy_line(turn, phase, &state.theme, 80).to_string();

        assert!(wide.contains("|"), "{wide}");
        assert!(wide.contains('…'), "{wide}");
        assert!(wide.contains("0s"), "{wide}");
        assert!(!wide.contains("running Read"), "{wide}");

        let medium = busy_line(turn, phase, &state.theme, 16).to_string();

        assert!(medium.contains('…'), "{medium}");
        assert!(!medium.contains("0s"), "{medium}");
        assert!(medium.chars().count() <= 16, "{medium}");

        let narrow = busy_line(turn, phase, &state.theme, 8).to_string();

        assert!(narrow.chars().count() <= 8, "{narrow:?}");
        assert!(!narrow.contains("0s"), "{narrow:?}");
    }

    #[test]
    fn compacting_busy_line_uses_the_fixed_label() {
        let mut state = state(Vec::new());
        state.turn.compacting = Some(Instant::now());

        let turn = BusyTurn {
            started: state.turn.compacting,
            seed: state.turn.seed,
            compacting: true,
        };
        let wide = busy_line(turn, 0, &state.theme, 80).to_string();

        assert!(wide.contains("| Compacting…"), "{wide}");
        assert!(wide.contains(" · 0s"), "{wide}");
    }

    #[test]
    fn member_compaction_draws_the_compacting_line_in_the_member_view() {
        let mut state = state(Vec::new());
        viewing_member(&mut state);
        state.apply_event(crate::bridge::UiEvent::Agent(
            dx_core::event::AgentEvent::AgentEvent {
                agent: "a1".to_owned(),
                event: Box::new(dx_core::event::AgentEvent::CompactionStarted {
                    estimated_tokens: 50_000,
                    context_limit: 128_000,
                }),
            },
        ));

        let lines = sync_member(&mut state, 80);
        assert!(
            lines.iter().any(|line| line.contains("Compacting…")),
            "{lines:?}"
        );

        state.apply_event(crate::bridge::UiEvent::Agent(
            dx_core::event::AgentEvent::AgentEvent {
                agent: "a1".to_owned(),
                event: Box::new(dx_core::event::AgentEvent::CompactionFinished {
                    checkpoint: None,
                    covered_messages: 4,
                    summary_chars: 12,
                    summary: "kept context".to_owned(),
                    estimated_tokens: 42,
                }),
            },
        ));
        let lines = sync_member(&mut state, 80);
        assert!(
            !lines.iter().any(|line| line.contains("Compacting")),
            "{lines:?}"
        );
        assert!(
            lines
                .iter()
                .any(|line| line.contains("Compacted 4 messages")),
            "{lines:?}"
        );
    }

    fn tool(body: &str, status: &str) -> Entry {
        Entry::Tool {
            call_id: "call-1".to_owned(),
            name: "read_file".to_owned(),
            status: status.to_owned(),
            content: body.to_owned(),
            truncated: false,
            title: "src/lib.rs".to_owned(),
            preview: ToolPreview::default(),
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts: None,
        }
    }

    fn plain(layout: &TranscriptLayout) -> Vec<String> {
        layout
            .visible_lines(0, layout.total_lines())
            .into_iter()
            .map(|(line, _)| line.to_string())
            .collect()
    }

    /// A session with a live swarm and one member card, as the driver publishes
    /// it while a swarm runs.
    fn swarm_session() -> AppState {
        let mut state = state(vec![
            Entry::User(
                "fix the failing test".to_owned(),
                dx_core::policy::Mode::Coding,
            ),
            Entry::Agent {
                id: "a2".to_owned(),
                role: "worker".to_owned(),
                status: ChildStatus::Working,
                isolation: "shared".to_owned(),
                worktree: None,
                branch: None,
                prompt: String::new(),
                report: None,
            },
            Entry::Agent {
                id: "a3".to_owned(),
                role: "verifier".to_owned(),
                status: ChildStatus::Working,
                isolation: "shared".to_owned(),
                worktree: None,
                branch: None,
                prompt: String::new(),
                report: None,
            },
            tool("one\ntwo\nthree", "ok"),
            Entry::Assistant("the fix is in".to_owned()),
        ]);

        for (id, name, role) in [("a2", "planner", "worker"), ("a3", "verifier", "verifier")] {
            state.agents.views.push(crate::bridge::AgentView {
                id: id.to_owned(),
                name: Some(name.to_owned()),
                group: None,
                role: role.to_owned(),
                model: "vendor/model".to_owned(),
                context_limit: None,
                turns: 1,
                queued: false,
                status: ChildStatus::Working,
                elapsed_ms: 12_000,
                steps: 3,
                swarm: Some("audit".to_owned()),
                worktree: None,
                branch: None,
                report: None,
            });
        }
        state.swarm = Some(SwarmView {
            name: "auth-fix".to_owned(),
            phase: dx_core::swarm::SwarmPhase::Live,
            budget_usd: "5.00".to_owned(),
            spent_usd: "1.20".to_owned(),
            posts: vec![post(1, &["all"], "kickoff")],
            integration_branch: None,
        });

        state
    }

    fn post(id: u64, to: &[&str], text: &str) -> PostView {
        PostView {
            id,
            from: "coordinator".to_owned(),
            to: to.iter().map(|address| (*address).to_owned()).collect(),
            text: text.to_owned(),
            at_ms: 1_796_000_000_000,
            done: false,
        }
    }

    /// One frame through the real render path, which is what retires the
    /// layout's work set.
    fn draw_transcript(state: &mut AppState, layout: &mut TranscriptLayout) {
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = ratatui::Terminal::new(backend).expect("test terminal");

        terminal
            .draw(|frame| super::render_transcript(frame, frame.area(), &mut state.view(), layout))
            .expect("draw succeeds");
    }

    #[test]
    fn each_rewritten_card_is_laid_out_once() {
        let mut state = swarm_session();
        let mut layout = TranscriptLayout::default();

        draw_transcript(&mut state, &mut layout);

        let mut builds = layout.entry_builds();

        for (agent, role) in [("a2", "worker"), ("a3", "verifier")] {
            state.apply_event(AgentEvent::AgentFinished {
                agent: agent.to_owned(),
                role: role.to_owned(),
                status: ChildStatus::Sleeping,
                summary: format!("{agent} is done"),
                steps: 4,
                worktree: None,
                branch: None,
                elapsed_ms: 780_000,
            });
            draw_transcript(&mut state, &mut layout);

            assert_eq!(
                layout.entry_builds(),
                builds + 1,
                "{agent} laid out every card it ever touched"
            );

            builds = layout.entry_builds();
        }
    }

    #[test]
    fn an_appended_entry_lays_out_only_that_entry() {
        let mut state = swarm_session();
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);

        let appended = |state: &mut AppState, layout: &mut TranscriptLayout, what: &str| {
            let before = layout.entry_builds();
            let entries = state.transcript.entries.len();

            layout.sync_root(state, 40);

            assert_eq!(
                layout.entry_builds(),
                before + 1,
                "{what} laid out the whole transcript"
            );
            assert_eq!(layout.entries.len(), entries, "{what} lost an entry");
        };

        state.push_info("note");
        appended(&mut state, &mut layout, "an info line");

        state.apply_event(crate::bridge::UiControl::MemberMessage {
            target: "a2".to_owned(),
            text: "hello".to_owned(),
        });
        appended(&mut state, &mut layout, "a message card");

        state.apply_event(AgentEvent::AgentSpawned {
            agent: "a3".to_owned(),
            role: "worker".to_owned(),
            isolation: "shared".to_owned(),
            worktree: None,
        });
        appended(&mut state, &mut layout, "a spawn card");

        state.apply_event(AgentEvent::BoardPosted {
            swarm: "auth-fix".to_owned(),
            id: 2,
            at_ms: 1_796_000_001_000,
            from: "planner".to_owned(),
            to: vec!["user".to_owned()],
            text: "the schema is migrated".to_owned(),
            done: false,
        });
        appended(&mut state, &mut layout, "a post to the user");

        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-steer".to_owned(),
            tool: "agent_steer".to_owned(),
            status: ToolStatus::Ok,
            content: String::new(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        appended(&mut state, &mut layout, "a steer card");
    }

    #[test]
    fn a_finished_member_lays_out_only_its_card() {
        let mut state = swarm_session();
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 80);

        let builds = layout.entry_builds();
        let before = plain(&layout);

        state.apply_event(AgentEvent::AgentFinished {
            agent: "a2".to_owned(),
            role: "worker".to_owned(),
            status: ChildStatus::Sleeping,
            summary: "the schema is migrated".to_owned(),
            steps: 4,
            worktree: None,
            branch: None,
            elapsed_ms: 780_000,
        });

        layout.sync_root(&mut state, 80);

        assert_eq!(
            layout.entry_builds(),
            builds + 1,
            "the report re-laid out the whole transcript"
        );
        assert_eq!(layout.entries.len(), state.transcript.entries.len());

        let after = plain(&layout);

        assert!(
            before.iter().any(|line| line.contains("working")),
            "the card started out working: {before:?}"
        );
        assert!(
            after
                .iter()
                .any(|line| line.contains("Agent · worker · sleeping · /agents")),
            "the card did not take its report: {after:?}"
        );
    }

    #[test]
    fn streamed_markdown_renders_like_the_committed_entry() {
        let doc = "# Title\n\nA paragraph with `code`, **bold**, and a [link](https://x.test).\n\n\
- one\n- two\n  - nested\n\n> quoted \n\n| a | b |\n|---|---|\n| 1 | 2 |\n\n\
héllo → wörld supercalifragilisticexpialidocious\n";
        let mut state = state(Vec::new());
        let mut layout = TranscriptLayout::default();
        let mut sent = 0;

        for end in 0..=doc.len() {
            if !doc.is_char_boundary(end) {
                continue;
            }

            state.apply_event(dx_core::event::AgentEvent::TextDelta {
                text: doc[sent..end].to_owned(),
            });
            sent = end;
            layout.sync_root(&mut state, 40);
        }

        let streamed = plain(&layout);

        state.flush_streaming();
        layout.sync_root(&mut state, 40);

        assert_eq!(streamed, plain(&layout));
        assert!(
            streamed.iter().any(|line| line.contains("Title")),
            "{streamed:?}"
        );
    }

    #[test]
    fn streamed_paragraph_rebuilds_for_a_new_width_and_theme() {
        let doc = "line **bold** and `code` with enough words to wrap\n".repeat(8);
        let mut state = state(Vec::new());
        let mut layout = TranscriptLayout::default();

        state.apply_event(AgentEvent::TextDelta { text: doc });
        layout.sync_root(&mut state, 40);

        let narrow = plain(&layout);

        layout.sync_root(&mut state, 72);

        let wide = plain(&layout);

        assert_ne!(
            narrow, wide,
            "a width change did not reflow the live paragraph"
        );

        let mut theme = crate::theme::Theme::fixed();

        theme.fg = ratatui::style::Color::Rgb(1, 2, 3);
        theme.warning = ratatui::style::Color::Rgb(4, 5, 6);
        theme.success = ratatui::style::Color::Rgb(7, 8, 9);
        state.theme = theme;
        layout.sync_root(&mut state, 72);

        let colors = layout
            .visible_lines(0, layout.total_lines())
            .into_iter()
            .flat_map(|(line, _)| line.spans)
            .filter_map(|span| span.style.fg)
            .collect::<Vec<_>>();

        assert!(colors.contains(&theme.fg), "{colors:?}");
        assert!(
            colors.contains(&theme.warning),
            "bold did not use the new theme: {colors:?}"
        );
        assert!(
            colors.contains(&theme.success),
            "code did not use the new theme: {colors:?}"
        );

        let streamed = plain(&layout);

        state.flush_streaming();
        layout.sync_root(&mut state, 72);

        assert_eq!(streamed, plain(&layout));
    }

    #[test]
    fn streamed_reasoning_renders_like_the_committed_entry() {
        let doc = "## plan\n\n- **bold** step with `code`\n\nmore text here\n";
        let mut state = state(Vec::new());
        let mut layout = TranscriptLayout::default();

        state.toggle_reasoning();

        let mut sent = 0;

        for end in 0..=doc.len() {
            if !doc.is_char_boundary(end) {
                continue;
            }

            state.apply_event(dx_core::event::AgentEvent::ReasoningDelta {
                text: doc[sent..end].to_owned(),
            });
            sent = end;
            layout.sync_root(&mut state, 40);
        }

        let streamed = plain(&layout);
        let bands = layout.visible_lines(0, layout.total_lines());

        state.commit_reasoning();
        layout.sync_root(&mut state, 40);

        let committed = plain(&layout);
        assert!(streamed[0].contains("Thinking"));
        assert!(committed[0].contains("Thought: "));
        assert_eq!(streamed[1..], committed[1..]);

        for (line, _) in &bands[1..] {
            for span in &line.spans[3..] {
                assert_eq!(span.style.fg, Some(state.theme.dim), "{span:?}");
            }
        }
    }

    #[test]
    fn collapsed_tool_output_is_one_summary_row() {
        let body = (1..=10)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let mut state = state(vec![tool(&body, "ok")]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);

        let text = plain(&layout).join("\n");

        assert!(text.contains("✓ Read 1 file"), "{text}");
        assert!(!text.contains("line 1\n"), "{text}");
        assert!(!text.contains("line 10"), "{text}");
        assert_eq!(layout.total_lines(), 1);

        state.toggle_expanded();
        layout.sync_root(&mut state, 40);

        assert_eq!(layout.total_lines(), 1 + 10);
        assert!(plain(&layout).join("\n").contains("line 1"));
    }

    #[test]
    fn a_skill_invocation_collapses_and_expands() {
        let body = (1..=10)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let entry = Entry::Skill {
            invocation: dx_core::event::SkillInvocation::new("review", None),
            content: body,
            truncated: false,
        };
        let mut state = state(vec![entry]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);

        let text = plain(&layout).join("\n");

        assert!(text.contains("/skill:review"), "{text}");
        assert!(!text.contains("line 1\n"), "{text}");
        assert!(!text.contains("line 10"), "{text}");
        assert_eq!(layout.total_lines(), 1);

        state.toggle_expanded();
        layout.sync_root(&mut state, 40);

        assert_eq!(layout.total_lines(), 1 + 10);
        assert!(plain(&layout).join("\n").contains("line 1"));
    }

    #[test]
    fn an_mcp_card_names_its_tool_once() {
        let mut state = state(Vec::new());
        let mut layout = TranscriptLayout::default();
        let name = "mcp__exa__web_search_exa";

        state.apply_event(dx_core::event::AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: name.to_owned(),
            arguments: serde_json::json!({ "query": "inkwell rust latest version" }),
        });
        state.apply_event(dx_core::event::AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: name.to_owned(),
            status: dx_core::tool::ToolStatus::Ok,
            content: "- Updated: about 1 month ago".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        layout.sync_root(&mut state, 60);

        let header = plain(&layout).remove(0);

        // The group summary uses `split_model_name` once; the server's tool
        // name is not repeated after it.
        assert!(header.contains("Called exa.web_search_exa"), "{header}");
        assert!(
            !header.contains("web_search_exa web_search_exa"),
            "{header}"
        );
    }

    #[test]
    fn the_swarm_finish_summary_renders_as_a_report_not_one_line() {
        // `/swarm finish` posts this body and the board notice draws it as
        // markdown, where a single newline is a soft break that joins the lines
        // into one paragraph. The summary now separates its blocks, so each
        // one gets its own rows.
        let state = state(Vec::new());
        let body = "**Swarm finished** · 12 posts · $0.42 of $5.00\n\n\
                    | member | state | branch |\n\
                    | --- | --- | --- |\n\
                    | `@core-model` | sleeping | `dx/s1/a1` |\n\
                    | `@verifier` | removed | `dx/s1/a2` |\n\n\
                    Integration branch `dx/s1/swarm-audit` at `/work/swarm`.\n\n\
                    Nothing was merged into your branch and nothing was deleted; the members \
                    are removed and keep what they made.";
        let rendered = super::member_card_entry("#9 · @dx → @user", body, 72, &state.theme)
            .lines
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        let line_with = |needle: &str| {
            rendered
                .iter()
                .find(|line| line.contains(needle))
                .unwrap_or_else(|| panic!("{needle} drew no row: {rendered:#?}"))
                .clone()
        };

        assert!(
            line_with("finished").contains("$0.42 of $5.00"),
            "{rendered:#?}"
        );
        assert!(
            line_with("@core-model").contains("dx/s1/a1"),
            "a member's state and branch share one row: {rendered:#?}"
        );
        assert!(line_with("@verifier").contains("dx/s1/a2"), "{rendered:#?}");
        assert!(
            line_with("Integration branch").contains("/work/swarm"),
            "{rendered:#?}"
        );

        // The closing sentence stands alone: the run-on this replaced had it on
        // the same row as the headline.
        let closing = line_with("Nothing was merged");

        assert!(!closing.contains("finished"), "{closing}");
        assert!(!closing.contains("@core-model"), "{closing}");
    }

    #[test]
    fn a_card_whose_long_lines_wrap_can_still_be_expanded() {
        // Exa answers with a couple of short lines and one long JSON line, so
        // the source has three lines but the card wraps far past its window.
        // The expand toggle must use the renderer's wrapped-row count; a gate
        // that counted source lines left the card stuck behind a marker it
        // could never honour.
        let body = format!(
            "Title: llvm\nURL: https://crates.io/keywords/llvm\n{}",
            "x".repeat(600)
        );
        let mut state = state(vec![Entry::Tool {
            call_id: "call-1".to_owned(),
            name: "mcp__exa__web_fetch_exa".to_owned(),
            status: "ok".to_owned(),
            content: body,
            truncated: false,
            title: String::new(),
            preview: ToolPreview::default(),
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts: None,
        }]);
        let mut layout = TranscriptLayout::default();

        // Wide enough that the collapse marker is not itself elided, so the
        // assertions below are about the card, not about the marker's width.
        layout.sync_root(&mut state, 80);

        let collapsed = plain(&layout).join("\n");

        assert!(collapsed.contains("exa.web_fetch_exa"), "{collapsed}");
        assert!(!collapsed.contains("Title: llvm"), "{collapsed}");

        state.toggle_expanded();
        layout.sync_root(&mut state, 80);

        let expanded = plain(&layout).join("\n");

        assert!(expanded.contains("Title: llvm"), "{expanded}");
    }

    #[test]
    fn mutation_cards_distinguish_failed_and_successful_edits() {
        for (name, success, failure) in [
            ("write_file", "Wrote", "Write failed"),
            ("edit_file", "Edited", "Edit failed"),
        ] {
            for (status, verb) in [("ok", success), ("error", failure)] {
                let mut entry = tool("details", status);
                if let Entry::Tool { name: field, .. } = &mut entry {
                    *field = name.to_owned();
                }
                let mut state = state(vec![entry]);
                state.toggle_expanded();
                let mut layout = TranscriptLayout::default();
                layout.sync_root(&mut state, 80);
                let lines = plain(&layout);
                let heading = lines
                    .iter()
                    .find(|line| line.contains("src/lib.rs"))
                    .unwrap();
                assert!(
                    heading.contains(verb) && (status == "ok" || !heading.contains(success)),
                    "{name} {status}: {lines:?}"
                );
            }
        }
    }

    #[test]
    fn non_ok_tool_results_are_never_collapsed() {
        let body = (1..=10)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");

        for status in [
            "error",
            "denied",
            "indeterminate",
            "not executed",
            "input required",
        ] {
            let mut state = state(vec![tool(&body, status)]);
            state.toggle_expanded();
            let mut layout = TranscriptLayout::default();

            layout.sync_root(&mut state, 40);

            assert_eq!(layout.total_lines(), 11, "{status}");
            assert!(!plain(&layout).join("\n").contains("earlier lines"));
        }
    }

    #[test]
    fn hidden_reasoning_keeps_the_untimed_header() {
        let mut state = state(vec![Entry::Reasoning {
            text: "private thought".to_owned(),
            duration: None,
        }]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);

        assert_eq!(plain(&layout), ["     Thought"]);

        state.toggle_reasoning();
        layout.sync_root(&mut state, 40);

        let lines = layout.visible_lines(0, layout.total_lines());

        assert_eq!(lines.len(), 2);
        assert!(lines[1].0.to_string().contains("private thought"));
        assert!(
            lines[1].0.spans.iter().any(|span| {
                span.style
                    .add_modifier
                    .contains(ratatui::style::Modifier::ITALIC)
                    && span.style.fg == Some(state.theme.dim)
            }),
            "reasoning should be dim italic"
        );
    }

    #[test]
    fn reasoning_renders_as_markdown_and_stays_dim_italic() {
        let mut state = state(vec![Entry::Reasoning {
            text: "## plan\n\n- **bold** step with `code`\n".to_owned(),
            duration: None,
        }]);
        let mut layout = TranscriptLayout::default();

        state.toggle_reasoning();
        layout.sync_root(&mut state, 60);

        let lines = layout.visible_lines(0, layout.total_lines());
        let text = lines
            .iter()
            .map(|(line, _)| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(text.contains("plan"), "{text}");
        assert!(!text.contains("##"), "{text}");
        assert!(!text.contains("**"), "{text}");
        assert!(!text.contains('`'), "{text}");
        assert!(text.contains("bold"), "{text}");
        assert!(layout.total_lines() >= 2, "{text}");

        for (line, _) in &lines[1..] {
            for span in &line.spans[3..] {
                assert_eq!(span.style.fg, Some(state.theme.dim), "{span:?}");
                assert!(
                    span.style
                        .add_modifier
                        .contains(ratatui::style::Modifier::ITALIC),
                    "{span:?}"
                );
                assert_eq!(span.style.bg, None, "{span:?}");
            }
        }

        assert!(
            lines
                .iter()
                .flat_map(|(line, _)| line.spans.iter())
                .any(|span| {
                    span.style
                        .add_modifier
                        .contains(ratatui::style::Modifier::BOLD)
                }),
            "bold emphasis should survive"
        );
    }

    #[test]
    fn bands_never_leak_into_neighboring_entries() {
        let mut state = state(vec![
            Entry::User("hello".to_owned(), dx_core::policy::Mode::Coding),
            Entry::Info("note".to_owned()),
            tool("contents", "ok"),
        ]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);

        let visible = layout.visible_lines(0, 7);

        assert_eq!(visible[0].1, Some(state.theme.raised));
        assert_eq!(visible[1].1, Some(state.theme.raised));
        assert_eq!(visible[2].1, Some(state.theme.raised));
        assert!(visible[3..].iter().all(|(_, band)| band.is_none()));
    }

    #[test]
    fn selection_crosses_the_last_banded_row() {
        let mut state = state(vec![
            Entry::User("hello".to_owned(), dx_core::policy::Mode::Coding),
            Entry::Info("note".to_owned()),
        ]);
        state.transcript.selection = Some(crate::state::Selection {
            anchor: super::Point::new(2, 10),
            focus: super::Point::new(3, 10),
            dragging: true,
            click_ms: 0,
            clicks: 1,
        });

        let mut layout = TranscriptLayout::default();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 8))
            .expect("test terminal");
        let frame = terminal
            .draw(|frame| {
                super::render_transcript(frame, frame.area(), &mut state.view(), &mut layout)
            })
            .expect("draw transcript");

        for (x, y, selected) in [(9, 2, false), (10, 2, true), (9, 3, true), (10, 3, false)] {
            let cell = &frame.buffer[(x, y)];
            assert_eq!(cell.bg == state.theme.raised, y == 2);
            assert_eq!(
                cell.modifier.contains(ratatui::style::Modifier::REVERSED),
                selected
            );
        }
    }

    fn edit_diff(body: &str) -> Entry {
        Entry::Tool {
            call_id: "call-1".to_owned(),
            name: "edit_file".to_owned(),
            status: "ok".to_owned(),
            content: "edited src/lib.rs".to_owned(),
            truncated: false,
            title: String::new(),
            preview: ToolPreview {
                text: body.to_owned(),
                kind: crate::state::PreviewKind::Diff,
                language: None,
                source: None,
                nested: Vec::new(),
            },
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts: None,
        }
    }

    #[test]
    fn edit_previews_show_the_last_eight_rows_until_expanded() {
        let body = std::iter::once("@@ -1,3 +1,3 @@".to_owned())
            .chain((1..=12).map(|line| format!(" context {line}")))
            .collect::<Vec<_>>()
            .join("\n");
        let mut state = state(vec![edit_diff(&body)]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 80);

        let text = plain(&layout).join("\n");

        assert!(text.contains("✓ Edited 1 file"), "{text}");
        assert!(!text.contains("context 12"), "{text}");

        state.toggle_expanded();
        layout.sync_root(&mut state, 80);

        let expanded = plain(&layout).join("\n");
        assert!(expanded.contains("✓ Edited"), "{expanded}");
        assert!(expanded.contains("context 4"), "{expanded}");
        assert!(expanded.contains("context 12"), "{expanded}");
    }

    #[test]
    fn a_bash_card_wraps_the_whole_command_instead_of_eliding_it() {
        let command = "cargo test --workspace --all-targets --all-features -- --nocapture";
        let entry = Entry::Tool {
            call_id: "call-1".to_owned(),
            name: "bash".to_owned(),
            status: "ok".to_owned(),
            content: "[exit code 0, 1.0s]\ndone".to_owned(),
            truncated: false,
            title: command.to_owned(),
            preview: ToolPreview::default(),
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts: None,
        };
        let mut state = state(vec![entry]);
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);

        let lines = plain(&layout);
        let header = lines.join("\n");
        // Wrapping can split a token across rows; the command is still whole.
        let squeezed = header
            .replace('┃', "")
            .split_whitespace()
            .collect::<String>();

        assert!(lines[0].starts_with("  ┃  ✓ Ran cargo"), "{lines:#?}");
        assert!(lines.len() > 2, "the label wraps: {lines:#?}");
        assert!(squeezed.contains("--all-features"), "{header}");
        assert!(squeezed.contains("--nocapture"), "{header}");
        assert!(
            !header.contains('…'),
            "the command is never elided: {header}"
        );
    }

    #[test]
    fn a_failed_bash_result_keeps_the_error_glyph_and_never_collapses() {
        let body = std::iter::once("[exit code 2, 0.4s]".to_owned())
            .chain((1..=12).map(|line| format!("error line {line}")))
            .collect::<Vec<_>>()
            .join("\n");
        let mut state = state(vec![Entry::Tool {
            call_id: "call-1".to_owned(),
            name: "bash".to_owned(),
            status: "ok".to_owned(),
            content: body,
            truncated: false,
            title: "false".to_owned(),
            preview: ToolPreview::default(),
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts: Some(shell_facts(Some(2), None, false, false)),
        }]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 60);

        assert_eq!(plain(&layout), vec!["     ✗ Ran 1 command"]);

        state.toggle_expanded();
        layout.sync_root(&mut state, 60);

        let text = plain(&layout).join("\n");

        assert!(text.contains('✗'), "{text}");
        assert!(text.contains("error line 1"), "{text}");
        assert!(text.contains("error line 12"), "{text}");
        assert!(!text.contains("earlier lines"), "{text}");
        assert_eq!(layout.total_lines(), 14, "header plus every error line");
    }

    #[test]
    fn a_timed_out_success_is_rendered_like_a_failure() {
        let mut state = state(vec![Entry::Tool {
            call_id: "call-1".to_owned(),
            name: "bash".to_owned(),
            status: "ok".to_owned(),
            content: "[timed out after 1.0s]\npartial".to_owned(),
            truncated: false,
            title: "sleep 5".to_owned(),
            preview: ToolPreview::default(),
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts: Some(shell_facts(None, None, true, false)),
        }]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 60);

        assert!(plain(&layout).join("\n").contains('✗'));
    }

    #[test]
    fn typed_shell_facts_decide_failure_without_output_scraping() {
        let cases = [
            (
                "exit zero",
                shell_facts(Some(0), None, false, false),
                "[exit code 9, 0.1s]\nlooks failed",
                true,
            ),
            (
                "exit failure",
                shell_facts(Some(7), None, false, false),
                "[exit code 0, 0.1s]\nlooks fine",
                false,
            ),
            (
                "timed out",
                shell_facts(None, None, true, false),
                "[exit code 0, 0.1s]",
                false,
            ),
            (
                "signal",
                shell_facts(None, Some(9), false, false),
                "[exit code 0, 0.1s]",
                false,
            ),
            (
                "cancelled",
                shell_facts(None, None, false, true),
                "[exit code 0, 0.1s]",
                false,
            ),
        ];

        for (name, facts, content, success) in cases {
            let mut entry = card(content, "cargo test");
            if let Entry::Tool { facts: slot, .. } = &mut entry {
                *slot = Some(facts);
            }
            let mut state = state(vec![entry]);
            let mut layout = TranscriptLayout::default();

            layout.sync_root(&mut state, 60);
            assert_eq!(
                plain(&layout),
                vec![if success {
                    "     ✓ Ran 1 command"
                } else {
                    "     ✗ Ran 1 command"
                }],
                "{name}"
            );

            state.toggle_expanded();
            layout.sync_root(&mut state, 60);
            let expanded = plain(&layout).join("\n");

            assert_eq!(expanded.contains('✓'), success, "{name}: {expanded}");
            assert_eq!(expanded.contains('✗'), !success, "{name}: {expanded}");
        }
    }

    #[test]
    fn legacy_rows_without_facts_use_status_and_structured_arguments_only() {
        // A legacy success status keeps success even when its output happens
        // to look like a shell failure header.
        let (_, lines, _) =
            render_entries(vec![card("[exit code 7, 0.1s]\ndone", "false")], 60, false);
        assert_eq!(lines, vec!["     ✓ Ran 1 command"]);

        // A failed status still renders as a failure without facts.
        let mut failed = card("[exit code 0, 0.1s]\nboom", "false");
        if let Entry::Tool { status, .. } = &mut failed {
            *status = "error".to_owned();
        }
        let (_, lines, _) = render_entries(vec![failed], 60, false);
        assert_eq!(lines, vec!["     ✗ Ran 1 command"]);

        // A legacy spawn row without facts or arguments falls back to one
        // attempted launch and never scrapes its rendered report text.
        let legacy_spawn = Entry::Tool {
            call_id: "spawn-1".to_owned(),
            name: "spawn_agents".to_owned(),
            status: "ok".to_owned(),
            content: "a1 @ghost started: role worker, isolation shared, model m".to_owned(),
            truncated: false,
            title: String::new(),
            preview: ToolPreview::default(),
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts: None,
        };
        let (layout, lines, _) = render_entries(vec![legacy_spawn], 80, true);
        let text = lines.join("\n");

        assert_eq!(text.matches("Spawned 1 agent").count(), 1, "{text}");
        assert!(!text.contains("3 agents"), "{text}");
        assert!(
            !layout
                .entry_detail_keys
                .iter()
                .flatten()
                .any(|key| matches!(key, RowKey::Agent(name) if name == "ghost")),
            "legacy spawn scraped an agent target from output text"
        );
    }

    #[test]
    fn typed_spawn_facts_render_each_agent_target() {
        let facts = dx_core::tool::ToolDisplayFacts {
            agents: Some(3),
            agent_names: vec!["one".to_owned(), "two".to_owned(), "three".to_owned()]
                .into_boxed_slice(),
            ..dx_core::tool::ToolDisplayFacts::default()
        };
        let entry = Entry::Tool {
            call_id: "spawn-1".to_owned(),
            name: "spawn_agents".to_owned(),
            status: "ok".to_owned(),
            content: "batch report without rendered handles".to_owned(),
            truncated: false,
            title: String::new(),
            preview: ToolPreview::default(),
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts: Some(facts),
        };
        let (layout, lines, _) = render_entries(vec![entry], 80, true);
        let text = lines.join("\n");

        assert!(text.contains("Spawned 3 agents"), "{text}");
        for name in ["one", "two", "three"] {
            assert_eq!(text.matches(&format!("@{name}")).count(), 1, "{text}");
            assert!(
                layout
                    .entry_detail_keys
                    .iter()
                    .flatten()
                    .any(|key| matches!(key, RowKey::Agent(agent) if agent == name)),
                "missing typed agent target @{name}"
            );
        }
    }

    #[test]
    fn live_reasoning_grows_and_then_commits() {
        let mut state = state(Vec::new());
        let mut layout = TranscriptLayout::default();

        state.apply_event(dx_core::event::AgentEvent::ReasoningDelta {
            text: "thinking about".to_owned(),
        });

        layout.sync_root(&mut state, 40);

        assert_eq!(layout.total_lines(), 1, "hidden reasoning keeps its header");

        state.toggle_reasoning();
        layout.sync_root(&mut state, 40);

        let live = plain(&layout).join("\n");

        assert!(live.contains("thinking about"), "{live}");
        assert!(
            state.transcript.entries.is_empty(),
            "live reasoning is not committed yet"
        );

        state.apply_event(dx_core::event::AgentEvent::TextDelta {
            text: "answer".to_owned(),
        });
        layout.sync_root(&mut state, 40);

        let committed = plain(&layout).join("\n");

        assert!(committed.contains("thinking about"), "{committed}");
        assert!(committed.contains("answer"), "{committed}");
        assert_eq!(
            layout.total_lines(),
            4,
            "reasoning header and body, gap, answer"
        );
    }

    #[test]
    fn a_running_tool_card_shows_streamed_output_and_the_result_replaces_it() {
        let mut state = state(Vec::new());
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();

        state.apply_event(dx_core::event::AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "cargo test" }),
        });

        layout.sync_root(&mut state, 60);

        assert_eq!(layout.total_lines(), 1, "header only before output");
        let header = &plain(&layout)[0];
        let elapsed = header
            .split_once("cargo test · ")
            .expect("elapsed in the header")
            .1;
        assert!(elapsed.ends_with('s'), "{header}");

        state.apply_event(dx_core::event::AgentEvent::ToolProgress {
            call_id: "call-1".to_owned(),
            chunk: "running test one\n".to_owned(),
            truncated: false,
        });
        layout.sync_root(&mut state, 60);

        let live = plain(&layout).join("\n");

        assert!(live.contains("running test one"), "{live}");
        assert!(
            live.contains(&format!(
                "{} Running cargo test",
                crate::spinner::frame(state.turn.spinner_phase)
            )),
            "the running glyph: {live}"
        );

        state.apply_event(dx_core::event::AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            status: dx_core::tool::ToolStatus::Ok,
            content: "[exit code 0, 1.0s]\nrunning test one\nok".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        layout.sync_root(&mut state, 60);

        let finished = plain(&layout).join("\n");

        assert!(!finished.contains('…'), "{finished}");
        assert!(finished.contains("Ran cargo test"), "{finished}");
        assert!(
            finished
                .lines()
                .any(|line| line.strip_prefix("  ┃    ") == Some("ok")),
            "{finished}"
        );
    }

    #[test]
    fn codemode_nested_audit_expands_inside_the_parent_even_after_failure() {
        use dx_core::event::AgentEvent;
        use dx_core::tool::ToolStatus;
        let mut state = state(Vec::new());
        let mut layout = TranscriptLayout::default();
        state.apply_event(AgentEvent::ToolCallStarted {
            call_id: "outer".into(),
            parent_call_id: None,
            tool: "codemode".into(),
            arguments: serde_json::json!({"code":"return 1"}),
        });
        // The view was opened after the nested start, so only its result arrives.
        for (id, parent, tool, status, content) in [
            (
                "read",
                Some("outer"),
                "read_file",
                ToolStatus::Ok,
                "nested \x1b[31mdata",
            ),
            (
                "outer",
                None,
                "codemode",
                ToolStatus::Error,
                "worker stopped",
            ),
        ] {
            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: parent.map(|_| serde_json::json!({"path":"audit.txt"})),
                call_id: id.into(),
                parent_call_id: parent.map(str::to_owned),
                tool: tool.into(),
                status,
                content: content.into(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            });
        }

        layout.sync_root(&mut state, 65);
        let collapsed = plain(&layout).join("\n");
        assert_eq!(state.transcript.entries.len(), 1);
        assert_eq!(collapsed, "     ✗ Ran 1 script");
        state.toggle_expanded();
        layout.sync_root(&mut state, 65);
        let expanded = plain(&layout).join("\n");
        assert!(
            expanded.contains("Ran codemode script")
                && expanded.contains("Script · JavaScript · 1 line")
                && expanded.contains("Read audit.txt"),
            "{expanded}"
        );
        assert!(
            expanded.contains("return 1")
                && expanded.contains("nested")
                && expanded.contains("data")
                && expanded.contains("worker stopped")
                && !expanded.contains('\x1b'),
            "expand-all did not reveal script source and nested output: {expanded}"
        );
    }

    fn placed_card(body: &str, placement: CardPlacement) -> Entry {
        Entry::Tool {
            call_id: format!("call-{body}"),
            name: "read_file".to_owned(),
            status: "ok".to_owned(),
            content: body.to_owned(),
            truncated: false,
            title: "src/lib.rs".to_owned(),
            preview: ToolPreview::default(),
            duration: None,
            placement,
            images: Vec::new(),
            facts: None,
        }
    }

    #[test]
    fn a_card_renders_where_its_call_started() {
        let mut state = state(vec![
            Entry::Info("BEFORE".to_owned()),
            Entry::Info("AFTER".to_owned()),
            placed_card("CARD-BODY", CardPlacement { anchor: 1, seq: 0 }),
        ]);
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 60);

        let text = plain(&layout).join("\n");
        let before = text.find("BEFORE").expect("the first entry");
        let card = text.find("CARD-BODY").expect("the card");
        let after = text.find("AFTER").expect("the later entry");

        assert!(before < card && card < after, "{text}");
    }

    #[test]
    fn a_card_anchored_at_the_tail_renders_last() {
        let mut state = state(vec![
            Entry::Info("FIRST".to_owned()),
            placed_card("TAIL-BODY", CardPlacement { anchor: 1, seq: 0 }),
        ]);
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 60);

        let text = plain(&layout);
        let last = text.iter().rposition(|line| !line.is_empty()).unwrap();

        assert!(text[last].contains("TAIL-BODY"), "{text:#?}");
    }

    #[test]
    fn cards_at_one_anchor_render_in_dispatch_order() {
        // The second call finished first, so it committed first.
        let mut state = state(vec![
            placed_card("SECOND-BODY", CardPlacement { anchor: 0, seq: 1 }),
            placed_card("FIRST-BODY", CardPlacement { anchor: 0, seq: 0 }),
        ]);
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 60);

        let text = plain(&layout).join("\n");
        let first = text.find("FIRST-BODY").expect("the first call");
        let second = text.find("SECOND-BODY").expect("the second call");

        assert!(first < second, "{text}");
    }

    #[test]
    fn a_live_card_stays_where_it_started_when_later_entries_arrive() {
        let mut state = state(Vec::new());
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();

        state.apply_event(dx_core::event::AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "make", "background": true }),
        });
        state.apply_event(dx_core::event::AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            status: dx_core::tool::ToolStatus::Ok,
            content: "started process-1".to_owned(),
            truncated: false,
            process_id: Some("process-1".to_owned()),
            images: Vec::new(),
            facts: None,
        });
        state.apply_event(dx_core::event::AgentEvent::TextCompleted {
            text: "LATER-TEXT".to_owned(),
        });

        layout.sync_root(&mut state, 60);

        let text = plain(&layout).join("\n");
        assert!(!text.contains("process-1"), "{text}");
        let card = text.find("make").expect("the live card");
        let later = text.find("LATER-TEXT").expect("the committed text");

        assert!(card < later, "the card moved to the tail: {text}");
    }

    #[test]
    fn a_progress_update_only_rebuilds_the_live_card() {
        let mut state = state(vec![Entry::Info("COMMITTED".to_owned())]);
        let mut layout = TranscriptLayout::default();

        state.apply_event(dx_core::event::AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "cargo test" }),
        });
        layout.sync_root(&mut state, 60);

        let entries = layout.entry_builds;
        let live = layout.live_builds;

        state.apply_event(dx_core::event::AgentEvent::ToolProgress {
            call_id: "call-1".to_owned(),
            chunk: "one\n".to_owned(),
            truncated: false,
        });
        layout.sync_root(&mut state, 60);

        assert_eq!(layout.entry_builds, entries);
        assert_eq!(layout.live_builds, live + 1);
    }

    #[test]
    fn a_growing_live_card_moves_a_later_entry_by_its_added_rows() {
        let mut state = state(Vec::new());
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();

        state.apply_event(dx_core::event::AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "cargo test" }),
        });
        // The card anchors where its call started, so a later entry follows it.
        state
            .transcript
            .entries
            .push(Entry::Info("LATER".to_owned()));
        layout.sync_root(&mut state, 60);

        let entry = layout.entry_segments[0];
        let before_entry = layout.segments[entry].start;
        let before_card = layout.live_spans[0].rows;
        let builds = layout.index_builds;

        state.apply_event(dx_core::event::AgentEvent::ToolProgress {
            call_id: "call-1".to_owned(),
            chunk: "one\ntwo\nthree\n".to_owned(),
            truncated: false,
        });
        layout.sync_root(&mut state, 60);

        assert_eq!(
            layout.index_builds, builds,
            "the progress update rebuilt the display index"
        );

        let entry = layout.entry_segments[0];
        let after_entry = layout.segments[entry].start;
        let after_card = layout.live_spans[0].rows;

        assert!(after_card > before_card, "the live card did not grow");
        assert_eq!(
            after_entry - before_entry,
            after_card - before_card,
            "the later entry did not move by the card's added rows"
        );

        let mut fresh = TranscriptLayout::default();

        fresh.sync_root(&mut state, 60);

        // Both renders carry the card's live elapsed time, which advances
        // between them. This test is about geometry, so that one token is
        // blanked before the comparison instead of racing a fast machine.
        fn without_elapsed(lines: Vec<String>) -> Vec<String> {
            lines
                .into_iter()
                .map(|line| match line.rsplit_once(" · ") {
                    Some((prefix, _)) => format!("{prefix} · <elapsed>"),
                    None => line,
                })
                .collect()
        }

        assert_eq!(
            without_elapsed(plain(&layout)),
            without_elapsed(plain(&fresh))
        );
    }

    #[test]
    fn selection_text_strips_gutters_and_whole_lines() {
        let mut state = state(vec![
            Entry::User(
                "first line\nsecond line".to_owned(),
                dx_core::policy::Mode::Coding,
            ),
            Entry::Assistant("hello world".to_owned()),
        ]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);

        // The band padding and ruler are not part of the copied content.
        assert_eq!(
            layout.selection_text(
                super::Point::new(1, 5),
                super::Point::new(2, 5 + "second line".len())
            ),
            "first line\nsecond line"
        );
        assert_eq!(
            layout.selection_text(super::Point::new(5, 5), super::Point::new(5, 10)),
            "hello"
        );
        // Ending at column zero after the last selected line drops that line.
        assert_eq!(
            layout.selection_text(super::Point::new(1, 5), super::Point::new(3, 0)),
            "first line\nsecond line"
        );
        // A selection inside one line stays inside it.
        assert_eq!(
            layout.selection_text(super::Point::new(1, 11), super::Point::new(1, 15)),
            "line"
        );
    }

    #[test]
    fn selection_text_uses_display_cells_for_wide_and_combining_characters() {
        let mut state = state(vec![Entry::User(
            "界abc\ne\u{301}xyz".to_owned(),
            dx_core::policy::Mode::Coding,
        )]);
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 40);

        for (row, start, end, expected) in [
            (1, 7, 10, "abc"),
            (1, 5, 7, "界"),
            (2, 5, 6, "e\u{301}"),
            (2, 6, 9, "xyz"),
        ] {
            assert_eq!(
                layout.selection_text(super::Point::new(row, start), super::Point::new(row, end)),
                expected
            );
        }
    }

    #[test]
    fn selection_text_drops_control_characters_and_keeps_columns_aligned() {
        let mut state = state(vec![Entry::Assistant(
            "Alpha \u{1b}]0;x\u{7}bravo \u{9b}2Jcharlie".to_owned(),
        )]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);

        // Control characters occupy no cells, so only the printable remainder
        // is copied and the column offsets count the displayed characters.
        let visible = "Alpha ]0;xbravo 2Jcharlie";
        let copied = layout.selection_text(
            super::Point::new(0, 5),
            super::Point::new(0, 5 + visible.chars().count()),
        );

        assert_eq!(copied, visible);
        assert!(!copied.chars().any(char::is_control), "{copied:?}");

        let charlie = 5 + "Alpha ]0;xbravo 2J".chars().count();

        assert_eq!(
            layout.selection_text(
                super::Point::new(0, charlie),
                super::Point::new(0, charlie + 7)
            ),
            "charlie"
        );
    }

    #[test]
    fn diff_previews_color_added_removed_and_hunk_lines() {
        let mut state = state(vec![edit_diff("@@ -1 +1 @@\n-removed\n+added")]);
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();
        let theme = crate::theme::Theme::fixed();

        layout.sync_root(&mut state, 80);

        let lines = layout.visible_lines(0, layout.total_lines());
        let color_for = |needle: &str| {
            lines
                .iter()
                .flat_map(|(line, _)| line.spans.iter())
                .find(|span| span.content.contains(needle))
                .and_then(|span| span.style.fg)
        };

        assert_eq!(color_for("@@ -1 +1 @@"), Some(theme.diff_context));
        assert_eq!(color_for("-removed"), Some(theme.diff_removed));
        assert_eq!(color_for("+added"), Some(theme.diff_added));
    }
    #[test]
    fn member_failure_rendering_gap_and_detail() {
        let mut state = state(Vec::new());
        viewing_member(&mut state);
        let mut lines = String::new();
        for index in 1..=16 {
            lines.push_str(&format!("content line {index:02}\n"));
        }
        let tool = HistoryEntry {
            compaction: None,
            nested_audit: Vec::new(),
            role: HistoryRole::Tool,
            text: lines.trim_end().to_owned(),
            images: Vec::new(),
            tool: Some("bash".to_owned()),
            arguments: Some(serde_json::json!({ "command": "cargo test" })),
            status: Some(ToolStatus::Ok),
            truncated: false,
            call_id: Some("call-1".to_owned()),
            running: false,
            delivery_id: None,
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
        };
        let failure = HistoryEntry::member_failure("provider request timed out");

        state.apply_event(crate::bridge::UiControl::MemberHistory {
            agent: "a1".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![tool, failure],
            usage: Vec::new(),
            context: Default::default(),
        });

        let mut tool_rows_by_expansion = Vec::new();
        for expanded in [false, true] {
            state
                .member
                .as_mut()
                .expect("a member view")
                .transcript
                .expanded = expanded;

            let mut layout = TranscriptLayout::default();
            layout.sync_member(&mut state, 80);

            let entries = &state
                .member
                .as_ref()
                .expect("a member view")
                .transcript
                .entries;
            let tool_index = entries
                .iter()
                .position(|entry| matches!(entry, Entry::Tool { .. }))
                .expect("the tool entry");
            let failure_index = entries
                .iter()
                .position(|entry| matches!(entry, Entry::MemberFailure { .. }))
                .expect("the failure entry");

            let tool_segment = &layout.segments[layout.entry_segments[tool_index]];
            let failure_segment = &layout.segments[layout.entry_segments[failure_index]];
            tool_rows_by_expansion.push(tool_segment.rows);
            let last_tool_row = tool_segment.end() - 1;
            let failure_row = failure_segment.content_start();

            assert!(
                failure_segment.gap,
                "expanded={expanded}: the failure row did not reuse the segment gap"
            );
            assert_eq!(
                failure_row - last_tool_row,
                2,
                "expanded={expanded}: expected one blank row between group and failure"
            );
            assert!(
                layout.line_text(failure_row).is_some_and(
                    |line| line.contains("@verifier failed · provider request timed out")
                ),
                "expanded={expanded}: {:?}",
                layout.line_text(failure_row)
            );
        }
        assert!(
            tool_rows_by_expansion[0] != tool_rows_by_expansion[1],
            "the 16-line tool never expanded: {tool_rows_by_expansion:?}"
        );

        // Root renders the short reason after an agent card using the same gap.
        state.close_member();
        state.transcript.entries = vec![
            Entry::Agent {
                id: "a2".to_owned(),
                role: "worker".to_owned(),
                status: ChildStatus::Sleeping,
                isolation: "shared".to_owned(),
                worktree: None,
                branch: None,
                prompt: "work".to_owned(),
                report: Some("done".to_owned()),
            },
            Entry::MemberFailure {
                agent: "verifier".to_owned(),
                message: "provider request timed out".to_owned(),
            },
        ];
        for expanded in [false, true] {
            state.transcript.expanded = expanded;
            let mut layout = TranscriptLayout::default();
            layout.sync_root(&mut state, 80);

            let agent_segment = &layout.segments[layout.entry_segments[0]];
            let failure_segment = &layout.segments[layout.entry_segments[1]];
            let last_agent_row = agent_segment.end() - 1;
            let failure_row = failure_segment.content_start();
            assert!(
                failure_segment.gap,
                "expanded={expanded}: root failure did not reuse the segment gap"
            );
            assert_eq!(
                failure_row - last_agent_row,
                2,
                "expanded={expanded}: expected one blank row after the agent card"
            );
            let rendered = layout.line_text(failure_row).unwrap_or_default();
            assert!(
                rendered.contains("@verifier failed · provider request timed out"),
                "expanded={expanded}: {rendered}"
            );
        }
    }
    #[test]
    fn image_cache_invalidation_keeps_row_keys_and_anchors() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("shot.png");
        let image = image::RgbImage::from_fn(16, 12, |x, y| {
            image::Rgb([(x * 9) as u8, (y * 13) as u8, 110])
        });
        image.save(&path).expect("write fixture");
        let bytes = std::fs::metadata(&path).expect("metadata").len();

        let mut state = state(vec![
            Entry::Assistant("first".to_owned()),
            Entry::Assistant("second".to_owned()),
            Entry::Images(vec![dx_core::content::ImageInput::new(
                "image/png",
                path,
                16,
                12,
                bytes,
            )]),
        ]);
        let mut layout = TranscriptLayout::default();
        let mut view = state.view();
        layout.sync(&mut view, 40);
        let keys = layout.entry_keys.clone();
        assert_eq!(keys.len(), 3);
        let second_line = layout.line_of_row_anchor(&keys[1], 0);

        let mut decoded = false;
        for _ in 0..200 {
            if layout.apply_image_results() {
                decoded = true;
                break;
            }

            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(decoded, "a finished decode was ignored");
        assert!(
            layout.entry_keys.is_empty(),
            "image decode kept stale entry keys"
        );

        let mut view = state.view();
        layout.sync(&mut view, 40);
        assert_eq!(layout.entry_keys, keys, "decode shifted committed row keys");
        assert_eq!(layout.line_of_row_anchor(&keys[1], 0), second_line);
        let placement = layout
            .image_placements
            .first()
            .expect("the decoded image did not produce a preview placement");
        assert!(
            matches!(
                layout.previews.outcome(&placement.key),
                Some(super::PreviewOutcome::Ready { .. })
            ),
            "the image did not decode"
        );

        state
            .transcript
            .push_row(Entry::Assistant("third".to_owned()), None);
        let mut view = state.view();
        layout.sync(&mut view, 40);
        assert_eq!(layout.entry_keys.len(), 4);
        assert_eq!(&layout.entry_keys[..3], keys.as_slice());
        assert_ne!(layout.entry_keys[3], keys[0]);
        assert_ne!(layout.entry_keys[3], keys[1]);
        assert!(layout.line_of_row_anchor(&keys[1], 0).is_some());
    }

    #[test]
    fn anchor_ancestor_resolves_hidden_nested_row() {
        let mut state = state(Vec::new());
        let parent = ScopedCallId::top_level(1, "parent", 1);
        let child = ScopedCallId::nested(1, "parent", 1, "child", 2);
        state.transcript.push_row(
            tool("parent output", "ok"),
            Some(RowKey::Call(parent.clone())),
        );
        let mut layout = TranscriptLayout::default();
        let mut view = state.view();
        layout.sync(&mut view, 40);
        let parent_line = layout.line_of_key(&RowKey::Call(parent), 0);
        assert!(parent_line.is_some(), "parent row was not laid out");
        assert_eq!(
            layout.line_of_row_anchor(&RowKey::Call(child), 0),
            parent_line,
            "a hidden nested call did not resolve its visible parent row"
        );
    }
    fn group_fixture_facts(paths: &[(&str, &str)]) -> dx_core::tool::ToolDisplayFacts {
        dx_core::tool::ToolDisplayFacts {
            workdir: Some("wd-a".to_owned()),
            files: paths
                .iter()
                .map(|(path, identity)| dx_core::tool::FileFacts {
                    path: (*path).to_owned(),
                    identity: (*identity).to_owned(),
                    read_range: None,
                    written_lines: None,
                    additions: None,
                    deletions: None,
                })
                .collect(),
            ..dx_core::tool::ToolDisplayFacts::default()
        }
    }

    fn group_fixture_tool(
        call_id: &str,
        name: &str,
        title: &str,
        status: &str,
        content: &str,
        facts: Option<dx_core::tool::ToolDisplayFacts>,
    ) -> Entry {
        Entry::Tool {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            status: status.to_owned(),
            content: content.to_owned(),
            truncated: false,
            title: title.to_owned(),
            preview: ToolPreview::default(),
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts,
        }
    }

    fn group_fixture_lines(state: &mut AppState, width: usize) -> (TranscriptLayout, Vec<String>) {
        let mut layout = TranscriptLayout::default();
        layout.sync_root(state, width);

        let lines = plain(&layout);

        (layout, lines)
    }

    fn group_fixture_spinner() -> &'static str {
        crate::spinner::frame(0)
    }

    fn group_fixture_state(entries: Vec<Entry>) -> AppState {
        state(entries)
    }

    fn group_fixture_identity(
        turn: u64,
        call_id: &str,
        ordinal: u64,
    ) -> dx_core::event::EventIdentity {
        dx_core::event::EventIdentity {
            occurrence: Some(dx_core::event::OccurrenceId::new(
                turn,
                HistoryRole::Tool,
                ordinal,
            )),
            byte_span: None,
            call: Some(ScopedCallId::top_level(turn, call_id, ordinal)),
        }
    }

    fn group_fixture_send_scoped(
        state: &mut AppState,
        identity: dx_core::event::EventIdentity,
        event: AgentEvent,
    ) {
        let view = crate::state::ViewKey::root(state.session_epoch());
        state.apply_event(crate::bridge::UiEvent::Scoped {
            view,
            identity: Some(identity),
            event,
        });
    }

    #[test]
    fn tool_groups_summary_by_action_kind() {
        let read_a = group_fixture_facts(&[("src/a.rs", "wd-a:src/a.rs")]);
        let read_b = group_fixture_facts(&[("src/b.rs", "wd-a:src/b.rs")]);
        let read_a_other = group_fixture_facts(&[("src/a.rs", "wd-b:src/a.rs")]);
        let write_a = group_fixture_facts(&[("src/a.rs", "wd-a:src/a.rs")]);
        let write_b = group_fixture_facts(&[("src/b.rs", "wd-a:src/b.rs")]);
        let spawn_three = dx_core::tool::ToolDisplayFacts {
            agents: Some(3),
            agent_names: vec!["one".to_owned(), "two".to_owned(), "three".to_owned()]
                .into_boxed_slice(),
            ..dx_core::tool::ToolDisplayFacts::default()
        };

        struct Case {
            name: &'static str,
            entries: Vec<Entry>,
            width: usize,
            expected: &'static str,
        }

        let cases = vec![
            Case {
                name: "command read command write",
                entries: vec![
                    group_fixture_tool("c1", "bash", "cargo fmt", "ok", "", None),
                    group_fixture_tool(
                        "c2",
                        "read_file",
                        "src/a.rs",
                        "ok",
                        "fn main() {}",
                        Some(read_a.clone()),
                    ),
                    group_fixture_tool("c3", "bash", "cargo test", "ok", "", None),
                    group_fixture_tool(
                        "c4",
                        "write_file",
                        "src/b.rs",
                        "ok",
                        "new",
                        Some(write_b.clone()),
                    ),
                ],
                width: 200,
                expected: "     ✓ Ran 2 commands, read 1 file, wrote 1 file",
            },
            Case {
                name: "read ranges dedup same file",
                entries: vec![
                    group_fixture_tool(
                        "r1",
                        "read_file",
                        "src/a.rs",
                        "ok",
                        "one",
                        Some(read_a.clone()),
                    ),
                    group_fixture_tool(
                        "r2",
                        "read_file",
                        "src/a.rs",
                        "ok",
                        "two",
                        Some(read_a.clone()),
                    ),
                    group_fixture_tool(
                        "r3",
                        "read_file",
                        "src/b.rs",
                        "ok",
                        "three",
                        Some(read_b.clone()),
                    ),
                ],
                width: 200,
                expected: "     ✓ Read 2 files",
            },
            Case {
                name: "same path different worktrees stay distinct",
                entries: vec![
                    group_fixture_tool(
                        "r1",
                        "read_file",
                        "src/a.rs",
                        "ok",
                        "one",
                        Some(read_a.clone()),
                    ),
                    group_fixture_tool(
                        "r2",
                        "read_file",
                        "src/a.rs",
                        "ok",
                        "two",
                        Some(read_a_other.clone()),
                    ),
                ],
                width: 200,
                expected: "     ✓ Read 2 files",
            },
            Case {
                name: "distinct edits and writes",
                entries: vec![
                    group_fixture_tool(
                        "e1",
                        "edit_file",
                        "src/a.rs",
                        "ok",
                        "",
                        Some(read_a.clone()),
                    ),
                    group_fixture_tool(
                        "e2",
                        "edit_file",
                        "src/a.rs",
                        "ok",
                        "",
                        Some(read_a.clone()),
                    ),
                    group_fixture_tool(
                        "w1",
                        "write_file",
                        "src/a.rs",
                        "ok",
                        "",
                        Some(write_a.clone()),
                    ),
                    group_fixture_tool(
                        "w2",
                        "write_file",
                        "src/b.rs",
                        "ok",
                        "",
                        Some(write_b.clone()),
                    ),
                ],
                width: 200,
                expected: "     ✓ Edited 1 file, wrote 2 files",
            },
            Case {
                name: "shell rg stays a command",
                entries: vec![group_fixture_tool(
                    "c1",
                    "bash",
                    "rg needle src/",
                    "ok",
                    "",
                    None,
                )],
                width: 200,
                expected: "     ✓ Ran 1 command",
            },
            Case {
                name: "mcp single uses split name",
                entries: vec![group_fixture_tool(
                    "m1",
                    "mcp__exa__web_search_exa",
                    "",
                    "ok",
                    "results",
                    None,
                )],
                width: 200,
                expected: "     ✓ Called exa.web_search_exa",
            },
            Case {
                name: "mcp multiple aggregates",
                entries: vec![
                    group_fixture_tool("m1", "mcp__exa__web_search_exa", "", "ok", "results", None),
                    group_fixture_tool("m2", "mcp__docs__lookup", "", "ok", "result", None),
                ],
                width: 200,
                expected: "     ✓ Made 2 MCP calls",
            },
            Case {
                name: "mcp malformed is unknown",
                entries: vec![group_fixture_tool("m1", "mcp__exa", "", "ok", "", None)],
                width: 200,
                expected: "     ✓ Called mcp__exa 1 time",
            },
            Case {
                name: "codemode counts once",
                entries: vec![group_fixture_tool(
                    "s1",
                    "codemode",
                    "script",
                    "ok",
                    "nested output",
                    None,
                )],
                width: 200,
                expected: "     ✓ Ran 1 script",
            },
            Case {
                name: "spawn batch counts agents",
                entries: vec![group_fixture_tool(
                    "a1",
                    "spawn_agents",
                    "",
                    "ok",
                    "",
                    Some(spawn_three),
                )],
                width: 200,
                expected: "     ✓ Spawned 3 agents",
            },
            Case {
                name: "built-in actions have human counts",
                entries: vec![
                    group_fixture_tool("t1", "task_create", "one", "ok", "", None),
                    group_fixture_tool("t2", "task_update", "#1", "ok", "", None),
                    group_fixture_tool("t3", "task_list", "", "ok", "", None),
                    group_fixture_tool("b1", "board_read", "", "ok", "", None),
                    group_fixture_tool("s1", "skill", "review", "ok", "skill body", None),
                    group_fixture_tool("p1", "process_stop", "p1", "ok", "", None),
                    group_fixture_tool("a1", "agent_wait", "", "ok", "", None),
                ],
                width: 200,
                expected: "     ✓ Created 1 task, updated 1 task, checked 1 task list, checked 1 board update, loaded 1 skill, stopped 1 process, waited for 1 agent",
            },
            Case {
                name: "single search keeps description",
                entries: vec![group_fixture_tool(
                    "s1",
                    "tool_search",
                    "\"pattern\" in src/",
                    "ok",
                    "",
                    None,
                )],
                width: 200,
                expected: "     ✓ Searched \"pattern\" in src/",
            },
            Case {
                name: "repeated search aggregates",
                entries: vec![
                    group_fixture_tool("s1", "tool_search", "\"a\"", "ok", "", None),
                    group_fixture_tool("s2", "tool_search", "\"b\"", "ok", "", None),
                    group_fixture_tool("s3", "tool_search", "\"c\"", "ok", "", None),
                ],
                width: 200,
                expected: "     ✓ Searched 3 times",
            },
            Case {
                name: "unknown tool names itself",
                entries: vec![
                    group_fixture_tool("u1", "mystery_tool", "", "ok", "", None),
                    group_fixture_tool("u2", "mystery_tool", "", "ok", "", None),
                ],
                width: 200,
                expected: "     ✓ Called mystery_tool 2 times",
            },
            Case {
                name: "model skill is an ordinary tool call",
                entries: vec![group_fixture_tool(
                    "k1",
                    "skill",
                    "review",
                    "ok",
                    "<skill>body</skill>",
                    None,
                )],
                width: 200,
                expected: "     ✓ Loaded 1 skill",
            },
            Case {
                name: "failed attempts still count",
                entries: vec![
                    group_fixture_tool("c1", "bash", "false", "error", "exit 1", None),
                    group_fixture_tool("r1", "read_file", "missing.rs", "error", "missing", None),
                ],
                width: 200,
                expected: "     ✗ Ran 1 command, read 1 file",
            },
        ];

        for case in cases {
            let mut state = group_fixture_state(case.entries);
            let (_, lines) = group_fixture_lines(&mut state, case.width);

            assert_eq!(lines.join("\n"), case.expected, "{}", case.name);
        }

        // Three read children of two files stay three call handles.
        let mut state = group_fixture_state(vec![
            group_fixture_tool(
                "r1",
                "read_file",
                "src/a.rs",
                "ok",
                "one",
                Some(read_a.clone()),
            ),
            group_fixture_tool("r2", "read_file", "src/a.rs", "ok", "two", Some(read_a)),
            group_fixture_tool("r3", "read_file", "src/b.rs", "ok", "three", Some(read_b)),
        ]);
        let (layout, _) = group_fixture_lines(&mut state, 200);
        assert_eq!(layout.groups.len(), 1);
        assert_eq!(layout.groups[0].members.len(), 3);

        // A live search call keeps its query and path on the committed entry.
        let mut state = group_fixture_state(Vec::new());
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "search-1".to_owned(),
            tool: "tool_search".to_owned(),
            arguments: serde_json::json!({ "query": "pattern", "path": "src/" }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "search-1".to_owned(),
            tool: "tool_search".to_owned(),
            status: ToolStatus::Ok,
            content: "found".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        let (_, lines) = group_fixture_lines(&mut state, 200);
        assert_eq!(lines, vec!["     ✓ Searched \"pattern\" in src/"]);
    }

    #[test]
    fn tool_group_live_progress_and_status() {
        // First active call: live action only, no duplicate card above the group.
        let mut state = group_fixture_state(Vec::new());
        let mut layout = TranscriptLayout::default();
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "check".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "cargo check" }),
        });
        layout.sync_root(&mut state, 80);
        let live = plain(&layout);
        assert_eq!(
            live,
            vec![format!(
                "     {} Running cargo check",
                group_fixture_spinner()
            )],
            "the live action was duplicated or not shown"
        );
        assert_eq!(
            live.join("\n").matches("Running cargo check").count(),
            1,
            "the live action appeared more than once"
        );
        let active_line = layout.visible_lines(0, 1).remove(0).0;
        let glyph = active_line
            .spans
            .iter()
            .find(|span| span.content == group_fixture_spinner())
            .expect("spinner glyph");
        assert_eq!(glyph.style.fg, Some(state.theme.accent));
        assert!(
            active_line
                .spans
                .iter()
                .filter(|span| span.content != group_fixture_spinner())
                .all(|span| span.style.fg != Some(state.theme.accent)),
            "text was colored like the spinner: {active_line:?}"
        );

        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "check".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: String::new(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        layout.sync_root(&mut state, 80);
        assert_eq!(plain(&layout), vec!["     ✓ Ran 1 command"]);
        let done = layout.visible_lines(0, 1).remove(0).0;
        let tick = done
            .spans
            .iter()
            .find(|span| span.content == "✓")
            .expect("success glyph");
        assert_eq!(tick.style.fg, Some(state.theme.success));
        assert!(
            done.spans
                .iter()
                .filter(|span| span.content != "✓")
                .all(|span| span.style.fg != Some(state.theme.success))
        );

        // Mixed run: two completed commands and a read while the third command
        // is active; results arrived in a different order.
        let mut state = group_fixture_state(Vec::new());
        let mut layout = TranscriptLayout::default();
        for (call_id, tool, arguments) in [
            (
                "cmd-1",
                "bash",
                serde_json::json!({ "command": "cargo fmt" }),
            ),
            (
                "read-1",
                "read_file",
                serde_json::json!({ "path": "src/main.rs" }),
            ),
            (
                "cmd-2",
                "bash",
                serde_json::json!({ "command": "cargo build" }),
            ),
            (
                "cmd-3",
                "bash",
                serde_json::json!({ "command": "cargo test" }),
            ),
        ] {
            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: tool.to_owned(),
                arguments,
            });
        }
        for (call_id, tool, status, content, facts) in [
            ("cmd-2", "bash", ToolStatus::Ok, String::new(), None),
            (
                "read-1",
                "read_file",
                ToolStatus::Ok,
                "fn main() {}".to_owned(),
                Some(group_fixture_facts(&[("src/main.rs", "wd-a:src/main.rs")])),
            ),
            ("cmd-1", "bash", ToolStatus::Ok, String::new(), None),
        ] {
            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: tool.to_owned(),
                status,
                content,
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts,
            });
        }
        layout.sync_root(&mut state, 120);
        assert_eq!(
            plain(&layout),
            vec![format!(
                "     {} Ran 2 commands, read 1 file",
                group_fixture_spinner()
            )]
        );

        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "cmd-3".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Error,
            content: "failed".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        layout.sync_root(&mut state, 120);
        assert_eq!(plain(&layout), vec!["     ✗ Ran 3 commands, read 1 file"]);
        let failed = layout.visible_lines(0, 1).remove(0).0;
        let cross = failed
            .spans
            .iter()
            .find(|span| span.content == "✗")
            .expect("failure glyph");
        assert_eq!(cross.style.fg, Some(state.theme.error));
        assert!(
            failed
                .spans
                .iter()
                .filter(|span| span.content != "✗")
                .all(|span| span.style.fg != Some(state.theme.error))
        );

        // One completion while another command is in flight counts only the
        // completed call.
        let mut state = group_fixture_state(Vec::new());
        let mut layout = TranscriptLayout::default();
        for call_id in ["first", "second"] {
            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": format!("run {call_id}") }),
            });
        }
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "first".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: String::new(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        layout.sync_root(&mut state, 80);
        assert_eq!(
            plain(&layout),
            vec![format!("     {} Ran 1 command", group_fixture_spinner())]
        );

        // Early failure followed by success stays failed.
        let mut state = group_fixture_state(Vec::new());
        let mut layout = TranscriptLayout::default();
        for (call_id, status) in [("bad", ToolStatus::Error), ("good", ToolStatus::Ok)] {
            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": call_id }),
            });
            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: "bash".to_owned(),
                status,
                content: if status == ToolStatus::Error {
                    "boom".to_owned()
                } else {
                    String::new()
                },
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            });
        }
        layout.sync_root(&mut state, 80);
        assert_eq!(plain(&layout), vec!["     ✗ Ran 2 commands"]);

        // Partial interruption preserves completed counts and ignores the
        // interrupted call.
        let mut state = group_fixture_state(Vec::new());
        let mut layout = TranscriptLayout::default();
        for call_id in ["fmt", "build", "read", "test"] {
            let (tool, arguments) = if call_id == "read" {
                ("read_file", serde_json::json!({ "path": "src/main.rs" }))
            } else {
                ("bash", serde_json::json!({ "command": call_id }))
            };
            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: tool.to_owned(),
                arguments,
            });
        }
        for call_id in ["fmt", "build", "read"] {
            let tool = if call_id == "read" {
                "read_file"
            } else {
                "bash"
            };
            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: tool.to_owned(),
                status: ToolStatus::Ok,
                content: String::new(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: (call_id == "read")
                    .then(|| group_fixture_facts(&[("src/main.rs", "wd-a:src/main.rs")])),
            });
        }
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "test".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Indeterminate,
            content:
                "cancelled while running; the outcome is unknown and the call will not be replayed"
                    .to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        layout.sync_root(&mut state, 120);
        assert_eq!(plain(&layout), vec!["     ✓ Ran 2 commands, read 1 file"]);

        // A wholly interrupted group is neutral, with no false count or tick.
        let mut state = group_fixture_state(Vec::new());
        let mut layout = TranscriptLayout::default();
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "only".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "cargo test" }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "only".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Indeterminate,
            content:
                "cancelled while running; the outcome is unknown and the call will not be replayed"
                    .to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        layout.sync_root(&mut state, 80);
        assert_eq!(plain(&layout), vec!["     – Interrupted cargo test"]);

        // Indeterminate without a cancellation marker stays neutral without
        // claiming user cancellation.
        let mut state = group_fixture_state(vec![group_fixture_tool(
            "unknown-1",
            "bash",
            "cargo lint",
            "indeterminate",
            "outcome unknown",
            None,
        )]);
        let (_, lines) = group_fixture_lines(&mut state, 80);
        assert_eq!(lines, vec!["     – cargo lint"]);
        assert!(!lines.join("\n").contains('✓'));
        assert!(!lines.join("\n").contains('✗'));

        // Normal failed result still shows a cross.
        let mut state = group_fixture_state(vec![group_fixture_tool(
            "failed-1",
            "bash",
            "cargo test",
            "error",
            "cancelled by user? no, a real failure",
            None,
        )]);
        let (_, lines) = group_fixture_lines(&mut state, 80);
        assert_eq!(lines, vec!["     ✗ Ran 1 command"]);

        // Progress and result refresh only their own group, not the whole
        // layout or an unaffected earlier group.
        let mut state = group_fixture_state(Vec::new());
        let mut layout = TranscriptLayout::default();
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "a".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "echo a" }),
        });
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "a".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: String::new(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        state.apply_event(AgentEvent::TextDelta {
            text: "between".to_owned(),
        });
        state.apply_event(AgentEvent::TextCompleted {
            text: "between".to_owned(),
        });
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "b".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "echo b" }),
        });
        layout.sync_root(&mut state, 80);
        assert_eq!(layout.groups.len(), 2, "{:#?}", plain(&layout));

        let entries = layout.entry_builds;
        let index = layout.index_builds;
        let updates = layout.group_updates;

        state.apply_event(AgentEvent::ToolProgress {
            call_id: "b".to_owned(),
            chunk: "partial".to_owned(),
            truncated: false,
        });
        layout.sync_root(&mut state, 80);
        assert_eq!(layout.entry_builds, entries, "progress rebuilt entries");
        assert_eq!(layout.index_builds, index, "progress rebuilt the index");
        assert_eq!(
            layout.group_updates,
            updates + 1,
            "progress did not refresh only its affected group"
        );

        let updates = layout.group_updates;
        state.turn.spinner_phase = 1;
        layout.sync_root(&mut state, 80);
        let active = plain(&layout);
        assert!(
            active.iter().any(|line| {
                line.contains(&format!("{} Running echo b", crate::spinner::frame(1)))
            }),
            "spinner did not advance: {active:?}"
        );
        assert_eq!(
            layout.group_updates,
            updates + 1,
            "spinner advance refreshed an unaffected group"
        );
        state.turn.spinner_phase = 0;
        layout.sync_root(&mut state, 80);

        let updates = layout.group_updates;
        state.apply_event(AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "b".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Error,
            content: "bad".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        layout.sync_root(&mut state, 80);
        assert_eq!(
            layout.group_updates,
            updates + 1,
            "result did not refresh only its affected group"
        );
        let lines = plain(&layout);
        assert!(lines.iter().any(|line| line.contains("✗ Ran 1 command")));
        assert!(lines.iter().any(|line| line.contains("between")));

        // Scoped root live events pair progress and result with the scoped run.
        let mut state = group_fixture_state(Vec::new());
        let mut layout = TranscriptLayout::default();
        let view = crate::state::ViewKey::root(state.session_epoch());
        let scope = ScopedCallId::top_level(1, "scoped-call", 1);
        let identity = dx_core::event::EventIdentity {
            occurrence: Some(dx_core::event::OccurrenceId::new(
                1,
                dx_core::event::HistoryRole::Tool,
                1,
            )),
            byte_span: None,
            call: Some(scope.clone()),
        };
        for event in [
            AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "scoped-call".to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": "cargo doc" }),
            },
            AgentEvent::ToolProgress {
                call_id: "scoped-call".to_owned(),
                chunk: "building".to_owned(),
                truncated: false,
            },
        ] {
            state.apply_event(crate::bridge::UiEvent::Scoped {
                view: view.clone(),
                identity: Some(identity.clone()),
                event,
            });
        }
        layout.sync_root(&mut state, 80);
        assert_eq!(
            plain(&layout),
            vec![format!(
                "     {} Running cargo doc",
                group_fixture_spinner()
            )]
        );
        state.apply_event(crate::bridge::UiEvent::Scoped {
            view,
            identity: Some(identity),
            event: AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "scoped-call".to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: "done".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            },
        });
        layout.sync_root(&mut state, 80);
        assert!(state.tools.runs.is_empty(), "scoped result left a live run");
        assert_eq!(plain(&layout), vec!["     ✓ Ran 1 command"]);
        assert_eq!(layout.groups.len(), 1);
        assert_eq!(layout.groups[0].members.len(), 1);
    }

    #[test]
    fn tool_group_boundaries_and_overflow() {
        // Visible items between calls split the run; failures do not.
        let between: Vec<(&str, Entry, bool)> = vec![
            (
                "visible thought",
                Entry::Reasoning {
                    text: "private thought".to_owned(),
                    duration: None,
                },
                true,
            ),
            ("message", Entry::Assistant("a message".to_owned()), true),
            (
                "delivered post",
                Entry::MemberCard {
                    call_id: None,
                    heading: "Message received".to_owned(),
                    body: "delivered".to_owned(),
                    placement: CardPlacement::default(),
                },
                true,
            ),
            (
                "standalone error",
                Entry::Error("genuine error".to_owned()),
                true,
            ),
        ];

        for (name, separator, _visible) in between {
            let mut state = group_fixture_state(vec![
                group_fixture_tool("c1", "bash", "one", "ok", "", None),
                separator,
                group_fixture_tool("c2", "bash", "two", "ok", "", None),
            ]);
            let (_, lines) = group_fixture_lines(&mut state, 80);
            let text = lines.join("\n");
            assert_eq!(
                text.matches("Ran 1 command").count(),
                2,
                "{name} did not split the group: {text}"
            );
            assert!(!text.contains("Ran 2 commands"), "{name}: {text}");
        }

        // Failures do not split runs.
        let mut state = group_fixture_state(vec![
            group_fixture_tool("c1", "bash", "one", "ok", "", None),
            group_fixture_tool("c2", "bash", "two", "error", "failed", None),
            group_fixture_tool("c3", "bash", "three", "ok", "", None),
        ]);
        let (_, lines) = group_fixture_lines(&mut state, 80);
        assert_eq!(lines, vec!["     ✗ Ran 3 commands"]);

        // Turn boundary splits even without any visible text between calls.
        let mut state = group_fixture_state(Vec::new());
        let turn1 = ScopedCallId::top_level(1, "call-1", 1);
        let turn2 = ScopedCallId::top_level(2, "call-2", 1);
        state.transcript.push_row(
            group_fixture_tool("call-1", "bash", "one", "ok", "", None),
            Some(RowKey::Call(turn1)),
        );
        state.transcript.push_row(
            group_fixture_tool("call-2", "bash", "two", "ok", "", None),
            Some(RowKey::Call(turn2)),
        );
        let (layout, lines) = group_fixture_lines(&mut state, 80);
        let text = lines.join("\n");
        assert_eq!(text.matches("Ran 1 command").count(), 2, "{text}");
        assert_eq!(layout.groups.len(), 2);

        // Hidden reasoning with no visible row does not split.
        let mut state = group_fixture_state(Vec::new());
        for call_id in ["c1", "c2"] {
            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": call_id }),
            });
            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: String::new(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            });
            if call_id == "c1" {
                state.apply_event(AgentEvent::ReasoningDelta {
                    text: "\n\n".to_owned(),
                });
                state.apply_event(AgentEvent::TextCompleted {
                    text: String::new(),
                });
            }
        }
        let (_, lines) = group_fixture_lines(&mut state, 80);
        assert_eq!(lines, vec!["     ✓ Ran 2 commands"]);

        // A user skill invocation separates model skill calls; it is not a
        // tool and model-invoked skills stay ordinary grouped calls.
        let mut state = group_fixture_state(vec![
            group_fixture_tool("m1", "skill", "review", "ok", "body", None),
            Entry::Skill {
                invocation: dx_core::event::SkillInvocation::new("review", None),
                content: "body".to_owned(),
                truncated: false,
            },
            group_fixture_tool("m2", "skill", "review", "ok", "body", None),
        ]);
        let (_, lines) = group_fixture_lines(&mut state, 80);
        let text = lines.join("\n");
        assert_eq!(text.matches("Loaded 1 skill").count(), 2, "{text}");
        assert!(text.contains("/skill:review"), "{text}");

        // Regrouping on a visibility toggle preserves order and returns the
        // same summary.
        let mut state = group_fixture_state(vec![
            group_fixture_tool("c1", "bash", "one", "ok", "", None),
            group_fixture_tool(
                "c2",
                "read_file",
                "src/a.rs",
                "ok",
                "body",
                Some(group_fixture_facts(&[("src/a.rs", "wd-a:src/a.rs")])),
            ),
        ]);
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 80);
        let collapsed = plain(&layout);
        assert_eq!(collapsed, vec!["     ✓ Ran 1 command, read 1 file"]);
        state.toggle_expanded();
        layout.sync_root(&mut state, 80);
        assert!(layout.groups.is_empty());
        let expanded = plain(&layout);
        assert!(expanded.iter().any(|line| line.contains("one")));
        assert!(expanded.iter().any(|line| line.contains("src/a.rs")));
        state.toggle_expanded();
        layout.sync_root(&mut state, 80);
        assert_eq!(plain(&layout), collapsed);

        // Narrow summary omits whole action types, +2 more for two hidden
        // kinds even when they contain more calls, and elides at cell width.
        let mut entries = Vec::new();
        for index in 0..3 {
            entries.push(group_fixture_tool(
                &format!("c{index}"),
                "bash",
                &format!("cmd {index}"),
                "ok",
                "",
                None,
            ));
        }
        for index in 0..2 {
            entries.push(group_fixture_tool(
                &format!("r{index}"),
                "read_file",
                &format!("src/{index}.rs"),
                "ok",
                "",
                Some(group_fixture_facts(&[(
                    &format!("src/{index}.rs"),
                    &format!("wd-a:src/{index}.rs"),
                )])),
            ));
        }
        for index in 0..2 {
            entries.push(group_fixture_tool(
                &format!("w{index}"),
                "write_file",
                &format!("src/w{index}.rs"),
                "ok",
                "",
                Some(group_fixture_facts(&[(
                    &format!("src/w{index}.rs"),
                    &format!("wd-a:src/w{index}.rs"),
                )])),
            ));
        }
        entries.push(group_fixture_tool(
            "e0",
            "edit_file",
            "src/e.rs",
            "ok",
            "",
            Some(group_fixture_facts(&[("src/e.rs", "wd-a:src/e.rs")])),
        ));
        let mut state = group_fixture_state(entries);
        let (layout, _) = group_fixture_lines(&mut state, 200);
        let expected = "✓ Ran 3 commands, read 2 files, +2 more";
        let width = ratatui::text::Span::raw(expected).width();
        let line = layout.groups[0].summary(width);
        assert_eq!(line.to_string(), expected);
        assert_eq!(line.width(), width);
        assert!(!line.to_string().contains("+3 more"));

        let narrow = layout.groups[0].summary(7);
        assert!(narrow.width() <= 7, "{narrow:?}");
        assert!(narrow.to_string().ends_with('…'), "{narrow:?}");

        let mut state = group_fixture_state(vec![group_fixture_tool(
            "s1",
            "tool_search",
            "\"你好世界你好世界\" in src/",
            "ok",
            "",
            None,
        )]);
        let (layout, _) = group_fixture_lines(&mut state, 200);
        let elided = layout.groups[0].summary(12);
        assert!(elided.width() <= 12, "{elided:?}");
        assert!(elided.to_string().ends_with('…'), "{elided:?}");
    }
    #[test]
    fn tool_group_stability_under_live_updates() {
        // Group key/memberships stay stable across append, in-place status
        // change and width resize.
        let mut state = group_fixture_state(vec![
            group_fixture_tool("c1", "bash", "one", "ok", "", None),
            group_fixture_tool(
                "r1",
                "read_file",
                "src/a.rs",
                "ok",
                "body",
                Some(group_fixture_facts(&[("src/a.rs", "wd-a:src/a.rs")])),
            ),
        ]);
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 80);
        assert_eq!(layout.groups.len(), 1);
        let key = layout.groups[0].key.clone();
        assert_eq!(
            plain(&layout).join("\n").trim(),
            "✓ Ran 1 command, read 1 file"
        );

        state.transcript.push_row(
            group_fixture_tool("c2", "bash", "two", "ok", "", None),
            None,
        );
        layout.sync_root(&mut state, 80);
        assert_eq!(layout.groups.len(), 1);
        assert_eq!(layout.groups[0].key, key);
        assert_eq!(layout.groups[0].members.len(), 3);
        assert_eq!(
            plain(&layout).join("\n").trim(),
            "✓ Ran 2 commands, read 1 file"
        );

        if let Entry::Tool {
            status: entry_status,
            ..
        } = &mut state.transcript.entries[0]
        {
            *entry_status = String::from("error");
        }
        state.transcript.mark_entry(0);
        layout.sync_root(&mut state, 80);
        assert_eq!(layout.groups.len(), 1);
        assert_eq!(layout.groups[0].key, key);
        assert_eq!(
            plain(&layout).join("\n").trim(),
            "✗ Ran 2 commands, read 1 file"
        );

        layout.sync_root(&mut state, 120);
        assert_eq!(layout.groups.len(), 1);
        assert_eq!(layout.groups[0].key, key);
        assert_eq!(
            plain(&layout).join("\n").trim(),
            "✗ Ran 2 commands, read 1 file"
        );

        // A background call keeps its scoped turn/key when the process exits;
        // an adjacent same-turn call stays in the same group with the same key.
        let mut state = group_fixture_state(Vec::new());
        let mut layout = TranscriptLayout::default();
        group_fixture_send_scoped(
            &mut state,
            group_fixture_identity(1, "bg", 1),
            AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "bg".to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": "sleep 1", "background": true }),
            },
        );
        group_fixture_send_scoped(
            &mut state,
            group_fixture_identity(1, "bg", 1),
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "bg".to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: "started process-1".to_owned(),
                truncated: false,
                process_id: Some("process-1".to_owned()),
                images: Vec::new(),
                facts: None,
            },
        );
        group_fixture_send_scoped(
            &mut state,
            group_fixture_identity(1, "after", 2),
            AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "after".to_owned(),
                tool: "read_file".to_owned(),
                arguments: serde_json::json!({ "path": "src/a.rs" }),
            },
        );
        group_fixture_send_scoped(
            &mut state,
            group_fixture_identity(1, "after", 2),
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "after".to_owned(),
                tool: "read_file".to_owned(),
                status: ToolStatus::Ok,
                content: "body".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: Some(group_fixture_facts(&[("src/a.rs", "wd-a:src/a.rs")])),
            },
        );
        layout.sync_root(&mut state, 120);
        assert_eq!(layout.groups.len(), 1, "{:#?}", plain(&layout));
        let key = layout.groups[0].key.clone();
        assert_eq!(layout.groups[0].members.len(), 2);
        assert_eq!(
            plain(&layout).join("\n").trim(),
            format!("{} Read 1 file", group_fixture_spinner())
        );

        state.apply_event(AgentEvent::ProcessStatus {
            process_id: "process-1".to_owned(),
            state: dx_core::event::ProcessState::Exited,
            exit_code: Some(0),
        });
        layout.sync_root(&mut state, 120);
        assert_eq!(layout.groups.len(), 1, "{:#?}", plain(&layout));
        assert_eq!(
            layout.groups[0].key, key,
            "background process commit changed the group key"
        );
        assert_eq!(layout.groups[0].members.len(), 2);
        assert_eq!(
            plain(&layout).join("\n").trim(),
            "✓ Ran 1 command, read 1 file"
        );

        // Cancelled batch: a completed call stays success and the unreached
        // sibling is neutral, not a cross.
        let mut state = group_fixture_state(Vec::new());
        let mut layout = TranscriptLayout::default();
        for (call_id, ordinal) in [("done", 1), ("unreached", 2)] {
            group_fixture_send_scoped(
                &mut state,
                group_fixture_identity(1, call_id, ordinal),
                AgentEvent::ToolCallStarted {
                    parent_call_id: None,
                    call_id: call_id.to_owned(),
                    tool: "bash".to_owned(),
                    arguments: serde_json::json!({ "command": format!("echo {call_id}") }),
                },
            );
        }
        group_fixture_send_scoped(
            &mut state,
            group_fixture_identity(1, "done", 1),
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "done".to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: String::new(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            },
        );
        group_fixture_send_scoped(
            &mut state,
            group_fixture_identity(1, "unreached", 2),
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "unreached".to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::NotExecuted,
                content: "turn ended before the call ran".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            },
        );
        layout.sync_root(&mut state, 120);
        assert_eq!(layout.groups.len(), 1);
        assert_eq!(layout.groups[0].members.len(), 2);
        assert_eq!(plain(&layout), vec!["     ✓ Ran 1 command"]);

        // Zero completed calls in an unreached batch stay neutral with no
        // fabricated count or cross.
        let mut state = group_fixture_state(vec![
            group_fixture_tool(
                "ne1",
                "bash",
                "echo waited",
                "not executed",
                "turn ended before the call ran",
                None,
            ),
            group_fixture_tool(
                "ne2",
                "bash",
                "echo also waited",
                "not executed",
                "turn ended before the call ran",
                None,
            ),
        ]);
        let (_, lines) = group_fixture_lines(&mut state, 120);
        assert_eq!(lines, vec!["     – echo waited"]);
        let text = lines.join("\n");
        assert!(!text.contains('✓') && !text.contains('✗'), "{text}");
        assert!(!text.contains("2 commands"), "{text}");

        // Reused live call IDs in two scoped turns keep distinct cache/spans
        // and refresh independently.
        let mut state = group_fixture_state(Vec::new());
        let mut layout = TranscriptLayout::default();
        for (turn, command) in [(1_u64, "echo one"), (2, "echo two")] {
            group_fixture_send_scoped(
                &mut state,
                group_fixture_identity(turn, "dup", 1),
                AgentEvent::ToolCallStarted {
                    parent_call_id: None,
                    call_id: "dup".to_owned(),
                    tool: "bash".to_owned(),
                    arguments: serde_json::json!({ "command": command }),
                },
            );
        }
        layout.sync_root(&mut state, 100);
        let active = plain(&layout)
            .into_iter()
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>();
        assert_eq!(active.len(), 2, "{active:?}");
        assert!(active[0].contains(&format!("{} Running echo one", group_fixture_spinner())));
        assert!(active[1].contains(&format!("{} Running echo two", group_fixture_spinner())));
        assert_eq!(layout.groups.len(), 2);
        assert_eq!(layout.live_spans.len(), 2);
        assert_eq!(layout.live_cache.len(), 2);
        assert_ne!(layout.groups[0].key, layout.groups[1].key);
        assert_ne!(
            layout.line_of_key(&RowKey::Call(ScopedCallId::top_level(1, "dup", 1)), 0),
            layout.line_of_key(&RowKey::Call(ScopedCallId::top_level(2, "dup", 1)), 0)
        );
        let key_one = layout.groups[0].key.clone();
        let key_two = layout.groups[1].key.clone();
        let builds = layout.live_builds;
        let updates = layout.group_updates;

        group_fixture_send_scoped(
            &mut state,
            group_fixture_identity(2, "dup", 1),
            AgentEvent::ToolProgress {
                call_id: "dup".to_owned(),
                chunk: "SECOND-OUTPUT".to_owned(),
                truncated: false,
            },
        );
        layout.sync_root(&mut state, 100);
        assert_eq!(layout.live_builds, builds + 1);
        assert_eq!(layout.group_updates, updates + 1);
        let runs_with_output = state
            .tools
            .runs
            .iter()
            .filter(|run| run.progress.contains("SECOND-OUTPUT"))
            .count();
        assert_eq!(runs_with_output, 1);
        assert!(
            layout.live_cache.values().all(|block| {
                block
                    .lines
                    .iter()
                    .all(|line| !line.to_string().contains("SECOND-OUTPUT"))
            }),
            "collapsed live cache duplicated hidden progress"
        );

        group_fixture_send_scoped(
            &mut state,
            group_fixture_identity(1, "dup", 1),
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "dup".to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: "done one".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            },
        );
        layout.sync_root(&mut state, 100);
        assert_eq!(layout.groups.len(), 2);
        assert_eq!(layout.groups[0].key, key_one);
        assert_eq!(layout.groups[1].key, key_two);
        let active = plain(&layout)
            .into_iter()
            .filter(|line| !line.trim().is_empty())
            .collect::<Vec<_>>();
        assert_eq!(active[0].trim(), "✓ Ran 1 command");
        assert!(active[1].contains(&format!("{} Running echo two", group_fixture_spinner())));

        // Real board_post delivery tool stays its own card and is not counted
        // among the adjacent tool commands.
        let mut state = group_fixture_state(Vec::new());
        for call_id in ["c1", "c2"] {
            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": format!("echo {call_id}") }),
            });
            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: call_id.to_owned(),
                tool: "bash".to_owned(),
                status: ToolStatus::Ok,
                content: String::new(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            });
            if call_id == "c1" {
                state.apply_event(AgentEvent::ToolCallStarted {
                    parent_call_id: None,
                    call_id: "post".to_owned(),
                    tool: "board_post".to_owned(),
                    arguments: serde_json::json!({ "text": "status update" }),
                });
                state.apply_event(AgentEvent::ToolResult {
                    nested_arguments: None,
                    parent_call_id: None,
                    call_id: "post".to_owned(),
                    tool: "board_post".to_owned(),
                    status: ToolStatus::Ok,
                    content: "posted #1, mentioning @user.".to_owned(),
                    truncated: false,
                    process_id: None,
                    images: Vec::new(),
                    facts: None,
                });
            }
        }
        let (layout, lines) = group_fixture_lines(&mut state, 120);
        let text = lines.join("\n");
        assert!(text.contains("Post #1"), "{text}");
        assert_eq!(layout.groups.len(), 2, "{text}");
        assert_eq!(text.matches("Ran 1 command").count(), 2, "{text}");
        assert!(!text.contains("Ran 2 commands"), "{text}");
        for name in [
            "board_post",
            "agent_steer",
            "swarm_land",
            "ask_user_question",
            "present_plan",
        ] {
            assert!(
                !super::groups::tool_is_groupable(name),
                "{name} was groupable"
            );
        }
        assert!(super::groups::tool_is_groupable("skill"));

        // Visibility change regroups the same calls without reordering them.
        let mut state = group_fixture_state(vec![
            group_fixture_tool("c1", "bash", "one", "ok", "", None),
            Entry::Assistant("separator".to_owned()),
            group_fixture_tool("c2", "bash", "two", "ok", "", None),
        ]);
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 80);
        assert_eq!(layout.groups.len(), 2, "{:#?}", plain(&layout));
        let key_one = layout.groups[0].key.clone();
        let key_two = layout.groups[1].key.clone();
        state.transcript.entries[1] = Entry::Images(Vec::new());
        state.transcript.mark_entry(1);
        layout.sync_root(&mut state, 80);
        assert_eq!(layout.groups.len(), 1, "{:#?}", plain(&layout));
        assert_eq!(layout.groups[0].key, key_one);
        assert_eq!(layout.groups[0].members.len(), 2);
        assert_eq!(
            layout.groups[0]
                .members
                .iter()
                .map(|member| member.call.turn)
                .collect::<Vec<_>>(),
            vec![0, 0]
        );
        assert_eq!(plain(&layout), vec!["     ✓ Ran 2 commands"]);

        state.transcript.entries[1] = Entry::Assistant("separator again".to_owned());
        state.transcript.mark_entry(1);
        layout.sync_root(&mut state, 80);
        assert_eq!(layout.groups.len(), 2, "{:#?}", plain(&layout));
        assert_eq!(layout.groups[0].key, key_one);
        assert_eq!(layout.groups[1].key, key_two);
        let text = plain(&layout).join("\n");
        assert_eq!(text.matches("Ran 1 command").count(), 2, "{text}");
    }

    #[test]
    fn cancelled_batch_is_not_executed() {
        // Unreached siblings in a cancelled parallel batch are neutral.
        let mut state = group_fixture_state(vec![
            group_fixture_tool("c1", "bash", "echo done", "ok", "", None),
            group_fixture_tool(
                "c2",
                "bash",
                "echo skipped",
                "not executed",
                "turn ended before the call ran",
                None,
            ),
        ]);
        let (layout, lines) = group_fixture_lines(&mut state, 100);
        assert_eq!(lines, vec!["     ✓ Ran 1 command"]);
        assert_eq!(layout.groups[0].members.len(), 2);

        let mut state = group_fixture_state(vec![group_fixture_tool(
            "c1",
            "bash",
            "echo skipped",
            "not executed",
            "turn ended before the call ran",
            None,
        )]);
        let (_, lines) = group_fixture_lines(&mut state, 100);
        assert_eq!(lines, vec!["     – echo skipped"]);
        assert!(!lines.join("\n").contains('✗'));
    }

    #[test]
    fn tool_group_search_restore_and_reopen() {
        for (arguments, expected) in [
            (
                serde_json::json!({ "query": "pattern", "path": "src/" }),
                "     ✓ Searched \"pattern\" in src/",
            ),
            (
                serde_json::json!({ "query": "pattern" }),
                "     ✓ Searched \"pattern\"",
            ),
        ] {
            let mut state = group_fixture_state(Vec::new());
            state.apply_event(crate::bridge::UiControl::HistoryRestored {
                entries: vec![HistoryEntry {
                    compaction: None,
                    nested_audit: Vec::new(),
                    role: HistoryRole::Tool,
                    text: "found".to_owned(),
                    images: Vec::new(),
                    tool: Some("tool_search".to_owned()),
                    arguments: Some(arguments.clone()),
                    status: Some(ToolStatus::Ok),
                    truncated: false,
                    call_id: Some("search-1".to_owned()),
                    running: false,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                }],
            });
            let (_, lines) = group_fixture_lines(&mut state, 120);
            assert_eq!(lines, vec![expected]);
        }

        // Member history replay and reopening keep the retained query/path.
        let mut state = group_fixture_state(Vec::new());
        viewing_member(&mut state);
        let entry = HistoryEntry {
            compaction: None,
            nested_audit: Vec::new(),
            role: HistoryRole::Tool,
            text: "found".to_owned(),
            images: Vec::new(),
            tool: Some("tool_search".to_owned()),
            arguments: Some(serde_json::json!({ "query": "needle", "path": "src/lib.rs" })),
            status: Some(ToolStatus::Ok),
            truncated: false,
            call_id: Some("member-search".to_owned()),
            running: false,
            delivery_id: None,
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
        };
        state.apply_event(crate::bridge::UiControl::MemberHistory {
            agent: "a1".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![entry.clone()],
            usage: Vec::new(),
            context: Default::default(),
        });
        let shown = sync_member(&mut state, 120).join("\n");
        assert!(
            shown.contains("✓ Searched \"needle\" in src/lib.rs"),
            "{shown}"
        );

        state.close_member();
        viewing_member(&mut state);
        state.apply_event(crate::bridge::UiControl::MemberHistory {
            agent: "a1".to_owned(),
            session_id: "session-1".to_owned(),
            entries: vec![entry],
            usage: Vec::new(),
            context: Default::default(),
        });
        let reopened = sync_member(&mut state, 120).join("\n");
        assert!(
            reopened.contains("✓ Searched \"needle\" in src/lib.rs"),
            "{reopened}"
        );
    }

    #[test]
    fn tool_group_narrow_live_and_interrupted() {
        let mut state = group_fixture_state(Vec::new());
        let mut layout = TranscriptLayout::default();
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "live".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "运行你好世界很长命令" }),
        });
        layout.sync_root(&mut state, 80);
        let running = layout.groups[0].summary(10);
        assert!(
            running.width() <= 10,
            "running summary overflowed: {running:?}"
        );
        assert!(running.to_string().ends_with('…'), "{running:?}");
        let tiny = layout.groups[0].summary(3);
        assert!(tiny.width() <= 3, "tiny running summary: {tiny:?}");

        let mut state = group_fixture_state(vec![group_fixture_tool(
            "c1",
            "bash",
            "运行你好世界很长命令",
            "indeterminate",
            "cancelled while running; the outcome is unknown",
            None,
        )]);
        let (layout, _) = group_fixture_lines(&mut state, 80);
        let interrupted = layout.groups[0].summary(12);
        assert!(
            interrupted.width() <= 12,
            "interrupted summary overflowed: {interrupted:?}"
        );
        assert!(interrupted.to_string().ends_with('…'), "{interrupted:?}");
        let tiny = layout.groups[0].summary(2);
        assert!(tiny.width() <= 2, "tiny interrupted summary: {tiny:?}");
    }

    #[test]
    fn spawn_failed_group_count_expanded() {
        for status in [ToolStatus::Error, ToolStatus::Denied] {
            let mut state = group_fixture_state(Vec::new());
            let arguments = serde_json::json!({
                "agents": [{ "role": "worker", "prompt": "work", "name": "w", "count": 3 }]
            });
            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "spawn-1".to_owned(),
                tool: "spawn_agents".to_owned(),
                arguments: arguments.clone(),
            });
            state.apply_event(AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "spawn-1".to_owned(),
                tool: "spawn_agents".to_owned(),
                status,
                content: "spawn refused".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            });
            let Entry::Tool {
                facts: Some(facts), ..
            } = &state.transcript.entries[0]
            else {
                panic!("spawn row lost its retained count metadata");
            };
            assert_eq!(facts.agents, Some(3));
            let (_, lines) = group_fixture_lines(&mut state, 120);
            assert_eq!(lines, vec!["     ✗ Spawned 3 agents"], "{status:?}");

            // Replay from history keeps the attempted count from arguments.
            let mut restored = group_fixture_state(Vec::new());
            restored.apply_event(crate::bridge::UiControl::HistoryRestored {
                entries: vec![HistoryEntry {
                    compaction: None,
                    nested_audit: Vec::new(),
                    role: HistoryRole::Tool,
                    text: "spawn refused".to_owned(),
                    images: Vec::new(),
                    tool: Some("spawn_agents".to_owned()),
                    arguments: Some(arguments),
                    status: Some(status),
                    truncated: false,
                    call_id: Some("spawn-1".to_owned()),
                    running: false,
                    delivery_id: None,
                    identity: dx_core::event::HistoryIdentity::default(),
                    facts: None,
                    skill: None,
                }],
            });
            let (_, lines) = group_fixture_lines(&mut restored, 120);
            assert_eq!(lines, vec!["     ✗ Spawned 3 agents"], "{status:?}");
        }
    }

    fn detail_fixture_state(entries: Vec<Entry>) -> AppState {
        state(entries)
    }

    fn detail_fixture_sync(state: &mut AppState, width: usize) -> (TranscriptLayout, Vec<String>) {
        let mut layout = TranscriptLayout::default();
        layout.sync_root(state, width);
        let lines = plain(&layout);
        (layout, lines)
    }

    fn detail_fixture_toggle_at(state: &mut AppState, layout: &TranscriptLayout, line: usize) {
        let key = layout
            .row_key_at(line)
            .unwrap_or_else(|| panic!("line {line} has no row action: {:?}", plain(layout)));
        state.toggle_row(key);
    }

    macro_rules! detail_fixture_tool {
        (
            $call_id:expr, $name:expr, $title:expr, $status:expr, $content:expr,
            $duration:expr, $facts:expr, $preview:expr $(,)?
        ) => {
            detail_fixture_tool_impl(
                $call_id,
                $name,
                $title,
                $status,
                $content,
                ($duration, $facts, $preview),
            )
        };
    }

    fn detail_fixture_tool_impl(
        call_id: &str,
        name: &str,
        title: &str,
        status: &str,
        content: &str,
        extras: (
            Option<std::time::Duration>,
            Option<dx_core::tool::ToolDisplayFacts>,
            ToolPreview,
        ),
    ) -> Entry {
        let (duration, facts, preview) = extras;
        Entry::Tool {
            call_id: call_id.to_owned(),
            name: name.to_owned(),
            status: status.to_owned(),
            content: content.to_owned(),
            truncated: false,
            title: title.to_owned(),
            preview,
            duration,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts,
        }
    }

    fn detail_fixture_facts(
        path: &str,
        range: Option<(u32, u32)>,
        written: Option<u32>,
        additions: Option<u32>,
        deletions: Option<u32>,
    ) -> dx_core::tool::ToolDisplayFacts {
        dx_core::tool::ToolDisplayFacts {
            workdir: Some("wd-a".to_owned()),
            files: vec![dx_core::tool::FileFacts {
                path: path.to_owned(),
                identity: format!("wd-a:{path}"),
                read_range: range.map(|(first_line, last_line)| dx_core::tool::LineRange {
                    first_line,
                    last_line,
                }),
                written_lines: written,
                additions,
                deletions,
            }],
            ..dx_core::tool::ToolDisplayFacts::default()
        }
    }

    #[test]
    fn detail_single_call_expands_into_multi_call_list() {
        let mut state = detail_fixture_state(Vec::new());
        state.apply_event(dx_core::event::AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "c1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "cargo check" }),
        });
        let (layout, _) = detail_fixture_sync(&mut state, 80);
        let first_key = layout.row_key_at(0).expect("single call summary action");
        state.toggle_row(first_key);

        let (_layout, lines) = detail_fixture_sync(&mut state, 80);
        let expanded = lines.join("\n");
        assert!(expanded.contains("Running cargo check"), "{expanded}");
        assert_eq!(expanded.matches("cargo check").count(), 1, "{expanded}");

        state.apply_event(dx_core::event::AgentEvent::ToolProgress {
            call_id: "c1".to_owned(),
            chunk: "first output\n".to_owned(),
            truncated: false,
        });
        let (_, lines) = detail_fixture_sync(&mut state, 80);
        assert!(lines.join("\n").contains("first output"));

        state.apply_event(dx_core::event::AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "c1".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "checks passed".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        let (_, lines) = detail_fixture_sync(&mut state, 80);
        let committed = lines.join("\n");
        assert!(committed.contains("Ran cargo check"), "{committed}");
        assert!(committed.contains("checks passed"), "{committed}");
        assert!(!committed.contains("Ran 1 command"), "{committed}");
        assert_eq!(committed.matches("cargo check").count(), 1, "{committed}");

        state.apply_event(dx_core::event::AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "c2".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "cargo fmt" }),
        });
        state.apply_event(dx_core::event::AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "c2".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "fmt done".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        let (_layout, lines) = detail_fixture_sync(&mut state, 80);
        let multi = lines.join("\n");
        assert!(multi.contains("Ran 2 commands"), "{multi}");
        assert!(multi.contains("Ran cargo check"), "{multi}");
        assert!(multi.contains("checks passed"), "{multi}");
        assert!(multi.contains("Ran cargo fmt"), "{multi}");
        assert!(!multi.contains("fmt done"), "{multi}");
        assert_eq!(multi.matches("cargo check").count(), 1, "{multi}");

        // Resize keeps the carried direct-open child open in place.
        let (_, resized) = detail_fixture_sync(&mut state, 50);
        let resized = resized.join("\n");
        assert!(resized.contains("checks passed"), "{resized}");
        assert!(resized.contains("Ran cargo fmt"), "{resized}");

        // Ctrl+O style overlay shows all calls; resizing keeps it active.
        state.toggle_expanded();
        let (layout, lines) = detail_fixture_sync(&mut state, 60);
        assert!(layout.groups.is_empty());
        let all = lines.join("\n");
        assert!(all.contains("checks passed"), "{all}");
        assert!(all.contains("fmt done"), "{all}");

        state.apply_event(dx_core::event::AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "c3".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "cargo test" }),
        });
        state.apply_event(dx_core::event::AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "c3".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "all green".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        let (_, resized) = detail_fixture_sync(&mut state, 55);
        assert!(resized.join("\n").contains("all green"));

        // Clearing the overlay restores the individual choice: only the first
        // call stays open; the later two are closed.
        state.toggle_expanded();
        let (layout, lines) = detail_fixture_sync(&mut state, 80);
        assert_eq!(layout.groups.len(), 1);
        let restored = lines.join("\n");
        assert!(restored.contains("Ran 3 commands"), "{restored}");
        assert!(restored.contains("checks passed"), "{restored}");
        assert!(restored.contains("Ran cargo fmt"), "{restored}");
        assert!(!restored.contains("fmt done"), "{restored}");
        assert!(restored.contains("Ran cargo test"), "{restored}");
        assert!(!restored.contains("all green"), "{restored}");

        // Group close hides the list but retains the child open flag; reopening
        // restores the first child open and the later two closed.
        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (layout, lines) = detail_fixture_sync(&mut state, 80);
        let closed = lines.join("\n");
        assert!(closed.contains("Ran 3 commands"), "{closed}");
        assert!(!closed.contains("checks passed"), "{closed}");
        assert!(!closed.contains("Ran cargo fmt"), "{closed}");
        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (_, lines) = detail_fixture_sync(&mut state, 80);
        let reopened = lines.join("\n");
        assert!(reopened.contains("checks passed"), "{reopened}");
        assert!(reopened.contains("Ran cargo fmt"), "{reopened}");
        assert!(!reopened.contains("fmt done"), "{reopened}");
        assert!(!reopened.contains("all green"), "{reopened}");

        // Two reads of the same path still reveal two chronological rows.
        let read_a = detail_fixture_tool!(
            "r1",
            "read_file",
            "src/a.rs",
            "ok",
            "fn a() {}",
            Some(std::time::Duration::from_millis(1300)),
            Some(detail_fixture_facts(
                "src/a.rs",
                Some((10, 12)),
                None,
                None,
                None
            )),
            ToolPreview {
                text: "fn a() {}".to_owned(),
                kind: crate::state::PreviewKind::Code,
                language: Some("rs".to_owned()),
                source: None,
                nested: Vec::new(),
            },
        );
        let read_b = detail_fixture_tool!(
            "r2",
            "read_file",
            "src/a.rs",
            "ok",
            "fn a() {}",
            None,
            Some(detail_fixture_facts(
                "src/a.rs",
                Some((10, 12)),
                None,
                None,
                None
            )),
            ToolPreview {
                text: "fn a() {}".to_owned(),
                kind: crate::state::PreviewKind::Code,
                language: Some("rs".to_owned()),
                source: None,
                nested: Vec::new(),
            },
        );
        let mut state = detail_fixture_state(vec![read_a, read_b]);
        let (layout, lines) = detail_fixture_sync(&mut state, 80);
        assert!(lines[0].contains("Read 1 file"), "{lines:?}");
        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (_, lines) = detail_fixture_sync(&mut state, 80);
        let text = lines.join("\n");
        assert_eq!(text.matches("Read src/a.rs:10-12").count(), 2, "{text}");
    }

    #[test]
    fn detail_rows_and_wrapping() {
        // A single call opens its details directly from the group summary.
        let mut state = detail_fixture_state(vec![detail_fixture_tool!(
            "call-1",
            "bash",
            "cargo fmt --check",
            "ok",
            "Exit 0",
            Some(std::time::Duration::from_millis(400)),
            None,
            ToolPreview::default(),
        )]);
        let (layout, lines) = detail_fixture_sync(&mut state, 80);
        assert_eq!(lines.join("\n").trim(), "✓ Ran 1 command");
        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (_, lines) = detail_fixture_sync(&mut state, 80);
        let text = lines.join("\n");
        assert!(text.contains("✓ Ran cargo fmt --check · 0.4s"), "{text}");
        assert!(text.contains("Exit 0"), "{text}");
        assert!(!text.contains("Ran 1 command"), "{text}");

        // Multiple calls list chronological child rows with shared glyph/verb
        // columns and timings only on shell commands.
        let mut state = detail_fixture_state(vec![
            detail_fixture_tool!(
                "c1",
                "bash",
                "cargo fmt --check",
                "ok",
                "Exit 0",
                Some(std::time::Duration::from_millis(400)),
                None,
                ToolPreview::default(),
            ),
            detail_fixture_tool!(
                "r1",
                "read_file",
                "src/ui.rs",
                "ok",
                "fn footer() {}",
                Some(std::time::Duration::from_millis(1300)),
                Some(detail_fixture_facts(
                    "src/ui.rs",
                    Some((120, 184)),
                    None,
                    None,
                    None,
                )),
                ToolPreview {
                    text: "fn footer() {}".to_owned(),
                    kind: crate::state::PreviewKind::Code,
                    language: Some("rs".to_owned()),
                    source: None,
                    nested: Vec::new(),
                },
            ),
            detail_fixture_tool!(
                "e1",
                "edit_file",
                "src/ui.rs",
                "ok",
                "edited",
                None,
                Some(detail_fixture_facts(
                    "src/ui.rs",
                    None,
                    None,
                    Some(12),
                    Some(4)
                )),
                ToolPreview::default(),
            ),
            detail_fixture_tool!(
                "w1",
                "write_file",
                "src/view.rs",
                "ok",
                "wrote",
                None,
                Some(detail_fixture_facts(
                    "src/view.rs",
                    None,
                    Some(86),
                    None,
                    None
                )),
                ToolPreview::default(),
            ),
        ]);
        let (layout, lines) = detail_fixture_sync(&mut state, 100);
        assert!(lines[0].contains("Ran 1 command"), "{lines:?}");
        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (_, lines) = detail_fixture_sync(&mut state, 100);
        let child_command = lines
            .iter()
            .position(|line| line.contains("Ran cargo fmt --check"))
            .expect("command child");
        let child_read = lines
            .iter()
            .position(|line| line.contains("Read src/ui.rs:120-184"))
            .expect("read child");
        let child_edit = lines
            .iter()
            .position(|line| line.contains("Edited src/ui.rs +12 −4"))
            .expect("edit child");
        let child_write = lines
            .iter()
            .position(|line| line.contains("Wrote src/view.rs +86"))
            .expect("write child");
        assert!(child_command < child_read && child_read < child_edit && child_edit < child_write);
        for index in [child_command, child_read, child_edit, child_write] {
            assert!(lines[index].starts_with("       ✓ "), "{lines:?}");
        }
        assert!(lines[child_command].contains("· 0.4s"), "{lines:?}");
        assert!(!lines[child_read].contains("1.3"), "{lines:?}");
        assert!(!lines[child_read].contains(" · "), "{lines:?}");
        assert!(!lines[child_edit].contains(" · "), "{lines:?}");
        assert!(!lines[child_write].contains(" · "), "{lines:?}");

        // Full long and multiline command wraps after expansion; output past
        // 20 lines stays available with no earlier-lines marker.
        let long_command = "cargo test --workspace --all-targets --all-features -- --nocapture\n  && cargo clippy --all-targets -- -D warnings";
        let long_output = (1..=30)
            .map(|line| format!("output line {line:02}"))
            .collect::<Vec<_>>()
            .join("\n")
            + "\nLAST-LINE-30";
        let mut state = detail_fixture_state(vec![
            detail_fixture_tool!(
                "long",
                "bash",
                long_command,
                "ok",
                &long_output,
                Some(std::time::Duration::from_millis(2300)),
                None,
                ToolPreview::default(),
            ),
            detail_fixture_tool!(
                "other",
                "bash",
                "true",
                "ok",
                "",
                None,
                None,
                ToolPreview::default(),
            ),
        ]);
        let (layout, _) = detail_fixture_sync(&mut state, 48);
        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (layout, lines) = detail_fixture_sync(&mut state, 48);
        let summary_line = lines
            .iter()
            .position(|line| line.contains("Ran cargo test"))
            .expect("long command row");
        let row = &lines[summary_line];
        assert!(row.contains('…'), "{row}");
        assert!(row.trim_end().ends_with("· 2.3s"), "{row}");
        assert!(row.contains("cargo test"), "{row}");
        detail_fixture_toggle_at(&mut state, &layout, summary_line);
        let (_, lines) = detail_fixture_sync(&mut state, 70);
        let expanded = lines.join("\n");
        let squeezed = expanded
            .replace('┃', "")
            .split_whitespace()
            .collect::<String>();
        assert!(squeezed.contains("cargotest--workspace"), "{expanded}");
        assert!(squeezed.contains("--nocapture"), "{expanded}");
        assert!(squeezed.contains("cargoclippy--all-targets"), "{expanded}");
        assert!(squeezed.contains("-Dwarnings"), "{expanded}");
        assert!(expanded.contains("output line 01"), "{expanded}");
        assert!(expanded.contains("LAST-LINE-30"), "{expanded}");
        assert!(!expanded.contains("earlier lines"), "{expanded}");

        // Long paths elide from the left on child rows, preserving basename
        // and range, and reveal the complete unelided path in details.
        let long_path = "deeply/nested/directory/another/level/src/state/member.rs";
        let mut state = detail_fixture_state(vec![
            detail_fixture_tool!(
                "read",
                "read_file",
                long_path,
                "ok",
                "fn long_path() {}",
                None,
                Some(detail_fixture_facts(
                    long_path,
                    Some((90, 142)),
                    None,
                    None,
                    None
                )),
                ToolPreview {
                    text: "fn long_path() {}".to_owned(),
                    kind: crate::state::PreviewKind::Code,
                    language: Some("rs".to_owned()),
                    source: None,
                    nested: Vec::new(),
                },
            ),
            detail_fixture_tool!(
                "other",
                "bash",
                "true",
                "ok",
                "",
                None,
                None,
                ToolPreview::default(),
            ),
        ]);
        let (layout, _lines) = detail_fixture_sync(&mut state, 42);
        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (layout, lines) = detail_fixture_sync(&mut state, 42);
        let read_row = lines
            .iter()
            .position(|line| line.contains("Read …/") || line.contains("Read …"))
            .unwrap_or_else(|| panic!("no elided path: {lines:?}"));
        assert!(lines[read_row].contains("…"), "{lines:?}");
        assert!(lines[read_row].contains("member.rs:90-142"), "{lines:?}");
        assert!(!lines[read_row].contains("deeply"), "{lines:?}");
        detail_fixture_toggle_at(&mut state, &layout, read_row);
        let (_, lines) = detail_fixture_sync(&mut state, 120);
        let expanded = lines.join("\n");
        assert!(
            expanded.contains(&format!("{long_path}:90-142")),
            "{expanded}"
        );
        assert!(!expanded.contains('…'), "{expanded}");

        // Codemode counts once and expands its safe source, ordered nested
        // calls and final result; a nested failure remains discoverable.
        let script = "const file = 'src/view.rs';\nconst result = await tools.read_file({ path: file });\nreturn result;";
        let preview = ToolPreview {
            text: String::new(),
            kind: crate::state::PreviewKind::Audit,
            language: Some("javascript".to_owned()),
            source: Some(script.to_owned()),
            nested: vec![crate::state::PreviewNestedCall {
                id: "nested-1".to_owned(),
                tool: "read_file".to_owned(),
                arguments: Some(serde_json::json!({ "path": "src/view.rs" }).to_string()),
                status: Some("error".to_owned()),
                content: "permission denied".to_owned(),
                truncated: false,
                progress: String::new(),
            }],
        };
        let mut state = detail_fixture_state(vec![detail_fixture_tool!(
            "script",
            "codemode",
            "",
            "ok",
            "handled result",
            None,
            None,
            preview,
        )]);
        let (layout, lines) = detail_fixture_sync(&mut state, 90);
        assert!(lines.join("\n").contains("Ran 1 script"), "{lines:?}");
        assert_eq!(lines.join("\n").matches("Ran 1 script").count(), 1);
        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (layout, lines) = detail_fixture_sync(&mut state, 90);
        let text = lines.join("\n");
        assert!(text.contains("Ran codemode script"), "{text}");
        assert!(text.contains("Script · JavaScript · 3 lines"), "{text}");
        assert!(text.contains("✗ Read src/view.rs"), "{text}");
        assert!(!text.contains("const file"), "{text}");
        let source_line = lines
            .iter()
            .position(|line| line.contains("Script · JavaScript"))
            .expect("source fold row");
        detail_fixture_toggle_at(&mut state, &layout, source_line);
        let (layout, lines) = detail_fixture_sync(&mut state, 90);
        let source_text = lines.join("\n");
        assert!(source_text.contains("const file"), "{source_text}");
        assert!(source_text.contains("await"), "{source_text}");
        let nested_line = lines
            .iter()
            .position(|line| line.contains("✗ Read src/view.rs"))
            .expect("nested failure row");
        detail_fixture_toggle_at(&mut state, &layout, nested_line);
        let (_, lines) = detail_fixture_sync(&mut state, 90);
        let nested_text = lines.join("\n");
        assert!(nested_text.contains("permission denied"), "{nested_text}");
        assert!(nested_text.contains("handled result"), "{nested_text}");
    }

    #[test]
    fn detail_safe_ansi_color_parsing() {
        let mut state = detail_fixture_state(Vec::new());
        state.apply_event(dx_core::event::AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "shell".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "run demo" }),
        });
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 44);
        detail_fixture_toggle_at(&mut state, &layout, 0);
        layout.sync_root(&mut state, 44);

        for (chunk, truncated) in [
            ("\x1b[3", false),
            ("2mgreen\x1b[0m plain \x1b]52;c;Y2xpcA", false),
            ("\x07\x1bP1$rm", false),
            ("\x1b\\\x1b[2J\x1b[?25l\r\x1b[?1;2z ok 你好", false),
            ("世界 \x1b[1;31mred\x1b[0m", false),
            (" stream\x1b[31", true),
            ("0mfin\x1b[0m", false),
        ] {
            state.apply_event(dx_core::event::AgentEvent::ToolProgress {
                call_id: "shell".to_owned(),
                chunk: chunk.to_owned(),
                truncated,
            });
            layout.sync_root(&mut state, 44);
            let _ = plain(&layout);
        }

        let rendered = plain(&layout).join("\n");
        assert!(rendered.contains("green plain"), "{rendered}");
        assert!(rendered.contains("ok 你好世界"), "{rendered}");
        assert!(rendered.contains("red"), "{rendered}");
        let normalized = rendered
            .replace('┃', "")
            .split_whitespace()
            .collect::<String>();
        assert!(normalized.contains("streamfin"), "{rendered}");
        assert!(!rendered.contains("0m"), "{rendered}");
        assert!(!rendered.contains('\x1b'), "{rendered}");
        assert!(!rendered.contains('\r'), "{rendered}");
        assert!(!rendered.contains("Y2xpcA"), "{rendered}");
        assert!(!rendered.contains("1$rm"), "{rendered}");
        assert!(!rendered.contains("[2J"), "{rendered}");
        assert!(!rendered.contains("?25l"), "{rendered}");
        for line in layout.visible_lines(0, layout.total_lines()) {
            assert!(line.0.width() <= 44, "{:?}", line.0);
        }

        let visible = layout.visible_lines(0, layout.total_lines());
        let spans = visible
            .iter()
            .flat_map(|(line, _)| line.spans.iter())
            .collect::<Vec<_>>();
        assert!(
            spans.iter().any(|span| {
                span.content.contains("green")
                    && span.style.fg == Some(ratatui::style::Color::Green)
            }),
            "green color span missing: {spans:?}"
        );
        assert!(
            spans.iter().any(|span| {
                span.content.contains("red")
                    && span.style.fg == Some(ratatui::style::Color::Red)
                    && span
                        .style
                        .add_modifier
                        .contains(ratatui::style::Modifier::BOLD)
            }),
            "red bold span missing: {spans:?}"
        );

        // Final result replaces the live stream without doubling it.
        state.apply_event(dx_core::event::AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "shell".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "green plain ok 你好世界 red streamfin done".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        layout.sync_root(&mut state, 44);
        let lines = plain(&layout);
        let final_text = lines.join("\n");
        assert_eq!(final_text.matches("run demo").count(), 1, "{final_text}");
        assert_eq!(final_text.matches("green").count(), 1, "{final_text}");
        let final_normalized = final_text
            .replace('┃', "")
            .split_whitespace()
            .collect::<String>();
        assert_eq!(
            final_normalized.matches("streamfin").count(),
            1,
            "{final_text}"
        );

        // Codemode source and nested failure output also stay control-free and
        // hide clipboard payloads.
        let hostile_source = "const x = \"\x1b]52;c;secret\x07\";\nreturn x;";
        let hostile_result = "\x1b[31mboom\x1b[0m \x1b]52;c;secret2\x07\x1bP1$rm\x1b\\";
        let preview = ToolPreview {
            text: String::new(),
            kind: crate::state::PreviewKind::Audit,
            language: Some("javascript".to_owned()),
            source: Some(hostile_source.to_owned()),
            nested: vec![crate::state::PreviewNestedCall {
                id: "bad".to_owned(),
                tool: "bash".to_owned(),
                arguments: Some(serde_json::json!({ "command": "false" }).to_string()),
                status: Some("error".to_owned()),
                content: hostile_result.to_owned(),
                truncated: false,
                progress: String::new(),
            }],
        };
        let mut state = detail_fixture_state(vec![detail_fixture_tool!(
            "script", "codemode", "", "ok", "done", None, None, preview,
        )]);
        let (layout, _) = detail_fixture_sync(&mut state, 80);
        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (layout, lines) = detail_fixture_sync(&mut state, 80);
        let source_line = lines
            .iter()
            .position(|line| line.contains("Script · JavaScript"))
            .expect("source row");
        detail_fixture_toggle_at(&mut state, &layout, source_line);
        let (layout, lines) = detail_fixture_sync(&mut state, 80);
        let nested_line = lines
            .iter()
            .position(|line| line.contains("✗ Ran false"))
            .expect("nested failure row");
        detail_fixture_toggle_at(&mut state, &layout, nested_line);
        let (_, lines) = detail_fixture_sync(&mut state, 80);
        let text = lines.join("\n");
        assert!(text.contains("boom"), "{text}");
        assert!(!text.contains('\x1b'), "{text}");
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("1$rm"), "{text}");
        detail_diff_uses_safe_ansi_colors();
    }

    fn detail_diff_uses_safe_ansi_colors() {
        let diff = "diff --git a/file b/file\n@@ -1 +1 @@\n\x1b[32m+added\x1b]52;c;secret\x07\x1b[0m\n\x1b[31m-removed\x1bP1$rm\x1b\\\x1b[0m";
        let mut state = detail_fixture_state(Vec::new());
        state.apply_event(dx_core::event::AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "diff".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "git diff" }),
        });
        state.apply_event(dx_core::event::AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "diff".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Error,
            content: diff.to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });

        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 80);
        detail_fixture_toggle_at(&mut state, &layout, 0);
        layout.sync_root(&mut state, 80);
        let text = plain(&layout).join("\n");
        assert!(text.contains("diff --git"), "{text}");
        assert!(text.contains("+added"), "{text}");
        assert!(text.contains("-removed"), "{text}");
        assert!(!text.contains('\x1b'), "{text}");
        assert!(!text.contains("secret"), "{text}");
        assert!(!text.contains("1$rm"), "{text}");
        let spans = layout
            .visible_lines(0, layout.total_lines())
            .into_iter()
            .flat_map(|(line, _)| line.spans)
            .collect::<Vec<_>>();
        assert!(
            spans.iter().any(|span| {
                span.content.contains("+added") && span.style.fg == Some(state.theme.diff_added)
            }),
            "{spans:?}"
        );
        assert!(
            spans.iter().any(|span| {
                span.content.contains("-removed") && span.style.fg == Some(state.theme.diff_removed)
            }),
            "{spans:?}"
        );
    }

    #[test]
    fn detail_failed_previews_and_interrupted_children() {
        let previews = [
            (
                "write_file",
                "src/lib.rs",
                ToolPreview {
                    text: "new write body\nsecond".to_owned(),
                    kind: crate::state::PreviewKind::Code,
                    language: Some("rs".to_owned()),
                    source: None,
                    nested: Vec::new(),
                },
                "new write body",
                "disk full while writing",
            ),
            (
                "edit_file",
                "src/lib.rs",
                ToolPreview {
                    text: "--- src/lib.rs\n+++ src/lib.rs\n@@ -1 +1 @@\n-old\n+new".to_owned(),
                    kind: crate::state::PreviewKind::Diff,
                    language: None,
                    source: None,
                    nested: Vec::new(),
                },
                "+new",
                "edit rejected",
            ),
            (
                "spawn_agents",
                "",
                ToolPreview {
                    text: "do the work".to_owned(),
                    kind: crate::state::PreviewKind::Code,
                    language: None,
                    source: None,
                    nested: Vec::new(),
                },
                "do the work",
                "spawn refused",
            ),
        ];
        for (name, title, preview, attempted, error) in previews {
            let mut state = detail_fixture_state(vec![detail_fixture_tool!(
                "failed", name, title, "error", error, None, None, preview,
            )]);
            let (layout, _) = detail_fixture_sync(&mut state, 80);
            detail_fixture_toggle_at(&mut state, &layout, 0);
            let (_, lines) = detail_fixture_sync(&mut state, 80);
            let text = lines.join("\n");
            assert!(text.contains(attempted), "{name}: {text}");
            assert!(text.contains(error), "{name}: {text}");
        }

        for (name, status, title, content) in [
            (
                "bash",
                "indeterminate",
                "cargo test",
                "cancelled while running",
            ),
            (
                "edit_file",
                "not executed",
                "src/lib.rs",
                "turn ended before the call ran",
            ),
            (
                "codemode",
                "indeterminate",
                "",
                "worker stopped before answering",
            ),
        ] {
            let mut state = detail_fixture_state(vec![detail_fixture_tool!(
                "interrupted",
                name,
                title,
                status,
                content,
                None,
                None,
                ToolPreview::default(),
            )]);
            let (layout, _) = detail_fixture_sync(&mut state, 80);
            detail_fixture_toggle_at(&mut state, &layout, 0);
            let (layout, lines) = detail_fixture_sync(&mut state, 80);
            let text = lines.join("\n");
            assert!(text.contains("Interrupted"), "{name}: {text}");
            assert!(!text.contains("Ran "), "{name}: {text}");
            assert!(!text.contains("failed"), "{name}: {text}");
            assert!(!text.contains("Edited"), "{name}: {text}");
            let spans = layout
                .visible_lines(0, layout.total_lines())
                .into_iter()
                .flat_map(|(line, _)| line.spans)
                .collect::<Vec<_>>();
            let glyph = spans
                .iter()
                .find(|span| span.content.trim() == "–")
                .unwrap_or_else(|| panic!("{name}: missing neutral glyph: {spans:?}"));
            assert_eq!(glyph.style.fg, Some(state.theme.dim), "{name}: {spans:?}");
            assert!(
                !spans.iter().any(|span| span.content.contains('✗')),
                "{name}: {spans:?}"
            );
        }
    }

    #[test]
    fn failed_read_file_uses_safe_ansi_not_highlight() {
        let mut state = detail_fixture_state(vec![detail_fixture_tool!(
            "read",
            "read_file",
            "src/lib.rs",
            "error",
            "\x1b[31mpermission denied\x1b[0m",
            None,
            None,
            ToolPreview::default(),
        )]);
        let (layout, _) = detail_fixture_sync(&mut state, 80);
        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (layout, lines) = detail_fixture_sync(&mut state, 80);
        let text = lines.join("\n");
        assert!(text.contains("permission denied"), "{text}");
        assert!(!text.contains('\x1b'), "{text}");
        let spans = layout
            .visible_lines(0, layout.total_lines())
            .into_iter()
            .flat_map(|(line, _)| line.spans)
            .collect::<Vec<_>>();
        assert!(
            spans.iter().any(|span| {
                span.content.contains("permission")
                    && span.style.fg == Some(ratatui::style::Color::Red)
            }),
            "failed read_file did not render safe ANSI: {spans:?}"
        );
    }

    #[test]
    fn expand_all_opens_codemode_source_and_nested_rows() {
        let script = "const file = 'src/view.rs';\nreturn file;";
        let preview = ToolPreview {
            text: String::new(),
            kind: crate::state::PreviewKind::Audit,
            language: Some("javascript".to_owned()),
            source: Some(script.to_owned()),
            nested: vec![crate::state::PreviewNestedCall {
                id: "n1".to_owned(),
                tool: "read_file".to_owned(),
                arguments: Some(serde_json::json!({ "path": "src/view.rs" }).to_string()),
                status: Some("error".to_owned()),
                content: "permission denied".to_owned(),
                truncated: false,
                progress: String::new(),
            }],
        };
        let mut state = detail_fixture_state(vec![detail_fixture_tool!(
            "script",
            "codemode",
            "",
            "ok",
            "final result",
            None,
            None,
            preview,
        )]);
        state.toggle_expanded();
        let (_, lines) = detail_fixture_sync(&mut state, 90);
        let text = lines.join("\n");
        assert!(text.contains("const file"), "{text}");
        assert!(text.contains("return file"), "{text}");
        assert!(text.contains("permission denied"), "{text}");
        assert!(text.contains("final result"), "{text}");
        assert!(text.contains("✗ Read src/view.rs"), "{text}");
    }

    #[test]
    fn detail_skill_occurrences_and_agent_targets() {
        let mut state = detail_fixture_state(Vec::new());
        let first = dx_core::event::OccurrenceId::new(0, dx_core::event::HistoryRole::Skill, 1);
        let second = dx_core::event::OccurrenceId::new(0, dx_core::event::HistoryRole::Skill, 2);
        state.apply_event(crate::bridge::UiControl::SkillLoaded {
            invocation: dx_core::event::SkillInvocation::new("review", None),
            occurrence: first,
            content: "SKILL-ONE".to_owned(),
            truncated: false,
        });
        state.apply_event(crate::bridge::UiControl::SkillLoaded {
            invocation: dx_core::event::SkillInvocation::new("review", None),
            occurrence: second,
            content: "SKILL-TWO".to_owned(),
            truncated: false,
        });
        assert_eq!(state.transcript.entries.len(), 2);
        let keys = state.transcript.row_keys.clone();
        assert_ne!(keys[0], keys[1], "skill occurrences shared a row key");
        assert_eq!(keys[0], RowKey::Skill(first));
        assert_eq!(keys[1], RowKey::Skill(second));
        state.toggle_row(keys[0].clone());
        let (_, lines) = detail_fixture_sync(&mut state, 80);
        let text = lines.join("\n");
        assert!(text.contains("SKILL-ONE"), "{text}");
        assert!(!text.contains("SKILL-TWO"), "{text}");

        let mut state = detail_fixture_state(Vec::new());
        state.agents.views = vec![crate::bridge::AgentView {
            id: "a1".to_owned(),
            name: Some("ui".to_owned()),
            group: None,
            role: "worker".to_owned(),
            model: "vendor/model".to_owned(),
            context_limit: None,
            turns: 1,
            queued: false,
            status: ChildStatus::Working,
            elapsed_ms: 1_000,
            steps: 1,
            swarm: None,
            worktree: None,
            branch: None,
            report: None,
        }];
        let (commands, _received) = crate::bridge::command_channel();
        state.activate_row(RowKey::Agent("ui".to_owned()), &commands);
        assert_eq!(
            state.member.as_ref().map(|member| member.agent.as_str()),
            Some("a1"),
            "display-name target did not resolve to its member id"
        );
    }

    #[test]
    fn group_scroll_anchor_roundtrip_and_fold() {
        let mut state = detail_fixture_state(vec![
            detail_fixture_tool!(
                "c1",
                "bash",
                "first",
                "ok",
                "first output",
                None,
                None,
                ToolPreview::default(),
            ),
            detail_fixture_tool!(
                "c2",
                "bash",
                "second",
                "ok",
                "second output\nsecond tail",
                None,
                None,
                ToolPreview::default(),
            ),
        ]);
        let (layout, _) = detail_fixture_sync(&mut state, 80);
        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (layout, lines) = detail_fixture_sync(&mut state, 80);
        let second_row = lines
            .iter()
            .position(|line| line.contains("Ran second"))
            .expect("second child row");
        detail_fixture_toggle_at(&mut state, &layout, second_row);
        let (layout, lines) = detail_fixture_sync(&mut state, 80);
        for line in 0..layout.total_lines() {
            if let Some((key, offset)) = layout.key_anchor_at(line) {
                assert_eq!(
                    layout.line_of_key(&key, offset),
                    Some(line),
                    "anchor line {line} ({key:?}, {offset}) did not round-trip: {lines:?}"
                );
                let anchor = layout.anchor_at(line).expect("rendered anchor");
                assert_eq!(
                    layout.line_of_anchor(&anchor),
                    Some(line),
                    "line anchor {line} did not round-trip: {lines:?}"
                );
            }
        }
        let second_key = state.transcript.row_keys[1].clone();
        assert_eq!(layout.line_of_key(&second_key, 0), Some(second_row));

        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (layout, _) = detail_fixture_sync(&mut state, 80);
        assert_eq!(
            layout.line_of_key(&second_key, 3),
            Some(0),
            "folded member key did not map to the group summary"
        );
        assert_eq!(
            layout.line_of_key(&state.transcript.row_keys[0], 2),
            Some(0),
            "folded first member key did not map to the group summary"
        );
    }

    #[test]
    fn restored_running_call_has_no_fabricated_duration() {
        let mut state = detail_fixture_state(Vec::new());
        state.tools.start_restored(
            None,
            "restored".to_owned(),
            "bash".to_owned(),
            serde_json::json!({ "command": "cargo test" }),
            CardPlacement { anchor: 0, seq: 0 },
        );
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 80);
        let collapsed = plain(&layout).join("\n");
        assert!(!collapsed.contains("0.0s"), "{collapsed}");
        let key = layout.row_key_at(0).expect("restored row action");
        state.toggle_row(key);
        layout.sync_root(&mut state, 80);
        let live = plain(&layout).join("\n");
        assert!(live.contains("Running cargo test"), "{live}");
        assert!(!live.contains("0.0s"), "{live}");
        assert!(!live.contains(" · "), "{live}");

        state.apply_event(dx_core::event::AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "restored".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "done".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        layout.sync_root(&mut state, 80);
        let finished = plain(&layout).join("\n");
        assert!(finished.contains("Ran cargo test"), "{finished}");
        assert!(finished.contains("done"), "{finished}");
        assert!(!finished.contains("0.0s"), "{finished}");
        assert!(!finished.contains(" · "), "{finished}");
        assert!(matches!(
            &state.transcript.entries[0],
            Entry::Tool { duration: None, .. }
        ));
    }

    #[test]
    fn detail_caches_and_nested_preview_are_bounded() {
        let entries = (0..40)
            .map(|index| {
                detail_fixture_tool!(
                    &format!("c{index}"),
                    "bash",
                    &format!("cmd {index}"),
                    "ok",
                    &format!("out {index}"),
                    None,
                    None,
                    ToolPreview::default(),
                )
            })
            .collect::<Vec<_>>();
        let mut state = detail_fixture_state(entries);
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 100);
        assert!(
            !layout.ansi.is_empty() && layout.ansi.len() <= super::ANSI_CACHE_CAP,
            "ANSI cache was not populated and capped: {}",
            layout.ansi.len()
        );
        layout.sync_root(&mut state, 100);
        assert!(
            !layout.ansi.is_empty() && layout.ansi.len() <= super::ANSI_CACHE_CAP,
            "repeated expanded sync lost the cache"
        );
        state.toggle_expanded();
        layout.sync_root(&mut state, 100);
        assert!(layout.ansi.is_empty(), "closed ANSI cache was retained");
        layout.sync_root(&mut state, 100);
        assert!(layout.ansi.is_empty(), "closed ANSI cache reappeared");

        let mut highlights = crate::markdown::HighlightCache::default();
        let theme = state.theme;
        for index in 0..8 {
            let text = format!("{index}{}", "x".repeat(120_000));
            let rows = highlights.highlight(&text, None, 200_000, &theme);
            assert_eq!(rows.len(), 1);
            assert!(
                highlights.byte_len() <= 512 * 1024,
                "highlight cache bytes {} exceeded bound",
                highlights.byte_len()
            );
        }

        let huge_args = serde_json::json!({
            "path": "src/a.rs",
            "blob": "x".repeat(80_000)
        })
        .to_string();
        let huge_content = format!("HEAD{}TAIL_MARKER", "y".repeat(50_000));
        let preview = ToolPreview {
            text: String::new(),
            kind: crate::state::PreviewKind::Audit,
            language: Some("javascript".to_owned()),
            source: Some("return 1".to_owned()),
            nested: vec![crate::state::PreviewNestedCall {
                id: "nested".to_owned(),
                tool: "read_file".to_owned(),
                arguments: Some(huge_args),
                status: Some("ok".to_owned()),
                content: huge_content,
                truncated: false,
                progress: String::new(),
            }],
        };
        let mut state = detail_fixture_state(vec![detail_fixture_tool!(
            "script", "codemode", "", "ok", "result", None, None, preview,
        )]);
        state.toggle_expanded();
        let (_, lines) = detail_fixture_sync(&mut state, 80);
        let text = lines.join("\n");
        assert!(
            text.contains("(args truncated)") || text.contains("(truncated)"),
            "{text}"
        );
        assert!(
            !text.contains("TAIL_MARKER"),
            "nested details ignored output limit"
        );

        let mut state = detail_fixture_state(Vec::new());
        state.apply_event(dx_core::event::AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "outer".to_owned(),
            tool: "codemode".to_owned(),
            arguments: serde_json::json!({ "code": "return 1" }),
        });
        state.apply_event(dx_core::event::AgentEvent::ToolResult {
            parent_call_id: Some("outer".to_owned()),
            call_id: "nested".to_owned(),
            tool: "read_file".to_owned(),
            nested_arguments: Some(serde_json::json!({ "blob": "z".repeat(90_000) })),
            status: ToolStatus::Ok,
            content: format!("HEAD{}TAIL", "w".repeat(60_000)),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        });
        let nested = &state.tools.runs[0].preview.nested[0];
        assert!(
            nested.arguments.as_ref().unwrap().len() <= dx_core::codemode::ARGUMENT_LIMIT,
            "nested arguments were not bounded"
        );
        assert!(
            nested.content.len() <= dx_core::codemode::OUTPUT_LIMIT,
            "nested content was not bounded"
        );
        assert!(nested.truncated);
    }

    #[test]
    fn background_live_reconciles_receipt_and_short_stdout() {
        let mut state = detail_fixture_state(Vec::new());
        state.apply_event(dx_core::event::AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "bg".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "run bg", "background": true }),
        });
        state.apply_event(dx_core::event::AgentEvent::ToolResult {
            nested_arguments: None,
            parent_call_id: None,
            call_id: "bg".to_owned(),
            tool: "bash".to_owned(),
            status: ToolStatus::Ok,
            content: "started process-1".to_owned(),
            truncated: false,
            process_id: Some("process-1".to_owned()),
            images: Vec::new(),
            facts: None,
        });
        state.apply_event(dx_core::event::AgentEvent::ToolProgress {
            call_id: "bg".to_owned(),
            chunk: "process".to_owned(),
            truncated: false,
        });
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 80);
        let key = layout.row_key_at(0).expect("background row");
        state.toggle_row(key);
        layout.sync_root(&mut state, 80);
        let live = plain(&layout).join("\n");
        assert!(!live.contains("process-1"), "{live}");
        assert!(
            live.lines()
                .any(|line| { line.trim_end().ends_with("process") && !line.contains("started") }),
            "short stdout was dropped while live: {live}"
        );

        state.apply_event(dx_core::event::AgentEvent::ProcessStatus {
            process_id: "process-1".to_owned(),
            state: dx_core::event::ProcessState::Exited,
            exit_code: Some(0),
        });
        layout.sync_root(&mut state, 80);
        let committed = plain(&layout).join("\n");
        assert_eq!(committed.matches("process-1").count(), 0, "{committed}");
        assert!(
            committed
                .lines()
                .any(|line| { line.trim_end().ends_with("process") && !line.contains("started") }),
            "committed stdout was lost: {committed}"
        );
        assert!(
            !committed.contains("process-1\nprocess-1"),
            "process receipt was duplicated: {committed}"
        );
    }

    #[test]
    fn idle_layout_reuses_entries_and_skips_cold_rebuilds() {
        let script_marker = "SCRIPT_BODY_ONLY_IN_DETAILS";
        let nested_marker = "NESTED_ONLY_IN_DETAILS";
        let mut entries = Vec::new();

        for index in 0..140 {
            match index % 3 {
                0 => entries.push(Entry::Assistant(format!(
                    "## section {index}\n\n```rust\nfn generated_{index}() {{ println!(\"row {index}\"); }}\n```\n\ntext {index}"
                ))),
                1 => entries.push(Entry::Tool {
                    call_id: format!("read-{index}"),
                    name: "read_file".to_owned(),
                    status: "ok".to_owned(),
                    content: format!("hidden read body {index}"),
                    truncated: false,
                    title: format!("src/file_{index}.rs"),
                    preview: ToolPreview::default(),
                    duration: None,
                    placement: CardPlacement::INLINE,
                    images: Vec::new(),
                    facts: None,
                }),
                _ => entries.push(Entry::Info(format!("history line {index}"))),
            }
        }

        entries.push(Entry::Assistant("before script".to_owned()));
        let script_source = (0..200)
            .map(|line| format!("const buried_{line} = {line}; // {script_marker}"))
            .collect::<Vec<_>>()
            .join("\n");
        entries.push(Entry::Tool {
            call_id: "script-1".to_owned(),
            name: dx_core::codemode::NAME.to_owned(),
            status: "ok".to_owned(),
            content: "script result".to_owned(),
            truncated: false,
            title: "codemode".to_owned(),
            preview: ToolPreview {
                text: String::new(),
                kind: crate::state::PreviewKind::Code,
                language: Some("javascript".to_owned()),
                source: Some(script_source),
                nested: vec![crate::state::PreviewNestedCall {
                    id: "nested-1".to_owned(),
                    tool: "read_file".to_owned(),
                    arguments: Some(r#"{"path":"src/ui.rs"}"#.to_owned()),
                    status: Some("ok".to_owned()),
                    content: nested_marker.to_owned(),
                    truncated: false,
                    progress: String::new(),
                }],
            },
            duration: None,
            placement: CardPlacement::INLINE,
            images: Vec::new(),
            facts: None,
        });
        entries.push(Entry::Assistant("tail".to_owned()));

        let script_index = entries.len() - 2;
        let mut state = state(entries);
        state.turn.spinner_phase = 0;
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "running".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "cargo test --profile fast" }),
        });

        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 100);

        let collapsed = plain(&layout).join("\n");
        assert!(
            collapsed.contains("Running cargo test --profile fast"),
            "{collapsed}"
        );
        assert!(
            !collapsed.contains(script_marker),
            "a collapsed summary rendered the full script body: {collapsed}"
        );
        assert!(
            !collapsed.contains(nested_marker),
            "a collapsed summary rendered nested details: {collapsed}"
        );

        // The body is still retained and appears only when its source row is
        // opened, so the collapsed check above is not vacuous.
        let script_key = layout.entry_keys[script_index].clone();
        let source_key = RowKey::Source(Box::new(script_key));
        state.toggle_expanded();
        layout.sync_root(&mut state, 100);
        state.toggle_row(source_key.clone());
        layout.sync_root(&mut state, 100);
        let expanded = plain(&layout).join("\n");
        assert!(expanded.contains(script_marker), "{expanded}");

        state.toggle_row(source_key);
        state.toggle_expanded();
        layout.sync_root(&mut state, 100);
        let warm_text = plain(&layout).join("\n");
        assert!(!warm_text.contains(script_marker), "{warm_text}");
        let warm = layout.entry_builds;

        // Only elapsed time and the spinner advance, as the live clock does.
        for tick in 1..=3 {
            state.turn.spinner_phase = tick;
            state.tools.runs[0].started =
                Instant::now() - std::time::Duration::from_secs(tick as u64);
            layout.sync_root(&mut state, 100);
        }

        let ticked = plain(&layout).join("\n");
        assert_ne!(
            ticked, warm_text,
            "the live clock did not update the running row"
        );
        assert!(
            ticked.contains("Running cargo test --profile fast"),
            "{ticked}"
        );
        assert!(!ticked.contains(script_marker), "{ticked}");
        assert_eq!(
            layout.entry_builds, warm,
            "elapsed-only ticks rebuilt cold history or its highlighting"
        );
    }

    #[test]
    fn expanded_tools_indent_under_their_parent() {
        let script = "const value = 1;\nreturn value;";
        let preview = ToolPreview {
            text: String::new(),
            kind: crate::state::PreviewKind::Code,
            language: Some("javascript".to_owned()),
            source: Some(script.to_owned()),
            nested: vec![crate::state::PreviewNestedCall {
                id: "nested-1".to_owned(),
                tool: "read_file".to_owned(),
                arguments: Some(serde_json::json!({ "path": "src/ui.rs" }).to_string()),
                status: Some("ok".to_owned()),
                content: "nested body".to_owned(),
                truncated: false,
                progress: String::new(),
            }],
        };
        let mut state = detail_fixture_state(vec![
            detail_fixture_tool!(
                "c1",
                "bash",
                "cargo fmt",
                "ok",
                "Exit 0",
                None,
                None,
                ToolPreview::default(),
            ),
            detail_fixture_tool!(
                "c2",
                dx_core::codemode::NAME,
                "",
                "ok",
                "script result",
                None,
                None,
                preview,
            ),
        ]);
        let (layout, lines) = detail_fixture_sync(&mut state, 100);
        assert!(lines[0].starts_with("     ✓ Ran 1 command"), "{lines:?}");
        detail_fixture_toggle_at(&mut state, &layout, 0);
        let (layout, lines) = detail_fixture_sync(&mut state, 100);
        let child = lines
            .iter()
            .find(|line| line.contains("Ran cargo fmt"))
            .expect("child command row");
        assert!(child.starts_with("       ✓ Ran cargo fmt"), "{child:?}");
        let overall = lines
            .iter()
            .position(|line| line.contains("Ran cargo fmt"))
            .expect("child index");
        // Expanding the child indents its details below the child header.
        detail_fixture_toggle_at(&mut state, &layout, overall);
        let (layout, lines) = detail_fixture_sync(&mut state, 100);
        let expanded_header = lines
            .iter()
            .find(|line| line.contains("Ran cargo fmt"))
            .expect("expanded child header");
        assert!(
            expanded_header.starts_with("    ┃  ✓ Ran cargo fmt"),
            "{expanded_header:?}"
        );
        let body = lines
            .iter()
            .find(|line| line.contains("Exit 0"))
            .expect("expanded child body");
        assert!(body.starts_with("    ┃    Exit 0"), "{body:?}");

        // Selection copy drops the group child's decoration columns exactly.
        let child_line = lines
            .iter()
            .position(|line| line.contains("✓ Ran cargo fmt"))
            .expect("expanded child line");
        let copied = layout.selection_text(
            super::Point::new(child_line, 0),
            super::Point::new(child_line, 80),
        );
        assert_eq!(copied, "✓ Ran cargo fmt");
        let padding = layout.selection_text(
            super::Point::new(child_line, 0),
            super::Point::new(child_line, 7),
        );
        assert!(padding.trim().is_empty(), "{padding:?}");

        // Ctrl+O expands every call: the call header stays at the top level and
        // its source/nested rows and nested bodies indent underneath.
        state.toggle_expanded();
        let (_layout, lines) = detail_fixture_sync(&mut state, 100);
        let script_header = lines
            .iter()
            .find(|line| line.contains("Ran codemode script"))
            .expect("script header");
        assert!(
            script_header.starts_with("  ┃  ✓ Ran codemode script"),
            "{script_header:?}"
        );
        let source_row = lines
            .iter()
            .find(|line| line.contains("Script · JavaScript"))
            .expect("source fold");
        assert!(
            source_row.starts_with("  ┃    ▾ Script · JavaScript"),
            "{source_row:?}"
        );
        let nested_row = lines
            .iter()
            .find(|line| line.contains("Read src/ui.rs"))
            .expect("nested row");
        assert!(
            nested_row.starts_with("  ┃    ✓ Read src/ui.rs"),
            "{nested_row:?}"
        );
        let source_line = lines
            .iter()
            .find(|line| line.contains("const value = 1;"))
            .expect("source body line");
        assert!(
            source_line.starts_with("  ┃      const value = 1;"),
            "{source_line:?}"
        );
    }

    #[test]
    fn focus_highlight_uses_mode_tint_and_raised_band() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::style::Modifier;

        for (label, mode, swarm, expected) in [
            (
                "coding",
                dx_core::policy::Mode::Coding,
                false,
                crate::theme::Theme::fixed().accent,
            ),
            (
                "plan",
                dx_core::policy::Mode::Plan,
                false,
                crate::theme::Theme::fixed().warning,
            ),
            (
                "swarm",
                dx_core::policy::Mode::Coding,
                true,
                crate::theme::Theme::fixed().title,
            ),
        ] {
            let mut state = state(vec![Entry::Tool {
                call_id: "c1".to_owned(),
                name: "bash".to_owned(),
                status: "ok".to_owned(),
                content: "output".to_owned(),
                truncated: false,
                title: "cargo check".to_owned(),
                preview: ToolPreview::default(),
                duration: None,
                placement: CardPlacement::default(),
                images: Vec::new(),
                facts: None,
            }]);
            state.header.mode = mode;
            if swarm {
                state.swarm = Some(SwarmView {
                    name: "audit".to_owned(),
                    phase: dx_core::swarm::SwarmPhase::Live,
                    budget_usd: "5".to_owned(),
                    spent_usd: "0".to_owned(),
                    posts: Vec::new(),
                    integration_branch: None,
                });
            }
            let mut layout = TranscriptLayout::default();
            let mut terminal = Terminal::new(TestBackend::new(80, 20)).expect("terminal");
            terminal
                .draw(|frame| {
                    super::render_transcript(frame, frame.area(), &mut state.view(), &mut layout)
                })
                .expect("unfocused draw");
            let key = layout.row_key_at(0).expect("summary action");
            state.active_transcript_mut().focus = Some(key);
            terminal
                .draw(|frame| {
                    super::render_transcript(frame, frame.area(), &mut state.view(), &mut layout)
                })
                .expect("focused draw");
            let buffer = terminal.backend().buffer();
            assert_eq!(
                buffer.cell((0, 0)).expect("marker").symbol(),
                "▌",
                "{label}"
            );
            assert_eq!(buffer.cell((0, 0)).expect("marker").fg, expected, "{label}");
            assert_eq!(
                buffer.cell((0, 0)).expect("marker").bg,
                state.theme.element,
                "{label}"
            );
            assert!(
                buffer
                    .cell((0, 0))
                    .expect("marker")
                    .modifier
                    .contains(Modifier::BOLD),
                "{label}"
            );
            assert_eq!(
                buffer.cell((5, 0)).expect("summary").bg,
                state.theme.element,
                "{label}"
            );
            assert_ne!(
                Some(buffer.cell((5, 0)).expect("summary").bg),
                state.theme.bg,
                "{label}"
            );
        }

        // Live tool focus uses the same mode tint and raised band.
        let mut live = state(Vec::new());
        live.header.mode = dx_core::policy::Mode::Coding;
        live.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "live".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "sleep 5" }),
        });
        let mut layout = TranscriptLayout::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).expect("terminal");
        terminal
            .draw(|frame| {
                crate::ui::render(frame, &mut live, &mut layout);
            })
            .expect("live draw");
        let key = layout.hits().first().expect("live hit").row.clone();
        live.active_transcript_mut().focus = Some(key);
        terminal
            .draw(|frame| {
                crate::ui::render(frame, &mut live, &mut layout);
            })
            .expect("focused live draw");
        let buffer = terminal.backend().buffer();
        let marker = (0..buffer.area.height)
            .find_map(|y| {
                (0..buffer.area.width).find_map(|x| {
                    buffer
                        .cell((x, y))
                        .filter(|cell| cell.symbol() == "▌")
                        .cloned()
                })
            })
            .expect("live focus marker");
        assert_eq!(marker.fg, crate::theme::Theme::fixed().accent);
        assert_eq!(marker.bg, crate::theme::Theme::fixed().element);

        // A member view draws through the same focused-row treatment.
        let mut member_state = state(vec![Entry::Tool {
            call_id: "member-call".to_owned(),
            name: "bash".to_owned(),
            status: "ok".to_owned(),
            content: "member output".to_owned(),
            truncated: false,
            title: "member command".to_owned(),
            preview: ToolPreview::default(),
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
            facts: None,
        }]);
        member_state.header.mode = dx_core::policy::Mode::Plan;
        let agent = crate::bridge::AgentView {
            id: "a1".to_owned(),
            name: Some("a1".to_owned()),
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
        member_state.agents.views.push(agent.clone());
        member_state.open_member(&agent);
        {
            let member = member_state.member.as_mut().expect("member");
            member.loading = false;
            member.transcript.entries = vec![Entry::Tool {
                call_id: "member-call".to_owned(),
                name: "bash".to_owned(),
                status: "ok".to_owned(),
                content: "member output".to_owned(),
                truncated: false,
                title: "member command".to_owned(),
                preview: ToolPreview::default(),
                duration: None,
                placement: CardPlacement::default(),
                images: Vec::new(),
                facts: None,
            }];
            member.transcript.row_keys = vec![RowKey::Local(0)];
        }
        member_state.active_transcript_mut().focus = Some(RowKey::Local(0));
        let mut member_layout = TranscriptLayout::default();
        let mut terminal = Terminal::new(TestBackend::new(80, 20)).expect("terminal");
        terminal
            .draw(|frame| {
                crate::ui::render(frame, &mut member_state, &mut member_layout);
            })
            .expect("member focus draw");
        let buffer = terminal.backend().buffer();
        let marker = (0..buffer.area.height)
            .find_map(|y| {
                (0..buffer.area.width).find_map(|x| {
                    buffer
                        .cell((x, y))
                        .filter(|cell| cell.symbol() == "▌")
                        .cloned()
                })
            })
            .expect("member focus marker");
        assert_eq!(marker.fg, crate::theme::Theme::fixed().warning);
        assert_eq!(marker.bg, crate::theme::Theme::fixed().element);
    }

    #[test]
    fn a_skill_invocation_sanitizes_ansi_and_controls() {
        let entry = Entry::Skill {
            invocation: dx_core::event::SkillInvocation::new(
                "review",
                Some("src\x1b[2J.rs".to_owned()),
            ),
            content: "\x1b[31mSAFE-RED\x1b[0m \x1b]52;c;Y2xlcA\x07TAIL\x1b[2J\nsecond".to_owned(),
            truncated: false,
        };
        let mut state = state(vec![entry]);
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 60);
        let lines = plain(&layout);
        let text = lines.join("\n");
        assert!(text.contains("/skill:review src.rs"), "{text}");
        assert!(text.contains("SAFE-RED TAIL"), "{text}");
        assert!(text.contains("second"), "{text}");
        assert!(!text.contains("Y2xlcA"), "{text}");
        assert!(
            !text
                .chars()
                .any(|character| character.is_control() && character != '\n'),
            "{text:?}"
        );
        assert!(
            lines
                .iter()
                .all(|line| !line.contains('\u{1b}') && !line.contains("[2J")),
            "{lines:?}"
        );
        assert!(
            layout.entries[0]
                .lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .any(|span| span.content.contains("SAFE-RED")
                    && span.style.fg == Some(ratatui::style::Color::Red)),
            "{:?}",
            layout.entries[0].lines
        );

        let last = layout.total_lines().saturating_sub(1);
        let copied = layout.selection_text(super::Point::new(0, 0), super::Point::new(last, 200));
        assert!(copied.contains("SAFE-RED"), "{copied:?}");
        assert!(copied.contains("TAIL"), "{copied:?}");
        assert!(!copied.contains('\u{1b}'), "{copied:?}");
        assert!(!copied.contains("Y2xlcA"), "{copied:?}");
    }

    #[test]
    fn expanded_group_child_images_keep_the_child_indent() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;

        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("shot.png");
        let image = image::RgbImage::from_fn(48, 32, |x, y| {
            image::Rgb([(x * 5) as u8, (y * 7) as u8, 90])
        });
        image.save(&path).expect("write fixture");
        let bytes = std::fs::metadata(&path).expect("metadata").len();

        let mut state = state(vec![
            detail_fixture_tool_impl(
                "read-1",
                "read_file",
                "other.txt",
                "ok",
                "plain",
                (None, None, ToolPreview::default()),
            ),
            Entry::Tool {
                call_id: "read-2".to_owned(),
                name: "read_file".to_owned(),
                status: "ok".to_owned(),
                content: "shot.png · image/png · 48x32".to_owned(),
                truncated: false,
                title: "shot.png".to_owned(),
                preview: ToolPreview::default(),
                duration: None,
                placement: CardPlacement::default(),
                images: vec![dx_core::content::ImageInput::new(
                    "image/png",
                    path,
                    48,
                    32,
                    bytes,
                )],
                facts: None,
            },
        ]);
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 90);
        assert_eq!(
            layout.groups.len(),
            1,
            "the two calls were not grouped:\n{}",
            plain(&layout).join("\n")
        );
        let group_key = RowKey::Group(layout.groups[0].key.clone());
        state.toggle_row(group_key);
        layout.sync_root(&mut state, 90);
        let child_key = layout.entry_keys[1].clone();
        state.toggle_row(child_key);
        layout.sync_root(&mut state, 90);
        let mut terminal = Terminal::new(TestBackend::new(90, 60)).expect("terminal");

        terminal
            .draw(|frame| {
                super::render_transcript(frame, frame.area(), &mut state.view(), &mut layout)
            })
            .expect("first draw");
        for _ in 0..200 {
            if layout.apply_image_results() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        terminal
            .draw(|frame| {
                super::render_transcript(frame, frame.area(), &mut state.view(), &mut layout)
            })
            .expect("second draw");

        let placement = layout
            .image_placements
            .first()
            .expect("ready image placement");
        let expected_left = super::CONTENT_GUTTER + super::GROUP_CHILD_INDENT;
        let expected_right = expected_left + placement.columns as usize;
        let buffer = terminal.backend().buffer();
        let mut min_x = usize::MAX;
        let mut max_x = 0usize;
        for y in 0..buffer.area.height {
            for x in 0..buffer.area.width {
                let symbol = buffer.cell((x, y)).map_or(" ", |cell| cell.symbol());
                if matches!(symbol, "▀" | "▄" | "█") {
                    min_x = min_x.min(x as usize);
                    max_x = max_x.max(x as usize + 1);
                }
            }
        }
        assert!(
            min_x != usize::MAX,
            "the grouped child image was never painted:\n{}",
            plain(&layout).join("\n")
        );
        assert_eq!(
            min_x, expected_left,
            "image left edge lost the child indent"
        );
        assert_eq!(
            max_x, expected_right,
            "image right edge exceeded its reservation"
        );
    }

    #[test]
    fn focus_highlight_covers_group_source_nested_agent_and_skill_rows() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use ratatui::style::{Color, Modifier};

        let theme = crate::theme::Theme::fixed();
        let accent = theme.accent;

        fn assert_focused(
            state: &mut AppState,
            layout: &mut TranscriptLayout,
            key: RowKey,
            label: &str,
            accent: Color,
        ) {
            let theme = crate::theme::Theme::fixed();
            state.active_transcript_mut().focus = Some(key.clone());
            let mut terminal = Terminal::new(TestBackend::new(100, 40)).expect("terminal");
            terminal
                .draw(|frame| {
                    super::render_transcript(frame, frame.area(), &mut state.view(), layout)
                })
                .expect("focused draw");
            let buffer = terminal.backend().buffer();
            let y = (0..buffer.area.height)
                .find(|&y| buffer.cell((0, y)).is_some_and(|cell| cell.symbol() == "▌"))
                .unwrap_or_else(|| panic!("{label}: no focus marker for {key:?}"));
            let marker = buffer.cell((0, y)).expect("marker");
            assert_eq!(marker.fg, accent, "{label}: marker accent");
            assert_eq!(marker.bg, theme.element, "{label}: marker band");
            assert!(
                marker.modifier.contains(Modifier::BOLD),
                "{label}: marker bold"
            );
            let band = buffer.cell((1, y)).expect("band cell");
            assert_eq!(band.bg, theme.element, "{label}: row band");
            assert!(band.modifier.contains(Modifier::BOLD), "{label}: row bold");
        }

        // Multi-call group summary and an opened child.
        let mut group = state(vec![
            detail_fixture_tool_impl(
                "c1",
                "bash",
                "cargo check",
                "ok",
                "one",
                (None, None, ToolPreview::default()),
            ),
            detail_fixture_tool_impl(
                "c2",
                "read_file",
                "src/a.rs",
                "ok",
                "two",
                (None, None, ToolPreview::default()),
            ),
        ]);
        let mut group_layout = TranscriptLayout::default();
        group_layout.sync_root(&mut group, 100);
        assert_eq!(
            group_layout.groups.len(),
            1,
            "{}",
            plain(&group_layout).join("\n")
        );
        let group_key = RowKey::Group(group_layout.groups[0].key.clone());
        assert_focused(
            &mut group,
            &mut group_layout,
            group_key.clone(),
            "group summary",
            accent,
        );
        group.toggle_row(group_key);
        let child_key = group_layout.entry_keys[0].clone();
        assert_focused(
            &mut group,
            &mut group_layout,
            child_key,
            "group child",
            accent,
        );

        // Codemode source fold and nested call inside its expanded details.
        let preview = ToolPreview {
            text: String::new(),
            kind: crate::state::PreviewKind::Code,
            language: Some("javascript".to_owned()),
            source: Some("const source = 1;".to_owned()),
            nested: vec![crate::state::PreviewNestedCall {
                id: "n1".to_owned(),
                tool: "read_file".to_owned(),
                arguments: Some(serde_json::json!({ "path": "src/a.rs" }).to_string()),
                status: Some("ok".to_owned()),
                content: "nested result".to_owned(),
                truncated: false,
                progress: String::new(),
            }],
        };
        let mut codemode = state(vec![detail_fixture_tool_impl(
            "cd1",
            dx_core::codemode::NAME,
            "script",
            "ok",
            "result",
            (None, None, preview),
        )]);
        codemode.toggle_expanded();
        let mut codemode_layout = TranscriptLayout::default();
        codemode_layout.sync_root(&mut codemode, 100);
        let parent = codemode_layout.entry_keys[0].clone();
        let source_key = RowKey::Source(Box::new(parent.clone()));
        assert_focused(
            &mut codemode,
            &mut codemode_layout,
            source_key,
            "codemode source fold",
            accent,
        );
        let nested_key = RowKey::Nested(Box::new(parent), "n1".to_owned());
        assert_focused(
            &mut codemode,
            &mut codemode_layout,
            nested_key,
            "codemode nested call",
            accent,
        );

        // Inline @agent target produced by a spawn call's typed facts.
        let spawn_facts = dx_core::tool::ToolDisplayFacts {
            agents: Some(1),
            agent_names: vec!["worker".to_owned()].into_boxed_slice(),
            ..dx_core::tool::ToolDisplayFacts::default()
        };
        let content = "a1 @ghost started: role worker, isolation shared, model m";
        let mut agent = state(vec![detail_fixture_tool_impl(
            "spawn-1",
            "spawn_agents",
            "spawn",
            "ok",
            content,
            (None, Some(spawn_facts), ToolPreview::default()),
        )]);
        agent.toggle_expanded();
        let mut agent_layout = TranscriptLayout::default();
        agent_layout.sync_root(&mut agent, 100);
        assert!(
            !agent_layout
                .entry_detail_keys
                .iter()
                .flatten()
                .any(|key| matches!(key, RowKey::Agent(name) if name == "ghost")),
            "spawn targets were scraped from output text"
        );
        assert_focused(
            &mut agent,
            &mut agent_layout,
            RowKey::Agent("worker".to_owned()),
            "inline @agent",
            accent,
        );

        // /skill invocation row.
        let occurrence =
            dx_core::event::OccurrenceId::new(0, dx_core::event::HistoryRole::Skill, 1);
        let mut skill = state(vec![Entry::Skill {
            invocation: dx_core::event::SkillInvocation::new("review", None),
            content: "review body".to_owned(),
            truncated: false,
        }]);
        skill.transcript.row_keys = vec![RowKey::Skill(occurrence)];
        let mut skill_layout = TranscriptLayout::default();
        skill_layout.sync_root(&mut skill, 100);
        assert_focused(
            &mut skill,
            &mut skill_layout,
            RowKey::Skill(occurrence),
            "/skill row",
            accent,
        );
    }

    #[test]
    fn compaction_savings_expand_to_show_cutoff_not_billing() {
        let mut state = state(vec![Entry::Compaction {
            covered_messages: 4,
            summary: "findings".into(),
            checkpoint: Some(dx_core::context::Checkpoint {
                user_positions: vec![],
                before: 1000,
                after: 200,
                read: 4,
                replaced: 4,
                retained: 2,
                elapsed_ms: 10,
                summary_chars: 8,
            }),
        }]);
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 80);
        assert!(plain(&layout).join(" ").contains("80% smaller"));
        state.toggle_row(layout.row_key_at(0).unwrap());
        layout.sync_root(&mut state, 80);
        assert!(
            plain(&layout)
                .join(" ")
                .contains("Prefix checkpoint at message 4")
        );
        layout.sync_root(&mut state, 18);
        assert!(plain(&layout).join(" ").contains("findings"));
    }

    #[test]
    fn compaction_summary_toggles_like_tool_output() {
        let mut state = state(vec![Entry::Compaction {
            checkpoint: None,
            covered_messages: 4,
            summary: "kept context".to_owned(),
        }]);
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 80);
        let key = layout.row_key_at(0).expect("compaction row action");
        assert!(!plain(&layout).join("\n").contains("kept context"));

        for visible in [true, false] {
            state.toggle_row(key.clone());
            layout.sync_root(&mut state, 80);
            assert_eq!(plain(&layout).join("\n").contains("kept context"), visible);
        }
    }

    #[test]
    fn live_spinner_updates_header_without_rebuilding_detail_body() {
        let mut state = state(Vec::new());
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "live".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({ "command": "cargo test" }),
        });
        state.apply_event(AgentEvent::ToolProgress {
            call_id: "live".to_owned(),
            chunk: "first output line\n".to_owned(),
            truncated: false,
        });
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 80);
        let key = layout.row_key_at(0).expect("live row action");
        state.toggle_row(key);
        layout.sync_root(&mut state, 80);
        let opened = plain(&layout).join("\n");
        assert!(opened.contains("first output line"), "{opened}");
        let body_builds = layout.live_body_builds;
        let content_builds = layout.live_content_builds;
        let block_builds = layout.live_builds;
        assert!(body_builds > 0 && content_builds > 0);
        let before = plain(&layout).join("\n");

        for tick in 1..=3 {
            state.turn.spinner_phase = tick;
            state.tools.runs[0].started =
                Instant::now() - std::time::Duration::from_secs(tick as u64);
            layout.sync_root(&mut state, 80);
        }

        let after = plain(&layout).join("\n");
        assert_ne!(
            before, after,
            "elapsed/spinner ticks did not update the header"
        );
        assert!(after.contains("first output line"), "{after}");
        assert_eq!(
            layout.live_body_builds, body_builds,
            "spinner tick rebuilt the detail body"
        );
        assert_eq!(
            layout.live_content_builds, content_builds,
            "spinner tick re-materialized live content"
        );
        assert_eq!(
            layout.live_builds, block_builds,
            "spinner tick rebuilt the live block layout"
        );

        state.apply_event(AgentEvent::ToolProgress {
            call_id: "live".to_owned(),
            chunk: "second output line\n".to_owned(),
            truncated: false,
        });
        layout.sync_root(&mut state, 80);
        assert_eq!(layout.live_body_builds, body_builds + 1);
        assert_eq!(layout.live_content_builds, content_builds + 1);
        assert_eq!(layout.live_builds, block_builds + 1);
        let updated = plain(&layout).join("\n");
        assert!(
            updated.contains("first output line") && updated.contains("second output line"),
            "{updated}"
        );
    }

    #[test]
    fn live_codemode_nested_spinner_tick_does_not_rebuild_detail_body() {
        let mut state = state(Vec::new());
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "script".to_owned(),
            tool: dx_core::codemode::NAME.to_owned(),
            arguments: serde_json::json!({ "code": "return 1" }),
        });
        state.apply_event(AgentEvent::ToolCallStarted {
            parent_call_id: Some("script".to_owned()),
            call_id: "nested".to_owned(),
            tool: "read_file".to_owned(),
            arguments: serde_json::json!({ "path": "src/a.rs" }),
        });
        state.apply_event(AgentEvent::ToolProgress {
            call_id: "nested".to_owned(),
            chunk: "nested output\n".to_owned(),
            truncated: false,
        });
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 80);
        state.toggle_expanded();
        layout.sync_root(&mut state, 80);
        let opened = plain(&layout).join("\n");
        assert!(opened.contains("nested output"), "{opened}");
        assert!(opened.contains("Reading src/a.rs"), "{opened}");
        let body_builds = layout.live_body_builds;
        let content_builds = layout.live_content_builds;
        let block_builds = layout.live_builds;
        assert!(body_builds > 0 && content_builds > 0);
        let before = plain(&layout).join("\n");

        for tick in 1..=3 {
            state.turn.spinner_phase = tick;
            state.tools.runs[0].started =
                Instant::now() - std::time::Duration::from_secs(tick as u64);
            layout.sync_root(&mut state, 80);
        }

        let after = plain(&layout).join("\n");
        assert_ne!(
            before, after,
            "spinner/elapsed ticks did not update the main header"
        );
        assert!(after.contains("nested output"), "{after}");
        assert_eq!(
            layout.live_body_builds, body_builds,
            "nested spinner tick rebuilt the detail body"
        );
        assert_eq!(
            layout.live_content_builds, content_builds,
            "nested spinner tick re-materialized live content"
        );
        assert_eq!(
            layout.live_builds, block_builds,
            "nested spinner tick rebuilt the live block layout"
        );

        state.apply_event(AgentEvent::ToolProgress {
            call_id: "nested".to_owned(),
            chunk: "more nested output\n".to_owned(),
            truncated: false,
        });
        layout.sync_root(&mut state, 80);
        assert_eq!(layout.live_body_builds, body_builds + 1);
        assert_eq!(layout.live_content_builds, content_builds + 1);
        assert_eq!(layout.live_builds, block_builds + 1);
        let updated = plain(&layout).join("\n");
        assert!(updated.contains("more nested output"), "{updated}");
    }

    #[test]
    fn live_tick_refreshes_only_affected_group() {
        let mut state = state(Vec::new());
        for turn in 1..=60u64 {
            for ordinal in 1..=2u64 {
                let call_id = format!("c{turn}-{ordinal}");
                let key = RowKey::Call(ScopedCallId::top_level(turn, call_id.as_str(), ordinal));
                let entry = detail_fixture_tool!(
                    &call_id,
                    "bash",
                    "echo grouped",
                    "ok",
                    "out",
                    None,
                    None,
                    ToolPreview::default(),
                );
                state.transcript.push_row(entry, Some(key));
            }
        }
        let anchor = state.transcript.entries.len();
        state.tools.start_scoped(
            ScopedCallId::top_level(60, "live", 3),
            "live".to_owned(),
            "bash".to_owned(),
            serde_json::json!({ "command": "cargo test" }),
            anchor,
        );

        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 80);
        assert_eq!(layout.groups.len(), 60, "{}", layout.groups.len());
        assert_eq!(layout.groups[59].members.len(), 3);
        let updates = layout.group_updates;
        let scans = layout.group_row_scans.get();
        let index_builds = layout.index_builds;
        let entry_builds = layout.entry_builds;

        for tick in 1..=8 {
            state.turn.spinner_phase = tick;
            state.tools.runs[0].started =
                Instant::now() - std::time::Duration::from_secs(tick as u64);
            layout.sync_root(&mut state, 80);
        }

        assert_eq!(
            layout.group_updates,
            updates + 8,
            "spinner tick refreshed groups it did not touch"
        );
        assert_eq!(
            layout.group_row_scans.get() - scans,
            8,
            "spinner tick recomputed every group's row count"
        );
        assert_eq!(layout.index_builds, index_builds);
        assert_eq!(layout.entry_builds, entry_builds);
    }

    #[test]
    fn folded_group_hides_opened_live_detail() {
        let mut state = state(Vec::new());
        for (id, command) in [("one", "echo one"), ("two", "echo two")] {
            state.apply_event(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: id.to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": command }),
            });
            state.apply_event(AgentEvent::ToolProgress {
                call_id: id.to_owned(),
                chunk: format!("{id} body\n"),
                truncated: false,
            });
        }
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 80);
        assert_eq!(layout.groups.len(), 1, "{}", plain(&layout).join("\n"));
        let group_key = RowKey::Group(layout.groups[0].key.clone());
        state.toggle_row(group_key.clone());
        layout.sync_root(&mut state, 80);
        let lines = plain(&layout);
        let second_line = lines
            .iter()
            .position(|line| line.contains("echo two"))
            .expect("second child row");
        let second_key = layout.row_key_at(second_line).expect("second child key");
        state.toggle_row(second_key);
        layout.sync_root(&mut state, 80);
        let opened = plain(&layout).join("\n");
        assert!(opened.contains("two body"), "{opened}");
        assert!(layout.live_body_builds > 0);

        state.toggle_row(group_key.clone());
        layout.sync_root(&mut state, 80);
        let folded = plain(&layout).join("\n");
        assert!(!folded.contains("two body"), "{folded}");
        assert!(
            layout.ansi.is_empty(),
            "folded detail retained ANSI caches: {}",
            layout.ansi.len()
        );
        let bodies = layout.live_body_builds;
        let entries = layout.entry_builds;

        state.turn.spinner_phase = 1;
        state.tools.runs[1].started = Instant::now() - std::time::Duration::from_secs(2);
        layout.sync_root(&mut state, 80);
        state.apply_event(AgentEvent::ToolProgress {
            call_id: "two".to_owned(),
            chunk: "hidden-more\n".to_owned(),
            truncated: false,
        });
        layout.sync_root(&mut state, 80);
        assert_eq!(
            layout.live_body_builds, bodies,
            "folded group rebuilt its hidden live detail"
        );
        assert_eq!(layout.entry_builds, entries);
        assert!(!plain(&layout).join("\n").contains("hidden-more"));

        state.toggle_row(group_key);
        layout.sync_root(&mut state, 80);
        let reopened = plain(&layout).join("\n");
        assert!(
            reopened.contains("two body") && reopened.contains("hidden-more"),
            "{reopened}"
        );
        assert!(layout.live_body_builds > bodies);
    }

    #[test]
    fn focus_and_anchor_lookup_follow_layout_changes() {
        let mut state = state(vec![
            Entry::Assistant("first".to_owned()),
            tool("one\ntwo\nthree", "ok"),
            Entry::Assistant("last".to_owned()),
        ]);
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 60);
        let keys = layout.entry_keys.clone();
        let last_key = keys[2].clone();
        let initial = layout
            .line_of_row_anchor(&last_key, 0)
            .expect("last row resolves");
        assert!(plain(&layout)[initial].contains("last"));
        let anchor = layout.anchor_at(initial).expect("anchor for last row");
        assert_eq!(layout.line_of_anchor(&anchor), Some(initial));
        assert_eq!(layout.line_of_row_anchor(&last_key, 0), Some(initial));

        state.toggle_expanded();
        layout.sync_root(&mut state, 60);
        let expanded = layout
            .line_of_row_anchor(&last_key, 0)
            .expect("expanded last row resolves");
        assert!(
            expanded > initial,
            "expanding the tool did not move the row"
        );
        assert!(plain(&layout)[expanded].contains("last"));
        assert_eq!(layout.line_of_anchor(&anchor), Some(expanded));

        state
            .transcript
            .push_row(Entry::Info("note".to_owned()), None);
        layout.sync_root(&mut state, 60);
        assert_eq!(layout.line_of_row_anchor(&last_key, 0), Some(expanded));

        layout.sync_root(&mut state, 28);
        let resized = layout
            .line_of_row_anchor(&last_key, 0)
            .expect("resized last row resolves");
        assert!(plain(&layout)[resized].contains("last"));
        assert_eq!(layout.line_of_anchor(&anchor), Some(resized));
        assert_eq!(layout.line_of_row_anchor(&last_key, 0), Some(resized));

        state.transcript.clear_for_history();
        let restored_key = RowKey::Local(999);
        state.transcript.push_row(
            Entry::Info("restored".to_owned()),
            Some(restored_key.clone()),
        );
        layout.sync_root(&mut state, 28);
        assert_eq!(layout.line_of_row_anchor(&last_key, 0), None);
        assert_eq!(layout.line_of_row_anchor(&restored_key, 0), Some(0));
    }

    #[test]
    fn ansi_cache_evicts_by_byte_budget() {
        let mut state = state(vec![
            tool("one", "ok"),
            tool("two", "ok"),
            tool("three", "ok"),
        ]);
        state.toggle_expanded();
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 100);
        let keys = layout.entry_keys.clone();
        layout.ansi.clear();
        layout.ansi_dirty = false;
        let large = "z".repeat(600_000);
        for (index, key) in keys.iter().enumerate() {
            let _ = layout.ansi.entry(key.clone()).or_default().render_for(
                key,
                index as u64 + 1,
                &large,
                false,
                1_000_000,
                ratatui::style::Style::default(),
            );
        }
        layout.ansi_dirty = true;
        let before = layout
            .ansi
            .values()
            .map(super::AnsiCache::estimated_bytes)
            .sum::<usize>();
        assert!(
            before > super::ANSI_CACHE_BYTES,
            "test setup did not exceed the ANSI byte budget"
        );

        layout.prune_ansi_cache();

        let after = layout
            .ansi
            .values()
            .map(super::AnsiCache::estimated_bytes)
            .sum::<usize>();
        assert!(after <= super::ANSI_CACHE_BYTES, "{after} > budget");
        assert!(layout.ansi.len() <= super::ANSI_CACHE_CAP);
        assert!(!layout.ansi.contains_key(&keys[0]), "oldest entry was kept");
        assert!(
            layout.ansi.contains_key(&keys[2]),
            "newest entry was evicted before older entries"
        );
    }

    #[test]
    fn publish_hits_shares_geometry_and_keeps_revision() {
        let mut state = state(vec![tool("output", "ok")]);
        let mut layout = TranscriptLayout::default();
        layout.sync_root(&mut state, 60);
        let view = state.view().view.clone();
        let area = ratatui::layout::Rect::new(0, 0, 60, 10);
        let first = layout.publish_hits(view.clone(), 0, 1, area, 0);
        assert!(std::sync::Arc::ptr_eq(&first, &layout.hits));
        let revision = layout.hit_revision();
        assert!(!first.is_empty());

        let second = layout.publish_hits(view, 0, 1, area, revision);
        assert_eq!(layout.hit_revision(), revision);
        assert_eq!(second, first);
    }

    #[test]
    fn committed_markdown_cache_reuses_renders_across_layout_recreation_and_width_theme() {
        crate::markdown::reset_render_cache_for_tests();
        let answer = "## Answer\n\n```rust\nfn generated() -> usize { 42 }\n```\n\n".to_owned()
            + &"body text ".repeat(30);
        let entries = vec![
            Entry::Assistant(answer),
            Entry::Assistant("second answer with `inline` code".to_owned()),
        ];
        let mut state = state(entries);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 80);
        let first_lines = plain(&layout);
        let rendered = crate::markdown::render_cache_stats().renders;

        assert_eq!(rendered, 2);
        assert!(first_lines.iter().any(|line| line.contains("generated")));

        // Recreating the layout lays every entry out again, but reuses the
        // committed markdown rows instead of re-parsing and re-highlighting.
        let mut recreated = TranscriptLayout::default();

        recreated.sync_root(&mut state, 80);
        assert_eq!(recreated.entry_builds, 2);
        assert_eq!(plain(&recreated), first_lines);
        assert_eq!(
            crate::markdown::render_cache_stats().renders,
            rendered,
            "recreating the layout reparsed committed markdown"
        );

        let mut narrow = TranscriptLayout::default();

        narrow.sync_root(&mut state, 40);
        let narrow_lines = plain(&narrow);
        let after_narrow = crate::markdown::render_cache_stats().renders;

        assert_eq!(
            after_narrow,
            rendered + 2,
            "a width change reused wider rows"
        );
        assert_ne!(narrow_lines, first_lines);

        let mut wide_again = TranscriptLayout::default();

        wide_again.sync_root(&mut state, 80);
        assert_eq!(plain(&wide_again), first_lines);
        assert_eq!(
            crate::markdown::render_cache_stats().renders,
            after_narrow,
            "returning to the previous width reparsed markdown"
        );

        let original_theme = state.theme;
        let mut changed_theme = original_theme;

        changed_theme.fg = ratatui::style::Color::Red;
        state.theme = changed_theme;
        let mut themed = TranscriptLayout::default();

        themed.sync_root(&mut state, 80);
        let after_theme = crate::markdown::render_cache_stats().renders;

        assert!(
            after_theme > after_narrow,
            "a theme change reused old colors"
        );
        assert_eq!(plain(&themed), first_lines);
        state.theme = original_theme;
        let mut back_to_theme = TranscriptLayout::default();

        back_to_theme.sync_root(&mut state, 80);
        assert_eq!(
            crate::markdown::render_cache_stats().renders,
            after_theme,
            "returning to the original theme reparsed markdown"
        );
    }

    #[test]
    fn history_replacement_and_rewind_clear_committed_markdown_cache() {
        crate::markdown::reset_render_cache_for_tests();
        let assistant = |text: &str| HistoryEntry {
            compaction: None,
            nested_audit: Vec::new(),
            role: HistoryRole::Assistant,
            text: text.to_owned(),
            images: Vec::new(),
            tool: None,
            arguments: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
            identity: dx_core::event::HistoryIdentity::default(),
            facts: None,
            skill: None,
        };
        let mut state = state(vec![Entry::Assistant("original answer".to_owned())]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 60);
        assert_eq!(crate::markdown::render_cache_stats().entries, 1);

        state.apply_event(crate::bridge::UiControl::HistoryRestored {
            entries: vec![assistant("restored answer")],
        });
        assert_eq!(
            crate::markdown::render_cache_stats().entries,
            0,
            "history replacement kept renders of the old conversation"
        );

        let mut restored = TranscriptLayout::default();

        restored.sync_root(&mut state, 60);
        let restored_text = plain(&restored).join("\n");

        assert!(restored_text.contains("restored answer"), "{restored_text}");
        assert!(
            !restored_text.contains("original answer"),
            "{restored_text}"
        );
        assert_eq!(crate::markdown::render_cache_stats().entries, 1);

        state.apply_event(crate::bridge::UiControl::Rewound {
            entries: vec![assistant("rewound answer")],
            prompt: "rewound prompt".to_owned(),
        });
        assert_eq!(
            crate::markdown::render_cache_stats().entries,
            0,
            "rewind kept renders of the discarded conversation"
        );

        let mut rewound = TranscriptLayout::default();

        rewound.sync_root(&mut state, 60);
        let rewound_text = plain(&rewound).join("\n");

        assert!(rewound_text.contains("rewound answer"), "{rewound_text}");
        assert!(!rewound_text.contains("restored answer"), "{rewound_text}");
    }
}
