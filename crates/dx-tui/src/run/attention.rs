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

/// Backlog at which display-only tool progress is dropped.
///
/// Deltas are joined whether or not the queue is busy; above this mark the
/// drain also drops `ToolProgress`, which only a live card draws. Structured
/// events are still applied in order.
const EVENT_BACKLOG_HIGH_WATER: usize = 4_096;

/// What one drain of the driver bus did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[doc(hidden)]
pub struct Drained {
    /// A structural event arrived, so the frame is drawn at once.
    pub urgent: bool,
    /// Something changed on screen. A burst of display detail nothing renders
    /// leaves this false, so the frame is not scheduled for it.
    pub applied: bool,
}

/// A run of consecutive deltas waiting to be absorbed as one event.
enum PendingDelta {
    Text(String),
    Reasoning(String),
    /// One member's streamed text; the member view is the only reader.
    Member {
        agent: String,
        text: String,
    },
    /// One member's streamed reasoning.
    MemberReasoning {
        agent: String,
        text: String,
    },
}

impl PendingDelta {
    /// Start a run with this event, if it is a delta the screen renders.
    fn start(event: &UiEvent) -> Option<Self> {
        match event {
            UiEvent::Agent(AgentEvent::TextDelta { text }) => Some(Self::Text(text.clone())),
            UiEvent::Agent(AgentEvent::ReasoningDelta { text }) => {
                Some(Self::Reasoning(text.clone()))
            }
            UiEvent::Agent(AgentEvent::AgentEvent { agent, event }) => match **event {
                AgentEvent::TextDelta { ref text } => Some(Self::Member {
                    agent: agent.clone(),
                    text: text.clone(),
                }),
                AgentEvent::ReasoningDelta { ref text } => Some(Self::MemberReasoning {
                    agent: agent.clone(),
                    text: text.clone(),
                }),
                _ => None,
            },
            _ => None,
        }
    }

    /// Join this event onto the run, if it continues the same stream.
    fn join(&mut self, event: &UiEvent) -> bool {
        match (self, event) {
            (Self::Text(buffer), UiEvent::Agent(AgentEvent::TextDelta { text })) => {
                buffer.push_str(text);
            }
            (Self::Reasoning(buffer), UiEvent::Agent(AgentEvent::ReasoningDelta { text })) => {
                buffer.push_str(text);
            }
            (
                Self::Member { agent, text },
                UiEvent::Agent(AgentEvent::AgentEvent { agent: next, event }),
            ) if agent == next => match **event {
                AgentEvent::TextDelta { text: ref next } => text.push_str(next),
                _ => return false,
            },
            (
                Self::MemberReasoning { agent, text },
                UiEvent::Agent(AgentEvent::AgentEvent { agent: next, event }),
            ) if agent == next => match **event {
                AgentEvent::ReasoningDelta { text: ref next } => text.push_str(next),
                _ => return false,
            },
            _ => return false,
        }

        true
    }

    fn into_event(self) -> UiEvent {
        let event = match self {
            Self::Text(text) => AgentEvent::TextDelta { text },
            Self::Reasoning(text) => AgentEvent::ReasoningDelta { text },
            Self::Member { agent, text } => AgentEvent::AgentEvent {
                agent,
                event: Box::new(AgentEvent::TextDelta { text }),
            },
            Self::MemberReasoning { agent, text } => AgentEvent::AgentEvent {
                agent,
                event: Box::new(AgentEvent::ReasoningDelta { text }),
            },
        };

        event.into()
    }
}

/// Whether an event is display detail for a member that is not on screen.
///
/// Every member's stream arrives here, token by token. Only the member view
/// renders a member's text and reasoning, so one for another member would buy a
/// status line and a frame for text nothing draws. Structural events — tool
/// starts and results, state changes, reports, posts — are never dropped.
fn unread_member_detail(state: &AppState, event: &UiEvent) -> bool {
    let UiEvent::Agent(AgentEvent::AgentEvent { agent, event }) = event else {
        return false;
    };

    if !matches!(
        **event,
        AgentEvent::TextDelta { .. }
            | AgentEvent::ReasoningDelta { .. }
            | AgentEvent::ToolProgress { .. }
    ) {
        return false;
    }

    state
        .member
        .as_ref()
        .is_none_or(|member| member.agent != *agent)
}

/// Absorb up to [`MAX_EVENTS_PER_FRAME`] queued messages from the driver.
///
/// A backlog above [`EVENT_BACKLOG_HIGH_WATER`] also drops display-only tool
/// progress, but structured events are always applied in order. Deltas of one
/// stream always coalesce, so a member's tokens cost one apply per frame.
#[doc(hidden)]
pub fn drain_events(
    receiver: &mut mpsc::Receiver<UiEvent>,
    state: &mut AppState,
    attention: &mut Attention,
) -> Drained {
    let backlogged = receiver.len() >= EVENT_BACKLOG_HIGH_WATER;
    let mut drained = Drained::default();
    let mut pending: Option<PendingDelta> = None;

    for _ in 0..MAX_EVENTS_PER_FRAME {
        let Ok(event) = receiver.try_recv() else {
            break;
        };

        if backlogged && matches!(event, UiEvent::Agent(AgentEvent::ToolProgress { .. })) {
            continue;
        }

        if unread_member_detail(state, &event) {
            if let UiEvent::Agent(AgentEvent::AgentEvent { agent, event }) = &event {
                state.cache_member_event(agent, event);
            }
            continue;
        }

        if pending.as_mut().is_some_and(|run| run.join(&event)) {
            continue;
        }

        if let Some(run) = pending.take() {
            drained.urgent |= absorb_event(state, attention, run.into_event());
            drained.applied = true;
        }

        match PendingDelta::start(&event) {
            Some(run) => pending = Some(run),
            None => {
                drained.urgent |= absorb_event(state, attention, event);
                drained.applied = true;
            }
        }
    }

    if let Some(run) = pending {
        drained.urgent |= absorb_event(state, attention, run.into_event());
        drained.applied = true;
    }

    drained
}

/// Apply one event from the bus, unless no view renders it.
///
/// The run loop's direct receive path uses this so a member's delta for a
/// member that is not on screen costs no frame there either.
pub(super) fn absorb_one(
    state: &mut AppState,
    attention: &mut Attention,
    event: UiEvent,
) -> Drained {
    if unread_member_detail(state, &event) {
        if let UiEvent::Agent(AgentEvent::AgentEvent { agent, event }) = &event {
            state.cache_member_event(agent, event);
        }
        return Drained::default();
    }

    Drained {
        urgent: absorb_event(state, attention, event),
        applied: true,
    }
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
                                parent_call_id: None,
                                call_id: "call-1".to_owned(),
                                tool: "present_plan".to_owned(),
                                arguments: serde_json::json!({ "plan": "# Plan" }),
                            },
                            AgentEvent::ToolResult {
                                nested_arguments: None,
                                parent_call_id: None,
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
        let (tx, mut rx) = mpsc::channel(8192);
        let mut attention = Attention::new(std::sync::Arc::new(RecordingNotifier::default()));
        let mut state = state();

        for _ in 0..(MAX_EVENTS_PER_FRAME + 10) {
            tx.try_send(UiEvent::from(AgentEvent::TextDelta {
                text: "x".to_owned(),
            }))
            .unwrap();
        }

        let drained = drain_events(&mut rx, &mut state, &mut attention);

        assert!(!drained.urgent);
        assert!(drained.applied);
        assert_eq!(rx.len(), 10, "the drain must stop at its budget");
        assert_eq!(state.streams.text, "x".repeat(MAX_EVENTS_PER_FRAME));
    }

    /// A member's streamed text, as the driver forwards a child's token.
    fn member_delta(agent: &str, text: &str) -> UiEvent {
        UiEvent::from(AgentEvent::AgentEvent {
            agent: agent.to_owned(),
            event: Box::new(AgentEvent::TextDelta {
                text: text.to_owned(),
            }),
        })
    }

    /// A member's streamed reasoning, as the driver forwards a child's token.
    fn member_reasoning(agent: &str, text: &str) -> UiEvent {
        UiEvent::from(AgentEvent::AgentEvent {
            agent: agent.to_owned(),
            event: Box::new(AgentEvent::ReasoningDelta {
                text: text.to_owned(),
            }),
        })
    }

    #[test]
    fn member_tokens_for_a_member_that_is_not_on_screen_apply_nothing() {
        let (tx, mut rx) = mpsc::channel(8192);
        let mut attention = Attention::new(std::sync::Arc::new(RecordingNotifier::default()));
        let mut state = state();

        for _ in 0..MAX_EVENTS_PER_FRAME {
            tx.try_send(member_delta("a2", "token ")).unwrap();
        }

        let drained = drain_events(&mut rx, &mut state, &mut attention);

        assert!(rx.is_empty(), "the burst was not drained");
        assert!(!drained.applied, "a frame was scheduled for unread text");
        assert!(!drained.urgent);
        assert!(state.transcript.entries.is_empty());
        assert!(state.member.is_none());
    }

    #[test]
    fn unread_member_reasoning_is_kept_for_opening_the_view_mid_stream() {
        let (tx, mut rx) = mpsc::channel(8192);
        let mut attention = Attention::new(std::sync::Arc::new(RecordingNotifier::default()));
        let mut state = state();

        state.apply_event(AgentEvent::AgentSpawned {
            agent: "a2".to_owned(),
            role: "worker".to_owned(),
            isolation: "shared".to_owned(),
            worktree: None,
        });

        for chunk in ["first ", "second", " third"] {
            tx.try_send(member_reasoning("a2", chunk)).unwrap();
        }

        let drained = drain_events(&mut rx, &mut state, &mut attention);

        assert!(rx.is_empty(), "the burst was not drained");
        assert!(!drained.applied, "unread reasoning scheduled a frame");
        assert!(state.member.is_none());

        let view = state.agents.views[0].clone();

        state.open_member(&view);
        state.apply_event(crate::bridge::UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),
            usage: Vec::new(),
        });

        assert_eq!(
            state
                .member
                .as_ref()
                .expect("a member view")
                .streams
                .reasoning,
            "first second third",
            "opening the view lost reasoning streamed while it was closed"
        );
    }

    #[test]
    fn the_viewed_members_tokens_arrive_joined_and_structural_events_still_apply() {
        let (tx, mut rx) = mpsc::channel(8192);
        let mut attention = Attention::new(std::sync::Arc::new(RecordingNotifier::default()));
        let mut state = state();

        state.apply_event(AgentEvent::AgentSpawned {
            agent: "a2".to_owned(),
            role: "worker".to_owned(),
            isolation: "shared".to_owned(),
            worktree: None,
        });
        let view = state.agents.views[0].clone();

        state.open_member(&view);
        state.apply_event(crate::bridge::UiControl::MemberHistory {
            agent: "a2".to_owned(),
            session_id: "session-1".to_owned(),
            entries: Vec::new(),
            usage: Vec::new(),
        });

        // One frame's worth of messages: a structural event among the tokens.
        tx.try_send(UiEvent::from(AgentEvent::AgentEvent {
            agent: "a2".to_owned(),
            event: Box::new(AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: "bash".to_owned(),
                arguments: serde_json::json!({ "command": "cargo test" }),
            }),
        }))
        .unwrap();

        for _ in 1..MAX_EVENTS_PER_FRAME {
            tx.try_send(member_delta("a2", "token ")).unwrap();
        }

        let drained = drain_events(&mut rx, &mut state, &mut attention);

        assert!(drained.applied);
        assert!(rx.is_empty(), "the burst was not drained");
        assert_eq!(
            state.member.as_ref().expect("a member view").streams.text,
            "token ".repeat(MAX_EVENTS_PER_FRAME - 1),
            "the tokens did not all arrive"
        );
        assert_eq!(
            state.agents.current.get("a2").map(String::as_str),
            Some("Bash"),
            "a structural event was dropped with the tokens"
        );
    }

    #[test]
    fn a_backlogged_drain_coalesces_deltas_and_drops_only_progress() {
        let (tx, mut rx) = mpsc::channel(8192);
        let mut attention = Attention::new(std::sync::Arc::new(RecordingNotifier::default()));
        let mut state = state();

        tx.try_send(UiEvent::from(AgentEvent::ToolCallStarted {
            parent_call_id: None,
            call_id: "call-1".to_owned(),
            tool: "bash".to_owned(),
            arguments: serde_json::json!({}),
        }))
        .unwrap();
        tx.try_send(UiEvent::from(AgentEvent::ToolProgress {
            call_id: "call-1".to_owned(),
            chunk: "display only".to_owned(),
            truncated: false,
        }))
        .unwrap();
        tx.try_send(UiEvent::from(AgentEvent::Warning {
            message: "keep me".to_owned(),
        }))
        .unwrap();

        for _ in 0..509 {
            tx.try_send(UiEvent::from(AgentEvent::TextDelta {
                text: "x".to_owned(),
            }))
            .unwrap();
        }

        for _ in 0..EVENT_BACKLOG_HIGH_WATER {
            tx.try_send(UiEvent::from(AgentEvent::TextDelta {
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
