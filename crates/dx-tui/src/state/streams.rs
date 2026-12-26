use std::time::Instant;

use dx_core::event::{EventIdentity, OccurrenceId};

use super::{AppState, Entry};

/// The text that has arrived but is not in the transcript yet.
///
/// Each buffer carries its own revision so the renderer can cache the block it
/// draws without re-parsing the transcript.
#[derive(Debug, Clone, Default)]
pub struct Streams {
    /// Assistant text streamed since the last commit.
    pub text: String,
    pub(crate) text_generation: u64,
    /// Reasoning is buffered until the next content boundary so it stays
    /// associated with the message it precedes.
    pub(crate) reasoning: String,
    pub(crate) reasoning_occurrence: Option<OccurrenceId>,
    pub(crate) reasoning_bytes: u64,
    pub(crate) reasoning_started: Option<Instant>,
    pub(crate) reasoning_generation: u64,
    /// Occurrence and covered byte offsets of the assistant text still streaming.
    pub(crate) text_occurrence: Option<OccurrenceId>,
    pub(crate) text_bytes: u64,
}

impl Streams {
    /// Buffer a reasoning chunk until the next content boundary.
    ///
    /// Reasoning is display-only and must stay attached to the message it
    /// precedes, so it is not appended to the transcript as it arrives.
    pub(crate) fn push_reasoning(&mut self, text: &str) {
        if !text.is_empty() {
            self.reasoning_started.get_or_insert_with(Instant::now);
        }

        self.reasoning.push_str(text);
        self.reasoning_generation = self.reasoning_generation.wrapping_add(1);
    }

    /// Append only the uncovered suffix of an identified reasoning fragment.
    pub(crate) fn push_reasoning_fragment(
        &mut self,
        occurrence: Option<OccurrenceId>,
        span: Option<(u64, u64)>,
        text: &str,
    ) {
        let Some(occurrence) = occurrence else {
            self.push_reasoning(text);

            return;
        };
        if self.reasoning_occurrence != Some(occurrence) {
            self.reasoning_occurrence = Some(occurrence);
            self.reasoning_bytes = 0;
        }
        let piece = suffix_from(self.reasoning_bytes, text, span);
        if !piece.is_empty() {
            if self.reasoning.is_empty() {
                self.reasoning_started.get_or_insert_with(Instant::now);
            }
            self.reasoning.push_str(piece);
            self.reasoning_generation = self.reasoning_generation.wrapping_add(1);
        }
        self.reasoning_bytes = next_offset(self.reasoning_bytes, text, span);
    }

    /// Take the reasoning buffered so far, with how long it streamed for.
    pub(crate) fn take_reasoning(&mut self) -> Option<(String, Option<std::time::Duration>)> {
        if self.reasoning.is_empty() {
            return None;
        }

        let text = std::mem::take(&mut self.reasoning);
        let duration = self
            .reasoning_started
            .take()
            .map(|started| started.elapsed());
        self.reasoning_occurrence = None;
        self.reasoning_bytes = 0;

        self.reasoning_generation = self.reasoning_generation.wrapping_add(1);

        Some((text, duration))
    }

    /// Append streamed assistant text.
    pub(crate) fn push_text(&mut self, text: &str) {
        self.text.push_str(text);
        self.text_generation = self.text_generation.wrapping_add(1);
    }

    /// Append only the uncovered suffix of an identified assistant fragment.
    pub(crate) fn push_text_fragment(
        &mut self,
        occurrence: Option<OccurrenceId>,
        span: Option<(u64, u64)>,
        text: &str,
    ) {
        let Some(occurrence) = occurrence else {
            self.push_text(text);

            return;
        };
        if self.text_occurrence != Some(occurrence) {
            self.text_occurrence = Some(occurrence);
            self.text_bytes = 0;
        }
        let piece = suffix_from(self.text_bytes, text, span);
        if !piece.is_empty() {
            self.push_text(piece);
        }
        self.text_bytes = next_offset(self.text_bytes, text, span);
    }

    /// Drop the streamed text, reporting whether anything was still arriving.
    pub(crate) fn clear_text(&mut self) -> bool {
        let had = !self.text.is_empty();
        if had {
            self.text_generation = self.text_generation.wrapping_add(1);
            self.text.clear();
        }
        self.text_occurrence = None;
        self.text_bytes = 0;

        had
    }

    /// Take the streamed text as one message.
    pub(crate) fn take_text(&mut self) -> Option<String> {
        let clear_occurrence = self.text_occurrence.take();
        let _ = clear_occurrence;
        self.text_bytes = 0;
        if self.text.is_empty() {
            return None;
        }

        self.text_generation = self.text_generation.wrapping_add(1);

        Some(std::mem::take(&mut self.text))
    }
}

pub(super) fn suffix_from(seen: u64, chunk: &str, span: Option<(u64, u64)>) -> &str {
    let Some((start, end)) = span else {
        return chunk;
    };
    if end <= seen {
        return "";
    }
    let mut skip = seen.saturating_sub(start) as usize;
    skip = skip.min(chunk.len());
    while skip < chunk.len() && !chunk.is_char_boundary(skip) {
        skip += 1;
    }
    &chunk[skip..]
}

fn next_offset(seen: u64, chunk: &str, span: Option<(u64, u64)>) -> u64 {
    match span {
        Some((_, end)) => seen.max(end),
        None => seen.saturating_add(chunk.len() as u64),
    }
}

impl AppState {
    pub(super) fn push_reasoning_delta(&mut self, text: String, identity: Option<&EventIdentity>) {
        if let Some(identity) = identity {
            let occurrence = identity.occurrence;
            let span = identity.byte_span;
            self.streams
                .push_reasoning_fragment(occurrence, span, &text);
        } else {
            self.streams.push_reasoning(&text);
        }
    }

    /// Append streamed assistant text.
    pub(super) fn push_text_delta(&mut self, text: String, identity: Option<&EventIdentity>) {
        self.commit_reasoning();
        if let Some(identity) = identity {
            let occurrence = identity.occurrence;
            let span = identity.byte_span;
            self.streams.push_text_fragment(occurrence, span, &text);
        } else {
            self.streams.push_text(&text);
        }
    }

    /// The model finished the message it was streaming.
    pub(super) fn complete_text(&mut self, text: String, identity: Option<&EventIdentity>) {
        let occurrence = identity
            .and_then(|identity| identity.occurrence)
            .or(self.streams.text_occurrence);
        self.commit_reasoning();
        self.streams.clear_text();

        // A whitespace-only completion renders nothing, and an entry for it
        // would still separate the cards around it.
        if !text.trim().is_empty() {
            self.push_assistant(text, occurrence);
        }
    }

    /// Commit buffered reasoning as its own display-only transcript entry.
    pub fn commit_reasoning(&mut self) {
        let occurrence = self.streams.reasoning_occurrence;
        let Some((text, duration)) = self.streams.take_reasoning() else {
            return;
        };

        if !text.trim().is_empty() {
            let key = occurrence.map(super::RowKey::Message);
            self.transcript
                .push_row(Entry::Reasoning { text, duration }, key);
        }
    }

    /// Commit the streamed text as one assistant entry.
    pub fn flush_streaming(&mut self) {
        self.commit_reasoning();
        let occurrence = self.streams.text_occurrence;

        if let Some(text) = self.streams.take_text()
            && !text.trim().is_empty()
        {
            self.push_assistant(text, occurrence);
        }
    }

    fn push_assistant(&mut self, text: String, occurrence: Option<OccurrenceId>) {
        if let Some(turn) = &mut self.turn.display {
            turn.has_text = true;
        }

        self.transcript.push_row(
            Entry::Assistant(text),
            occurrence.map(super::RowKey::Message),
        );
    }

    /// Revision of the in-progress assistant text.
    pub fn streaming_generation(&self) -> u64 {
        self.streams.text_generation
    }

    /// Revision of the live reasoning block.
    pub fn reasoning_generation(&self) -> u64 {
        self.streams.reasoning_generation
    }

    /// Reasoning text received but not yet committed to the transcript.
    pub fn reasoning(&self) -> &str {
        &self.streams.reasoning
    }
}
