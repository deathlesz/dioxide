//! The `/handoff` brief.
//!
//! A handoff starts the next session from a written brief rather than from a
//! replay of this transcript. What counts as the brief is decided here: only a
//! final reply appended by this turn, never earlier assistant prose or
//! commentary attached to a tool call.

/// What `/handoff` asks the model to write, so the next session starts from a
/// brief rather than from a replay of this transcript.
///
/// The four sections are fixed: the new session's seed prompt is this reply, and
/// a reader (human or agent) needs to know what landed, what did not, the state
/// the next agent walks into, and what to do next, in that order.
pub(crate) const HANDOFF_INSTRUCTION: &str = "
Finish what you are doing, then write a handoff brief for the agent that
continues this work in a fresh session. Use tools only to confirm the working
tree, branches, and running processes: do not start new work.

Reply in markdown with exactly these sections, in this order:

## Done
What this session accomplished, as finished outcomes rather than a narration
of the steps.

## Left
What is still open: unfinished work, known bugs, skipped verification.

## State
The branch, uncommitted files, live background processes and child agents, and
the decisions already taken that a newcomer would otherwise revisit.

## Instructions
What the next agent should do first, and anything it must not do.
";

/// The brief a finished `/handoff` turn hands to the next session, or `None`
/// when the turn should leave this session alone.
///
/// A cancelled turn, an error, a finish that stopped for tool calls, and an
/// empty reply all yield `None`. The attempted turn remains in the old session.
pub(crate) fn handoff_seed(
    result: &Result<dx_core::agent::TurnOutcome, crate::session::SessionError>,
    conversation: &dx_core::Conversation,
    boundary: usize,
) -> Option<String> {
    match result {
        Ok(turn)
            if matches!(
                turn.finish,
                dx_core::agent::TurnFinish::Stop | dx_core::agent::TurnFinish::Length
            ) =>
        {
            handoff_brief(conversation, boundary)
        }
        Ok(_) | Err(_) => None,
    }
}

/// Accept only a final reply appended by this turn, never earlier assistant
/// prose or commentary attached to a tool call.
pub(crate) fn handoff_brief(
    conversation: &dx_core::Conversation,
    boundary: usize,
) -> Option<String> {
    let message = conversation.messages().get(boundary..)?.last()?;

    if message.role != dx_core::Role::Assistant || message.tool_calls().next().is_some() {
        return None;
    }

    let text = message.text();
    let brief = text.trim();

    (!brief.is_empty()).then(|| brief.to_owned())
}

#[cfg(test)]
mod tests {
    use dx_core::content::Content;
    use dx_core::message::{Conversation, Message};
    use dx_core::tool::{ToolResult, ToolStatus};

    use super::{HANDOFF_INSTRUCTION, handoff_brief, handoff_seed};

    fn assistant(text: &str) -> Message {
        Message::assistant(vec![Content::text(text)])
    }

    #[test]
    fn handoff_brief_uses_the_last_assistant_reply() {
        let mut conversation = Conversation::new();
        conversation.push_user_text("first");
        conversation.push(assistant("older reply"));
        conversation.push_user_text(HANDOFF_INSTRUCTION);
        conversation.push(assistant("## Done\nshipped the parser"));

        assert_eq!(
            handoff_brief(&conversation, 3).as_deref(),
            Some("## Done\nshipped the parser")
        );
    }

    #[test]
    fn handoff_brief_rejects_tool_commentary_and_empty_final_reply() {
        let mut conversation = Conversation::new();
        conversation.push_user_text(HANDOFF_INSTRUCTION);
        conversation.push(Message::assistant(vec![
            Content::text("checking the parser"),
            Content::ToolCall(dx_core::tool::ToolCall::new(
                "call-1",
                "read_file",
                serde_json::json!({}),
            )),
        ]));
        conversation.push(Message::tool_results([ToolResult {
            call_id: "call-1".to_owned().into(),
            name: "read_file".to_owned(),
            status: ToolStatus::Ok,
            content: "ok".to_owned(),
            truncated: false,
            images: Vec::new(),
            facts: None,
        }]));
        assert_eq!(handoff_brief(&conversation, 1), None);
        conversation.push(assistant(""));

        assert_eq!(handoff_brief(&conversation, 1), None);
    }

    #[test]
    fn handoff_brief_is_none_without_a_non_empty_reply() {
        assert_eq!(handoff_brief(&Conversation::new(), 0), None);

        for empty in ["", "   ", "\n\t"] {
            let mut conversation = Conversation::new();
            conversation.push(assistant("older reply"));
            conversation.push_user_text(HANDOFF_INSTRUCTION);
            conversation.push(assistant(empty));

            assert_eq!(handoff_brief(&conversation, 2), None, "{empty:?}");
        }
    }

    /// A conversation that answered the handoff instruction with `reply`.
    fn handed_off(reply: &str) -> Conversation {
        let mut conversation = Conversation::new();
        conversation.push_user_text("first");
        conversation.push_user_text(HANDOFF_INSTRUCTION);
        conversation.push(assistant(reply));

        conversation
    }

    #[test]
    fn a_completed_handoff_turn_seeds_the_next_session() {
        use dx_core::agent::{TurnFinish, TurnOutcome};

        for finish in [TurnFinish::Stop, TurnFinish::Length] {
            let conversation = handed_off("## Done\nship it");
            let result = Ok(TurnOutcome { steps: 1, finish });

            assert_eq!(
                handoff_seed(&result, &conversation, 2).as_deref(),
                Some("## Done\nship it"),
                "{finish:?}"
            );
        }
    }

    #[test]
    fn a_handoff_that_ended_badly_starts_no_session() {
        use dx_core::agent::{TurnFinish, TurnOutcome};

        let conversation = handed_off("## Done\nship it");

        for error in [
            dx_core::AgentError::Cancelled,
            dx_core::AgentError::Provider(dx_core::ProviderError::Other("failed".into())),
        ] {
            assert_eq!(handoff_seed(&Err(error.into()), &conversation, 2), None);
        }

        for finish in [
            TurnFinish::MaxSteps,
            TurnFinish::InputRequired,
            TurnFinish::PlanPresented,
            TurnFinish::ModeChanged,
        ] {
            let result = Ok(TurnOutcome { steps: 1, finish });

            assert_eq!(
                handoff_seed(&result, &conversation, 2),
                None,
                "a {finish:?} handoff started a session"
            );
        }

        // A completed turn with nothing to carry over is still no brief.
        let empty = handed_off("   ");

        assert_eq!(
            handoff_seed(
                &Ok(TurnOutcome {
                    steps: 1,
                    finish: TurnFinish::Stop,
                }),
                &empty,
                2,
            ),
            None,
            "an empty reply seeded a session"
        );
    }
}
