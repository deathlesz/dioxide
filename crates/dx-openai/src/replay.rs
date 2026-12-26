//! Duplicate-safe delivery for mid-stream retries.
//!
//! A retry after output was already forwarded must reproduce the delivered
//! assistant deltas exactly. This guard suppresses that delivered prefix and
//! forwards only new text, and it refuses the retry when the new stream
//! diverges or when a terminal event was already delivered.

use dx_core::ProviderError;
use dx_core::provider::ProviderEvent;

/// Most bytes kept for comparing a retried stream with already delivered output.
const MAX_REPLAY_BYTES: usize = crate::sse::MAX_SSE_FRAME_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DeltaKind {
    Text,
    Reasoning,
}

#[derive(Debug)]
struct DeliveredDelta {
    kind: DeltaKind,
    text: String,
}

#[derive(Debug, Clone, Copy)]
struct ReplayCursor {
    piece: usize,
    offset: usize,
}

/// Tracks assistant deltas already forwarded downstream across retries.
#[derive(Debug, Default)]
pub struct ReplayGuard {
    delivered: Vec<DeliveredDelta>,
    retained_bytes: usize,
    replay: Option<ReplayCursor>,
    committed: bool,
    overflowed: bool,
    skip_history: bool,
}

impl ReplayGuard {
    pub fn new() -> Self {
        Self::default()
    }

    /// A guard for a request that can never be retried, so no delta history is
    /// copied or retained.
    pub fn without_replay() -> Self {
        Self {
            skip_history: true,
            ..Self::default()
        }
    }

    /// Prepare for a new response body.
    ///
    /// Once any assistant delta was delivered, the next attempt must reproduce
    /// it before new output can be forwarded.
    pub fn begin_attempt(&mut self) {
        self.replay = if self.delivered.is_empty() {
            None
        } else {
            Some(ReplayCursor {
                piece: 0,
                offset: 0,
            })
        };
    }

    /// Whether a failure may be retried without replaying terminal output.
    pub fn can_retry(&self) -> bool {
        !self.committed && !self.overflowed
    }

    /// Transform one streamed event before forwarding it.
    ///
    /// Returns `Ok(None)` when the event only reproduced an already-delivered
    /// delta, `Ok(Some(event))` to forward, and `Err` when the retried stream
    /// diverged from the output already shown.
    pub fn forward(
        &mut self,
        event: ProviderEvent,
    ) -> Result<Option<ProviderEvent>, ProviderError> {
        match event {
            ProviderEvent::TextDelta(text) => self.forward_delta(DeltaKind::Text, text),
            ProviderEvent::ReasoningDelta(text) => self.forward_delta(DeltaKind::Reasoning, text),
            event @ ProviderEvent::Warning(_) => Ok(Some(event)),
            other => {
                if self.replay.is_some() {
                    return Err(diverged());
                }
                self.committed = true;

                Ok(Some(other))
            }
        }
    }

    fn forward_delta(
        &mut self,
        kind: DeltaKind,
        text: String,
    ) -> Result<Option<ProviderEvent>, ProviderError> {
        if text.is_empty() {
            return Ok(None);
        }

        let Some(mut cursor) = self.replay.take() else {
            self.record(kind, &text);

            return Ok(Some(delta_event(kind, text)));
        };

        let mut remaining = text.as_str();

        while !remaining.is_empty() {
            if cursor.piece == self.delivered.len() {
                self.record(kind, remaining);

                return Ok(Some(delta_event(kind, remaining.to_owned())));
            }

            let piece = &self.delivered[cursor.piece];
            if piece.kind != kind {
                return Err(diverged());
            }

            let expected = &piece.text[cursor.offset..];
            let shared = common_prefix_len(expected.as_bytes(), remaining.as_bytes());
            if shared == 0
                || !expected.is_char_boundary(shared)
                || !remaining.is_char_boundary(shared)
            {
                return Err(diverged());
            }

            cursor.offset += shared;
            remaining = &remaining[shared..];

            if cursor.offset == piece.text.len() {
                cursor.piece += 1;
                cursor.offset = 0;

                if remaining.is_empty() {
                    if cursor.piece < self.delivered.len() {
                        self.replay = Some(cursor);
                    }

                    return Ok(None);
                }
            } else if remaining.is_empty() {
                self.replay = Some(cursor);

                return Ok(None);
            } else {
                return Err(diverged());
            }
        }

        Ok(None)
    }

    fn record(&mut self, kind: DeltaKind, text: &str) {
        if self.skip_history || self.overflowed {
            return;
        }

        let retained = self.retained_bytes.saturating_add(text.len());
        if retained > MAX_REPLAY_BYTES {
            self.delivered.clear();
            self.retained_bytes = 0;
            self.overflowed = true;
            self.replay = None;

            return;
        }
        self.retained_bytes = retained;

        if let Some(last) = self.delivered.last_mut()
            && last.kind == kind
        {
            last.text.push_str(text);

            return;
        }

        self.delivered.push(DeliveredDelta {
            kind,
            text: text.to_owned(),
        });
    }
}

fn common_prefix_len(left: &[u8], right: &[u8]) -> usize {
    left.iter()
        .zip(right)
        .take_while(|(left, right)| left == right)
        .count()
}

fn delta_event(kind: DeltaKind, text: String) -> ProviderEvent {
    match kind {
        DeltaKind::Text => ProviderEvent::TextDelta(text),
        DeltaKind::Reasoning => ProviderEvent::ReasoningDelta(text),
    }
}

fn diverged() -> ProviderError {
    ProviderError::MalformedStream(
        "the retried response did not match the output already delivered".to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use dx_core::error::ProviderError;
    use dx_core::provider::{FinishReason, ProviderEvent};

    use super::ReplayGuard;

    fn forward(guard: &mut ReplayGuard, event: ProviderEvent) -> Option<ProviderEvent> {
        guard.forward(event).expect("no divergence")
    }

    #[test]
    fn replay_budget_stops_retries_without_truncating_output() {
        let mut guard = ReplayGuard::new();
        let delta = ProviderEvent::TextDelta("x".repeat(4096));
        for _ in 0..1025 {
            assert_eq!(forward(&mut guard, delta.clone()), Some(delta.clone()));
        }
        assert!(!guard.can_retry());
    }

    #[test]
    fn a_single_send_guard_keeps_no_replay_history() {
        let mut guard = ReplayGuard::without_replay();
        let delta = ProviderEvent::TextDelta("answer".to_owned());
        assert_eq!(forward(&mut guard, delta.clone()), Some(delta.clone()));
        guard.begin_attempt();
        let other = ProviderEvent::TextDelta("different".to_owned());
        assert_eq!(forward(&mut guard, other.clone()), Some(other));
    }

    #[test]
    fn a_delta_that_extends_the_delivered_prefix_forwards_only_the_suffix() {
        let mut guard = ReplayGuard::new();

        guard.begin_attempt();
        assert_eq!(
            forward(&mut guard, ProviderEvent::TextDelta("Hel".to_owned())),
            Some(ProviderEvent::TextDelta("Hel".to_owned()))
        );

        guard.begin_attempt();
        assert_eq!(
            forward(&mut guard, ProviderEvent::TextDelta("Hello".to_owned())),
            Some(ProviderEvent::TextDelta("lo".to_owned()))
        );
        assert_eq!(
            forward(&mut guard, ProviderEvent::TextDelta(" world".to_owned())),
            Some(ProviderEvent::TextDelta(" world".to_owned()))
        );
    }

    #[test]
    fn rechunked_deltas_match_the_delivered_prefix() {
        let mut guard = ReplayGuard::new();

        guard.begin_attempt();
        let _ = forward(&mut guard, ProviderEvent::TextDelta("Hel".to_owned()));
        let _ = forward(&mut guard, ProviderEvent::TextDelta("lo".to_owned()));

        guard.begin_attempt();
        assert_eq!(
            forward(&mut guard, ProviderEvent::TextDelta("He".to_owned())),
            None
        );
        assert_eq!(
            forward(&mut guard, ProviderEvent::TextDelta("llo".to_owned())),
            None
        );
        assert_eq!(
            forward(&mut guard, ProviderEvent::TextDelta("!".to_owned())),
            Some(ProviderEvent::TextDelta("!".to_owned()))
        );
    }

    #[test]
    fn reasoning_and_text_order_must_match_the_delivered_prefix() {
        let mut guard = ReplayGuard::new();

        guard.begin_attempt();
        let _ = forward(
            &mut guard,
            ProviderEvent::ReasoningDelta("think".to_owned()),
        );
        let _ = forward(&mut guard, ProviderEvent::TextDelta("answer".to_owned()));

        guard.begin_attempt();
        assert_eq!(
            forward(
                &mut guard,
                ProviderEvent::ReasoningDelta("think".to_owned())
            ),
            None
        );
        assert_eq!(
            forward(&mut guard, ProviderEvent::TextDelta("answer".to_owned())),
            None
        );
        assert_eq!(
            forward(&mut guard, ProviderEvent::TextDelta("!".to_owned())),
            Some(ProviderEvent::TextDelta("!".to_owned()))
        );
    }

    #[test]
    fn openai_reasoning_trace_replay_guard() {
        let mut guard = ReplayGuard::new();

        guard.begin_attempt();
        assert_eq!(
            forward(&mut guard, ProviderEvent::ReasoningDelta("\"".to_owned())),
            Some(ProviderEvent::ReasoningDelta("\"".to_owned()))
        );
        assert_eq!(
            forward(&mut guard, ProviderEvent::ReasoningDelta(" ".to_owned())),
            Some(ProviderEvent::ReasoningDelta(" ".to_owned()))
        );
        assert_eq!(
            forward(&mut guard, ProviderEvent::ReasoningDelta("\"".to_owned())),
            Some(ProviderEvent::ReasoningDelta("\"".to_owned()))
        );

        guard.begin_attempt();
        assert_eq!(
            forward(&mut guard, ProviderEvent::ReasoningDelta("\"".to_owned())),
            None
        );
        assert_eq!(
            forward(&mut guard, ProviderEvent::ReasoningDelta(" \"".to_owned())),
            None
        );
        assert_eq!(
            forward(&mut guard, ProviderEvent::ReasoningDelta("next".to_owned())),
            Some(ProviderEvent::ReasoningDelta("next".to_owned()))
        );

        let mut guard = ReplayGuard::new();

        guard.begin_attempt();
        assert_eq!(
            forward(
                &mut guard,
                ProviderEvent::ReasoningDelta("a\u{00e9}".to_owned())
            ),
            Some(ProviderEvent::ReasoningDelta("a\u{00e9}".to_owned()))
        );
        assert_eq!(
            forward(
                &mut guard,
                ProviderEvent::ReasoningDelta("\u{2192}b".to_owned())
            ),
            Some(ProviderEvent::ReasoningDelta("\u{2192}b".to_owned()))
        );

        guard.begin_attempt();
        assert_eq!(
            forward(&mut guard, ProviderEvent::ReasoningDelta("a".to_owned())),
            None
        );
        assert_eq!(
            forward(
                &mut guard,
                ProviderEvent::ReasoningDelta("\u{00e9}\u{2192}".to_owned())
            ),
            None
        );
        assert_eq!(
            forward(&mut guard, ProviderEvent::ReasoningDelta("b!".to_owned())),
            Some(ProviderEvent::ReasoningDelta("!".to_owned()))
        );

        let mut guard = ReplayGuard::new();

        guard.begin_attempt();
        let _ = forward(
            &mut guard,
            ProviderEvent::ReasoningDelta("\u{00e9}".to_owned()),
        );
        guard.begin_attempt();
        assert!(matches!(
            guard.forward(ProviderEvent::ReasoningDelta("\u{00ea}".to_owned())),
            Err(ProviderError::MalformedStream(message)) if message.contains("did not match")
        ));
    }

    #[test]
    fn a_divergent_or_reordered_prefix_is_refused() {
        let mut guard = ReplayGuard::new();

        guard.begin_attempt();
        let _ = forward(&mut guard, ProviderEvent::TextDelta("Hello".to_owned()));

        guard.begin_attempt();
        assert!(matches!(
            guard.forward(ProviderEvent::TextDelta("Held".to_owned())),
            Err(ProviderError::MalformedStream(message)) if message.contains("did not match")
        ));

        let mut guard = ReplayGuard::new();

        guard.begin_attempt();
        let _ = forward(&mut guard, ProviderEvent::TextDelta("Hello".to_owned()));
        guard.begin_attempt();
        assert!(matches!(
            guard.forward(ProviderEvent::ReasoningDelta("Hello".to_owned())),
            Err(ProviderError::MalformedStream(_))
        ));

        let mut guard = ReplayGuard::new();

        guard.begin_attempt();
        let _ = forward(&mut guard, ProviderEvent::TextDelta("Hello".to_owned()));
        guard.begin_attempt();
        assert!(matches!(
            guard.forward(ProviderEvent::Finished(FinishReason::Stop)),
            Err(ProviderError::MalformedStream(_))
        ));
    }

    #[test]
    fn a_terminal_event_commits_the_stream_and_forbids_retry() {
        let mut guard = ReplayGuard::new();

        guard.begin_attempt();
        assert!(guard.can_retry());
        let _ = forward(&mut guard, ProviderEvent::TextDelta("done".to_owned()));
        let _ = forward(&mut guard, ProviderEvent::Finished(FinishReason::Stop));
        assert!(!guard.can_retry());

        // A warning stays informational and does not commit the stream.
        let mut guard = ReplayGuard::new();

        guard.begin_attempt();
        let _ = forward(&mut guard, ProviderEvent::Warning("retry".to_owned()));
        assert!(guard.can_retry());
    }
}
