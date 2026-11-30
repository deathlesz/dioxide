//! Absorbing driver messages into the dashboard and raising the notifications
//! they imply.

use tokio::sync::mpsc;

use dx_core::event::AgentEvent;

use crate::bridge::UiEvent;
use crate::notify::Attention;
use crate::state::AppState;

/// Cap driver messages absorbed between draws.
///
/// Input is biased first and separately capped, so a sustained delta stream
/// cannot starve the keyboard or the redraw.
const MAX_EVENTS_PER_FRAME: usize = 512;

/// Backlog at which display-only coalescing starts.
///
/// Above this mark consecutive text and reasoning deltas are joined and
/// `ToolProgress`, which is display-only, is dropped; structured events are
/// still applied in order.
const EVENT_BACKLOG_HIGH_WATER: usize = 4_096;

/// A run of consecutive deltas waiting to be absorbed as one event.
enum PendingDelta {
    Text(String),
    Reasoning(String),
}

impl PendingDelta {
    fn into_event(self) -> UiEvent {
        let event = match self {
            Self::Text(text) => AgentEvent::TextDelta { text },
            Self::Reasoning(text) => AgentEvent::ReasoningDelta { text },
        };

        event.into()
    }
}

/// Absorb up to [`MAX_EVENTS_PER_FRAME`] queued messages from the driver.
///
/// Returns whether any absorbed event is urgent. A backlog above
/// [`EVENT_BACKLOG_HIGH_WATER`] joins consecutive deltas and drops display-only
/// tool progress, but always applies structured events in order.
pub(super) fn drain_events(
    receiver: &mut mpsc::UnboundedReceiver<UiEvent>,
    state: &mut AppState,
    attention: &mut Attention,
) -> bool {
    let backlogged = receiver.len() >= EVENT_BACKLOG_HIGH_WATER;
    let mut urgent = false;
    let mut pending: Option<PendingDelta> = None;

    for _ in 0..MAX_EVENTS_PER_FRAME {
        let Ok(event) = receiver.try_recv() else {
            break;
        };

        if backlogged && matches!(event, UiEvent::Agent(AgentEvent::ToolProgress { .. })) {
            continue;
        }

        if !backlogged {
            urgent |= absorb_event(state, attention, event);

            continue;
        }

        let joined = match (&mut pending, &event) {
            (Some(PendingDelta::Text(buffer)), UiEvent::Agent(AgentEvent::TextDelta { text })) => {
                buffer.push_str(text);
                true
            }
            (
                Some(PendingDelta::Reasoning(buffer)),
                UiEvent::Agent(AgentEvent::ReasoningDelta { text }),
            ) => {
                buffer.push_str(text);
                true
            }
            _ => false,
        };

        if joined {
            continue;
        }

        if let Some(buffer) = pending.take() {
            urgent |= absorb_event(state, attention, buffer.into_event());
        }

        match event {
            UiEvent::Agent(AgentEvent::TextDelta { text }) => {
                pending = Some(PendingDelta::Text(text));
            }
            UiEvent::Agent(AgentEvent::ReasoningDelta { text }) => {
                pending = Some(PendingDelta::Reasoning(text));
            }
            other => urgent |= absorb_event(state, attention, other),
        }
    }

    if let Some(buffer) = pending {
        urgent |= absorb_event(state, attention, buffer.into_event());
    }

    urgent
}

/// Apply one event and raise the notifications it implies.
///
/// The plan-choice transition is detected around `apply_event` because the
/// modal is TUI-local state, not its own agent event.
pub(super) fn absorb_event(
    state: &mut AppState,
    attention: &mut Attention,
    event: UiEvent,
) -> bool {
    let urgent = event_is_urgent(&event);
    let had_plan_choice = state.overlays.plan_choice.is_some();
    let started = matches!(event, UiEvent::Agent(AgentEvent::TurnStarted { .. }));

    let finished = match &event {
        UiEvent::Agent(AgentEvent::TurnFinished { reason, .. }) => Some(*reason),
        _ => None,
    };

    if started {
        attention.turn_started();
    }

    state.apply_event(event);

    if !had_plan_choice && state.overlays.plan_choice.is_some() {
        attention.plan_ready();
    }

    if let Some(reason) = finished {
        attention.turn_finished(reason);
    }

    urgent
}

/// Whether an event should interrupt the frame coalescing.
///
/// Token, reasoning, and tool-output deltas arrive many times per second and are
/// drawn at the next frame boundary; everything structural — and every control
/// message, which changes what the screen is about — is drawn at once.
fn event_is_urgent(event: &UiEvent) -> bool {
    !matches!(
        event,
        UiEvent::Agent(
            AgentEvent::TextDelta { .. }
                | AgentEvent::ReasoningDelta { .. }
                | AgentEvent::ToolProgress { .. }
                | AgentEvent::UsageRecorded { .. }
                | AgentEvent::AgentEvent { .. }
                | AgentEvent::AgentSpawned { .. }
                | AgentEvent::AgentFinished { .. }
                | AgentEvent::MemberState { .. }
                | AgentEvent::MemberRemoved { .. }
                | AgentEvent::MemberModel { .. }
                | AgentEvent::TaskChanged { .. }
                | AgentEvent::BoardPosted { .. }
                | AgentEvent::SwarmStarted { .. }
                | AgentEvent::SwarmDone { .. }
                | AgentEvent::SwarmFinished { .. }
                | AgentEvent::SwarmBudget { .. }
        )
    )
}

#[cfg(test)]
mod tests {
    use dx_core::TurnFinishReason;
    use dx_core::event::AgentEvent;

    use crate::bridge::UiEvent;
    use dx_core::policy::Mode;
    use tokio::sync::mpsc;

    use super::{EVENT_BACKLOG_HIGH_WATER, MAX_EVENTS_PER_FRAME, absorb_event, drain_events};
    use crate::notify::{
        Attention, Notifier, PLAN_READY, QUESTION_WAITING, RecordingNotifier, TURN_FAILED,
        TURN_FINISHED,
    };
    use crate::run::test_support::state;
    use crate::state::Entry;

    /// One step of a scripted session, applied the way the UI loop applies it.
    enum Step {
        Started,
        Delta,
        Finished(TurnFinishReason),
        Error,
        PlanHandOff,
        Question,
    }

    #[test]
    fn attention_raises_one_brief_message_per_turn() {
        let cases: &[(&str, &[Step], &[&str])] = &[
            (
                "a finished turn notifies once",
                &[
                    Step::Started,
                    Step::Delta,
                    Step::Finished(TurnFinishReason::Stop),
                ],
                &[TURN_FINISHED],
            ),
            (
                "a failed turn says so briefly",
                &[Step::Started, Step::Finished(TurnFinishReason::Error)],
                &[TURN_FAILED],
            ),
            (
                "a plan hand-off replaces the turn end",
                &[
                    Step::Started,
                    Step::PlanHandOff,
                    Step::Finished(TurnFinishReason::PlanPresented),
                ],
                &[PLAN_READY],
            ),
            (
                "a mid-turn error stays in the transcript",
                &[
                    Step::Started,
                    Step::Error,
                    Step::Finished(TurnFinishReason::Stop),
                ],
                &[TURN_FINISHED],
            ),
            (
                "a question always notifies",
                &[Step::Started, Step::Question],
                &[QUESTION_WAITING],
            ),
            (
                "a second turn may notify again",
                &[
                    Step::Started,
                    Step::Finished(TurnFinishReason::Stop),
                    Step::Started,
                    Step::Finished(TurnFinishReason::Stop),
                ],
                &[TURN_FINISHED, TURN_FINISHED],
            ),
        ];

        for (name, steps, expected) in cases {
            let mut state = state();
            let recorder = std::sync::Arc::new(RecordingNotifier::default());
            let mut attention =
                Attention::new(std::sync::Arc::clone(&recorder) as std::sync::Arc<dyn Notifier>);

            for step in *steps {
                match step {
                    Step::Started => {
                        absorb_event(
                            &mut state,
                            &mut attention,
                            UiEvent::from(AgentEvent::TurnStarted { turn: 1 }),
                        );
                    }
                    Step::Delta => {
                        absorb_event(
                            &mut state,
                            &mut attention,
                            UiEvent::from(AgentEvent::TextDelta {
                                text: "streaming".to_owned(),
                            }),
                        );
                    }
                    Step::Finished(reason) => {
                        absorb_event(
                            &mut state,
                            &mut attention,
                            UiEvent::from(AgentEvent::TurnFinished {
                                turn: 1,
                                reason: *reason,
                            }),
                        );
                    }
                    Step::Error => {
                        absorb_event(
                            &mut state,
                            &mut attention,
                            UiEvent::from(AgentEvent::Error {
                                message: "boom".to_owned(),
                            }),
                        );
                    }
                    Step::PlanHandOff => {
                        state.header.mode = Mode::Plan;

                        for event in [
                            AgentEvent::ToolCallStarted {
                                call_id: "call-1".to_owned(),
                                tool: "present_plan".to_owned(),
                                arguments: serde_json::json!({ "plan": "# Plan" }),
                            },
                            AgentEvent::ToolResult {
                                call_id: "call-1".to_owned(),
                                tool: "present_plan".to_owned(),
                                status: dx_core::tool::ToolStatus::Ok,
                                content: String::new(),
                                truncated: false,
                                process_id: None,
                                images: Vec::new(),
                            },
                        ] {
                            absorb_event(&mut state, &mut attention, event.into());
                        }
                    }
                    Step::Question => attention.question(),
                }
            }

            let messages = recorder.messages();

            assert_eq!(
                messages.iter().map(String::as_str).collect::<Vec<_>>(),
                *expected,
                "{name}"
            );
        }
    }

    #[test]
    fn the_event_drain_is_budgeted_and_leaves_the_rest_queued() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut attention = Attention::new(std::sync::Arc::new(RecordingNotifier::default()));
        let mut state = state();

        for _ in 0..(MAX_EVENTS_PER_FRAME + 10) {
            tx.send(UiEvent::from(AgentEvent::TextDelta {
                text: "x".to_owned(),
            }))
            .unwrap();
        }

        let urgent = drain_events(&mut rx, &mut state, &mut attention);

        assert!(!urgent);
        assert_eq!(rx.len(), 10, "the drain must stop at its budget");
        assert_eq!(state.streams.text, "x".repeat(MAX_EVENTS_PER_FRAME));
    }

    #[test]
    fn a_backlogged_drain_coalesces_deltas_and_drops_only_progress() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut attention = Attention::new(std::sync::Arc::new(RecordingNotifier::default()));
        let mut state = state();

        tx.send(UiEvent::from(AgentEvent::ToolCallStarted {
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({}),
        }))
        .unwrap();
        tx.send(UiEvent::from(AgentEvent::ToolProgress {
            call_id: "call-1".to_owned(),
            chunk: "display only".to_owned(),
            truncated: false,
        }))
        .unwrap();
        tx.send(UiEvent::from(AgentEvent::Warning {
            message: "keep me".to_owned(),
        }))
        .unwrap();

        for _ in 0..509 {
            tx.send(UiEvent::from(AgentEvent::TextDelta {
                text: "x".to_owned(),
            }))
            .unwrap();
        }

        for _ in 0..EVENT_BACKLOG_HIGH_WATER {
            tx.send(UiEvent::from(AgentEvent::TextDelta {
                text: "y".to_owned(),
            }))
            .unwrap();
        }

        drain_events(&mut rx, &mut state, &mut attention);

        assert_eq!(state.streams.text, "x".repeat(509));
        assert_eq!(
            state.tools.runs[0].progress, "",
            "display-only progress must be dropped under backlog"
        );
        assert!(
            state
                .transcript
                .entries
                .iter()
                .any(|entry| matches!(entry, Entry::Info(text) if text.contains("keep me"))),
            "{:?}",
            state.transcript.entries
        );
        assert_eq!(rx.len(), EVENT_BACKLOG_HIGH_WATER);
    }
}
