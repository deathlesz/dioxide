//! Transcript rendering: committed entries, live blocks, and the cached
//! layout that places them.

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
use crate::state::{
    BusyTurn, CardPlacement, Entry, Point, PreviewKind, ToolPreview, TranscriptView,
    friendly_tool_name,
};
use crate::theme::Theme;
use crate::ui::{character_width, elide};

pub(crate) fn render_transcript(
    frame: &mut Frame,
    area: Rect,
    view: &mut TranscriptView<'_>,
    layout: &mut TranscriptLayout,
    separate_tail: bool,
) {
    view.transcript.area = area;
    if area.height == 0 || area.width == 0 {
        return;
    }

    let previous = layout.previous_total();
    let previous_height = view.transcript.height;
    // Capture the block under the top row before the layout changes, so a
    // toggle that removes or adds rows keeps that text in place.
    let anchor = if view.transcript.detached_at_tail && view.transcript.scroll == 0 {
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
    let mut area = area;
    if separate_tail
        && !view.transcript.detached()
        && area.height > 1
        && total >= area.height as usize
        && layout.tail_has_band()
    {
        area.height -= 1;
        view.transcript.area = area;
    }

    let height = area.height as usize;
    let max_scroll = total.saturating_sub(height);

    view.transcript.height = height;
    view.transcript.max_scroll = max_scroll;

    // While the user is scrolled up, keep the anchored row at the top as lines
    // arrive or a display toggle changes the transcript height. Following the
    // tail (`scroll == 0`) keeps tracking new content.
    if view.transcript.detached() {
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

    let start = end.saturating_sub(height);
    let (lines, bands): (Vec<_>, Vec<_>) = layout.visible_lines(start, end).into_iter().unzip();

    view.transcript.start = start;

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
        let width = placement.columns.min(
            area.width
                .saturating_sub(CONTENT_GUTTER as u16 + TRANSCRIPT_RIGHT_INSET),
        );

        if height == 0 || width == 0 {
            continue;
        }

        let Some(PreviewOutcome::Ready { protocol, .. }) = layout.previews.outcome(&placement.key)
        else {
            continue;
        };

        // The image starts at the content column, five columns from the left edge. The reservation
        // already excludes both the inset and the right padding.
        let rect = Rect::new(
            area.x + 5,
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

/// Number of trailing tool-body lines kept while output is collapsed.
pub const COLLAPSED_TOOL_LINES: usize = 10;

/// Preview bodies collapse to their first lines; `ctrl+o` shows every line.
pub const PREVIEW_COLLAPSED_LINES: usize = 8;

/// Tagline shown in the two-row startup banner on fresh sessions.
pub const BANNER_DESCRIPTION: &str = "Breathe out code.";

#[derive(Debug, Default)]
struct EntryLayout {
    lines: Vec<Line<'static>>,
    bands: Vec<Option<Color>>,
    /// Columns of leading gutter that are not transcript text.
    gutter: usize,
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
    Tool(String),
}

/// One rendered block that is not committed to the transcript yet.
#[derive(Debug)]
struct LiveBlock {
    lines: Vec<Line<'static>>,
    bands: Vec<Option<Color>>,
    gutter: usize,
    generation: u64,
    width: usize,
    elapsed_seconds: u64,
    spinner_phase: usize,
    has_result: bool,
}

/// One live block placed in the transcript.
///
/// A tool card carries the dispatch position of its call; the reasoning and
/// assistant streams have none and always follow the committed transcript.
#[derive(Debug)]
struct LiveSpan {
    key: LiveKey,
    placement: Option<crate::state::CardPlacement>,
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
}

/// A stable point in the transcript, used to keep the viewport in place while
/// the transcript grows or a display toggle changes its height.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Anchor {
    Entry { index: usize, offset: usize },
    Live { key: LiveKey, offset: usize },
}

/// The shape of one live span, as far as the display index is concerned.
#[derive(Debug, Clone, PartialEq, Eq)]
struct SpanShape {
    key: LiveKey,
    placement: Option<CardPlacement>,
    rows: usize,
}

/// One growing markdown block, rendered incrementally while text arrives.
#[derive(Debug)]
struct StreamingBlock {
    renderer: crate::markdown::StreamingRenderer,
    generation: u64,
    width: usize,
}

/// Cached transcript layout. Committed entries and live blocks are rebuilt only
/// when their generation, the width, or the palette changes; a display-only
/// toggle rebuilds just the entries it affects, and tool bodies are wrapped
/// once and reused while scrolling.
#[derive(Debug)]
pub struct TranscriptLayout {
    width: usize,
    retained_anchor: Option<Anchor>,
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
    /// Segment of each cached entry, in commit order.
    entry_segments: Vec<usize>,
    /// Live blocks still growing, in the order they were collected.
    live_spans: Vec<LiveSpan>,
    /// Segment of each live span.
    live_segments: Vec<usize>,
    live_cache: std::collections::HashMap<LiveKey, LiveBlock>,
    /// Wrapping of each running tool body, so a growing command re-wraps only
    /// the bytes that arrived since the last frame.
    live_wrap: std::collections::HashMap<LiveKey, WrapCache>,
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
}

impl Default for TranscriptLayout {
    fn default() -> Self {
        Self {
            width: 0,
            retained_anchor: None,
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
            entry_segments: Vec::new(),
            live_spans: Vec::new(),
            live_segments: Vec::new(),
            live_cache: std::collections::HashMap::new(),
            live_wrap: std::collections::HashMap::new(),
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
    pub fn sync(&mut self, view: &TranscriptView<'_>, width: usize) {
        let width = width.max(1);
        let content_width = width
            .saturating_sub(CONTENT_GUTTER + usize::from(TRANSCRIPT_RIGHT_INSET))
            .max(1);
        let generation = view.transcript.generation;
        let session_changed = self.image_session != view.session_id;

        if session_changed {
            self.image_session = view.session_id.to_owned();
            self.previews.invalidate();
        }

        let invalidate = session_changed
            || self.width != width
            || self.entries_generation != generation
            || view.transcript.entries.len() < self.entries_len
            || self.theme != view.theme;

        if invalidate {
            self.entries_revision = self.entries_revision.wrapping_add(1);
            self.width = width;
            self.content_width = content_width;
            self.entries.clear();
            self.segments.clear();
            self.entry_segments.clear();
            self.live_segments.clear();
            self.entries_len = 0;
            self.entries_generation = generation;
            self.entries_dirty = view.transcript.dirty_generation;
            self.show_reasoning = view.show_reasoning;
            self.expanded = view.transcript.expanded;
            self.theme = view.theme;
            self.live_cache.clear();
            self.live_wrap.clear();
            self.assistant = None;
            self.reasoning_stream = None;
            self.image_placements.clear();
        }

        for entry in &view.transcript.entries[self.entries_len..] {
            if let Entry::Images(images) = entry {
                self.push_images_entry(images);
            } else {
                self.push_entry_layout(entry);
            }
        }

        self.entries_len = view.transcript.entries.len();

        // An entry rewritten in place (a member card taking its report) is laid
        // out again on its own; nothing else in the transcript changed.
        if self.entries_dirty != view.transcript.dirty_generation {
            self.entries_dirty = view.transcript.dirty_generation;

            for index in view.transcript.dirty_entries.iter().copied() {
                let Some(entry) = view.transcript.entries.get(index) else {
                    continue;
                };

                self.rebuild_entry(entry, index);
            }
        }

        // A display-only toggle changes how a subset of entries render. Rebuild
        // only that subset; the line index is rebuilt once at the end of the
        // sync, so ctrl-o and ctrl-r stay cheap on a long transcript.
        if self.expanded != view.transcript.expanded {
            self.expanded = view.transcript.expanded;
            self.rebuild_entries(&view.transcript.entries, expanded_affects);
            // Running tool cards are windowed by the same flag.
            self.live_cache
                .retain(|key, _| !matches!(key, LiveKey::Tool(_)));
            self.live_wrap.clear();
        }

        if self.show_reasoning != view.show_reasoning {
            self.show_reasoning = view.show_reasoning;
            self.rebuild_entries(&view.transcript.entries, |entry| {
                matches!(entry, Entry::Reasoning { .. })
            });
        }

        self.sync_live(view);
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
        self.segments.clear();
        self.entry_segments.clear();
        self.live_segments.clear();
        self.entries_len = 0;
        self.image_placements.clear();
        self.entries_revision = self.entries_revision.wrapping_add(1);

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
    fn push_entry_layout(&mut self, entry: &Entry) {
        let index = self.entries.len();
        let (layout, placements) = build_entry_with_images(
            entry,
            self.content_width,
            &self.theme,
            self.show_reasoning,
            self.expanded,
            &mut self.previews,
        );

        self.push_entry(layout);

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
                self.rebuild_entry(entry, index);
            }
        }
    }

    /// Lay one committed entry out again, with whatever image rows it carries.
    fn rebuild_entry(&mut self, entry: &Entry, index: usize) {
        let Some(layout) = self.entries.get_mut(index) else {
            return;
        };

        let (built, placements) = build_entry_with_images(
            entry,
            self.content_width,
            &self.theme,
            self.show_reasoning,
            self.expanded,
            &mut self.previews,
        );

        *layout = built;
        self.entries_revision = self.entries_revision.wrapping_add(1);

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

    /// Rebuild the live blocks and the display order that places every card
    /// where its call started.
    fn sync_live(&mut self, view: &TranscriptView<'_>) {
        let content_width = self.content_width;
        let theme = self.theme;
        let expanded = self.expanded;
        let mut spans = Vec::new();

        for run in &view.tools.runs {
            let key = LiveKey::Tool(run.call_id.clone());
            let elapsed = run.started.elapsed();
            let stale = self.live_cache.get(&key).is_none_or(|block| {
                block.generation != run.generation
                    || block.width != content_width
                    || (run.result.is_none() || run.process_id.is_some())
                        && (block.elapsed_seconds != elapsed.as_secs()
                            || block.spinner_phase != view.spinner_phase)
            });

            if stale {
                let cache = self.live_wrap.entry(key.clone()).or_default();
                if self
                    .live_cache
                    .get(&key)
                    .is_some_and(|block| block.has_result != run.result.is_some())
                {
                    // A background launch result is prepended to prior progress.
                    *cache = WrapCache::default();
                }
                let mut content = match (&run.result, run.progress.is_empty()) {
                    (Some(result), true) => result.content.clone(),
                    (Some(result), false) => format!("{}\n{}", result.content, run.progress),
                    (None, _) => run.progress.clone(),
                };

                if run.truncated && !run.progress.is_empty() {
                    content.push_str("\n[streamed output truncated]\n");
                }

                let status = run
                    .result
                    .as_ref()
                    .map(|result| result.status.as_str())
                    .unwrap_or("running");
                let running_process = status == "ok" && run.process_id.is_some();
                let title = if let Some(id) = run.process_id.as_deref().filter(|_| running_process)
                {
                    format!("{} · {id}", run.title)
                } else {
                    run.title.clone()
                };
                let status = if running_process { "running" } else { status };
                let tool = ToolLayout {
                    name: &run.tool,
                    status,
                    content: &content,
                    title: &title,
                    preview: &run.preview,
                    duration: Some(elapsed),
                    // A live card is a call in flight; a result that carried
                    // images commits its own card once it arrives.
                    images: &[],
                    width: content_width,
                    theme: &theme,
                    expanded,
                    cache: Some(cache),
                };
                let truncated =
                    run.truncated || run.result.as_ref().is_some_and(|result| result.truncated);
                let body = tool_entry(tool, truncated, crate::spinner::frame(view.spinner_phase));

                self.live_cache.insert(
                    key.clone(),
                    LiveBlock {
                        lines: body.lines,
                        bands: body.bands,
                        gutter: body.gutter,
                        generation: run.generation,
                        width: content_width,
                        elapsed_seconds: elapsed.as_secs(),
                        spinner_phase: view.spinner_phase,
                        has_result: run.result.is_some(),
                    },
                );

                #[cfg(test)]
                {
                    self.live_builds += 1;
                }
            }

            spans.push(LiveSpan {
                key,
                placement: Some(run.placement),
                rows: 0,
                start: 0,
                gap: false,
            });
        }

        if view.streams.reasoning.is_empty() {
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
                #[cfg(test)]
                {
                    self.live_builds += 1;
                }
            }

            // Reasoning is a stream, not a card: it follows the transcript.
            spans.push(LiveSpan {
                key: LiveKey::Reasoning,
                placement: None,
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
                #[cfg(test)]
                {
                    self.live_builds += 1;
                }
            }

            spans.push(LiveSpan {
                key: LiveKey::Assistant,
                placement: None,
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
                    gutter: busy.gutter,
                    generation: 0,
                    width: content_width,
                    elapsed_seconds: 0,
                    spinner_phase: view.spinner_phase,
                    has_result: false,
                },
            );
            spans.push(LiveSpan {
                key: LiveKey::Busy,
                placement: None,
                rows: 0,
                start: 0,
                gap: false,
            });
        }

        self.live_cache
            .retain(|key, _| spans.iter().any(|span| &span.key == key));
        self.live_wrap
            .retain(|key, _| spans.iter().any(|span| &span.key == key));

        let rows = spans
            .iter()
            .map(|span| self.live_row_count(&span.key).unwrap_or(0))
            .collect::<Vec<_>>();

        for (span, rows) in spans.iter_mut().zip(rows) {
            span.rows = rows;
        }

        self.live_spans = spans;
        self.sync_segments(view);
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
                rows: span.rows,
            })
            .collect::<Vec<_>>();

        if self.index_entries_revision == self.entries_revision && self.index_spans == spans {
            return;
        }

        let same_structure =
            self.index_entries_revision == self.entries_revision
                && self.index_spans.len() == spans.len()
                && self.index_spans.iter().zip(&spans).all(|(cached, span)| {
                    cached.key == span.key && cached.placement == span.placement
                });

        if same_structure {
            self.refresh_live_rows();
        } else {
            self.rebuild_segments(view);
            self.index_entries_revision = self.entries_revision;
        }

        self.index_spans = spans;
    }

    /// Recompute line offsets after live blocks grew or shrank.
    ///
    /// Only the changed blocks can move later lines, so the scan starts at the
    /// first of them and leaves every earlier line untouched.
    fn refresh_live_rows(&mut self) {
        for (index, span) in self.live_spans.iter().enumerate() {
            let Some(segment) = self.live_segments.get(index).copied() else {
                continue;
            };

            if let Some(entry) = self.segments.get_mut(segment) {
                entry.rows = span.rows;
            }
        }

        let mut first: Option<usize> = None;

        for (index, cached) in self.index_spans.iter().enumerate() {
            let Some(span) = self.live_spans.get(index) else {
                continue;
            };

            if span.rows == cached.rows {
                continue;
            }

            let Some(segment) = self.live_segments.get(index).copied() else {
                continue;
            };

            first = Some(first.map_or(segment, |current| current.min(segment)));
        }

        let Some(first) = first else {
            return;
        };

        let Some(start) = self.segments.get(first).map(|segment| segment.start) else {
            return;
        };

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
            let Some(entry) = self.segments.get(segment) else {
                continue;
            };

            span.start = entry.start;
            span.gap = entry.gap;
        }
    }

    /// Recompute the display order and the line index.
    ///
    /// A card renders before the entry at its anchor, the transcript position
    /// where its call was dispatched. Entries without a card placement keep
    /// their commit position, and the reasoning and assistant streams follow
    /// everything else.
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

        // Reuse the buffers: this runs every frame, and a long transcript must
        // not allocate its whole index again for each draw.
        let mut segments = std::mem::take(&mut self.segments);
        let mut entry_segments = std::mem::take(&mut self.entry_segments);
        let mut live_segments = std::mem::take(&mut self.live_segments);
        let mut live_start = vec![0; self.live_spans.len()];
        let mut live_gap = vec![false; self.live_spans.len()];

        segments.clear();
        entry_segments.clear();
        entry_segments.resize(entries, usize::MAX);
        live_segments.clear();
        live_segments.resize(self.live_spans.len(), usize::MAX);

        let mut total = 0;
        let mut any = false;
        let mut cursor = 0;

        for position in 0..=entries {
            while let Some((anchor, _, live, index)) = cards.get(cursor) {
                if *anchor != position {
                    break;
                }

                let rows = if *live {
                    self.live_spans[*index].rows
                } else {
                    self.entries[*index].lines.len()
                };
                let gap = any && rows > 0;
                let start = total;

                total += usize::from(gap) + rows;
                any |= rows > 0;

                let segment = segments.len();

                segments.push(Segment {
                    kind: if *live {
                        SegmentKind::Live(*index)
                    } else {
                        SegmentKind::Entry(*index)
                    },
                    start,
                    gap,
                    rows,
                });

                if *live {
                    live_segments[*index] = segment;
                    live_start[*index] = start;
                    live_gap[*index] = gap;
                } else {
                    entry_segments[*index] = segment;
                }

                cursor += 1;
            }

            if position < entries && view.transcript.entries[position].placement().is_none() {
                let rows = self.entries[position].lines.len();
                let gap = any && rows > 0;
                let start = total;

                total += usize::from(gap) + rows;
                any |= rows > 0;

                let segment = segments.len();

                segments.push(Segment {
                    kind: SegmentKind::Entry(position),
                    start,
                    gap,
                    rows,
                });
                entry_segments[position] = segment;
            }
        }

        for (index, span) in self.live_spans.iter().enumerate() {
            if span.placement.is_some() {
                continue;
            }

            let rows = span.rows;
            let gap = any && rows > 0;
            let start = total;

            total += usize::from(gap) + rows;
            any |= rows > 0;

            let segment = segments.len();

            segments.push(Segment {
                kind: SegmentKind::Live(index),
                start,
                gap,
                rows,
            });
            live_segments[index] = segment;
            live_start[index] = start;
            live_gap[index] = gap;
        }

        for (index, span) in self.live_spans.iter_mut().enumerate() {
            span.start = live_start[index];
            span.gap = live_gap[index];
        }

        self.segments = segments;
        self.entry_segments = entry_segments;
        self.live_segments = live_segments;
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
            _ => self.live_cache.get(key)?.lines.len(),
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

                Some((block.lines.get(offset)?.clone(), block.bands[offset]))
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
        })
    }

    /// Absolute line of one image cell row, after any card above it moved it.
    fn image_start(&self, placement: &ImagePlacement) -> Option<usize> {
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
        })
    }

    /// The line an anchor resolves to now, or `None` when its block is gone.
    fn line_of_anchor(&self, anchor: &Anchor) -> Option<usize> {
        let segment = match anchor {
            Anchor::Entry { index, .. } => self.segments.get(*self.entry_segments.get(*index)?)?,
            Anchor::Live { key, .. } => {
                let index = self.live_spans.iter().position(|span| &span.key == key)?;

                self.segments.get(*self.live_segments.get(index)?)?
            }
        };
        let offset = match anchor {
            Anchor::Entry { offset, .. } | Anchor::Live { offset, .. } => *offset,
        };

        Some(segment.content_start() + offset.min(segment.rows.saturating_sub(1)))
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
                .is_some_and(|block| block.bands[offset].is_some()),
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
            let chars = line
                .to_string()
                .chars()
                .filter(|character| !character.is_control())
                .skip(gutter)
                .collect::<Vec<_>>();
            let from = if index == start.line {
                start.column.saturating_sub(gutter)
            } else {
                0
            };
            let to = if index == end.line {
                end.column.saturating_sub(gutter)
            } else {
                chars.len()
            };
            let from = from.min(chars.len());
            let to = to.min(chars.len()).max(from);

            lines.push(
                chars[from..to]
                    .iter()
                    .collect::<String>()
                    .trim_end()
                    .to_owned(),
            );
        }

        lines.join("\n")
    }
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
fn build_entry_with_images(
    entry: &Entry,
    width: usize,
    theme: &Theme,
    show_reasoning: bool,
    expanded: bool,
    previews: &mut ImagePreviews,
) -> (EntryLayout, Vec<(usize, PreviewKey, u16, u16)>) {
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
            name,
            status,
            content,
            title,
            preview,
            duration,
            images,
            truncated,
            ..
        } => build_card(
            ToolLayout {
                name,
                status,
                content,
                title,
                preview,
                duration: *duration,
                images,
                width,
                theme,
                expanded,
                cache: None,
            },
            *truncated,
            previews,
        ),
        Entry::Info(text) => (notice_entry(text, "", "info", width, theme), Vec::new()),
        Entry::Notice {
            title,
            body,
            status,
        } => (notice_entry(title, body, status, width, theme), Vec::new()),
        Entry::Error(text) => (
            notice_entry(&format!("error: {text}"), "", "error", width, theme),
            Vec::new(),
        ),

        Entry::Plan { body, mode, .. } => (plan_entry(body, *mode, width, theme), Vec::new()),
        Entry::ModeChange { from, to } => (mode_change_entry(*from, *to, width, theme), Vec::new()),
        Entry::Startup { version } => (startup_entry(version, width, theme), Vec::new()),
        Entry::MemberCard { heading, body, .. } => {
            (member_card_entry(heading, body, width, theme), Vec::new())
        }
        Entry::Agent {
            id,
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
                    id,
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
    id: &'a str,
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
    let mut heading = format!(
        "Agent {} · {} · {}",
        card.id,
        card.role,
        card.status.as_str()
    );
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
    let failed = status == "error";
    let color = if failed { theme.error } else { theme.fg };
    let dim = Style::default().fg(theme.dim);
    let inner = width.saturating_sub(2).max(1);
    let mut title_rows = text_rows(title, inner, Style::default().fg(color));
    let mut header = title_rows.next().unwrap_or_default();
    header.spans.insert(
        0,
        Span::styled(
            if failed { "✗ " } else { "◆ " },
            Style::default().fg(if failed { theme.error } else { theme.accent }),
        ),
    );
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

struct ToolLayout<'a> {
    name: &'a str,
    status: &'a str,
    content: &'a str,
    title: &'a str,
    preview: &'a ToolPreview,
    duration: Option<Duration>,
    /// Images the call returned, rendered under the body.
    images: &'a [dx_core::content::ImageInput],
    width: usize,
    theme: &'a Theme,
    expanded: bool,
    /// Wrapping of a growing body, reused across frames while the tool runs.
    cache: Option<&'a mut WrapCache>,
}

/// A tool card with the images its result carried.
///
/// The card body is built exactly as it would be alone; the image captions and
/// preview rows are appended to the same entry so a returned screenshot stays
/// attached to the call that read it.
fn build_card(
    layout: ToolLayout<'_>,
    truncated: bool,
    previews: &mut ImagePreviews,
) -> (EntryLayout, Vec<(usize, PreviewKey, u16, u16)>) {
    let images = layout.images;
    let width = layout.width;
    let theme = layout.theme;
    let show_images = layout.expanded || tool_failed(layout.status, layout.content);
    let mut card = tool_entry(layout, truncated, tool_glyph("running"));
    if images.is_empty() || !show_images {
        return (card, Vec::new());
    }

    let (block, placements) = images_layout(images, width, theme, previews);
    let offset = card.lines.len();

    card.lines.extend(block.lines);
    card.bands.extend(block.bands);

    let placements = placements
        .into_iter()
        .map(|(at, key, columns, rows)| (offset + at, key, columns, rows))
        .collect();

    (card, placements)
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

fn tool_failed(status: &str, content: &str) -> bool {
    !matches!(status, "ok" | "running") || content_reports_failure(status, content)
}

#[cfg(test)]
fn build_tool(layout: ToolLayout<'_>) -> EntryLayout {
    tool_entry(layout, false, tool_glyph("running"))
}

fn tool_entry(layout: ToolLayout<'_>, truncated: bool, spinner: &str) -> EntryLayout {
    let ToolLayout {
        name,
        status,
        content,
        title,
        preview,
        duration,
        width,
        theme,
        expanded,
        cache,
        ..
    } = layout;
    let failed = tool_failed(status, content);
    let running = status == "running";
    let shell = matches!(name, "bash" | "process_output" | "process_stop");
    let mutation = match name {
        "write_file" => Some(("#", "Wrote", "Writing", "Write failed")),
        "edit_file" => Some(("←", "Edited", "Editing", "Edit failed")),
        "apply_patch" => Some(("◐", "Patched", "Patching", "Patch failed")),
        _ => None,
    };
    let block = shell || mutation.is_some();
    let dim = Style::default().fg(theme.dim);
    let label_style = Style::default().fg(if failed { theme.error } else { theme.fg });
    let (glyph, label) = if shell {
        (
            "$",
            if name == "bash" && !title.is_empty() {
                title.to_owned()
            } else {
                format!("{} {title}", friendly_tool_name(name))
                    .trim_end()
                    .to_owned()
            },
        )
    } else if let Some((symbol, success, in_progress, failure)) = mutation {
        let verb = if failed {
            failure
        } else if running {
            in_progress
        } else {
            success
        };

        (symbol, format!("{verb} {title}"))
    } else {
        (
            tool_glyph(status),
            format!("{} {title}", friendly_tool_name(name))
                .trim_end()
                .to_owned(),
        )
    };
    let glyph = if failed {
        "✗"
    } else if running {
        spinner
    } else {
        glyph
    };
    let glyph_style = if block && !failed && !running {
        dim
    } else {
        Style::default().fg(if failed {
            theme.error
        } else {
            tool_status_color(status, theme)
        })
    };
    let elapsed = duration.map_or_else(String::new, |duration| {
        format!(" · {}", format_tool_duration(duration))
    });
    let suffix = if running && !shell {
        " · running".to_owned()
    } else {
        elapsed
    };
    let label_width = width.saturating_sub(2).max(1);
    let label = if shell {
        label
    } else {
        elide(
            &label.split_whitespace().collect::<Vec<_>>().join(" "),
            label_width.saturating_sub(suffix.chars().count()).max(1),
        )
    };
    // Keep the command intact, including wrapped lines. Attach elapsed time to
    // the last header row, using a separate row only if it cannot fit there.
    let mut lines: Vec<_> = text_rows(&label, label_width, label_style)
        .map(indent_details)
        .collect();
    if lines.is_empty() {
        lines.push(Line::raw("  "));
    }
    lines[0].spans[0] = Span::styled(format!("{glyph} "), glyph_style);
    if !suffix.is_empty() {
        let last = lines.last_mut().expect("header row");
        if shell && last.width() + suffix.chars().count() > width {
            lines.push(Line::styled(suffix, dim));
        } else {
            last.spans.push(Span::styled(suffix, dim));
        }
    }
    let header_rows = lines.len();

    if block || expanded || failed {
        let body_width = if block { width } else { label_width };
        if !preview.is_empty() && preview.kind != PreviewKind::Audit {
            let mut body = preview_lines(preview, body_width, theme);
            if !expanded && !failed && body.len() > PREVIEW_COLLAPSED_LINES {
                let hidden = body.len() - PREVIEW_COLLAPSED_LINES;
                lines.push(Line::styled(format!("({hidden} earlier lines)"), dim));
                body.drain(..hidden);
            }
            lines.extend(body);
            if failed && !content.trim().is_empty() {
                lines.extend(text_rows(content, body_width, dim));
            }
        } else if !content.trim().is_empty() {
            let clean = shell.then(|| clean_shell_output(content)).flatten();
            let tail = if !expanded && !failed {
                if shell {
                    Some(COLLAPSED_TOOL_LINES)
                } else {
                    mutation.map(|_| PREVIEW_COLLAPSED_LINES)
                }
            } else {
                None
            };
            let cache = if clean.is_some() { None } else { cache };
            let content = clean.as_deref().unwrap_or(content);
            let (total, rows) = if let Some(cache) = cache {
                cache.set_width(body_width);
                cache.page(content, tail)
            } else {
                let ranges = visible_ranges(content, body_width);
                let total = ranges.len();
                let skip = tail.map_or(0, |tail| total.saturating_sub(tail));
                (total, ranges[skip..].to_vec())
            };
            let hidden = total.saturating_sub(rows.len());
            if hidden != 0 {
                lines.push(Line::styled(format!("({hidden} earlier lines)"), dim));
            }
            lines.extend(
                rows.into_iter()
                    .map(|(start, end)| Line::styled(content[start..end].to_owned(), dim)),
            );
        }
    }
    if truncated {
        lines.push(Line::styled("(capture truncated)", dim));
    }
    if preview.kind == PreviewKind::Audit && !preview.is_empty() {
        if expanded {
            lines.extend(preview_lines(preview, label_width, theme));
        } else {
            lines.extend(text_rows(
                "Nested calls · Ctrl-O to expand",
                label_width,
                dim,
            ));
        }
    }
    if block {
        let border = if failed {
            theme.error
        } else if running {
            theme.border_active
        } else {
            theme.border_subtle
        };
        let padded = lines.len() > header_rows;
        block_entry(lines, theme, border, padded)
    } else {
        for line in &mut lines[header_rows..] {
            line.spans.insert(0, Span::raw("  "));
        }
        part_entry(lines)
    }
}

/// Drop terminal escape sequences from captured text without interpreting them.
/// Ordinary output borrows the original buffer and retains incremental wraps.
fn clean_shell_output(content: &str) -> Option<String> {
    if !content.chars().any(|ch| ch.is_control() && ch != '\n') {
        return None;
    }

    let mut clean = String::with_capacity(content.len());
    let mut chars = content.chars().peekable();
    while let Some(ch) = chars.next() {
        let escape = if ch == '\x1b' {
            chars.next().unwrap_or_default()
        } else {
            ch
        };
        match (ch, escape) {
            ('\x1b', '[') | ('\u{9b}', _) => {
                while chars.peek().is_some_and(|ch| (' '..='?').contains(ch)) {
                    chars.next();
                }
                if chars.peek().is_some_and(|ch| ('@'..='~').contains(ch)) {
                    chars.next();
                }
            }
            ('\x1b', ']' | 'P' | 'X' | '^' | '_')
            | ('\u{9d}' | '\u{90}' | '\u{98}' | '\u{9e}' | '\u{9f}', _) => {
                while let Some(ch) = chars.next() {
                    if matches!(ch, '\x07' | '\u{9c}')
                        || ch == '\x1b' && chars.next_if_eq(&'\\').is_some()
                    {
                        break;
                    }
                }
            }
            ('\x1b', _) => {
                if (' '..='/').contains(&escape) {
                    while chars.peek().is_some_and(|ch| (' '..='/').contains(ch)) {
                        chars.next();
                    }
                    if chars.peek().is_some_and(|ch| ('0'..='~').contains(ch)) {
                        chars.next();
                    }
                }
            }
            ('\t', _) => clean.push_str("    "),
            ('\n', _) => clean.push(ch),
            _ if !ch.is_control() => clean.push(ch),
            _ => {}
        }
    }
    Some(clean)
}

/// Whether the expand toggle can change how this entry renders.
///
/// A card whose body cannot fill more than the collapsed window looks the same
fn expanded_affects(entry: &Entry) -> bool {
    matches!(entry, Entry::Agent { .. })
        || matches!(entry, Entry::Tool { status, content, preview, .. }
        if preview.kind == PreviewKind::Audit || (status == "ok" && !content_reports_failure(status, content)))
}

#[cfg(test)]
/// Whether `content` wraps to more than `limit` visible rows at `width`.
///
/// Counts rows exactly as [`visible_ranges`] would — trailing blank rows do not
/// count, interior ones do — and stops as soon as a visible row past the limit
/// settles the answer, so a megabyte of output costs nothing to test.
fn wraps_past(content: &str, width: usize, limit: usize) -> bool {
    let width = width.max(1);
    let mut row = 0;
    let mut column = 0;
    let mut blank = true;
    // Index of the last row carrying visible content; every row after it is
    // trimmed away, and an all-blank body still occupies one row.
    let mut last_visible: Option<usize> = None;

    for character in content.chars() {
        // A newline closes the row it terminates, and an over-long row closes
        // itself before the character that would have overflowed it. A newline
        // takes precedence: it is never part of the row it ends.
        if character == '\n' || column == width {
            if !blank {
                last_visible = Some(row);

                if row >= limit {
                    return true;
                }
            }

            row += 1;
            column = 0;
            blank = true;

            if character == '\n' {
                continue;
            }
        }

        blank &= character.is_whitespace();
        column += 1;
    }

    if !blank {
        last_visible = Some(row);
    }

    last_visible.map_or(1, |row| row + 1) > limit
}

/// Whether a tool-level success actually reports a failed command.
fn content_reports_failure(status: &str, content: &str) -> bool {
    if status != "ok" {
        return false;
    }

    let Some(first) = content.lines().next() else {
        return false;
    };
    let first = first.trim();

    if first.starts_with("[timed out")
        || first.starts_with("[cancelled")
        || first.starts_with("[terminated by signal")
    {
        return true;
    }

    if let Some(rest) = first.strip_prefix("[exit code ") {
        let code = rest.split(',').next().unwrap_or_default().trim();

        return code.parse::<i32>().is_ok_and(|code| code != 0);
    }

    false
}

fn preview_lines(preview: &ToolPreview, width: usize, theme: &Theme) -> Vec<Line<'static>> {
    match preview.kind {
        PreviewKind::Diff => diff_preview_lines(&preview.text, width, theme),
        PreviewKind::Code => crate::markdown::highlight_preview(
            &preview.text,
            preview.language.as_deref(),
            width,
            theme,
        )
        .into_iter()
        .map(Line::from)
        .collect(),
        PreviewKind::Audit => {
            text_rows(&preview.text, width, Style::default().fg(theme.dim)).collect()
        }
        PreviewKind::None => Vec::new(),
    }
}

fn diff_preview_lines(text: &str, width: usize, theme: &Theme) -> Vec<Line<'static>> {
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

fn tool_status_color(status: &str, theme: &Theme) -> Color {
    match status {
        "ok" => theme.success,
        "running" => theme.accent,
        "error" => theme.error,
        "denied" => theme.warning,
        "input required" => theme.accent,
        _ => theme.dim,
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
    let verb = crate::spinner::verb(turn.seed, crate::spinner::verb_bucket(elapsed));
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
        let view = state.view();

        self.sync(&view, width);
    }

    /// Sync against the member view on screen, the way the renderer does.
    pub(crate) fn sync_member(&mut self, state: &mut crate::state::AppState, width: usize) {
        let session_id = state.header.session_id.clone();
        let theme = state.theme;
        let show_reasoning = state.reasoning.show_reasoning;
        let Some(member) = state.member.as_mut() else {
            return;
        };

        let view = member.view(theme, show_reasoning, &session_id, 0);

        self.sync(&view, width);
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::time::Instant;

    use super::{
        COLLAPSED_TOOL_LINES, ToolLayout, TranscriptLayout, WrapCache, build_tool, busy_line,
        images_layout, visible_ranges, wrap_ranges,
    };
    use crate::state::ToolPreview;
    use crate::state::{AppState, BusyTurn, CardPlacement, Entry, Header, PostView, SwarmView};
    use dx_core::event::AgentEvent;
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

    #[test]
    fn wraps_long_text_at_the_requested_width() {
        assert_eq!(ranges("abcdef", 3), vec!["abc", "def"]);
        assert_eq!(ranges("ab\n\ncd", 4), vec!["ab", "", "cd"]);
    }

    #[test]
    fn a_card_body_ending_in_newline_adds_no_blank_rows() {
        let state = state(Vec::new());
        let theme = &state.theme;
        let base = "line one\nline two is longer than nothing";

        let expected = build_tool(ToolLayout {
            name: "bash",
            status: "ok",
            content: base,
            title: "cargo fmt",
            preview: &ToolPreview::default(),
            duration: None,
            images: &[],
            width: 40,
            theme,
            expanded: true,
            cache: None,
        });

        for body in [
            format!("{base}\n"),
            format!("{base}\n\n"),
            format!("{base}\n\n\n"),
        ] {
            for expanded in [true, false] {
                let built = build_tool(ToolLayout {
                    name: "bash",
                    status: "ok",
                    content: &body,
                    title: "cargo fmt",
                    preview: &ToolPreview::default(),
                    duration: None,
                    images: &[],
                    width: 40,
                    theme,
                    expanded,
                    cache: None,
                });

                assert_eq!(built.lines, expected.lines, "{body:?} expanded {expanded}");
                assert_eq!(built.bands, expected.bands, "{body:?} expanded {expanded}");
            }

            // The cached card must agree with the uncached one.
            let mut cache = WrapCache::new(39);
            let cached = build_tool(ToolLayout {
                name: "bash",
                status: "ok",
                content: &body,
                title: "cargo fmt",
                preview: &ToolPreview::default(),
                duration: None,
                images: &[],
                width: 40,
                theme,
                expanded: true,
                cache: Some(&mut cache),
            });

            assert_eq!(cached.lines, expected.lines, "{body:?} cached");
        }

        // The same rule covers plain rows: an info line ending in a newline is
        // one row, not two.
        let plain = |text: &str| super::notice_entry(text, "", "info", 40, theme);
        let whole = plain("restored 3 entries");

        assert_eq!(plain("restored 3 entries\n").lines, whole.lines);
        assert_eq!(plain("restored 3 entries\n\n").bands, whole.bands);
    }

    #[test]
    fn interior_blank_rows_inside_tool_output_are_kept() {
        let state = state(Vec::new());
        let built = build_tool(ToolLayout {
            name: "bash",
            status: "ok",
            content: "first paragraph\n\nsecond paragraph\n",
            title: "",
            preview: &ToolPreview::default(),
            duration: None,
            images: &[],
            width: 40,
            theme: &state.theme,
            expanded: true,
            cache: None,
        });
        let text = built
            .lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(text.contains("first paragraph"), "{text}");
        assert!(text.contains("second paragraph"), "{text}");
        // Padded block: header, first paragraph, separator, second paragraph.
        assert_eq!(built.lines.len(), 6, "{text}");
        assert!(
            built.lines[3].to_string().trim() == "┃",
            "the paragraph separator was dropped: {text}"
        );
    }

    #[test]
    fn the_collapse_marker_counts_the_rows_actually_hidden() {
        let state = state(Vec::new());
        let body =
            "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\n\n\n";
        let built = build_tool(ToolLayout {
            name: "bash",
            status: "ok",
            content: body,
            title: "",
            preview: &ToolPreview::default(),
            duration: None,
            images: &[],
            width: 40,
            theme: &state.theme,
            expanded: false,
            cache: None,
        });
        let expanded = build_tool(ToolLayout {
            name: "bash",
            status: "ok",
            content: body,
            title: "",
            preview: &ToolPreview::default(),
            duration: None,
            images: &[],
            width: 40,
            theme: &state.theme,
            expanded: true,
            cache: None,
        });
        let marker = built.lines[2].to_string();
        let hidden = marker
            .split_once('(')
            .and_then(|(_, rest)| rest.split_once(' '))
            .and_then(|(count, _)| count.parse::<usize>().ok())
            .unwrap_or_else(|| panic!("a collapse marker: {marker}"));

        // Header + marker + the collapsed window; the two trailing newlines
        // are rows nobody can see and must not be counted as hidden.
        assert_eq!(built.lines.len(), 4 + COLLAPSED_TOOL_LINES, "{marker}");
        assert_eq!(expanded.lines.len(), 3 + 12, "the padding rows are kept");
        assert_eq!(hidden, 12 - COLLAPSED_TOOL_LINES, "{marker}");
        assert_eq!(hidden + COLLAPSED_TOOL_LINES, expanded.lines.len() - 3);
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
    fn the_wraps_past_count_agrees_with_the_rows_a_card_draws() {
        // `wraps_past` decides whether ctrl-o can change a card, and
        // `visible_ranges` decides what it draws; disagreement leaves a card
        // behind a marker it never honours, or rebuilds it for nothing.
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
            for width in [1, 3, 5, 10] {
                let rows = visible_ranges(text, width).len();

                for limit in 0..8 {
                    assert_eq!(
                        super::wraps_past(text, width, limit),
                        rows > limit,
                        "{text:?} w{width} limit {limit}: {rows} rows"
                    );
                }
            }
        }
    }

    #[test]
    fn a_running_tool_card_built_incrementally_matches_a_fresh_build() {
        let state = state(Vec::new());
        let body = "line one\nline two is longer than the card width\n\r\nsecond para\n                    héllo wörld with a wide tail\n";

        for width in [20, 41] {
            for expanded in [false, true] {
                let expected = build_tool(ToolLayout {
                    name: "bash",
                    status: "running",
                    content: body,
                    title: "",
                    preview: &ToolPreview::default(),
                    duration: None,
                    images: &[],
                    width,
                    theme: &state.theme,
                    expanded,
                    cache: None,
                });
                let mut cache = WrapCache::default();
                let mut built = None;

                for end in 1..=body.len() {
                    if !body.is_char_boundary(end) {
                        continue;
                    }

                    built = Some(build_tool(ToolLayout {
                        name: "bash",
                        status: "running",
                        content: &body[..end],
                        title: "",
                        preview: &ToolPreview::default(),
                        duration: None,
                        images: &[],
                        width,
                        theme: &state.theme,
                        expanded,
                        cache: Some(&mut cache),
                    }));
                }

                let built = built.expect("a built card");

                assert_eq!(built.lines, expected.lines, "w{width} expanded {expanded}");
                assert_eq!(built.bands, expected.bands, "w{width} expanded {expanded}");
                assert_eq!(built.gutter, expected.gutter);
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
        assert!(restored[0].contains("restored"), "{restored:?}");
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
            let view = member.view(theme, show_reasoning, &session_id, spinner_phase);

            layout.sync(&view, width);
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
            }],

            usage: Vec::new(),
        });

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
            .draw(|frame| {
                super::render_transcript(frame, frame.area(), &mut state.view(), layout, false)
            })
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
                .any(|line| line.contains("Agent a2 · worker · sleeping · /agents")),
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

        assert!(text.contains("✓ Read src/lib.rs"), "{text}");
        assert!(!text.contains("line 1\n"), "{text}");
        assert!(!text.contains("line 10"), "{text}");
        assert_eq!(layout.total_lines(), 1);

        state.toggle_expanded();
        layout.sync_root(&mut state, 40);

        assert_eq!(layout.total_lines(), 1 + 10);
        assert!(plain(&layout).join("\n").contains("line 1"));
    }

    #[test]
    fn a_skill_card_collapses_and_expands() {
        let body = (1..=10)
            .map(|line| format!("line {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        let entry = Entry::Tool {
            call_id: "skill:review".to_owned(),
            name: "skill".to_owned(),
            status: "ok".to_owned(),
            content: body,
            truncated: false,
            title: "review".to_owned(),
            preview: ToolPreview::default(),
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
        };
        let mut state = state(vec![entry]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 40);

        let text = plain(&layout).join("\n");

        assert!(text.contains("✓ Skill review"), "{text}");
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
        });

        layout.sync_root(&mut state, 60);

        let header = plain(&layout).remove(0);

        // `friendly_tool_name` already spells out `Exa · web_search_exa`; the
        // title must not repeat the server's own tool name after it.
        assert!(header.contains("Exa · web_search_exa"), "{header}");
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
        let body = "**swarm `audit` finished** · 12 posts · $0.42 of $5\n\n\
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

        assert!(line_with("finished").contains("$0.42"), "{rendered:#?}");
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
        }]);
        let mut layout = TranscriptLayout::default();

        // Wide enough that the collapse marker is not itself elided, so the
        // assertions below are about the card, not about the marker's width.
        layout.sync_root(&mut state, 80);

        let collapsed = plain(&layout).join("\n");

        assert!(collapsed.contains("Exa"), "{collapsed}");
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
            ("apply_patch", "Patched", "Patch failed"),
        ] {
            for (status, verb) in [("ok", success), ("error", failure)] {
                let mut entry = tool("details", status);
                if let Entry::Tool { name: field, .. } = &mut entry {
                    *field = name.to_owned();
                }
                let mut state = state(vec![entry]);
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
                super::render_transcript(frame, frame.area(), &mut state.view(), &mut layout, false)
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

    fn patch(body: &str) -> Entry {
        Entry::Tool {
            call_id: "call-1".to_owned(),
            name: "apply_patch".to_owned(),
            status: "ok".to_owned(),
            content: "applied patch to 1 file(s): src/lib.rs (12 bytes)".to_owned(),
            truncated: false,
            title: String::new(),
            preview: ToolPreview {
                text: body.to_owned(),
                kind: crate::state::PreviewKind::Diff,
                language: None,
            },
            duration: None,
            placement: CardPlacement::default(),
            images: Vec::new(),
        }
    }

    #[test]
    fn patch_previews_show_the_last_eight_rows_until_expanded() {
        let body = std::iter::once("@@ -1,3 +1,3 @@".to_owned())
            .chain((1..=12).map(|line| format!(" context {line}")))
            .collect::<Vec<_>>()
            .join("\n");
        let mut state = state(vec![patch(&body)]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 80);

        let text = plain(&layout).join("\n");

        assert!(text.contains("◐ Patched"), "{text}");
        assert!(text.contains("(5 earlier lines)"), "{text}");
        assert!(text.contains("context 12"), "{text}");
        assert!(!text.contains("context 4"), "{text}");

        state.toggle_expanded();
        layout.sync_root(&mut state, 80);

        assert!(plain(&layout).join("\n").contains("context 4"));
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

        assert!(lines[1].starts_with("  ┃  $ cargo"), "{lines:#?}");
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
        }]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 60);

        let text = plain(&layout).join("\n");

        assert!(text.contains('✗'), "{text}");
        assert!(text.contains("error line 1"), "{text}");
        assert!(text.contains("error line 12"), "{text}");
        assert!(!text.contains("earlier lines"), "{text}");
        assert_eq!(
            layout.total_lines(),
            16,
            "padded header plus every error line"
        );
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
        }]);
        let mut layout = TranscriptLayout::default();

        layout.sync_root(&mut state, 60);

        assert!(plain(&layout).join("\n").contains('✗'));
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
                "{} cargo test",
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
        });
        layout.sync_root(&mut state, 60);

        let finished = plain(&layout).join("\n");

        assert!(!finished.contains('…'), "{finished}");
        assert!(finished.contains("$ cargo test"), "{finished}");
        assert!(
            finished
                .lines()
                .any(|line| line.strip_prefix("  ┃  ") == Some("ok")),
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
            });
        }

        layout.sync_root(&mut state, 65);
        let collapsed = plain(&layout).join("\n");
        assert_eq!(state.transcript.entries.len(), 1);
        assert!(
            collapsed.contains("worker stopped") && !collapsed.contains("audit.txt"),
            "{collapsed}"
        );
        state.toggle_expanded();
        layout.sync_root(&mut state, 65);
        let expanded = plain(&layout).join("\n");
        assert!(
            expanded.contains("read_file: ok") && expanded.contains("audit.txt"),
            "{expanded}"
        );
        assert!(
            expanded.contains("nested") && !expanded.contains('\x1b'),
            "{expanded}"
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
        });
        state.apply_event(dx_core::event::AgentEvent::TextCompleted {
            text: "LATER-TEXT".to_owned(),
        });

        layout.sync_root(&mut state, 60);

        let text = plain(&layout).join("\n");
        let card = text.find("make · process-1").expect("the live card");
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
        let mut state = state(vec![patch("@@ -1 +1 @@\n-removed\n+added")]);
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
}
