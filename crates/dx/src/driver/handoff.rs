//! The `/handoff` brief.
//!
//! A handoff starts the next session from a written brief rather than from a
//! replay of this transcript. What counts as the brief is decided here: only a
//! final reply appended by this turn, never earlier assistant prose or
//! commentary attached to a tool call.

use dx_core::agent::{TurnFinish, TurnOutcome};

/// What `/handoff` asks the model to write, so the next session starts from a
/// brief rather than from a replay of this transcript.
///
/// The four sections are fixed: the new session's seed prompt is this reply, and
/// a reader (human or agent) needs to know what landed, what did not, the state
/// the next agent walks into, and what to do next, in that order.
pub(super) const HANDOFF_INSTRUCTION: &str = "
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
pub(super) fn handoff_seed(
    result: &Result<TurnOutcome, dx_core::AgentError>,
    conversation: &dx_core::Conversation,
    boundary: usize,
) -> Option<String> {
    match result {
        Ok(turn) if matches!(turn.finish, TurnFinish::Stop | TurnFinish::Length) => {
            handoff_brief(conversation, boundary)
        }
        Ok(_) | Err(_) => None,
    }
}

/// Accept only a final reply appended by this turn, never earlier assistant
/// prose or commentary attached to a tool call.
pub(super) fn handoff_brief(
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
