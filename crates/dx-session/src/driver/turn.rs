//! One turn: submitting a prompt, running the agent, and settling the boundary.
//!
//! The loop decides when a turn may start; this module owns what a turn does
//! with the commands that arrive while it runs, and what the turn boundary
//! applies once it ends. Every started turn ends here, so a failed or cancelled
//! turn never leaves the queue, the mode, or a pending session switch unclear.

use dx_core::agent::{TurnFinish, TurnOutcome};
use dx_core::content::ImageInput;
use dx_core::event::UserMessageSource;
use dx_core::message::{Conversation, Message};
use tokio_util::sync::CancellationToken;

use super::queue::Queue;
use super::warming::Warming;
use crate::compose::Session;

/// One started turn's shared bookkeeping, before its run future is polled.
pub(crate) struct PreparedTurn {
    pub(crate) cancel: CancellationToken,
    conversation: Conversation,
    turn_started: tokio::time::Instant,
}

/// The runtime services a shared turn reads and updates.
pub(crate) struct TurnContext<'a> {
    pub queue: &'a mut Queue,
    pub warming: &'a mut Warming,
    pub reported_journal_failure: &'a mut bool,
}

/// A blocked journal observed by shared turn code.
///
/// The actor publishes the transition and error after this state change.
pub(crate) struct JournalFailure {
    pub cause: String,
    pub newly_paused: bool,
}

/// Report a blocked journal once, pausing the queue.
pub(crate) fn journal_failure(
    session: &Session,
    queue: &mut Queue,
    reported: &mut bool,
) -> Option<JournalFailure> {
    let Some(cause) = session
        .journal
        .as_ref()
        .and_then(|journal| journal.failure())
        .map(str::to_owned)
    else {
        *reported = false;
        return None;
    };

    let newly_paused = if !*reported {
        *reported = true;
        queue.pause();
        true
    } else {
        false
    };

    Some(JournalFailure {
        cause,
        newly_paused,
    })
}

/// Queue identities created by a turn's durable settlement.
pub(crate) struct SettledTurn {
    pub(crate) late_queued_ids: Vec<String>,
}

impl PreparedTurn {
    /// Move the turn's conversation out so the run future can borrow it while
    /// the rest of the prepared state remains directly accessible.
    pub(crate) fn take_conversation(&mut self) -> Conversation {
        std::mem::take(&mut self.conversation)
    }

    pub(crate) fn restore_conversation(&mut self, conversation: Conversation) {
        self.conversation = conversation;
    }

    /// Restore the conversation and durably settle the turn boundary.
    ///
    /// Late steering that arrived after the last agent boundary is appended
    /// behind work already scheduled during the turn, matching execution and
    /// reserved identity order. Every queue addition and pause write is durable
    /// before the caller reports settlement; a failed write leaves the queue
    /// paused and returns the error for adapter publication.
    pub(crate) async fn settle(
        self,
        session: &mut Session,
        queue: &mut Queue,
        warming: &mut Warming,
        outcome: &Result<TurnOutcome, dx_core::AgentError>,
    ) -> Result<SettledTurn, crate::session::SessionError> {
        session.conversation = self.conversation;

        if outcome.is_ok() {
            warming.record_normal_activity(self.turn_started);
        }

        if let Some(agents) = &session.agents {
            agents.swarm.set_root_turn(false);
        }

        let late_steering = session.agent.take_pending_steering_entries();
        let mut late_queued_ids = Vec::new();

        for entry in late_steering
            .into_iter()
            .filter(|entry| !entry.text.is_empty())
        {
            let id = uuid::Uuid::new_v4().to_string();

            if let Some(journal) = &session.journal
                && let Err(error) = journal
                    .queue_add_skill(id.clone(), entry.text.clone(), entry.skill.clone())
                    .await
            {
                queue.pause();

                return Err(error);
            }

            queue.commit_add(crate::session::QueuedInput {
                id: id.clone(),
                text: entry.text,
                skill: entry.skill,
            });
            late_queued_ids.push(id);
        }

        match outcome {
            Ok(turn) if matches!(turn.finish, TurnFinish::Stop | TurnFinish::Length) => {
                if queue.is_empty() {
                    queue.unpause();
                }
            }
            Ok(_) | Err(_) => {
                if !queue.is_empty() {
                    queue.pause();

                    if let Some(journal) = &session.journal
                        && let Err(error) = journal.queue_paused(true).await
                    {
                        return Err(error);
                    }
                }
            }
        }

        Ok(SettledTurn { late_queued_ids })
    }
}

/// Journal one prompt message and put it in the live conversation.
///
/// Both the driver's submission path and the session actor use this one commit,
/// so a queued prompt replaces its queue entry in a single durable record and a
/// normal prompt is appended exactly once.
pub(crate) async fn commit_prompt_message(
    session: &mut Session,
    text: &str,
    images: Vec<ImageInput>,
    queue_id: Option<String>,
    source: UserMessageSource,
) -> Result<Message, crate::session::SessionError> {
    commit_prompt_message_with_skill(session, text, images, queue_id, source, None).await
}

/// Journal one explicit user skill invocation and put its formatted prompt in
/// the live conversation, keeping the typed invocation beside the content.
pub(crate) async fn commit_skill_message(
    session: &mut Session,
    text: &str,
    invocation: dx_core::event::SkillInvocation,
    truncated: bool,
) -> Result<Message, crate::session::SessionError> {
    commit_prompt_message_with_skill(
        session,
        text,
        Vec::new(),
        None,
        UserMessageSource::Submitted,
        Some((invocation, truncated)),
    )
    .await
}

/// Journal one delivered queued skill prompt, keeping its typed invocation
/// beside the prepared message and replacing its queue entry in one record.
pub(crate) async fn commit_queued_skill_message(
    session: &mut Session,
    text: &str,
    images: Vec<ImageInput>,
    queue_id: String,
    source: UserMessageSource,
    activation: &dx_core::event::SkillActivation,
) -> Result<Message, crate::session::SessionError> {
    commit_prompt_message_with_skill(
        session,
        text,
        images,
        Some(queue_id),
        source,
        Some((activation.invocation.clone(), activation.truncated)),
    )
    .await
}

async fn commit_prompt_message_with_skill(
    session: &mut Session,
    text: &str,
    images: Vec<ImageInput>,
    queue_id: Option<String>,
    source: UserMessageSource,
    skill: Option<(dx_core::event::SkillInvocation, bool)>,
) -> Result<Message, crate::session::SessionError> {
    let mut message = Message::user_with_images(Some(text.to_owned()), images);
    if source == UserMessageSource::Swarm {
        message = message.with_source(dx_core::message::MessageSource::Swarm);
    }
    if let Some((invocation, truncated)) = skill {
        message = message.with_skill_invocation(invocation, truncated);
    }
    let queued = queue_id.is_some();

    if let Some(journal) = &session.journal {
        let record = crate::session::JournalRecord::Message {
            queue_id,
            message: message.clone(),
        };
        if queued {
            journal.append_durable(record).await?;
        } else {
            journal.append(record).await?;
        }
    }

    session.conversation.push_at_turn(message.clone(), 0);

    Ok(message)
}

/// Why a turn could not start, plus the one notification its adapter may need.
pub(crate) struct PrepareError {
    pub(crate) error: dx_core::AgentError,
    pub(crate) event: Option<String>,
    pub(crate) queue_changed: bool,
}

/// Start the shared turn bookkeeping after route and journal preflight.
pub(crate) async fn prepare_turn(
    session: &mut Session,
    host: &mut TurnContext<'_>,
    cancel: CancellationToken,
) -> Result<PreparedTurn, PrepareError> {
    if let Err(error) = session.record_turn_route().await {
        let failure = journal_failure(session, host.queue, host.reported_journal_failure);
        let (event, queue_changed) = match failure {
            Some(failure) if failure.newly_paused => (
                Some(format!("Session writes are blocked: {}", failure.cause)),
                true,
            ),
            Some(_) => (None, false),
            None => (Some(error.to_string()), false),
        };

        return Err(PrepareError {
            error,
            event,
            queue_changed,
        });
    }
    if let Some(cause) = session
        .journal
        .as_ref()
        .and_then(|journal| journal.failure())
        .map(str::to_owned)
    {
        let failure = journal_failure(session, host.queue, host.reported_journal_failure);
        let queue_changed = failure.as_ref().is_some_and(|failure| failure.newly_paused);

        return Err(PrepareError {
            error: dx_core::AgentError::Journal(cause.clone()),
            event: queue_changed.then(|| format!("Session writes are blocked: {cause}")),
            queue_changed,
        });
    }

    // Every turn gets a fresh spawn budget: user turns and idle wake turns
    // alike, because the limit is per turn, not per session. The swarm's
    // watchdog also has to know the coordinator is busy: a swarm whose members
    // are quiet is not stuck while this turn is thinking.
    if let Some(agents) = &session.agents {
        agents.registry.begin_turn();
        agents.swarm.set_root_turn(true);
    }

    host.warming.stop_active().await;

    let turn_started = tokio::time::Instant::now();
    let conversation = std::mem::take(&mut session.conversation);

    Ok(PreparedTurn {
        cancel,
        conversation,
        turn_started,
    })
}
