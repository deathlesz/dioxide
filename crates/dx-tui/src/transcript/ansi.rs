//! Safe incremental ANSI SGR parsing for captured process output.
//!
//! Only colors and basic text attributes survive: cursor motion, clipboard
//! writes, OSC/DCS strings and every other control sequence are consumed and
//! dropped. The parser keeps its state across chunks, so an escape split over
//! two progress updates cannot leak into the rendered text or become a raw
//! control sequence.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use super::super::ui::character_width;
use crate::state::RowKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Ground,
    Escape,
    EscapeIntermediate,
    Csi,
    CsiOverflow,
    Osc,
    OscEscape,
    Dcs,
    DcsEscape,
    StringOsc,
    StringOscEscape,
}

#[derive(Debug)]
struct AnsiParser {
    state: State,
    csi: String,
    style: Style,
    base: Style,
}

impl AnsiParser {
    fn new(base: Style) -> Self {
        Self {
            state: State::Ground,
            csi: String::new(),
            style: base,
            base,
        }
    }

    fn reset(&mut self, base: Style) {
        self.state = State::Ground;
        self.csi.clear();
        self.base = base;
        self.style = base;
    }

    fn abort_and_reset_style(&mut self) {
        self.state = State::Ground;
        self.csi.clear();
        self.style = self.base;
    }

    fn feed(&mut self, character: char, emit: &mut impl FnMut(char, Style)) {
        if character == '\u{1b}' {
            match self.state {
                State::Osc => {
                    self.state = State::OscEscape;
                    return;
                }
                State::Dcs => {
                    self.state = State::DcsEscape;
                    return;
                }
                State::StringOsc => {
                    self.state = State::StringOscEscape;
                    return;
                }
                _ => {
                    self.state = State::Escape;
                    self.csi.clear();
                    return;
                }
            }
        }

        match self.state {
            State::Ground => self.ground(character, emit),
            State::Escape => self.escape(character),
            State::EscapeIntermediate => {
                if ('0'..='~').contains(&character) {
                    self.state = State::Ground;
                }
            }
            State::Csi => self.csi(character, emit),
            State::CsiOverflow => {
                if ('@'..='~').contains(&character) {
                    self.state = State::Ground;
                }
            }
            State::Osc | State::Dcs | State::StringOsc => {
                if character == '\x07' || character == '\u{9c}' {
                    self.state = State::Ground;
                }
            }
            State::OscEscape | State::DcsEscape | State::StringOscEscape => {
                if character == '\\' || character == '\x07' || character == '\u{9c}' {
                    self.state = State::Ground;
                }
            }
        }
    }

    fn ground(&mut self, character: char, emit: &mut impl FnMut(char, Style)) {
        match character {
            '\u{9b}' => {
                self.state = State::Csi;
                self.csi.clear();
            }
            '\u{9d}' => self.state = State::Osc,
            '\u{90}' => self.state = State::Dcs,
            '\u{98}' | '\u{9e}' | '\u{9f}' => self.state = State::StringOsc,
            '\n' => emit('\n', self.style),
            '\t' => {
                for _ in 0..4 {
                    emit(' ', self.style);
                }
            }
            '\r' => {}
            other if other.is_control() => {}
            other => emit(other, self.style),
        }
    }

    fn escape(&mut self, character: char) {
        match character {
            '[' => {
                self.state = State::Csi;
                self.csi.clear();
            }
            ']' => self.state = State::Osc,
            'P' => self.state = State::Dcs,
            'X' | '^' | '_' => self.state = State::StringOsc,
            '\\' => self.state = State::Ground,
            ' '..='/' => self.state = State::EscapeIntermediate,
            '\n' | '\r' => {
                self.state = State::Ground;
            }
            other if other.is_control() => {
                self.state = State::Ground;
            }
            _ => self.state = State::Ground,
        }
    }

    fn csi(&mut self, character: char, emit: &mut impl FnMut(char, Style)) {
        match character {
            '0'..='9' | ';' | ':' => {
                if self.csi.len() >= 64 {
                    self.state = State::CsiOverflow;
                } else {
                    self.csi.push(character);
                }
            }
            ' '..='?' => {
                // Parameter/intermediate bytes; SGR has no intermediates.
                if self.csi.len() >= 64 {
                    self.state = State::CsiOverflow;
                } else {
                    self.csi.push(character);
                }
            }
            '@'..='~' => {
                let params = std::mem::take(&mut self.csi);
                self.state = State::Ground;
                if character == 'm' {
                    self.apply_sgr(&params);
                }
            }
            '\n' => {
                // An interrupted sequence cannot extend across a line.
                self.state = State::Ground;
                self.csi.clear();
                emit('\n', self.style);
            }
            other if other.is_control() => {
                self.state = State::Ground;
                self.csi.clear();
            }
            _ => {
                self.state = State::CsiOverflow;
            }
        }
    }

    fn apply_sgr(&mut self, params: &str) {
        if params.is_empty() {
            self.style = self.base;

            return;
        }

        let mut parsed = Vec::new();
        for part in params.split(';') {
            if part.is_empty() {
                parsed.push(0u16);
                continue;
            }

            let Ok(value) = part.parse::<u16>() else {
                // Malformed SGR is discarded instead of partially applied.
                return;
            };
            parsed.push(value);
        }

        let mut index = 0;
        while index < parsed.len() {
            let code = parsed[index];
            match code {
                0 => self.style = self.base,
                1 => self.style = self.style.add_modifier(Modifier::BOLD),
                2 => self.style = self.style.add_modifier(Modifier::DIM),
                3 => self.style = self.style.add_modifier(Modifier::ITALIC),
                4 => self.style = self.style.add_modifier(Modifier::UNDERLINED),
                7 => self.style = self.style.add_modifier(Modifier::REVERSED),
                22 => {
                    self.style = self.style.remove_modifier(Modifier::BOLD | Modifier::DIM);
                }
                23 => self.style = self.style.remove_modifier(Modifier::ITALIC),
                24 => self.style = self.style.remove_modifier(Modifier::UNDERLINED),
                27 => self.style = self.style.remove_modifier(Modifier::REVERSED),
                30..=37 => self.style = self.style.fg(named_color(code - 30)),
                39 => self.style = self.style.fg(self.base.fg.unwrap_or(Color::Reset)),
                40..=47 => self.style = self.style.bg(named_color(code - 40)),
                49 => self.style = self.style.bg(self.base.bg.unwrap_or(Color::Reset)),
                90..=97 => self.style = self.style.fg(bright_color(code - 90)),
                100..=107 => self.style = self.style.bg(bright_color(code - 100)),
                38 | 48 => {
                    let foreground = code == 38;
                    let Some(next) = parsed.get(index + 1).copied() else {
                        return;
                    };
                    match next {
                        5 => {
                            let Some(value) = parsed.get(index + 2).copied() else {
                                return;
                            };
                            let color = Color::Indexed(value.min(255) as u8);
                            self.style = if foreground {
                                self.style.fg(color)
                            } else {
                                self.style.bg(color)
                            };
                            index += 2;
                        }
                        2 => {
                            let (Some(red), Some(green), Some(blue)) = (
                                parsed.get(index + 2).copied(),
                                parsed.get(index + 3).copied(),
                                parsed.get(index + 4).copied(),
                            ) else {
                                return;
                            };
                            let color = Color::Rgb(
                                red.min(255) as u8,
                                green.min(255) as u8,
                                blue.min(255) as u8,
                            );
                            self.style = if foreground {
                                self.style.fg(color)
                            } else {
                                self.style.bg(color)
                            };
                            index += 4;
                        }
                        _ => return,
                    }
                }
                _ => {}
            }
            index += 1;
        }
    }
}

fn named_color(index: u16) -> Color {
    match index {
        0 => Color::Black,
        1 => Color::Red,
        2 => Color::Green,
        3 => Color::Yellow,
        4 => Color::Blue,
        5 => Color::Magenta,
        6 => Color::Cyan,
        _ => Color::Gray,
    }
}

fn bright_color(index: u16) -> Color {
    match index {
        0 => Color::DarkGray,
        1 => Color::LightRed,
        2 => Color::LightGreen,
        3 => Color::LightYellow,
        4 => Color::LightBlue,
        5 => Color::LightMagenta,
        6 => Color::LightCyan,
        _ => Color::White,
    }
}

#[derive(Debug, Default)]
struct StyledLine {
    segments: Vec<(String, Style)>,
}

impl StyledLine {
    fn push(&mut self, character: char, style: Style) {
        if let Some((text, current)) = self.segments.last_mut()
            && *current == style
        {
            text.push(character);

            return;
        }

        self.segments.push((character.to_string(), style));
    }
}

/// Incremental parsed form and wrapped rows of one captured output stream.
#[derive(Debug)]
pub(crate) struct AnsiCache {
    source: String,
    parser: AnsiParser,
    base_style: Style,
    width: usize,
    truncated: bool,
    lines: Vec<StyledLine>,
    wrapped: Vec<Line<'static>>,
    wrap_starts: Vec<usize>,
    owner: Option<RowKey>,
    last_used: u64,
}

impl Default for AnsiCache {
    fn default() -> Self {
        let base = Style::default();
        Self {
            source: String::new(),
            parser: AnsiParser::new(base),
            base_style: base,
            width: 0,
            truncated: false,
            lines: Vec::new(),
            wrapped: Vec::new(),
            wrap_starts: Vec::new(),
            owner: None,
            last_used: 0,
        }
    }
}

impl AnsiCache {
    /// Parse and wrap `content`, returning visible rows with safe styled spans.
    pub(crate) fn render(
        &mut self,
        content: &str,
        truncated: bool,
        width: usize,
        base_style: Style,
    ) -> Vec<Line<'static>> {
        self.sync(content, truncated, width, base_style);

        self.visible_rows().to_vec()
    }

    /// Parse and wrap `content` for a cache entry owned by `owner`.
    pub(crate) fn render_for(
        &mut self,
        owner: &RowKey,
        tick: u64,
        content: &str,
        truncated: bool,
        width: usize,
        base_style: Style,
    ) -> Vec<Line<'static>> {
        self.prepare(owner, tick);
        self.render(content, truncated, width, base_style)
    }

    fn prepare(&mut self, owner: &RowKey, tick: u64) {
        if self.owner.is_none() {
            self.owner = Some(owner.clone());
        }
        self.last_used = tick;
    }

    /// Visible wrapped rows, excluding trailing blank rows.
    pub(crate) fn visible_rows(&self) -> &[Line<'static>] {
        let end = self
            .wrapped
            .iter()
            .rposition(|line| !line.spans.iter().all(|span| span.content.trim().is_empty()))
            .map_or(0, |index| index + 1);

        &self.wrapped[..end]
    }

    pub(crate) fn owner(&self) -> Option<&RowKey> {
        self.owner.as_ref()
    }

    pub(crate) fn last_used(&self) -> u64 {
        self.last_used
    }

    /// Estimated heap footprint of the source, parsed lines and wrapped spans.
    pub(crate) fn estimated_bytes(&self) -> usize {
        let styled = self
            .lines
            .iter()
            .map(|line| {
                line.segments
                    .iter()
                    .map(|(text, _)| text.len() + std::mem::size_of::<(String, Style)>())
                    .sum::<usize>()
                    + std::mem::size_of::<Vec<(String, Style)>>()
            })
            .sum::<usize>();
        let wrapped = self
            .wrapped
            .iter()
            .map(|line| {
                line.spans
                    .iter()
                    .map(|span| span.content.len() + std::mem::size_of::<Span<'static>>())
                    .sum::<usize>()
                    + std::mem::size_of::<Vec<Span<'static>>>()
            })
            .sum::<usize>();

        self.source.len()
            + styled
            + wrapped
            + self.wrap_starts.len() * std::mem::size_of::<usize>()
            + self.parser.csi.capacity()
            + std::mem::size_of::<Self>()
    }

    fn sync(&mut self, content: &str, truncated: bool, width: usize, base_style: Style) {
        let width = width.max(1);
        let content_len = content.len();
        let same_len = content_len == self.source.len();
        let same_source = same_len && self.source == content;
        if self.width == width
            && self.base_style == base_style
            && self.truncated == truncated
            && same_source
        {
            return;
        }

        let base_changed = self.base_style != base_style;
        let width_changed = self.width != width;
        let replacement = !content.starts_with(&self.source);
        let truncation_restart =
            truncated && (self.truncated != truncated || content_len > self.source.len());

        if base_changed || replacement || truncation_restart {
            self.reset(base_style, width);
            self.feed_all(content, truncated);
            self.source.clear();
            self.source.push_str(content);
        } else {
            let appended = content.len().saturating_sub(self.source.len());
            if appended > 0 {
                let suffix_start = self.source.len();
                self.append(&content[suffix_start..]);
                self.source.push_str(&content[suffix_start..]);
            }
            if width_changed {
                self.rewrap_all(width);
            }
        }

        self.width = width;
        self.base_style = base_style;
        self.truncated = truncated;
    }

    fn reset(&mut self, base_style: Style, width: usize) {
        self.source.clear();
        self.parser.reset(base_style);
        self.base_style = base_style;
        self.width = width;
        self.truncated = false;
        self.lines.clear();
        self.wrapped.clear();
        self.wrap_starts.clear();
    }

    fn feed_all(&mut self, content: &str, truncated: bool) {
        self.lines.push(StyledLine::default());
        let mut parser = std::mem::replace(&mut self.parser, AnsiParser::new(self.base_style));
        let lines = &mut self.lines;
        parser.feed_each(content, &mut |character, style| match character {
            '\n' => lines.push(StyledLine::default()),
            other => {
                if let Some(line) = lines.last_mut() {
                    line.push(other, style);
                }
            }
        });
        if truncated {
            parser.abort_and_reset_style();
        }
        self.parser = parser;
        self.rewrap_all(self.width);
    }

    fn append(&mut self, suffix: &str) {
        let dirty = self.lines.len().saturating_sub(1);
        let mut parser = std::mem::replace(&mut self.parser, AnsiParser::new(self.base_style));
        let lines = &mut self.lines;
        if lines.is_empty() {
            lines.push(StyledLine::default());
        }
        parser.feed_each(suffix, &mut |character, style| match character {
            '\n' => lines.push(StyledLine::default()),
            other => {
                if let Some(line) = lines.last_mut() {
                    line.push(other, style);
                }
            }
        });
        self.parser = parser;
        // The dirty tail line and any newly appended lines are wrapped once,
        // after feeding the suffix.
        self.rewrap_from(dirty);
    }

    fn rewrap_all(&mut self, width: usize) {
        self.wrapped.clear();
        self.wrap_starts.clear();
        self.width = width;
        for line in &self.lines {
            self.wrap_starts.push(self.wrapped.len());
            self.wrapped.extend(wrap_styled(line, width));
        }
    }

    fn rewrap_from(&mut self, line_index: usize) {
        if self.wrap_starts.len() > line_index {
            let start = self.wrap_starts[line_index];
            self.wrapped.truncate(start);
            self.wrap_starts.truncate(line_index);
        } else {
            self.wrap_starts.clear();
            self.wrapped.clear();
        }
        for line in self.lines.iter().skip(self.wrap_starts.len()) {
            self.wrap_starts.push(self.wrapped.len());
            self.wrapped.extend(wrap_styled(line, self.width));
        }
    }
}

impl AnsiParser {
    fn feed_each(&mut self, text: &str, emit: &mut impl FnMut(char, Style)) {
        for character in text.chars() {
            self.feed(character, emit);
        }
    }
}

fn wrap_styled(line: &StyledLine, width: usize) -> Vec<Line<'static>> {
    let width = width.max(1);
    let mut rows = Vec::new();
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut column = 0usize;
    let mut has_content = false;

    for (text, style) in &line.segments {
        for character in text.chars() {
            let cells = character_width(character).min(width);
            if column + cells > width {
                rows.push(Line::from(std::mem::take(&mut spans)));
                column = 0;
            }
            if let Some(last) = spans.last_mut()
                && last.style == *style
            {
                last.content.to_mut().push(character);
            } else {
                spans.push(Span::styled(character.to_string(), *style));
            }
            column += cells;
            has_content = true;
        }
    }

    if has_content || spans.is_empty() {
        rows.push(Line::from(spans));
    }

    rows
}

/// Copy at most `max_bytes` of `text` with the same truncation note used by
/// tool output, without allocating a full copy of a large source string first.
pub(crate) fn bounded_text(text: &str, max_bytes: usize) -> (String, bool) {
    if text.len() <= max_bytes {
        return (text.to_owned(), false);
    }

    const NOTE: &str = "\n(truncated to fit the output limit)";
    let note = if max_bytes > NOTE.len() { NOTE } else { "" };
    let budget = max_bytes.saturating_sub(note.len());
    let mut cut = budget.min(text.len());

    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }

    let mut out = String::with_capacity(cut + note.len());
    out.push_str(&text[..cut]);
    out.push_str(note);

    (out, true)
}

/// Strip terminal control sequences and raw controls from display-safe text
/// that will be syntax-highlighted rather than parsed for colors.
pub(crate) fn display_safe(text: &str) -> String {
    let mut parser = AnsiParser::new(Style::default());
    let mut out = String::new();
    parser.feed_each(text, &mut |character, _style| {
        if character == '\n' {
            out.push('\n');
        } else if character.is_control() {
            out.push('�');
        } else {
            out.push(character);
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_chunks(chunks: &[&str], width: usize) -> Vec<Line<'static>> {
        let mut cache = AnsiCache::default();
        let mut source = String::new();
        let mut last = Vec::new();
        for chunk in chunks {
            source.push_str(chunk);
            last = cache.render(&source, false, width, Style::default());
        }
        last
    }

    fn text(lines: &[Line<'static>]) -> String {
        lines
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn split_sgr_and_reset_keep_color_but_no_controls() {
        let lines = render_chunks(&["\x1b[3", "2mgreen\x1b", "[0m plain"], 40);
        let rendered = text(&lines);

        assert_eq!(rendered, "green plain");
        assert!(
            lines[0]
                .spans
                .iter()
                .any(|span| span.content.contains("green") && span.style.fg == Some(Color::Green)),
            "{lines:?}"
        );
        assert!(
            lines[0]
                .spans
                .iter()
                .any(|span| span.content.contains("plain") && span.style.fg != Some(Color::Green)),
            "{lines:?}"
        );
        assert!(!rendered.chars().any(|character| character.is_control()));
    }

    #[test]
    fn hostile_controls_are_dropped_whole_and_across_chunks() {
        let chunks = [
            "a\x1b]52;c;Y2xpcA",
            "\x07b\x1bP1$rm",
            "\x1b\\c\x1b[2Jd\x1b[?25le\rf\x1b[31",
            ";999;1mg",
        ];
        let rendered = text(&render_chunks(&chunks, 40));

        assert_eq!(rendered, "abcdefg");
        assert!(!rendered.contains('\u{1b}'));
        assert!(!rendered.contains("Y2xpcA"));
    }

    #[test]
    fn invalid_csi_is_dropped_without_swallowing_following_text() {
        let rendered = text(&render_chunks(&["x\x1b[?1;2zy\x1b[12?mz"], 40));

        assert_eq!(rendered, "xyz");
    }

    #[test]
    fn carriage_returns_disappear_and_wide_characters_keep_width() {
        let rendered = render_chunks(&["你好\r\n世界"], 4);
        let lines = rendered
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>();

        assert_eq!(lines, vec!["你好", "世界"]);
    }

    #[test]
    fn replacement_and_truncation_invalidate_parser_state() {
        let mut cache = AnsiCache::default();
        let _ = cache.render("\x1b[32mgreen", false, 40, Style::default());
        let replaced = cache.render("plain", false, 40, Style::default());
        let joined = replaced
            .iter()
            .map(|line| line.to_string())
            .collect::<Vec<_>>()
            .join("\n");

        assert_eq!(joined, "plain");
        assert_eq!(replaced[0].spans[0].style.fg, None);

        // A CSI split across an upstream truncation boundary is reparsed
        // from the retained content instead of leaking the continuation.
        let mut truncated = AnsiCache::default();
        let first = truncated.render("a\x1b[3", true, 40, Style::default());
        assert_eq!(text(&first), "a");
        let second = truncated.render("a\x1b[31mred\x1b[0m", true, 40, Style::default());
        assert_eq!(text(&second), "ared");
        assert!(
            second[0]
                .spans
                .iter()
                .any(|span| { span.content.contains("red") && span.style.fg == Some(Color::Red) }),
            "{second:?}"
        );
        assert!(!text(&second).contains("1m"));
    }

    #[test]
    fn width_and_base_style_invalidate_cached_layout() {
        let mut cache = AnsiCache::default();
        let red = Style::default().fg(Color::Red);
        let blue = Style::default().fg(Color::Blue);

        let red_lines = cache.render("\x1b[0mplain", false, 3, red);
        assert_eq!(red_lines[0].spans[0].style.fg, Some(Color::Red));
        let blue_lines = cache.render("\x1b[0mplain", false, 3, blue);
        assert_eq!(blue_lines[0].spans[0].style.fg, Some(Color::Blue));

        let narrow = cache.render("abcdef", false, 3, blue);
        assert_eq!(
            narrow.iter().map(ToString::to_string).collect::<Vec<_>>(),
            vec!["abc", "def"]
        );
        let wide = cache.render("abcdef", false, 5, blue);
        assert_eq!(
            wide.iter().map(ToString::to_string).collect::<Vec<_>>(),
            vec!["abcde", "f"]
        );
    }

    #[test]
    fn append_extends_source_and_estimated_bytes() {
        let mut cache = AnsiCache::default();
        let owner = RowKey::Local(7);
        let first = cache.render_for(&owner, 1, "alpha", false, 10, Style::default());
        assert_eq!(cache.source, "alpha");
        assert_eq!(cache.owner(), Some(&owner));
        assert_eq!(cache.last_used(), 1);
        assert_eq!(text(&first), "alpha");
        let first_bytes = cache.estimated_bytes();

        let second = cache.render_for(&owner, 2, "alpha\nbeta", false, 10, Style::default());
        assert_eq!(cache.source, "alpha\nbeta");
        assert_eq!(cache.last_used(), 2);
        assert!(cache.estimated_bytes() > first_bytes);
        assert_eq!(text(&second), "alpha\nbeta");
        assert_eq!(cache.visible_rows(), second.as_slice());

        let replaced = cache.render_for(&owner, 3, "gamma", false, 10, Style::default());
        assert_eq!(cache.source, "gamma");
        assert_eq!(cache.last_used(), 3);
        assert_eq!(text(&replaced), "gamma");
    }

    #[test]
    fn append_matches_fresh_wrap_with_split_escapes_and_wide_rows() {
        let chunks = [
            "prefix line long enough to pass the boundary sample\n",
            "\x1b[3",
            "2mgreen",
            " text that wraps beyond the narrow width\n",
            "第二行 wide characters wrap too\n",
            "\x1b[0mplain tail",
        ];
        let full = chunks.concat();
        let mut cache = AnsiCache::default();
        let mut last = Vec::new();
        let mut source = String::new();
        for chunk in chunks {
            source.push_str(chunk);
            last = cache.render(&source, false, 9, Style::default());
        }
        let mut fresh = AnsiCache::default();
        let expected = fresh.render(&full, false, 9, Style::default());

        assert_eq!(last, expected);
        assert_eq!(cache.visible_rows(), last.as_slice());
        assert_eq!(cache.source, full);
        let joined = text(&last);
        let flattened = joined.replace('\n', "");
        assert!(flattened.contains("green text"), "{joined}");
        assert!(flattened.contains("第二行 wide"), "{joined}");
        assert!(flattened.contains("plain tail"), "{joined}");
        assert!(
            last.iter()
                .flat_map(|line| &line.spans)
                .any(|span| span.content.contains("green") && span.style.fg == Some(Color::Green)),
            "{last:?}"
        );
    }

    #[test]
    fn longer_replacement_diverging_before_the_boundary_resets_source() {
        let old = format!("{}{}", "A".repeat(40), "B".repeat(40));
        let new = format!("{}{}{}    ", "A".repeat(32), "C".repeat(8), "B".repeat(40));
        assert!(new.len() > old.len());
        assert_eq!(&old[..32], &new[..32]);
        assert_eq!(&old[64..80], &new[64..80]);
        assert_ne!(&old[32..48], &new[32..48]);

        let mut cache = AnsiCache::default();
        let _ = cache.render(&old, false, 100, Style::default());
        let replaced = cache.render(&new, false, 100, Style::default());
        let mut fresh = AnsiCache::default();
        let expected = fresh.render(&new, false, 100, Style::default());

        assert_eq!(replaced, expected);
        assert_eq!(cache.source, new);
        assert!(text(&replaced).contains("CCCCCCCC"));
        assert!(!text(&replaced).contains(&"A".repeat(40)));
    }

    #[test]
    fn longer_replacement_changing_unsampled_gaps_resets_from_fresh_content() {
        let old = format!("{}{}", "A".repeat(40), "B".repeat(40));
        let gap_replacement = format!(
            "{}{}{}{}tail",
            "A".repeat(40),
            "B".repeat(12),
            "C".repeat(8),
            "B".repeat(20)
        );
        let near_end_replacement = format!(
            "{}{}{}{}{}tail",
            "A".repeat(40),
            "B".repeat(20),
            "D".repeat(4),
            "B".repeat(16),
            ""
        );
        for (new, marker) in [
            (gap_replacement, "CCCCCCCC"),
            (near_end_replacement, "DDDD"),
        ] {
            assert!(new.len() > old.len());
            assert_eq!(&old[..16], &new[..16]);
            assert_eq!(&old[32..48], &new[32..48]);
            assert_eq!(&old[64..80], &new[64..80]);

            let mut cache = AnsiCache::default();
            let _ = cache.render(&old, false, 100, Style::default());
            let replaced = cache.render(&new, false, 100, Style::default());
            let mut fresh = AnsiCache::default();
            let expected = fresh.render(&new, false, 100, Style::default());

            assert_eq!(replaced, expected);
            assert_eq!(cache.source, new);
            assert!(text(&replaced).contains(marker));
            assert!(!text(&replaced).starts_with(&old));
        }
    }

    #[test]
    fn longer_final_result_replaces_previous_progress_without_stale_prefix() {
        let progress = "compiling crate one\nrunning 12 tests\n";
        let result = format!(
            "test result: ok. 12 passed; 0 failed\n{}",
            "detail line\n".repeat(3)
        );
        assert!(result.len() > progress.len());
        let mut cache = AnsiCache::default();
        let _ = cache.render(progress, false, 80, Style::default());
        let final_rows = cache.render(&result, false, 80, Style::default());
        let mut fresh = AnsiCache::default();
        let expected = fresh.render(&result, false, 80, Style::default());

        assert_eq!(final_rows, expected);
        assert_eq!(cache.source, result);
        let rendered = text(&final_rows);
        assert!(rendered.contains("12 passed"), "{rendered}");
        assert!(!rendered.contains("compiling crate one"), "{rendered}");
    }

    #[test]
    fn eight_bit_string_terminators_are_dropped_across_chunks() {
        let chunks = ["a\x1b]52;c;Y2xpcA", "\u{9c}b\x1bP1$rm", "\u{9c}c"];
        let rendered = text(&render_chunks(&chunks, 40));

        assert_eq!(rendered, "abc");
        assert!(!rendered.contains("Y2xpcA"));
        assert!(!rendered.contains("1$rm"));
    }
}
