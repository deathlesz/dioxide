//! One text buffer and one key table for every editable field.
//!
//! The composer, the model and session filters, the masked login prompt, and a
//! question's custom answer all edit through [`Editor`], so a key means the same
//! thing in each of them. The cursor is a character index, not a byte offset, so
//! multi-byte text moves one glyph at a time.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

/// Display cells one character consumes inside a wrap column of `width`.
///
/// The composer wraps drafts with this rule and maps the caret with it, so a
/// wrapped row's bounds and its rendering cannot drift apart.
pub(crate) fn wrap_cells(character: char, width: usize) -> usize {
    crate::ui::character_width(character).min(width.max(1))
}

/// Advance a hard-wrapped column by one character, returning whether the
/// character begins a new visual row.
pub(crate) fn wrap_advance(column: &mut usize, character: char, width: usize) -> bool {
    let width = width.max(1);
    let cells = wrap_cells(character, width);
    let wrapped = *column + cells > width;

    if wrapped {
        *column = 0;
    }

    *column += cells;

    wrapped
}

/// One editing command, independent of where the text is being edited.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Edit {
    Insert(char),
    Newline,
    Backspace,
    Delete,
    Left,
    Right,
    Up,
    Down,
    LineStart,
    LineEnd,
    KillToEnd,
    KillToStart,
    KillWordBack,
    Yank,
    WordLeft,
    WordRight,
}

/// Map a key event to an editing command, if it is one.
///
/// Modifier-carrying keys are matched before the plain text arm so `Alt-b`
/// moves by a word instead of typing `b`.
pub fn binding(key: &KeyEvent) -> Option<Edit> {
    let control = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);

    match key.code {
        KeyCode::Char('a') if control => Some(Edit::LineStart),
        KeyCode::Char('e') if control => Some(Edit::LineEnd),
        KeyCode::Char('b') if control => Some(Edit::Left),
        KeyCode::Char('f') if control => Some(Edit::Right),
        KeyCode::Char('p') if control => Some(Edit::Up),
        KeyCode::Char('n') if control => Some(Edit::Down),
        KeyCode::Char('k') if control => Some(Edit::KillToEnd),
        KeyCode::Char('u') if control => Some(Edit::KillToStart),
        KeyCode::Char('w') if control => Some(Edit::KillWordBack),
        KeyCode::Char('y') if control => Some(Edit::Yank),
        KeyCode::Char('h') if control => Some(Edit::Backspace),
        KeyCode::Char('d') if control => Some(Edit::Delete),
        KeyCode::Char('m') if control => Some(Edit::Newline),
        KeyCode::Char('b') if alt => Some(Edit::WordLeft),
        KeyCode::Char('f') if alt => Some(Edit::WordRight),
        KeyCode::Home => Some(Edit::LineStart),
        KeyCode::End => Some(Edit::LineEnd),
        KeyCode::Left => Some(Edit::Left),
        KeyCode::Right => Some(Edit::Right),
        KeyCode::Up => Some(Edit::Up),
        KeyCode::Down => Some(Edit::Down),
        KeyCode::Backspace => Some(Edit::Backspace),
        KeyCode::Delete => Some(Edit::Delete),
        KeyCode::Enter => Some(Edit::Newline),
        KeyCode::Char(character) if !control && !alt => Some(Edit::Insert(character)),
        _ => None,
    }
}

/// One inline pending image in a draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftAttachment {
    /// Stable identity of the stored image: its path, never a display label.
    pub id: String,
    /// Draft-local number shown as `[image #N]` and reused only while no
    /// token holds it.
    pub label: usize,
    /// Character range of the token in the displayed text.
    start: usize,
    end: usize,
}

impl DraftAttachment {
    pub(crate) fn char_range(&self) -> std::ops::Range<usize> {
        self.start..self.end
    }
}

/// A text buffer with a character cursor and one kill ring entry.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Editor {
    text: String,
    /// Character index of the cursor, `0..=text.chars().count()`.
    cursor: usize,
    /// Last killed text; `ctrl+y` inserts it again.
    kill: String,
    /// Pending image tokens, ordered by their position in `text`.
    attachments: Vec<DraftAttachment>,
    /// Stable identities removed by recent edits, drained by the owner so the
    /// driver can forget exactly those images.
    removed: Vec<String>,
}

impl Editor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_text(text: impl Into<String>) -> Self {
        let text = text.into();

        Self {
            cursor: text.chars().count(),
            text,
            kill: String::new(),
            attachments: Vec::new(),
            removed: Vec::new(),
        }
    }

    /// The displayed draft, including inline image tokens.
    ///
    /// This is what the composer draws. Command routing, history, and provider
    /// prompts read [`Editor::typed_text`] so a token never becomes literal
    /// prompt text.
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Whether two editors hold the same draft content and pending images,
    /// ignoring cursor, kill ring, and removal bookkeeping.
    pub(crate) fn same_draft(&self, other: &Self) -> bool {
        self.text == other.text && self.attachments == other.attachments
    }

    /// The typed text with every inline image token removed.
    pub fn typed_text(&self) -> String {
        let mut typed = String::with_capacity(self.text.len());
        let mut last = 0;
        let mut previous_end = 0;

        for token in &self.attachments {
            debug_assert!(
                token.start >= previous_end,
                "attachment ranges overlap at {previous_end}"
            );

            let start = self.byte(token.start);
            let end = self.byte(token.end);

            typed.push_str(&self.text[last..start]);
            last = end;
            previous_end = token.end;
        }

        typed.push_str(&self.text[last..]);

        typed
    }

    /// Pending image tokens in draft order.
    pub fn attachments(&self) -> &[DraftAttachment] {
        &self.attachments
    }

    /// Stable identities of the pending images, in draft order.
    pub fn attachment_ids(&self) -> Vec<String> {
        self.attachments
            .iter()
            .map(|token| token.id.clone())
            .collect()
    }

    /// Identities removed since the last call, oldest first.
    pub fn take_removed_attachments(&mut self) -> Vec<String> {
        std::mem::take(&mut self.removed)
    }

    /// Restore a refused submission without discarding intervening edits. Insert
    /// tokens by identity so their displayed numbers cannot collide.
    pub(crate) fn prepend_draft(&mut self, draft: Self) {
        // A cleared command keeps its pending images attached while the text is
        // gone. Restoring with no intervening typed text replaces that shell
        // with the saved draft so token positions and labels stay exact.
        if self.typed_text().is_empty()
            && self
                .attachments
                .iter()
                .all(|token| draft.attachments.iter().any(|saved| saved.id == token.id))
        {
            *self = draft;
            return;
        }

        // Preserved tokens from the cleared command are rebuilt by the draft;
        // removing them first prevents duplicate tokens and new [image #N]
        // numbers when new typed text exists beside them. These removals are
        // internal bookkeeping: the same identities are reinserted below and
        // must not reach the driver as AttachmentRemoved events.
        let preserved: Vec<String> = self
            .attachments
            .iter()
            .filter(|token| draft.attachments.iter().any(|saved| saved.id == token.id))
            .map(|token| token.id.clone())
            .collect();
        let recorded = self.removed.len();
        for id in preserved {
            self.remove_attachment(&id);
        }
        self.removed.truncate(recorded);

        self.set_cursor(0);
        let mut start = 0;
        for token in &draft.attachments {
            self.insert_str(&draft.text[start..draft.byte(token.start)]);
            self.insert_attachment(token.id.clone());
            start = draft.byte(token.end);
        }
        self.insert_str(&draft.text[start..]);
        self.insert('\n');
    }

    /// Insert one pending image token at the cursor and return its label.
    pub fn insert_attachment(&mut self, id: impl Into<String>) -> usize {
        self.set_cursor(self.cursor);

        let label = self
            .attachments
            .iter()
            .map(|token| token.label)
            .max()
            .unwrap_or(0)
            + 1;
        let literal = format!("[image #{label}]");
        let length = literal.chars().count();
        let start = self.cursor;
        let at = self.byte(start);

        self.text.insert_str(at, &literal);

        for token in &mut self.attachments {
            if token.start >= start {
                token.start += length;
                token.end += length;
            }
        }

        self.attachments.push(DraftAttachment {
            id: id.into(),
            label,
            start,
            end: start + length,
        });
        self.attachments.sort_by_key(|token| token.start);
        self.cursor += length;

        label
    }

    /// Remove a token by stable identity, leaving its backing image alone.
    ///
    /// The driver uses the same identity, so this is also how an
    /// `AttachmentRemoved` acknowledgement is applied.
    pub fn remove_attachment(&mut self, id: &str) -> bool {
        let Some(token) = self
            .attachments
            .iter()
            .find(|token| token.id == id)
            .cloned()
        else {
            return false;
        };

        let start = token.start;
        let end = token.end;
        let cursor = self.cursor;

        if !self.remove_range(start, end) {
            return false;
        }

        // Other tokens stay in the display text, so map the caret through the
        // removed token's own length rather than through all hidden literals.
        self.cursor = if cursor >= end {
            cursor - (end - start)
        } else if cursor > start {
            start
        } else {
            cursor
        };
        self.cursor = self.cursor.min(self.len());

        true
    }

    /// Drop every token while keeping the typed text.
    pub fn clear_attachments(&mut self) -> Vec<String> {
        let ids = self.attachment_ids();
        if self.attachments.is_empty() {
            return ids;
        }

        let cursor = self.typed_position(self.cursor);
        let mut remaining = String::with_capacity(self.text.len());
        let mut last = 0;

        for token in &self.attachments {
            let start = self.byte(token.start);
            let end = self.byte(token.end);

            remaining.push_str(&self.text[last..start]);
            last = end;
        }

        remaining.push_str(&self.text[last..]);
        self.text = remaining;
        self.attachments.clear();
        self.cursor = cursor.min(self.len());

        ids
    }

    /// Character index in the typed text corresponding to a display index.
    ///
    /// A display index inside a token maps to the position its removed literal
    /// would leave, so clearing or removing tokens keeps the caret on the same
    /// typed character even with several tokens.
    fn typed_position(&self, cursor: usize) -> usize {
        let mut hidden = 0;

        for token in &self.attachments {
            if token.end <= cursor {
                hidden += token.end - token.start;
            } else if token.start < cursor {
                return token.start - hidden;
            } else {
                break;
            }
        }

        cursor - hidden
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn len(&self) -> usize {
        self.text.chars().count()
    }

    /// Character index of the cursor.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    /// Move the cursor to a character index, clamped to the buffer.
    ///
    /// A position inside a token snaps to the nearer edge: editing commands
    /// never start inside one.
    pub fn set_cursor(&mut self, cursor: usize) {
        let mut cursor = cursor.min(self.len());

        if let Some(token) = self
            .attachments
            .iter()
            .find(|token| token.start < cursor && cursor < token.end)
        {
            cursor = if cursor - token.start <= token.end - cursor {
                token.start
            } else {
                token.end
            };
        }

        self.cursor = cursor;
    }

    /// Take the buffer contents, leaving it empty.
    pub fn take(&mut self) -> String {
        self.clear_attachments();
        self.cursor = 0;
        std::mem::take(&mut self.text)
    }

    /// Empty the draft and report every token it held.
    pub fn clear(&mut self) -> Vec<String> {
        let removed = self.clear_attachments();

        self.text.clear();
        self.cursor = 0;

        removed
    }

    /// Replace the typed text and place the cursor at the end.
    ///
    /// Pending images are not text, so a recall or completion keeps them,
    /// anchored at their typed offset clamped into the new text rather than
    /// dropping or duplicating them.
    pub fn set_text(&mut self, text: impl Into<String>) {
        let text = text.into();

        if self.attachments.is_empty() {
            self.text = text;
            self.cursor = self.len();

            return;
        }

        let total = text.chars().count();
        let mut anchors = Vec::with_capacity(self.attachments.len());
        let mut hidden = 0;

        for token in &self.attachments {
            let length = token.end - token.start;
            let anchor = token.start.saturating_sub(hidden).min(total);

            anchors.push((token.clone(), anchor));
            hidden += length;
        }

        let mut rebuilt = String::with_capacity(text.len());
        let mut attachments = Vec::with_capacity(anchors.len());
        let mut chars = text.chars();
        let mut typed_written = 0;
        let mut written = 0;

        for (mut token, anchor) in anchors {
            while typed_written < anchor {
                if let Some(character) = chars.next() {
                    rebuilt.push(character);
                    typed_written += 1;
                    written += 1;
                }
            }

            let start = written;
            let literal = format!("[image #{}]", token.label);
            let length = literal.chars().count();

            rebuilt.push_str(&literal);
            written += length;
            token.start = start;
            token.end = start + length;
            attachments.push(token);
        }

        rebuilt.extend(chars);
        self.cursor = rebuilt.chars().count();
        self.text = rebuilt;
        self.attachments = attachments;
    }

    /// Byte offset of a character index.
    fn byte(&self, chars: usize) -> usize {
        self.text
            .char_indices()
            .nth(chars)
            .map(|(offset, _)| offset)
            .unwrap_or(self.text.len())
    }

    pub fn insert(&mut self, character: char) {
        self.set_cursor(self.cursor);

        let at = self.byte(self.cursor);

        self.text.insert(at, character);
        self.shift_after_insert(1);
        self.cursor += 1;
    }

    pub fn insert_str(&mut self, text: &str) {
        self.set_cursor(self.cursor);

        let at = self.byte(self.cursor);
        let inserted = text.chars().count();

        self.text.insert_str(at, text);
        self.shift_after_insert(inserted);
        self.cursor += inserted;
    }

    fn shift_after_insert(&mut self, inserted: usize) {
        let at = self.cursor;

        for token in &mut self.attachments {
            if token.start >= at {
                token.start += inserted;
                token.end += inserted;
            }
        }
    }

    /// Remove the character before the cursor. Returns whether anything changed.
    ///
    /// Immediately after a token this removes the whole token, so backspace can
    /// never leave a partial label or a detached image.
    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }

        let range = self.expanded_range(self.cursor - 1, self.cursor);

        if !self.remove_range(range.0, range.1) {
            return false;
        }

        self.cursor = range.0;

        true
    }

    /// Remove the character at the cursor. Returns whether anything changed.
    pub fn delete(&mut self) -> bool {
        if self.cursor >= self.len() {
            return false;
        }

        let range = self.expanded_range(self.cursor, self.cursor + 1);

        if !self.remove_range(range.0, range.1) {
            return false;
        }

        self.cursor = range.0;

        true
    }

    pub fn left(&mut self) {
        if self.cursor == 0 {
            return;
        }

        let mut index = self.cursor - 1;

        if let Some(token) = self
            .attachments
            .iter()
            .find(|token| token.start <= index && index < token.end)
        {
            index = token.start;
        }

        self.cursor = index;
    }

    pub fn right(&mut self) {
        if let Some(token) = self
            .attachments
            .iter()
            .find(|token| token.start <= self.cursor && self.cursor < token.end)
        {
            self.cursor = token.end;

            return;
        }

        self.cursor = (self.cursor + 1).min(self.len());
    }

    /// Expand a character range to whole tokens wherever it touches one.
    fn expanded_range(&self, mut start: usize, mut end: usize) -> (usize, usize) {
        loop {
            let mut changed = false;

            for token in &self.attachments {
                if token.start < end && start < token.end {
                    let next = (start.min(token.start), end.max(token.end));

                    if next != (start, end) {
                        (start, end) = next;
                        changed = true;
                    }
                }
            }

            if !changed {
                return (start, end);
            }
        }
    }

    /// Delete a character range, recording every token it removes.
    ///
    /// The range must already cover whole tokens; every caller runs it through
    /// [`Editor::expanded_range`] first.
    fn remove_range(&mut self, start: usize, end: usize) -> bool {
        if start >= end {
            return false;
        }

        let from = self.byte(start);
        let to = self.byte(end);

        self.text.replace_range(from..to, "");

        let mut position = 0;

        while position < self.attachments.len() {
            let token = &self.attachments[position];

            if token.start >= start && token.end <= end {
                let id = token.id.clone();

                self.attachments.remove(position);
                self.removed.push(id);
            } else {
                if token.start >= end {
                    self.attachments[position].start -= end - start;
                    self.attachments[position].end -= end - start;
                }

                position += 1;
            }
        }

        true
    }

    /// Character range of the line containing `cursor`.
    ///
    /// Scans the text without collecting it: this runs on every cursor
    /// movement, and the composer can hold kilobytes of prompt.
    fn line_bounds(&self, cursor: usize) -> (usize, usize) {
        let mut start = 0;
        let mut index = 0;
        let mut end = None;

        for character in self.text.chars() {
            if character == '\n' {
                if index < cursor {
                    start = index + 1;
                } else {
                    end = Some(index);

                    break;
                }
            }

            index += 1;
        }

        (start, end.unwrap_or(index))
    }

    /// Character range of the visual wrapped row containing `cursor` at
    /// `width`.
    ///
    /// Newlines always start a new row. A logical line wider than `width`
    /// wraps at terminal cells with the composer's rule; the caret at the end
    /// of a line that fills its last row stays on that row, so Home moves to
    /// the start of the last wrapped row rather than a phantom column.
    fn wrapped_line_bounds(&self, cursor: usize, width: usize) -> (usize, usize) {
        let width = width.max(1);
        let (line_start, line_end) = self.line_bounds(cursor);
        let total = line_end - line_start;
        let relative_cursor = cursor.saturating_sub(line_start).min(total);
        let mut column = 0;
        let mut row_start = 0;
        let mut chars = self.text.chars().skip(line_start).take(total).peekable();

        for (index, character) in chars.by_ref().take(relative_cursor).enumerate() {
            if wrap_advance(&mut column, character, width) {
                row_start = index;
            }
        }

        if let Some(&next) = chars.peek() {
            let mut probe = column;

            if wrap_advance(&mut probe, next, width) {
                row_start = relative_cursor;
                column = 0;
            }
        }

        let row_end = chars
            .enumerate()
            .find_map(|(offset, character)| {
                wrap_advance(&mut column, character, width).then_some(relative_cursor + offset)
            })
            .unwrap_or(total);

        (line_start + row_start, line_start + row_end)
    }

    pub fn line_start(&mut self) {
        self.line_start_at(usize::MAX);
    }

    pub fn line_start_at(&mut self, width: usize) {
        let (start, _) = self.wrapped_line_bounds(self.cursor, width);

        self.set_cursor(start);
    }

    pub fn line_end(&mut self) {
        self.line_end_at(usize::MAX);
    }

    pub fn line_end_at(&mut self, width: usize) {
        let (_, end) = self.wrapped_line_bounds(self.cursor, width);

        self.set_cursor(end);
    }

    /// Column of the cursor within its line.
    fn column(&self) -> usize {
        let (start, _) = self.line_bounds(self.cursor);

        self.cursor - start
    }

    /// Move up one line, keeping the column where the line is long enough.
    pub fn move_up(&mut self) {
        let (start, _) = self.line_bounds(self.cursor);

        if start == 0 {
            return;
        }

        let previous_end = start - 1;
        let (previous_start, _) = self.line_bounds(previous_end);
        let column = self.column();

        self.set_cursor((previous_start + column).min(previous_end));
    }

    /// Move down one line, keeping the column where the line is long enough.
    pub fn move_down(&mut self) {
        let (_, end) = self.line_bounds(self.cursor);

        if end >= self.len() {
            return;
        }

        let next_start = end + 1;
        let (_, next_end) = self.line_bounds(next_start);
        let column = self.column();

        self.set_cursor((next_start + column).min(next_end));
    }

    /// Kill from the cursor to the end of the line. Returns whether the text
    /// changed.
    pub fn kill_to_end(&mut self) -> bool {
        let (_, end) = self.line_bounds(self.cursor);

        if end <= self.cursor {
            return false;
        }

        let range = self.expanded_range(self.cursor, end);
        let start = self.byte(range.0);
        let stop = self.byte(range.1);

        self.kill = self.text[start..stop].to_owned();
        self.remove_range(range.0, range.1);
        self.cursor = range.0;

        true
    }

    /// Kill from the start of the line to the cursor. Returns whether the text
    /// changed.
    pub fn kill_to_start(&mut self) -> bool {
        let (start, _) = self.line_bounds(self.cursor);

        if start >= self.cursor {
            return false;
        }

        let range = self.expanded_range(start, self.cursor);
        let from = self.byte(range.0);
        let to = self.byte(range.1);

        self.kill = self.text[from..to].to_owned();
        self.remove_range(range.0, range.1);
        self.cursor = range.0;

        true
    }

    /// Kill the word before the cursor, leaving the whitespace in front of it.
    /// Returns whether the text changed.
    pub fn kill_word_back(&mut self) -> bool {
        let chars = self.text.chars().collect::<Vec<_>>();
        let mut start = self.cursor;

        while start > 0 && chars[start - 1].is_whitespace() {
            start -= 1;
        }

        while start > 0 && !chars[start - 1].is_whitespace() {
            start -= 1;
        }

        if start == self.cursor {
            return false;
        }

        let range = self.expanded_range(start, self.cursor);
        let from = self.byte(range.0);
        let to = self.byte(range.1);

        self.kill = self.text[from..to].to_owned();
        self.remove_range(range.0, range.1);
        self.cursor = range.0;

        true
    }

    /// Insert the last killed text. Returns whether the text changed.
    pub fn yank(&mut self) -> bool {
        if self.kill.is_empty() {
            return false;
        }

        let kill = self.kill.clone();

        self.insert_str(&kill);

        true
    }

    pub fn word_left(&mut self) {
        let chars = self.text.chars().collect::<Vec<_>>();
        let mut index = self.cursor;

        while index > 0 && chars[index - 1].is_whitespace() {
            index -= 1;
        }

        while index > 0 && !chars[index - 1].is_whitespace() {
            index -= 1;
        }

        // A token is one word even though its literal contains a space. The
        // scan can stop inside it; land on its leading edge instead.
        if let Some(token) = self
            .attachments
            .iter()
            .find(|token| token.start < index && index < token.end)
        {
            index = token.start;
        }

        self.set_cursor(index);
    }

    pub fn word_right(&mut self) {
        let chars = self.text.chars().collect::<Vec<_>>();
        let mut index = self.cursor;

        while index < chars.len() && !chars[index].is_whitespace() {
            index += 1;
        }

        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }

        // Cross the whole token rather than stopping at the space inside its
        // literal.
        if let Some(token) = self
            .attachments
            .iter()
            .find(|token| token.start < index && index < token.end)
        {
            index = token.end;
        }

        self.set_cursor(index);
    }

    /// Apply one editing command. Returns whether the text changed.
    ///
    /// Each arm reports its own change, so no copy of the buffer is needed to
    /// compare against: a keystroke in a large prompt stays cheap.
    pub fn apply(&mut self, edit: Edit) -> bool {
        self.apply_with_width(edit, usize::MAX)
    }

    /// Apply one editing command with the composer's wrap width for line
    /// start and end.
    pub fn apply_with_width(&mut self, edit: Edit, width: usize) -> bool {
        match edit {
            Edit::Insert(character) => {
                self.insert(character);

                true
            }
            Edit::Newline => {
                self.insert('\n');

                true
            }
            Edit::Backspace => self.backspace(),
            Edit::Delete => self.delete(),
            Edit::Left => {
                self.left();

                false
            }
            Edit::Right => {
                self.right();

                false
            }
            Edit::Up => {
                self.move_up();

                false
            }
            Edit::Down => {
                self.move_down();

                false
            }
            Edit::LineStart => {
                self.line_start_at(width);

                false
            }
            Edit::LineEnd => {
                self.line_end_at(width);

                false
            }
            Edit::KillToEnd => self.kill_to_end(),
            Edit::KillToStart => self.kill_to_start(),
            Edit::KillWordBack => self.kill_word_back(),
            Edit::Yank => self.yank(),
            Edit::WordLeft => {
                self.word_left();

                false
            }
            Edit::WordRight => {
                self.word_right();

                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    use super::{Edit, Editor, binding};

    fn editor(text: &str) -> Editor {
        Editor::from_text(text)
    }

    fn key(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn insertion_and_deletion_follow_the_cursor() {
        let mut editor = editor("ac");

        editor.set_cursor(1);
        editor.insert('b');
        assert_eq!(editor.as_str(), "abc");
        assert_eq!(editor.cursor(), 2);

        editor.backspace();
        assert_eq!(editor.as_str(), "ac");
        assert_eq!(editor.cursor(), 1);

        editor.delete();
        assert_eq!(editor.as_str(), "a");
        assert_eq!(editor.cursor(), 1);
        assert!(!editor.delete());
    }

    #[test]
    fn line_motion_and_kills_share_one_buffer() {
        let mut editor = editor("alpha beta\nsecond");

        editor.set_cursor(5);
        editor.kill_to_end();
        assert_eq!(editor.as_str(), "alpha\nsecond");
        assert_eq!(editor.cursor(), 5);

        editor.yank();
        assert_eq!(editor.as_str(), "alpha beta\nsecond");

        editor.line_end();
        assert_eq!(editor.cursor(), 10);
        editor.kill_to_start();
        assert_eq!(editor.as_str(), "\nsecond");
        assert_eq!(editor.cursor(), 0);

        editor.set_text("one two");
        editor.kill_word_back();
        assert_eq!(editor.as_str(), "one ");
    }

    #[test]
    fn word_motion_stops_at_word_boundaries() {
        let mut editor = editor("one two three");

        editor.word_left();
        assert_eq!(editor.cursor(), 8);
        editor.word_left();
        assert_eq!(editor.cursor(), 4);

        editor.word_right();
        assert_eq!(editor.cursor(), 8, "the cursor stops after the whitespace");

        editor.set_cursor(0);
        editor.kill_word_back();
        assert_eq!(editor.as_str(), "one two three");
    }

    #[test]
    fn wrapped_line_motion_follows_the_visual_row_and_respects_newlines() {
        let long = "x".repeat(50);
        let cases = [(0, 0, 20), (20, 20, 40), (30, 20, 40), (50, 40, 50)];

        for (cursor, start, end) in cases {
            let mut editor = editor(&long);
            editor.set_cursor(cursor);
            editor.line_start_at(20);
            assert_eq!(editor.cursor(), start, "start at {cursor}");
            editor.set_cursor(cursor);
            editor.line_end_at(20);
            assert_eq!(editor.cursor(), end, "end at {cursor}");
        }

        // A row filled exactly ends at the same offset as the next row starts;
        // Home still reaches the start of that row rather than a phantom cell.
        let mut exact = editor("abcd");
        exact.line_start_at(4);
        assert_eq!(exact.cursor(), 0);
        exact.set_cursor(2);
        exact.line_end_at(4);
        assert_eq!(exact.cursor(), 4);

        // CJK glyphs wrap by terminal cells, not characters.
        let mut wide = editor("測試a");
        wide.set_cursor(1);
        wide.line_end_at(3);
        assert_eq!(wide.cursor(), 3);
        wide.set_cursor(1);
        wide.line_start_at(3);
        assert_eq!(wide.cursor(), 1);
        wide.set_cursor(2);
        wide.line_start_at(3);
        assert_eq!(wide.cursor(), 1);

        let mut mixed = editor("ab界c");
        mixed.line_start_at(3);
        assert_eq!(mixed.cursor(), 2);
        mixed.line_end_at(3);
        assert_eq!(mixed.cursor(), 4);

        // Real newlines keep separate rows and bounds.
        let mut multiline = editor("aaaa\nbbbbbbbbbb\ncccc");
        multiline.set_cursor(10);
        multiline.line_start_at(4);
        assert_eq!(multiline.cursor(), 9);
        multiline.set_cursor(10);
        multiline.line_end_at(4);
        assert_eq!(multiline.cursor(), 13);
        multiline.set_cursor(14);
        multiline.line_end_at(4);
        assert_eq!(multiline.cursor(), 15);
        multiline.set_cursor(17);
        multiline.line_start_at(4);
        assert_eq!(multiline.cursor(), 16);
    }

    #[test]
    fn vertical_motion_keeps_the_column_when_it_fits() {
        let mut editor = editor("abcdef\nxy\nabcdef");

        editor.set_cursor(4);

        editor.move_down();
        assert_eq!(editor.cursor(), 9, "clamped to the short line");
        editor.move_down();
        assert_eq!(editor.cursor(), 12, "the column is measured after clamping");
        editor.move_up();
        assert_eq!(editor.cursor(), 9);
    }

    #[test]
    fn replacing_text_keeps_separated_attachments_at_typed_offsets() {
        let mut draft = editor("é");
        draft.insert_attachment("one");
        draft.insert_str("界b");
        draft.insert_attachment("two");
        draft.insert_str("c");

        draft.set_text("界xyé");
        assert_eq!(draft.as_str(), "界[image #1]xy[image #2]é");
        assert_eq!(draft.typed_text(), "界xyé");
        draft.set_text("αβ");
        assert_eq!(draft.as_str(), "α[image #1]β[image #2]");
        assert_eq!(draft.typed_text(), "αβ");
    }

    #[test]
    fn composer_attachment_is_one_edit_and_never_provider_text() {
        let mut draft = editor("héllo wörld");
        draft.set_cursor(5);

        assert_eq!(draft.insert_attachment("/state/one.png"), 1);
        assert_eq!(draft.insert_attachment("/state/two.png"), 2);

        // The token is display projection only: provider text, command routing,
        // and history all read the typed text around it.
        assert_eq!(draft.as_str(), "héllo[image #1][image #2] wörld");
        assert_eq!(draft.typed_text(), "héllo wörld");

        // One left or right crosses a whole token, never landing inside one.
        draft.left();
        assert_eq!(draft.cursor(), "héllo[image #1]".chars().count());
        draft.left();
        assert_eq!(draft.cursor(), 5);
        draft.right();
        assert_eq!(draft.cursor(), "héllo[image #1]".chars().count());
        draft.right();
        assert_eq!(draft.cursor(), "héllo[image #1][image #2]".chars().count());

        // A single backspace immediately after a token removes the whole image
        // and reports its identity; the other token keeps its label and id.
        assert!(draft.take_removed_attachments().is_empty());
        assert!(draft.backspace());
        assert_eq!(draft.as_str(), "héllo[image #1] wörld");
        assert_eq!(draft.typed_text(), "héllo wörld");
        assert_eq!(
            draft.take_removed_attachments(),
            vec!["/state/two.png".to_owned()]
        );
        assert_eq!(draft.attachments().len(), 1);
        assert_eq!(draft.attachments()[0].id, "/state/one.png");
        assert_eq!(draft.attachments()[0].label, 1);

        // A range kill that crosses a token removes the whole token, never a
        // fragment, and a yank brings back plain text rather than an image.
        draft.set_cursor(0);
        assert!(draft.kill_to_end());
        assert!(draft.as_str().is_empty());
        assert_eq!(
            draft.take_removed_attachments(),
            vec!["/state/one.png".to_owned()]
        );
        assert!(draft.attachments().is_empty());
        assert!(draft.yank());
        assert_eq!(draft.typed_text(), "héllo[image #1] wörld");
        assert!(draft.attachments().is_empty());

        // Delete at a token's leading edge also removes the whole token.
        let mut deleting = Editor::new();
        deleting.insert_attachment("/state/three.png");
        deleting.insert_str(" tail");
        deleting.set_cursor(0);
        assert!(deleting.delete());
        assert_eq!(deleting.typed_text(), " tail");
        assert_eq!(
            deleting.take_removed_attachments(),
            vec!["/state/three.png".to_owned()]
        );

        // Replacing the text, as a history recall does, keeps a pending token
        // anchored at its typed offset instead of dropping or duplicating it.
        let mut recalled = editor("héllo wörld");
        recalled.set_cursor(5);
        recalled.insert_attachment("/state/four.png");
        recalled.set_text("new");
        assert_eq!(recalled.typed_text(), "new");
        assert_eq!(recalled.as_str(), "new[image #1]");
        assert_eq!(recalled.attachments()[0].id, "/state/four.png");
        assert_eq!(recalled.attachments()[0].label, 1);

        // A typed literal is ordinary text: it is not a token, it survives into
        // the outgoing text, and nothing tries to remove an image for it.
        let mut typed = editor("typed [image #1] stays");

        assert_eq!(typed.typed_text(), "typed [image #1] stays");
        assert!(typed.attachments().is_empty());
        assert!(typed.take_removed_attachments().is_empty());
    }

    #[test]
    fn word_motion_and_insertion_never_enter_a_token() {
        let mut draft = editor("ab");
        draft.set_cursor(2);
        draft.insert_attachment("/state/one.png");

        // The literal contains a space, but Alt-B still lands before the whole
        // token, and typing there leaves the token intact and visible in text.
        draft.word_left();
        assert_eq!(draft.cursor(), 2);
        draft.insert('X');
        assert_eq!(draft.typed_text(), "abX");
        assert_eq!(draft.attachments().len(), 1);
        assert!(draft.as_str().contains("[image #1]"));

        // Alt-F from before the token crosses it as one word.
        draft.set_cursor(2);
        draft.word_right();
        assert_eq!(draft.cursor(), draft.attachments()[0].end);
        assert_eq!(draft.typed_text(), "abX");

        // A word kill that reaches a token removes the whole token, never a
        // fragment, and reports its identity.
        let mut killed = Editor::new();
        killed.insert_str("tail ");
        killed.set_cursor(5);
        killed.insert_attachment("/state/two.png");
        assert!(killed.kill_word_back());
        assert!(killed.attachments().is_empty());
        assert_eq!(
            killed.take_removed_attachments(),
            vec!["/state/two.png".to_owned()]
        );
        assert_eq!(killed.typed_text(), "tail ");
    }

    #[test]
    fn clearing_several_tokens_keeps_the_typed_caret_and_removals_are_not_stale() {
        let mut draft = Editor::new();
        draft.insert_attachment("/state/one.png");
        draft.insert_attachment("/state/two.png");
        draft.insert_str("abc");

        let removed = draft.clear_attachments();

        assert_eq!(removed.len(), 2);
        assert_eq!(draft.typed_text(), "abc");
        assert_eq!(draft.cursor(), 3, "the caret stays after the typed text");
        assert!(!draft.remove_attachment("/state/one.png"));

        // Removing one of several tokens maps the caret through that token
        // only; the other literal stays in the display text.
        let mut caret = Editor::new();
        caret.insert_attachment("/state/a.png");
        caret.insert_attachment("/state/b.png");
        caret.insert_str("abc");
        caret.remove_attachment("/state/b.png");
        assert_eq!(caret.cursor(), caret.len());
        assert_eq!(caret.typed_text(), "abc");

        // Clearing a whole draft reports its identities once; the next edit
        // does not replay them as stale removals.
        let mut replaced = Editor::new();
        replaced.insert_attachment("/state/three.png");
        assert_eq!(replaced.clear().len(), 1);
        replaced.insert('x');
        assert!(replaced.take_removed_attachments().is_empty());
        assert!(!replaced.remove_attachment("/state/three.png"));
    }

    #[test]
    fn bindings_match_emacs_and_never_insert_modified_letters() {
        let control = KeyModifiers::CONTROL;
        let alt = KeyModifiers::ALT;

        assert_eq!(
            binding(&key(KeyCode::Char('a'), control)),
            Some(Edit::LineStart)
        );
        assert_eq!(
            binding(&key(KeyCode::Char('e'), control)),
            Some(Edit::LineEnd)
        );
        assert_eq!(binding(&key(KeyCode::Char('p'), control)), Some(Edit::Up));
        assert_eq!(binding(&key(KeyCode::Char('n'), control)), Some(Edit::Down));
        assert_eq!(
            binding(&key(KeyCode::Char('k'), control)),
            Some(Edit::KillToEnd)
        );
        assert_eq!(binding(&key(KeyCode::Char('y'), control)), Some(Edit::Yank));
        assert_eq!(binding(&key(KeyCode::Char('b'), alt)), Some(Edit::WordLeft));
        assert_eq!(
            binding(&key(KeyCode::Char('b'), KeyModifiers::NONE)),
            Some(Edit::Insert('b'))
        );
        assert_eq!(binding(&key(KeyCode::Char('e'), alt)), None);
    }

    #[test]
    fn prepending_a_draft_does_not_duplicate_preserved_tokens() {
        let mut saved = Editor::new();
        saved.insert_str("/swarm finish");
        saved.insert_attachment("/state/one.png");

        // A cleared command keeps its pending token while the typed command is
        // gone; restoring replaces that shell with the exact saved draft.
        let mut cleared = Editor::new();
        cleared.insert_attachment("/state/one.png");
        assert_eq!(cleared.typed_text(), "");
        cleared.prepend_draft(saved.clone());
        assert_eq!(cleared.as_str(), "/swarm finish[image #1]");
        assert_eq!(cleared.typed_text(), "/swarm finish");
        assert_eq!(cleared.attachments().len(), 1);
        assert_eq!(cleared.attachments()[0].label, 1);
        assert!(!cleared.as_str().contains("[image #2]"));
        assert!(
            cleared.take_removed_attachments().is_empty(),
            "restoring a preserved token recorded its removal"
        );

        // New typed text is preserved after the restored draft, and the
        // preserved token is rebuilt once rather than duplicated.
        let mut edited = Editor::new();
        edited.insert_attachment("/state/one.png");
        edited.set_text("typed after");
        assert_eq!(edited.as_str(), "[image #1]typed after");
        edited.prepend_draft(saved);
        assert_eq!(edited.as_str(), "/swarm finish[image #1]\ntyped after");
        assert_eq!(edited.typed_text(), "/swarm finish\ntyped after");
        assert_eq!(edited.attachments().len(), 1);
        assert_eq!(edited.attachments()[0].label, 1);
        assert!(!edited.as_str().contains("[image #2]"));
        assert!(
            edited.take_removed_attachments().is_empty(),
            "prepending recorded the preserved token as removed"
        );

        // A cursor-only edit and a following insertion still own the image.
        assert!(!edited.apply(Edit::Left));
        assert!(edited.take_removed_attachments().is_empty());
        assert!(edited.apply(Edit::Insert('x')));
        assert!(edited.take_removed_attachments().is_empty());
        assert_eq!(edited.attachments().len(), 1);
    }
}
