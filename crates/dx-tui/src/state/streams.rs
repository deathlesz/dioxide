use std::time::Instant;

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
    pub(crate) reasoning_started: Option<Instant>,
    pub(crate) reasoning_generation: u64,
}

impl AppState {
    /// Buffer a reasoning chunk until the next content boundary.
    ///
    /// Reasoning is display-only and must stay attached to the message it
    /// precedes, so it is not appended to the transcript as it arrives.
    pub(super) fn push_reasoning_delta(&mut self, text: String) {
        if !text.is_empty() {
            self.streams
                .reasoning_started
                .get_or_insert_with(Instant::now);
        }

        self.streams.reasoning.push_str(&text);
        self.streams.reasoning_generation = self.streams.reasoning_generation.wrapping_add(1);
    }

    /// Append streamed assistant text.
    pub(super) fn push_text_delta(&mut self, text: String) {
        self.commit_reasoning();
        self.streams.text.push_str(&text);
        self.streams.text_generation = self.streams.text_generation.wrapping_add(1);
    }

    /// The model finished the message it was streaming.
    pub(super) fn complete_text(&mut self, text: String) {
        self.commit_reasoning();

        if !self.streams.text.is_empty() {
            self.streams.text_generation = self.streams.text_generation.wrapping_add(1);
        }

        self.streams.text.clear();

        // A whitespace-only completion renders nothing, and an entry for it
        // would still separate the cards around it.
        if !text.trim().is_empty() {
            self.push_assistant(text);
        }
    }

    /// Commit buffered reasoning as its own display-only transcript entry.
    pub fn commit_reasoning(&mut self) {
        if self.streams.reasoning.is_empty() {
            return;
        }

        let text = std::mem::take(&mut self.streams.reasoning);
        let duration = self
            .streams
            .reasoning_started
            .take()
            .map(|started| started.elapsed());

        self.streams.reasoning_generation = self.streams.reasoning_generation.wrapping_add(1);

        if !text.trim().is_empty() {
            self.transcript
                .entries
                .push(Entry::Reasoning { text, duration });
        }
    }

    /// Commit the streamed text as one assistant entry.
    pub fn flush_streaming(&mut self) {
        self.commit_reasoning();

        if self.streams.text.is_empty() {
            return;
        }

        let text = std::mem::take(&mut self.streams.text);

        self.streams.text_generation = self.streams.text_generation.wrapping_add(1);

        if !text.trim().is_empty() {
            self.push_assistant(text);
        }
    }

    fn push_assistant(&mut self, text: String) {
        if let Some(turn) = &mut self.turn.display {
            turn.has_text = true;
        }

        self.transcript.entries.push(Entry::Assistant(text));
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
