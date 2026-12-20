//! One turn: submitting a prompt, running the agent, and settling the boundary.
//!
//! The loop decides when a turn may start; this module owns what a turn does
//! with the commands that arrive while it runs, and what the turn boundary
//! applies once it ends. Every started turn ends here, so a failed or cancelled
//! turn never leaves the queue, the mode, or a pending session switch unclear.

use dx_core::agent::{TurnFinish, TurnOutcome};
use dx_core::content::ImageInput;
use dx_core::event::{AgentEvent, UserMessageSource};
use dx_core::message::{Conversation, Message};
use dx_core::policy::Mode;
use dx_tools::ManagedProcesses;
use dx_tui::bridge::{ModelRow, TuiCommand, UiControl};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::events::Events;
use super::handoff::{HANDOFF_INSTRUCTION, handoff_seed};
use super::lifecycle::session_has_model;
use super::queue::Queue;
use super::session::new_session;
use super::warming::Warming;
use super::{Discovery, Runtime, btw, mode, model, processes, queue};
use crate::compose::Session;
use crate::session::SessionJournal;

/// One started turn's shared bookkeeping, before its run future is polled.
pub(crate) struct PreparedTurn {
    pub(crate) cancel: CancellationToken,
    pub(crate) journal: Option<std::sync::Arc<SessionJournal>>,
    pub(crate) processes: std::sync::Arc<ManagedProcesses>,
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
/// Publication belongs to the adapter: the legacy driver emits its stamped
/// control and error event, while the session actor publishes its bounded
/// transition and event. This helper only mutates shared state.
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

    pub(super) fn turn_events(
        &self,
        session: &Session,
        events: &Events,
        provider_failures: dx_core::event::ProviderFailureSender,
    ) -> dx_core::event::EventEmitter {
        events
            .agent()
            .scoped(self.cancel.clone())
            .with_provider_failures(provider_failures, session.selected_route().id())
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

        let late_steering = session.agent.take_pending_steering();
        let mut late_queued_ids = Vec::new();

        for text in late_steering.into_iter().filter(|text| !text.is_empty()) {
            let id = uuid::Uuid::new_v4().to_string();

            if let Some(journal) = &session.journal
                && let Err(error) = journal.queue_add(id.clone(), text.clone()).await
            {
                queue.pause();

                return Err(error);
            }

            queue.commit_add(crate::session::QueuedInput {
                id: id.clone(),
                text,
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

/// One event from the shared turn select: completion or a live command.
enum TurnStep<C> {
    Finished(Result<TurnOutcome, dx_core::AgentError>),
    Command(Option<C>),
}

/// Poll the agent run and the live command channel with completion priority.
///
/// A finished run wins over a command that arrived at the same instant.
/// Otherwise a prompt sent exactly at the turn boundary can be swallowed as
/// steering for the turn that just ended, and the next turn never begins (so
/// per-turn limits never reset).
async fn select_turn_step<F, Fut, C>(run: &mut std::pin::Pin<&mut F>, command: Fut) -> TurnStep<C>
where
    F: std::future::Future<Output = Result<TurnOutcome, dx_core::AgentError>>,
    Fut: std::future::Future<Output = Option<C>>,
{
    tokio::select! {
        biased;
        result = run.as_mut() => TurnStep::Finished(result),
        command = command => TurnStep::Command(command),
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
    let mut message = Message::user_with_images(Some(text.to_owned()), images);
    if source == UserMessageSource::Swarm {
        message = message.with_source(dx_core::message::MessageSource::Swarm);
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

    session.conversation.push(message.clone());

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
    let journal = session.journal.clone();
    let processes = std::sync::Arc::clone(&session.processes);
    let conversation = std::mem::take(&mut session.conversation);

    Ok(PreparedTurn {
        cancel,
        journal,
        processes,
        conversation,
        turn_started,
    })
}

/// What the driver asked for during a turn and applies at its boundary.
#[derive(Default)]
pub(super) struct Boundary {
    /// A model picked during a turn. A request needs a settled boundary to
    /// pick it up, so it is held rather than swapped under the running turn.
    pub(super) model: Option<ModelRow>,
    /// A mode picked during a turn.
    pub(super) mode: Option<Mode>,
    /// A new session requested mid-turn.
    pub(super) new_session: Option<(Option<Mode>, Option<String>)>,
    /// Conversation length just before the `/handoff` turn starts.
    pub(super) handoff: Option<usize>,
}

/// `TuiCommand::Submit` and `TuiCommand::Steer` while the driver is idle.
///
/// A prompt that cannot run yet is queued instead of refused, so nothing the
/// user typed is lost while `/model` or discovery is still outstanding.
pub(super) async fn submit(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    prompt: String,
    attachments: Vec<String>,
    events: &Events,
) {
    submit_from(
        session,
        runtime,
        discovery,
        command_rx,
        Submission {
            prompt,
            attachments: &attachments,
            source: dx_core::event::UserMessageSource::Submitted,
        },
        events,
    )
    .await;
}

/// `TuiCommand::Swarm`: run the instructions dx wrote for a swarm's coordinator.
///
/// The message is the conversation's user turn, but it is not text the user
/// typed, so its preamble carries a source of its own and a frontend draws a
/// card instead of echoing it. Everything else is a submitted prompt: a model
/// and a settled discovery are required, and a prompt that cannot run yet is
/// queued rather than lost.
pub(super) async fn submit_swarm(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    prompt: String,
    events: &Events,
) {
    submit_from(
        session,
        runtime,
        discovery,
        command_rx,
        Submission {
            prompt,
            attachments: &[],
            source: dx_core::event::UserMessageSource::Swarm,
        },
        events,
    )
    .await;
}

/// One prompt on its way to a turn: the typed text, the stable image
/// identities an ordinary submission names, and the origin the frontend needs.
struct Submission<'a> {
    prompt: String,
    attachments: &'a [String],
    source: dx_core::event::UserMessageSource,
}

/// Submit one prompt with the origin its frontend needs.
async fn submit_from(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    submission: Submission<'_>,
    events: &Events,
) {
    let Submission {
        prompt,
        attachments,
        source,
    } = submission;

    if prompt.trim().is_empty() {
        return;
    }

    if !session_has_model(session) {
        defer_prompt(
            runtime,
            session,
            prompt,
            attachments,
            "no model is selected: choose one with /model before sending a prompt".to_owned(),
            events,
        )
        .await;

        return;
    }

    if let Some(pending) = discovery.pending() {
        defer_prompt(
            runtime,
            session,
            prompt,
            attachments,
            pending.message().to_owned(),
            events,
        )
        .await;

        return;
    }

    if !submit_prompt(session, runtime, prompt, attachments, None, source, events).await {
        return;
    }

    run(session, runtime, discovery, command_rx, events).await;
}

/// Hold a prompt the driver cannot run yet and keep its images visible.
///
/// The queue carries text only. The pending images stay in [`Runtime`], so
/// their tokens are republished for the draft with a warning that says the
/// queued prompt did not carry them.
async fn defer_prompt(
    runtime: &mut Runtime,
    session: &Session,
    prompt: String,
    attachments: &[String],
    message: String,
    events: &Events,
) {
    runtime.queue.add(prompt, &session.journal, events).await;

    if attachments.is_empty() {
        events.send(AgentEvent::Warning { message }).await;

        return;
    }

    queue::restore_selected(runtime, attachments, events);
    events
        .send(AgentEvent::Warning {
            message: format!(
                "{message}; the prompt was queued without its images, which are back in the draft"
            ),
        })
        .await;
}

/// `TuiCommand::Handoff`: run the briefing turn and seed the next session.
pub(super) async fn handoff(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    events: &Events,
) {
    if !session_has_model(session) {
        events
            .send(AgentEvent::Warning {
                message: "no model is selected: choose one with /model before handing off"
                    .to_owned(),
            })
            .await;

        return;
    }

    if let Some(pending) = discovery.pending() {
        events
            .send(AgentEvent::Warning {
                message: pending.message().to_owned(),
            })
            .await;

        return;
    }

    if !submit_prompt(
        session,
        runtime,
        HANDOFF_INSTRUCTION.to_owned(),
        &[],
        None,
        dx_core::event::UserMessageSource::Submitted,
        events,
    )
    .await
    {
        return;
    }

    runtime.boundary.handoff = Some(session.conversation.len());

    run(session, runtime, discovery, command_rx, events).await;
}

/// `TuiCommand::ActivateSkill`: load the skill with its value substituted, then
/// run one turn from the skill-bearing conversation when a value was supplied.
pub(super) async fn activate_skill_command(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    name: String,
    value: Option<String>,
    events: &Events,
) {
    let value = value.filter(|value| !value.trim().is_empty());

    if !activate_skill(session, &name, value.as_deref(), events).await {
        return;
    }

    if value.is_none() {
        return;
    }

    if let Some(pending) = discovery.pending() {
        runtime.pending_skill_turn = true;
        events
            .send(AgentEvent::Warning {
                message: pending.message().to_owned(),
            })
            .await;

        return;
    }

    run(session, runtime, discovery, command_rx, events).await;
}

/// Run the turn a skill value asked for once startup discovery has settled.
pub(super) async fn run_pending_skill_turn(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    events: &Events,
) {
    run(session, runtime, discovery, command_rx, events).await;
}

/// Load a skill on explicit user request and journal it as a user message.
///
/// The message is replayed on resume; `history_entries` rebuilds the same
/// `Skill` card the live event produces instead of echoing the instructions as
/// prose.
async fn activate_skill(
    session: &mut Session,
    name: &str,
    value: Option<&str>,
    events: &Events,
) -> bool {
    let document = match session.skills.load(name) {
        Ok(document) => document,
        Err(message) => {
            events.send(AgentEvent::Error { message }).await;

            return false;
        }
    };
    let (text, truncated) = match dx_tools::skill::format_skill(
        &document,
        dx_tools::SkillLoadSource::User,
        value,
        session.max_output_bytes,
    ) {
        Ok(formatted) => formatted,
        Err(message) => {
            events.send(AgentEvent::Error { message }).await;

            return false;
        }
    };

    if truncated {
        events
            .send(AgentEvent::Warning {
                message: format!("skill `{name}` was truncated to fit the output limit"),
            })
            .await;
    }

    if let Err(error) = commit_prompt_message(
        session,
        &text,
        Vec::new(),
        None,
        UserMessageSource::Submitted,
    )
    .await
    {
        events
            .send(AgentEvent::Error {
                message: format!("cannot record the skill message: {error}"),
            })
            .await;

        return false;
    }

    events.control(UiControl::SkillLoaded {
        name: name.to_owned(),
        content: text,
        truncated,
    });

    true
}

/// Run the next queued prompt.
///
/// Returns `false` when the prompt could not be journaled, so the caller can
/// hold the queue instead of dropping what the user typed.
pub(super) async fn run_queued(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    text: String,
    queue_id: Option<String>,
    events: &Events,
) -> bool {
    if !submit_prompt(
        session,
        runtime,
        text,
        &[],
        queue_id,
        dx_core::event::UserMessageSource::Submitted,
        events,
    )
    .await
    {
        return false;
    }

    run(session, runtime, discovery, command_rx, events).await;

    true
}

/// Journal one submitted prompt and, when it came from the queue, consume it.
///
/// A queued follow-up leaves the queue because this message record carries its
/// id, so consuming it and recording the user message are one transition: no
/// crash can lose the prompt or leave it both queued and sent. The record is
/// durable before the model sees the prompt, because the queue entry it
/// replaces is already on the disk.
async fn submit_prompt(
    session: &mut Session,
    runtime: &mut Runtime,
    text: String,
    attachment_ids: &[String],
    queue_id: Option<String>,
    source: dx_core::event::UserMessageSource,
    events: &Events,
) -> bool {
    let images = match runtime.attachments.select(attachment_ids) {
        Ok(images) => images,
        Err(message) => {
            // The composer already marked this submission as a turn. A select
            // that fails closed starts no turn, so the frontend must receive the
            // normal error that abandons that waiting state.
            events.send(AgentEvent::Error { message }).await;

            return false;
        }
    };

    // A notice queued behind a cancel, or while the idle wake was disabled, is
    // delivered with this prompt rather than never or one turn late.
    if deliver_queued_notices(session, runtime, events, true)
        .await
        .is_err()
    {
        // The prompt was refused before the model saw it; republish the tokens
        // so the images the draft named stay visible and removable.
        queue::restore_selected(runtime, attachment_ids, events);

        return false;
    }

    let queued = queue_id.is_some();

    if let Err(error) =
        commit_prompt_message(session, &text, images.clone(), queue_id, source).await
    {
        events
            .send(AgentEvent::Error {
                message: format!("the session journal stopped accepting input: {error}"),
            })
            .await;
        // Nothing was journaled, so the named images never left the draft:
        // restore their tokens before reporting the refusal.
        queue::restore_selected(runtime, attachment_ids, events);

        return false;
    }

    let source = if queued {
        runtime.queue.pop_front();
        runtime.queue.emit(events);
        UserMessageSource::Queued
    } else {
        source
    };

    // Only the accepted submission forgets its images: a refused journal write
    // left the draft's pending images untouched above.
    runtime.attachments.consume(attachment_ids);
    events
        .send(AgentEvent::UserMessage {
            text,
            source,
            images,
            delivery_id: None,
        })
        .await;

    true
}

/// Run one turn and settle its boundary.
async fn run(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    events: &Events,
) {
    let result = execute_turn(session, runtime, command_rx, events).await;

    handle_turn_end(session, runtime, discovery, events, &result).await;
}

pub(super) async fn execute_turn(
    session: &mut Session,
    runtime: &mut Runtime,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    events: &Events,
) -> Result<TurnOutcome, dx_core::AgentError> {
    let mut prepared = {
        let mut host = TurnContext {
            queue: &mut runtime.queue,
            warming: &mut runtime.warming,
            reported_journal_failure: &mut runtime.reported_journal_failure,
        };

        match prepare_turn(session, &mut host, CancellationToken::new()).await {
            Ok(prepared) => prepared,
            Err(failure) => {
                if let Some(message) = failure.event {
                    events.send(AgentEvent::Error { message }).await;
                }

                return Err(failure.error);
            }
        }
    };
    let mut conversation = prepared.take_conversation();
    let cancel = prepared.cancel.clone();
    let outcome = {
        let turn_events =
            prepared.turn_events(session, events, runtime.frontend.provider_failures());
        let run = session.agent.run(&mut conversation, &turn_events, &cancel);

        tokio::pin!(run);

        loop {
            match select_turn_step(&mut run, command_rx.recv()).await {
                TurnStep::Finished(result) => break result,
                TurnStep::Command(Some(command)) => {
                    handle_while_running(
                        command,
                        session,
                        runtime,
                        &prepared.processes,
                        &prepared.journal,
                        &cancel,
                        events,
                    )
                    .await;
                }
                TurnStep::Command(None) => {
                    cancel.cancel();
                    break Err(dx_core::AgentError::Cancelled);
                }
            }
        }
    };
    prepared.restore_conversation(conversation);

    if let Err(error) = prepared
        .settle(session, &mut runtime.queue, &mut runtime.warming, &outcome)
        .await
        && !runtime.report_journal_failure(session, events).await
    {
        events
            .send(AgentEvent::Error {
                message: format!("cannot settle the turn: {error}"),
            })
            .await;
    }

    if !runtime.queue.is_empty() {
        runtime.queue.emit(events);
    }

    outcome
}

/// Apply one command that arrived while a turn was running.
///
/// Nothing here may start a second turn: the loop owns that boundary. A model
/// or mode picked now is held until the turn ends.
async fn handle_while_running(
    command: TuiCommand,
    session: &Session,
    runtime: &mut Runtime,
    processes: &ManagedProcesses,
    journal: &Option<std::sync::Arc<SessionJournal>>,
    cancel: &CancellationToken,
    events: &Events,
) {
    match command {
        TuiCommand::Cancel => {
            cancel.cancel();
            // Latch before cancelling the children: their reports arrive later
            // and must not wake a new turn.
            runtime.cancelled_by_user = true;
            // Esc stops the coordinator's own turn, not the swarm: the members
            // work in their own contexts, and Ctrl-C is the interrupt that
            // pauses them with it.
            interrupt_turn(session, events).await;
        }
        TuiCommand::CancelAll => {
            cancel.cancel();
            runtime.cancelled_by_user = true;
            pause_children(session, events).await;
        }
        TuiCommand::Steer(text) => session.agent.steer(text),
        TuiCommand::Queue(text) => {
            runtime.queue.add(text, journal, events).await;
        }
        TuiCommand::Dequeue => {
            queue::retract(session, runtime, events).await;
        }
        TuiCommand::ChatGptOpenBrowser
        | TuiCommand::ChatGptPaste(_)
        | TuiCommand::ChatGptCancel => {}
        TuiCommand::SaveApiKey { .. } | TuiCommand::ChatGptLogin | TuiCommand::Logout { .. } => {
            events
                .send(AgentEvent::Warning {
                    message: "finish the current turn before logging in/out".to_owned(),
                })
                .await;
        }
        TuiCommand::SelectModel(model) => {
            super::invalidate_usage_limits(
                session,
                runtime,
                crate::metrics::limits::MODEL_CHANGED_REASON,
            );
            events
                .send(AgentEvent::Warning {
                    message: format!(
                        "model `{}` will be applied at the next turn boundary",
                        model.label()
                    ),
                })
                .await;
            runtime.boundary.model = Some(model);
        }
        TuiCommand::SetReasoningEffort(effort) => {
            model::apply_reasoning(session, effort, events).await;
        }
        TuiCommand::SetMode(mode) => {
            runtime.boundary.mode = Some(mode);
            session.agent.request_mode(mode);
        }
        TuiCommand::Attach {
            path,
            bytes,
            media_type,
        } => {
            queue::attach(runtime, session, path, bytes, media_type, events).await;
        }
        TuiCommand::PasteClipboard => {
            queue::paste(runtime, session, events).await;
        }
        TuiCommand::Submit {
            prompt,
            attachments,
        } => {
            if !attachments.is_empty() {
                queue::restore_selected(runtime, &attachments, events);
                events.send(AgentEvent::Warning {
                    message: "a prompt queued during a turn cannot carry images; the images are back in the draft"
                        .to_owned(),
                }).await;
            }

            runtime.queue.add(prompt, journal, events).await;
        }
        TuiCommand::RemoveAttachment { id } => {
            queue::remove(runtime, journal, &id, events).await;
        }
        TuiCommand::NewSession { mode, seed } => {
            runtime.boundary.new_session = Some((mode, seed));
            events
                .send(AgentEvent::Warning {
                    message: "the new session starts at the turn boundary".to_owned(),
                })
                .await;
        }
        TuiCommand::ResumeSession(_) => {
            events
                .send(AgentEvent::Warning {
                    message: "finish the current turn before switching sessions".to_owned(),
                })
                .await;
        }
        TuiCommand::Fork => {
            events
                .send(AgentEvent::Warning {
                    message: "finish the current turn before forking".to_owned(),
                })
                .await;
        }
        TuiCommand::Handoff => {
            events
                .send(AgentEvent::Warning {
                    message: "finish the current turn before handing off".to_owned(),
                })
                .await;
        }
        TuiCommand::Rewind { .. } => {
            events
                .send(AgentEvent::Warning {
                    message: "finish the current turn before rewinding".to_owned(),
                })
                .await;
        }
        TuiCommand::Btw { id, question } => {
            // Use only the last request dispatched by this turn.
            btw::ask_during_turn(session, runtime, id, question, journal.clone(), events).await;
        }
        TuiCommand::BtwCancel(id) => btw::cancel(runtime, id).await,
        // Reading a member's journal only displays what it already recorded, so
        // it is answered mid-turn instead of waiting for the boundary.
        TuiCommand::OpenMember { agent } => {
            super::open_member(session, runtime, agent, events).await;
        }
        TuiCommand::UsageLimits { panel_generation } => {
            super::open_usage_limits(session, runtime, panel_generation);
        }
        TuiCommand::UsageLimitsClosed { panel_generation } => {
            runtime.limits.close(panel_generation);
        }
        TuiCommand::UsageSnapshot {
            panel_generation,
            request_generation,
            scope,
        } => {
            super::request_usage_snapshot(
                session,
                runtime,
                panel_generation,
                request_generation,
                scope,
                events,
            );
        }
        TuiCommand::ListSessions => {
            runtime
                .lifecycle
                .publish_session_list(&runtime.paths, &runtime.canonical_root);
        }
        TuiCommand::ProcessList => {
            processes::emit(processes, &runtime.processes, events);
        }
        TuiCommand::InspectProcess { request, id } => {
            processes::publish_detail(processes, &runtime.processes, request, id);
        }
        TuiCommand::ProcessView(id) => processes::view(processes, id, events).await,
        TuiCommand::ProcessStop(id) => {
            processes::stop(processes, &runtime.processes, id, events).await;
        }
        TuiCommand::ActivateSkill { .. } => {
            events
                .send(AgentEvent::Warning {
                    message: "finish the current turn before loading a skill".to_owned(),
                })
                .await;
        }
        // Finishing only pauses members and journals, so it is allowed while the
        // session's own turn runs. Starting a swarm submits the coordinator's own
        // turn, which cannot begin inside the one that is running, and changing
        // the budget mid-turn would answer the coordinator with a notice it
        // cannot read until this turn ends.
        TuiCommand::Swarm(dx_tui::bridge::SwarmCommand::Finish) => {
            super::swarm::finish(session, events).await;
        }
        TuiCommand::Swarm(_) => {
            events
                .send(AgentEvent::Warning {
                    message: "finish the current turn before changing the swarm".to_owned(),
                })
                .await;
        }
        // A message to a member is delivered now: it never touches this turn's
        // conversation, and the member may be waiting for it.
        TuiCommand::MessageMember { target, text } => {
            super::swarm::message_member(session, &target, &text, events).await;
        }
        TuiCommand::Quit => {
            runtime.quit = true;
            session.agent.steer("");
            cancel.cancel();
            pause_children(session, events).await;
            runtime.btw.stop().await;
        }
    }
}

pub(super) async fn handle_turn_end(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    events: &Events,
    result: &Result<TurnOutcome, dx_core::AgentError>,
) {
    // A model or mode chosen during the turn applies at this boundary, where
    // the next request will pick it up.
    if let Some(model) = runtime.boundary.model.take() {
        runtime.warming.reset().await;
        let before = (session.agent.model().to_owned(), session.selected_route());
        model::apply_model(session, &model, events, &runtime.lifecycle).await;
        if (session.agent.model().to_owned(), session.selected_route()) != before {
            super::invalidate_usage_limits(
                session,
                runtime,
                crate::metrics::limits::MODEL_CHANGED_REASON,
            );
        }
    }

    if let Some(mode) = runtime.boundary.mode.take() {
        runtime.warming.reset().await;
        mode::switch(session, mode, &mut discovery.mcp, events).await;
    }

    let handoff = if let Some(boundary) = runtime.boundary.handoff.take() {
        let brief = handoff_seed(result, &session.conversation, boundary);

        if brief.is_none() {
            events
                .send(AgentEvent::Warning {
                    message:
                        "the handoff produced no brief; no new session was started by the handoff"
                            .to_owned(),
                })
                .await;
        }

        brief
    } else {
        None
    };

    // Resolve both intents before replacing the conversation. An explicit
    // `/new` wins over a handoff brief, so only one session switch can happen.
    let next_session = runtime
        .boundary
        .new_session
        .take()
        .or_else(|| handoff.map(|brief| (Some(session.mode), Some(brief))));

    if let Some((mode, seed)) = next_session {
        new_session(session, runtime, discovery, events, mode, seed).await;
    }

    runtime.queue.emit(events);
    processes::emit(&session.processes, &runtime.processes, events);

    // The turn may have created files; keep `@` completion current without
    // making the next prompt wait for a walk.
    runtime
        .frontend
        .refresh_project_files(&runtime.project_root);
}

/// Say what an interrupt of the coordinator's own turn left running.
///
/// The members are independent: they work in their own contexts and their
/// reports arrive at the next boundary. A silent interrupt reads as "the swarm
/// stopped too", so the one line names what does stop them.
///
/// Swarm members and plain children are counted apart: `/swarm finish` ends a
/// swarm, and would be wrong advice for a child that is not on its board.
pub(super) async fn interrupt_turn(session: &Session, events: &Events) {
    let Some(state) = &session.agents else {
        return;
    };

    let members = state.swarm.working_member_count();
    let children = state.registry.working().saturating_sub(members);

    let message = match (members, children) {
        (0, 0) => return,
        (0, children) => format!(
            "{children} child agent{} still working · ctrl-c stops {} too",
            if children == 1 { "" } else { "s" },
            if children == 1 { "it" } else { "them" }
        ),
        (members, _) => format!(
            "{members} member{} still working · ctrl-c stops them too · /swarm finish ends the swarm",
            if members == 1 { "" } else { "s" }
        ),
    };

    events.send(AgentEvent::Warning { message }).await;
}

/// Pause every member the session started, and say how many were paused.
///
/// A member's turn is meaningless once its parent stopped, and leaving one
/// running means spending money with nobody to read the result. The members are
/// kept, not forgotten: their interrupted state is journaled, and they continue
/// only when something wakes them.
///
/// This is the user's own stop — Ctrl-C, quit, or an interrupt while nothing can
/// be recorded — so the swarm is not chased afterwards: a paused swarm is not a
/// stuck one.
pub(super) async fn pause_children(session: &Session, events: &Events) {
    let Some(state) = &session.agents else {
        return;
    };

    let paused = state.pause_members().await;

    if paused > 0 {
        state.swarm.note_user_pause();

        events
            .send(AgentEvent::Warning {
                message: format!(
                    "paused {paused} child agent{}; their worktrees were kept",
                    if paused == 1 { "" } else { "s" }
                ),
            })
            .await;
    }
}

/// Inject every queued notice into the root conversation.
///
/// Agent reports come first, then process exits, because a child's report is
/// usually what the user is waiting for. `Agent::deliver_notice` journals and
/// announces each message, so this is the only write path. Returns whether a
/// notice was delivered. A failed injection is reported and the notice is not
/// retried: a report stays readable through `agent_status` and `/agents`, and
/// a process stays readable through `process_output`.
pub(super) async fn deliver_queued_notices(
    session: &mut Session,
    runtime: &mut Runtime,
    events: &Events,
    include_process: bool,
) -> Result<bool, ()> {
    if runtime.report_journal_failure(session, events).await {
        return Err(());
    }

    let delivery = super::notices::deliver_pending(
        session,
        &mut runtime.processes.notices,
        super::notices::NoticeScope {
            agents: true,
            process: include_process,
        },
    )
    .await;
    let result = delivery.result();
    for event in delivery.events() {
        events.agent().send(event).await;
    }
    result
}

/// Deliver queued child reports and run a turn so the model can act on them.
///
/// This is the idle path: children finished after the parent's turn ended, and
/// the notices are the only reason to spend another request. Returns `false`
/// when there was nothing to deliver or the turn did not run.
pub(super) async fn deliver_pending_notices(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    events: &Events,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    include_process: bool,
) -> bool {
    // A wake turn is a turn too: it must not start with half the tools
    // registered. The notice stays queued and is delivered once discovery
    // settles, which is the same reason a submitted prompt waits.
    if discovery.pending().is_some() {
        return false;
    }

    // An unrelated wake (or a notice already read through `agent_wait`) costs
    // one loop iteration, not a request.
    match deliver_queued_notices(session, runtime, events, include_process).await {
        Ok(true) => {}
        Ok(false) | Err(()) => return false,
    }

    // The wake turn reads the live command channel, so Ctrl-C, Esc, and quit end
    // it exactly as they end a user turn. A turn nobody can cancel is a turn
    // nobody can escape, and this one spends money unattended.
    run(session, runtime, discovery, command_rx, events).await;

    true
}

#[cfg(test)]
mod tests {
    use dx_core::agent::{TurnFinish, TurnOutcome};

    use super::{TurnStep, select_turn_step};

    #[tokio::test]
    async fn completion_wins_when_run_and_command_are_both_ready() {
        let run = async {
            Ok(TurnOutcome {
                steps: 1,
                finish: TurnFinish::Stop,
            })
        };
        tokio::pin!(run);
        let command = std::future::ready(Some("simultaneous".to_owned()));

        let step = select_turn_step(&mut run, command).await;

        match step {
            TurnStep::Finished(Ok(outcome)) => {
                assert_eq!(outcome.finish, TurnFinish::Stop);
            }
            TurnStep::Finished(other) => panic!("unexpected finish: {other:?}"),
            TurnStep::Command(command) => {
                panic!("command must not win over a ready completion: {command:?}")
            }
        }
    }
}
