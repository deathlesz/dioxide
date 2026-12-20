//! Driver task behind the TUI.
//!
//! The TUI only sends user intent; this task owns the conversation, queue,
//! attachments, model/mode changes, and journal writes. Agent events are
//! forwarded by a separate task so streaming never blocks the screen.
//!
//! This file is the loop: it decides *when* discovery settles, a turn starts, a
//! session transitions, or the driver stops. What each of those does lives with
//! the feature it belongs to — see `lifecycle` for session transitions.

use std::path::PathBuf;
use std::sync::Arc;

use dx_core::agent::ConversationSnapshot;
use dx_core::content::ImageInput;
use dx_core::event::{AgentEvent, EventEmitter, SequencedEvent};
use dx_core::subagent::ChildStatus;
use dx_tui::bridge::{TuiCommand, TuiEndpoints, UiControl};
use tokio::sync::{mpsc, oneshot};

use crate::compose::Session;
use crate::providers::Catalog;
use crate::session::{QueuedInput, SessionJournal};
use crate::state::StatePaths;
use crate::usage::UsageLedger;

mod auth;
mod btw;
mod events;
mod frontend;
mod handoff;
mod lifecycle;
pub(crate) mod mcp;
pub(crate) mod mode;
mod model;
pub(crate) mod notices;
mod processes;
mod queue;
mod rewind;
mod session;
mod swarm;
mod turn;
mod warming;

pub(crate) use lifecycle::{Adoption, bind_prepared as bind_prepared_session, session_has_model};
pub(crate) use queue::{Attachments, Queue};
pub(crate) use session::{ResumePolicyError, resume_policy};
/// Handing the coordinator its unread posts, shared with a headless swarm run.
pub(crate) use swarm::deliver_board_notices;
/// `/swarm`'s start, shared with a headless run so both frontends open a swarm
/// with the same hub call, the same name, and the same instructions.
pub(crate) use swarm::open_swarm;
pub(crate) use turn::commit_prompt_message;
pub(crate) use turn::{TurnContext, journal_failure, prepare_turn};
pub(crate) use warming::Warming;

use auth::Auth;
use btw::SideQuestions;
pub(crate) use events::Events;
use frontend::Frontend;
pub(crate) use frontend::attach_idle_wake;
use lifecycle::Lifecycle;
use mcp::McpRun;
use model::CatalogRun;
use processes::Processes;
use turn::Boundary;

pub struct DriverInit {
    /// The one event stream this session writes to. The spawner shares it, so
    /// child events reach the same forwarder as the root's.
    pub emitter: EventEmitter,
    pub event_rx: mpsc::UnboundedReceiver<SequencedEvent>,
    pub paths: StatePaths,
    pub ledger: Arc<UsageLedger>,
    pub project_root: PathBuf,
    pub queued: Vec<QueuedInput>,
    pub queue_paused: bool,
    pub attachments: Vec<ImageInput>,
    pub session_id: String,
    pub max_image_encoded_bytes: usize,
    /// Wake an idle agent when a background process exits.
    pub notify_on_exit: bool,
    /// Where each credential came from at startup.
    pub sources: crate::AuthSources,
}

/// The state that outlives every turn and every session transition.
///
/// Everything a single feature owns lives with that feature: the session-scoped
/// handles in [`Lifecycle`], credentials in [`Auth`], pending input in
/// [`Queue`] and [`Attachments`], process panels in [`Processes`], the side
/// request in [`SideQuestions`], turn-boundary intents in [`Boundary`], and
/// frontend-only publication in [`Frontend`].
struct Runtime {
    paths: StatePaths,
    ledger: Arc<UsageLedger>,
    project_root: PathBuf,
    /// Canonical form of `project_root`, shared by every session comparison.
    canonical_root: PathBuf,
    lifecycle: Lifecycle,
    auth: Auth,
    queue: Queue,
    attachments: Attachments,
    processes: Processes,
    btw: SideQuestions,
    warming: Warming,
    limits: crate::metrics::limits::LimitsController,
    boundary: Boundary,
    frontend: Frontend,
    /// What the running turn last sent, so a side question can read it.
    snapshot: ConversationSnapshot,
    /// Set when the journal cannot accept another write; reported once.
    reported_journal_failure: bool,
    /// A skill with a value was activated while startup discovery still ran;
    /// its turn begins as soon as the tool list is complete.
    pending_skill_turn: bool,
    /// Set when the user cancelled a turn.
    ///
    /// A cancel must leave the session idle until the user speaks again. Without
    /// this, the cancelled children still report, their notices wake the driver,
    /// and a fresh turn starts by itself — so a cancel looks like it did nothing
    /// while quietly spending money.
    cancelled_by_user: bool,
    quit: bool,
}

/// Start the limits read for one usage-panel open.
fn open_usage_limits(session: &Session, runtime: &Runtime, panel_generation: u64) {
    let token = crate::metrics::limits::LimitsToken {
        panel_generation,
        route: session.selected_route(),
        auth_generation: runtime.auth.generation(),
    };

    runtime.limits.open(token, session.routing.clone());
}

/// Label any open panel's limits stale after a model, route, or account change.
fn invalidate_usage_limits(session: &Session, runtime: &Runtime, reason: &'static str) {
    runtime.limits.invalidate(reason, session.selected_route());
}

/// Start one offline usage snapshot read for the open panel.
///
/// The read runs on the blocking pool and answers with a control message
/// tagged by panel, request, and scope. A session-scoped request always reads
/// the session the driver currently owns, regardless of the id the composer
/// sent.
fn request_usage_snapshot(
    session: &Session,
    runtime: &Runtime,
    panel_generation: u64,
    request_generation: u64,
    scope: dx_core::metrics::UsageScope,
    events: &Events,
) {
    let scope = match scope {
        dx_core::metrics::UsageScope::AllTime => dx_core::metrics::UsageScope::AllTime,
        dx_core::metrics::UsageScope::Session { .. } => {
            let current = session
                .current_session
                .lock()
                .map(|id| id.clone())
                .unwrap_or_else(|poison| poison.into_inner().clone())
                .or_else(|| {
                    session
                        .journal
                        .as_ref()
                        .map(|journal| journal.id().to_string())
                });

            match current {
                Some(session_id) => dx_core::metrics::UsageScope::Session { session_id },
                None => {
                    events.control(UiControl::UsageSnapshot {
                        panel_generation,
                        request_generation,
                        scope,
                        result: Err("this session has not been recorded yet".to_owned()),
                    });

                    return;
                }
            }
        }
    };

    let paths = runtime.paths.clone();
    let reply_events = events.clone();
    let reply_scope = scope.clone();

    tokio::spawn(async move {
        let loaded =
            tokio::task::spawn_blocking(move || crate::metrics::load_snapshot(&paths, scope));
        let result = match loaded.await {
            Ok(result) => result.map(Box::new),
            Err(error) => Err(format!("usage snapshot task failed: {error}")),
        };

        reply_events.control(UiControl::UsageSnapshot {
            panel_generation,
            request_generation,
            scope: reply_scope,
            result,
        });
    });
}

impl Runtime {
    async fn report_journal_failure(&mut self, session: &Session, events: &Events) -> bool {
        let Some(failure) =
            journal_failure(session, &mut self.queue, &mut self.reported_journal_failure)
        else {
            return false;
        };

        if failure.newly_paused {
            self.queue.emit(events);
            events
                .send(AgentEvent::Error {
                    message: format!("Session writes are blocked: {}", failure.cause),
                })
                .await;
        }

        true
    }
}

/// What a prompt submitted now is waiting for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Catalog,
    Mcp,
    Both,
}

impl Pending {
    fn message(self) -> &'static str {
        match self {
            Self::Catalog => "waiting for model metadata before running this prompt",
            Self::Mcp => "waiting for MCP servers before running this prompt",
            Self::Both => "waiting for model metadata and MCP servers before running this prompt",
        }
    }
}

enum DiscoveryEvent {
    Catalog(Result<Result<Catalog, String>, oneshot::error::RecvError>),
    Mcp(mcp::McpResult),
    Command(Option<TuiCommand>),
    JournalFailed,
}

/// Catalog and MCP discovery, which both run off the main loop.
struct Discovery {
    catalog: CatalogRun,
    mcp: McpRun,
}

impl Discovery {
    fn pending(&self) -> Option<Pending> {
        match (self.catalog.gated, self.mcp.pending) {
            (true, true) => Some(Pending::Both),
            (true, false) => Some(Pending::Catalog),
            (false, true) => Some(Pending::Mcp),
            (false, false) => None,
        }
    }

    /// Wait for whichever discovery result is in flight, or for a command.
    ///
    /// A receiver goes back only when its run is still the one that was
    /// pending: a credential change restarts the catalog and a session switch
    /// aborts MCP, so a stale result must never be delivered against either.
    async fn wait(
        &mut self,
        command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
        journal: Option<&SessionJournal>,
    ) -> DiscoveryEvent {
        let catalog_generation = self.catalog.generation;
        let mcp_generation = self.mcp.generation;
        let mut catalog_rx = self.catalog.result.take();
        let mut mcp_rx = self.mcp.result.take();

        debug_assert!(catalog_rx.is_some() || mcp_rx.is_some());

        let event = tokio::select! {
            result = async { catalog_rx.as_mut().expect("a pending catalog has a receiver").await },
                if catalog_rx.is_some() => DiscoveryEvent::Catalog(result),
            result = async { mcp_rx.as_mut().expect("a pending MCP startup has a receiver").await },
                if mcp_rx.is_some() => DiscoveryEvent::Mcp(result),
            command = command_rx.recv() => DiscoveryEvent::Command(command),
            () = wait_for_journal_failure(journal), if journal.is_some() => DiscoveryEvent::JournalFailed,
        };

        if self.catalog.generation == catalog_generation {
            self.catalog.result = catalog_rx;
        }

        if self.mcp.generation == mcp_generation {
            self.mcp.result = mcp_rx;
        }

        event
    }
}

async fn wait_for_journal_failure(journal: Option<&SessionJournal>) {
    match journal {
        Some(journal) => journal.wait_for_failure().await,
        None => std::future::pending().await,
    }
}

pub async fn drive(mut session: Session, endpoints: TuiEndpoints, init: DriverInit) {
    let TuiEndpoints {
        mut command_rx,
        event_tx,
        session_epoch,
        catalog_tx,
        reasoning_tx,
        auth_tx,
        chatgpt_login_tx,
        sessions_tx,
        skills_tx,
        files_tx,
        process_tx,
        process_detail_tx,
        agents_tx,
        tasks_tx,
        context_tx,
        mcp_tx,
        btw_tx,
        limits_tx,
        history_tx,
    } = endpoints;
    let DriverInit {
        emitter,
        event_rx,
        paths,
        ledger,
        project_root,
        queued,
        queue_paused,
        attachments,
        session_id,
        max_image_encoded_bytes,
        notify_on_exit,
        sources,
    } = init;

    // The driver's own messages travel on their own channel and are merged into
    // the frontend bus by the forwarder, which is also what keeps the agent and
    // task snapshots live: it sees every message, so it is the one place that can
    // refresh them without the turn loop polling, and it owns the senders after
    // this task starts.
    let (control_tx, control_rx) = mpsc::unbounded_channel();
    let (provider_failures, forwarder) = frontend::spawn_forwarder(
        event_rx,
        control_rx,
        event_tx,
        session.agents.clone(),
        session.tasks.clone(),
        agents_tx,
        tasks_tx,
    );
    let events = Events::new(emitter, control_tx);

    let canonical_root =
        std::fs::canonicalize(&project_root).unwrap_or_else(|_| project_root.clone());
    let mut runtime = Runtime {
        paths,
        ledger,
        project_root,
        canonical_root,
        lifecycle: Lifecycle::new(session_epoch, sessions_tx, context_tx, reasoning_tx),
        auth: Auth::new(sources, auth_tx, chatgpt_login_tx),
        queue: Queue::new(queued, queue_paused),
        attachments: Attachments::new(max_image_encoded_bytes),
        processes: Processes::new(process_tx, process_detail_tx, notify_on_exit),
        btw: SideQuestions::new(btw_tx),
        warming: Warming::new(session.warming.clone()),
        limits: crate::metrics::limits::LimitsController::new(limits_tx),
        boundary: Boundary::default(),
        frontend: Frontend::new(history_tx, files_tx, skills_tx, provider_failures),
        snapshot: ConversationSnapshot::default(),
        reported_journal_failure: false,
        pending_skill_turn: false,
        cancelled_by_user: false,
        quit: false,
    };

    // The session this run opens with is published through the same block every
    // transition uses, so the first frame and a resumed session agree. The
    // restored audit and reasoning stay on the session so a later rewind keeps
    // the entries that belong to the retained prefix.
    let transcript = frontend::history_entries_with_audit(
        &session.conversation,
        session.nested_audit.clone(),
        &session.reasoning_history,
    );
    lifecycle::publish(
        &mut runtime,
        &session,
        lifecycle::Publication {
            id: session_id,
            transcript,
            usage: Vec::new(),
            attachments,
            reasoning: false,
        },
        &events,
    )
    .await;

    // A member the restored session left interrupted says so once, after the
    // transcript it belongs next to is on screen.
    lifecycle::warn_interrupted_members(&session, &events).await;

    // A child that finishes while the parent is idle wakes the driver, which
    // starts a turn to deliver the notice. The wake is created once and handed
    // to the spawner so a finished child never has to know about the loop.
    let wake = Arc::new(tokio::sync::Notify::new());
    // A notice nobody reads is not a notification, so an idle parent is woken by
    // default. It spends money with nobody typing, so it can be turned off; then
    // reports are delivered with the user's next message instead.
    let wake_enabled = session.agents.is_some()
        && session
            .agents
            .as_ref()
            .is_some_and(|state| state.wake_on_finish());

    if let Some(agents) = &session.agents {
        // The registry is the only writer of notices, so the wake is triggered
        // by the spawner's finish path; share it through the state.
        frontend::attach_idle_wake(agents, Arc::clone(&wake));
    }

    processes::emit(&session.processes, &runtime.processes, &events);
    runtime.frontend.publish_skills(&session);

    // Index project files for `@` completion off the main loop; the first frame
    // must not wait for a large repository walk.
    runtime
        .frontend
        .refresh_project_files(&runtime.project_root);

    // The cross-session prompt ring is scanned once, at startup: a session
    // resumed later contributes through its restored transcript instead.
    let current_session = session
        .journal
        .as_ref()
        .map(|journal| journal.id().to_string());
    runtime
        .frontend
        .publish_prompt_history(&runtime.paths, &runtime.project_root, current_session);

    // Start discovery without making the first frame wait for it. The results
    // are kept in one-shot channels so the loop can keep handling input
    // meanwhile.
    let mut discovery = Discovery {
        catalog: CatalogRun::new(catalog_tx),
        mcp: McpRun::new(mcp_tx),
    };

    if session.has_credentials {
        if session.catalog_pending() {
            model::seed_catalog(
                &mut session,
                &discovery.catalog,
                &runtime.lifecycle,
                &events,
            )
            .await;
            discovery.catalog.restart(&session);
        }
    } else {
        discovery
            .catalog
            .publish_unauthenticated(&mut session, &runtime.lifecycle);
    }

    // The cell survives `/new` and `/resume`: the agent is re-pointed by the
    // same session object, so every turn publishes into one shared cell.
    session.agent.set_snapshot(runtime.snapshot.clone());

    // A remote MCP handshake can take seconds, so the startup the build handed
    // over runs here rather than before the first frame. With nothing to start,
    // the gate lifts immediately.
    match session.deferred_mcp.take() {
        Some(startup) => discovery
            .mcp
            .restart(startup, session.agent.tool_context().clone()),
        None => discovery.mcp.publish_initial(&session.mcp),
    }

    // The display subscriptions are made here, before the task exists: a
    // subscription registers when it is created, so subscribing inside the task
    // would leave a window between the spawn and its first poll.
    let mut process_exits = session.processes.subscribe_exits();
    let progress_task = tokio::spawn(processes::forward_progress(
        Arc::clone(&session.processes),
        events.clone(),
        session.processes.subscribe_progress(),
        session.processes.subscribe_exits(),
        runtime.processes.reported(),
    ));

    while !runtime.quit {
        // Exits that happened while the driver was busy are noticed here, not
        // in the idle wait: only the latest state matters to the next turn. The
        // card's own status was already published by the forwarder.
        while let Ok(exit) = process_exits.try_recv() {
            processes::queue_exit(&mut runtime.processes, &session.processes, exit);
        }

        discovery
            .catalog
            .apply_ready(&mut session, &runtime.lifecycle, &events)
            .await;
        discovery.catalog.gated = discovery.catalog.result.is_some() && !session.catalog_warm();
        let journal_failed = runtime.report_journal_failure(&session, &events).await;
        let journal = session.journal.clone();

        if runtime.pending_skill_turn && discovery.pending().is_none() {
            runtime.pending_skill_turn = false;

            if !journal_failed {
                turn::run_pending_skill_turn(
                    &mut session,
                    &mut runtime,
                    &mut discovery,
                    &mut command_rx,
                    &events,
                )
                .await;

                continue;
            }
        }

        if !journal_failed
            && runtime.processes.notify_on_exit()
            && !runtime.cancelled_by_user
            && runtime.processes.has_notices()
            && turn::deliver_pending_notices(
                &mut session,
                &mut runtime,
                &mut discovery,
                &events,
                &mut command_rx,
                true,
            )
            .await
        {
            continue;
        }

        if !journal_failed
            && discovery.pending().is_none()
            && lifecycle::session_has_model(&session)
            && let Some(item) = runtime.queue.next()
        {
            if !turn::run_queued(
                &mut session,
                &mut runtime,
                &mut discovery,
                &mut command_rx,
                item.text,
                Some(item.id),
                &events,
            )
            .await
            {
                runtime.queue.pause();
                runtime.queue.emit(&events);
                continue;
            }

            continue;
        }

        if discovery.pending().is_some() {
            let watched_journal = if journal_failed {
                None
            } else {
                journal.as_deref()
            };
            match discovery.wait(&mut command_rx, watched_journal).await {
                DiscoveryEvent::JournalFailed => continue,
                DiscoveryEvent::Command(command) => {
                    let Some(command) = command else {
                        break;
                    };

                    if !handle_command(
                        &mut session,
                        &mut runtime,
                        &mut command_rx,
                        &mut discovery,
                        command,
                        &events,
                    )
                    .await
                    {
                        break;
                    }
                }
                DiscoveryEvent::Catalog(result) => {
                    let result = match result {
                        Ok(result) => result,
                        Err(_) => Err("the model catalog task stopped unexpectedly".to_owned()),
                    };

                    discovery
                        .catalog
                        .finish(&mut session, result, &runtime.lifecycle, &events)
                        .await;
                }
                DiscoveryEvent::Mcp(result) => {
                    let (hub, warnings) = discovery.mcp.finish(result);
                    session
                        .install_mcp(hub, &warnings, Some(events.agent()))
                        .await;
                }
            }

            continue;
        }

        // Idle: wait for user intent, notices, a warm catalog refresh, or
        // opt-in session warming.
        let warming_deadline = if !journal_failed && !runtime.cancelled_by_user {
            runtime.warming.next_deadline()
        } else {
            None
        };
        let command = tokio::select! {
            biased;
            result = async { discovery.catalog.result.as_mut().expect("catalog receiver").await },
                if discovery.catalog.result.is_some() => {
                    discovery
                        .catalog
                        .finish(
                            &mut session,
                            result.unwrap_or_else(model::catalog_task_stopped),
                            &runtime.lifecycle,
                            &events,
                        )
                        .await;
                    continue;
                }
            command = command_rx.recv() => command,
            outcome = runtime.warming.wait_active(), if runtime.warming.has_active() => {
                runtime.warming.finish_active(outcome);
                continue;
            }
            () = async {
                tokio::time::sleep_until(warming_deadline.expect("guarded by is_some")).await
            }, if warming_deadline.is_some() => {
                runtime.warming.start(&session, &events);
                continue;
            }
            () = wait_for_journal_failure(journal.as_deref()), if !journal_failed => continue,
            () = wake.notified(),
                if wake_enabled && !journal_failed && !runtime.cancelled_by_user => None,
            // Always receive an exit so it is queued even when the wake is
            // disabled; the delivery decision is made below.
            exit = process_exits.recv(),
                if !runtime.cancelled_by_user => {
                    if let Ok(exit) = exit {
                        processes::queue_exit(&mut runtime.processes, &session.processes, exit);
                    }

                    None
                }
        };

        let Some(command) = command else {
            // Either the channel closed or a child finished. A finish without a
            // command means the parent must be woken with a turn that delivers
            // the notice; a closed channel means the interface is gone.
            if command_rx.is_closed() {
                break;
            }

            let include_process = runtime.processes.notify_on_exit();

            if turn::deliver_pending_notices(
                &mut session,
                &mut runtime,
                &mut discovery,
                &events,
                &mut command_rx,
                include_process,
            )
            .await
            {
                continue;
            }

            if runtime.quit {
                break;
            }

            continue;
        };

        // Any real user intent ends the cancelled state, so notices waiting from
        // before the cancel are delivered with the next prompt.
        if !matches!(command, TuiCommand::Cancel | TuiCommand::CancelAll) {
            runtime.cancelled_by_user = false;
        }

        // Never make user input wait on a background warming call.
        runtime.warming.stop_active().await;

        if !handle_command(
            &mut session,
            &mut runtime,
            &mut command_rx,
            &mut discovery,
            command,
            &events,
        )
        .await
        {
            break;
        }
    }

    runtime.btw.stop().await;
    runtime.warming.stop_active().await;
    runtime.limits.shutdown();
    crate::metrics::flush_journal(session.journal.as_ref()).await;
    discovery.catalog.abort();
    discovery.mcp.retire(&mut session, &events).await;

    drop(events);

    // The session's spawner holds its own emitter clone for the whole run, so
    // the forwarder's channel never closes on its own. It is a display task with
    // nothing left to display once the interface is gone, so it is aborted rather
    // than awaited: awaiting would hang shutdown whenever agents are enabled.
    forwarder.abort();
    progress_task.abort();
    session.processes.shutdown().await;
}

/// Apply a command that arrived while the driver was idle.
///
/// Returns `false` when the driver should stop. While discovery is pending,
/// prompts are queued rather than sent with an incomplete tool list or limits.
async fn handle_command(
    session: &mut Session,
    runtime: &mut Runtime,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    discovery: &mut Discovery,
    command: TuiCommand,
    events: &Events,
) -> bool {
    if runtime.report_journal_failure(session, events).await {
        match &command {
            // With the journal blocked, neither interrupt can report what it
            // left running, so both stop the members outright.
            TuiCommand::Cancel | TuiCommand::CancelAll => {
                turn::pause_children(session, events).await;
            }
            TuiCommand::Submit { .. }
            | TuiCommand::Steer(_)
            | TuiCommand::Btw { .. }
            | TuiCommand::Handoff
            | TuiCommand::Fork
            | TuiCommand::ActivateSkill { .. }
            | TuiCommand::Queue(_)
            | TuiCommand::Rewind { .. } => {
                let cause = session
                    .journal
                    .as_ref()
                    .and_then(|journal| journal.failure())
                    .unwrap_or_default();
                events
                    .send(AgentEvent::Warning {
                        message: format!("Session writes are blocked: {cause}"),
                    })
                    .await;
                return true;
            }
            _ => {}
        }
    }

    match command {
        TuiCommand::Quit => {
            runtime.quit = true;
            // A member working while the parent is idle would outlive the
            // session: it is paused, and its interruption is journaled.
            turn::pause_children(session, events).await;
            false
        }
        // A cancel with nothing running is already satisfied. It stays a no-op
        // rather than an error, because a user pressing ctrl+c twice is normal.
        TuiCommand::Cancel | TuiCommand::CancelAll => true,
        TuiCommand::Submit {
            prompt,
            attachments,
        } => {
            turn::submit(
                session,
                runtime,
                discovery,
                command_rx,
                prompt,
                attachments,
                events,
            )
            .await;

            true
        }
        TuiCommand::Steer(prompt) => {
            turn::submit(
                session,
                runtime,
                discovery,
                command_rx,
                prompt,
                Vec::new(),
                events,
            )
            .await;

            true
        }
        TuiCommand::RemoveAttachment { id } => {
            queue::remove(runtime, &session.journal, &id, events).await;

            true
        }
        TuiCommand::Btw { id, question } => {
            btw::ask(session, runtime, id, question, events).await;

            true
        }
        TuiCommand::BtwCancel(id) => {
            btw::cancel(runtime, id).await;

            true
        }
        TuiCommand::Handoff => {
            turn::handoff(session, runtime, discovery, command_rx, events).await;

            true
        }
        TuiCommand::Queue(text) => {
            queue::enqueue(runtime, session, text, events).await;

            true
        }
        TuiCommand::Dequeue => {
            queue::retract(session, runtime, events).await;

            true
        }
        TuiCommand::SaveApiKey { provider, key } => {
            auth::save_api_key(
                session,
                runtime,
                &mut discovery.catalog,
                provider,
                key,
                events,
            )
            .await;

            true
        }
        TuiCommand::ChatGptLogin => {
            auth::chatgpt_login_command(
                session,
                runtime,
                &mut discovery.catalog,
                command_rx,
                events,
            )
            .await
        }
        TuiCommand::ChatGptOpenBrowser
        | TuiCommand::ChatGptPaste(_)
        | TuiCommand::ChatGptCancel => true,
        TuiCommand::Logout { provider } => {
            runtime.warming.reset().await;
            auth::logout_command(session, runtime, &mut discovery.catalog, &provider, events).await;

            true
        }
        TuiCommand::SelectModel(row) => {
            runtime.warming.reset().await;
            let before = (session.agent.model().to_owned(), session.selected_route());
            model::select(session, runtime, &row, events).await;
            if (session.agent.model().to_owned(), session.selected_route()) != before {
                invalidate_usage_limits(
                    session,
                    runtime,
                    crate::metrics::limits::MODEL_CHANGED_REASON,
                );
            }

            true
        }
        TuiCommand::SetReasoningEffort(effort) => {
            runtime.warming.reset().await;
            model::set_effort(session, effort, events).await;

            true
        }
        TuiCommand::SetMode(target) => {
            runtime.warming.reset().await;
            mode::switch(session, target, &mut discovery.mcp, events).await;

            true
        }
        TuiCommand::Attach {
            path,
            bytes,
            media_type,
        } => {
            queue::attach(runtime, session, path, bytes, media_type, events).await;

            true
        }
        TuiCommand::PasteClipboard => {
            queue::paste(runtime, session, events).await;

            true
        }
        TuiCommand::NewSession { mode, seed } => {
            session::new_command(session, runtime, discovery, events, mode, seed).await;

            true
        }
        TuiCommand::Fork => {
            session::fork_command(session, runtime, discovery, events).await;

            true
        }
        TuiCommand::Rewind { user_index } => {
            rewind::command(session, runtime, discovery, user_index, events).await;

            true
        }
        TuiCommand::ResumeSession(id) => {
            let before = (session.agent.model().to_owned(), session.selected_route());
            session::resume_command(session, runtime, discovery, &id, events).await;
            if (session.agent.model().to_owned(), session.selected_route()) != before {
                invalidate_usage_limits(
                    session,
                    runtime,
                    crate::metrics::limits::MODEL_CHANGED_REASON,
                );
            }

            true
        }
        TuiCommand::ListSessions => {
            runtime
                .lifecycle
                .publish_session_list(&runtime.paths, &runtime.canonical_root);

            true
        }
        TuiCommand::ProcessList => {
            processes::emit(&session.processes, &runtime.processes, events);

            true
        }
        TuiCommand::InspectProcess { request, id } => {
            processes::publish_detail(&session.processes, &runtime.processes, request, id);

            true
        }
        TuiCommand::ProcessView(id) => {
            processes::view(&session.processes, id, events).await;

            true
        }
        TuiCommand::ProcessStop(id) => {
            processes::stop(&session.processes, &runtime.processes, id, events).await;

            true
        }
        TuiCommand::OpenMember { agent } => {
            open_member(session, runtime, agent, events).await;

            true
        }
        TuiCommand::UsageLimits { panel_generation } => {
            open_usage_limits(session, runtime, panel_generation);

            true
        }
        TuiCommand::UsageLimitsClosed { panel_generation } => {
            runtime.limits.close(panel_generation);

            true
        }
        TuiCommand::UsageSnapshot {
            panel_generation,
            request_generation,
            scope,
        } => {
            request_usage_snapshot(
                session,
                runtime,
                panel_generation,
                request_generation,
                scope,
                events,
            );

            true
        }
        TuiCommand::Swarm(command) => {
            swarm::command(session, runtime, discovery, command_rx, command, events).await;

            true
        }
        TuiCommand::MessageMember { target, text } => {
            swarm::message_member(session, &target, &text, events).await;

            true
        }
        TuiCommand::ActivateSkill { name, value } => {
            turn::activate_skill_command(
                session, runtime, discovery, command_rx, name, value, events,
            )
            .await;

            true
        }
    }
}

/// Answer a member-view request with the conversation the member's own journal
/// recorded.
///
/// The journal is the member's whole conversation, so the view shows the work
/// it really did. Replaying it is a file read plus, for a member that ran for
/// minutes, a few hundred kilobytes of parsing, so it runs off the driver loop: a
/// view request must not stall the events the interface is waiting for. A member
/// the session never ran has nothing to show, and an unknown name is a mistake
/// worth reporting rather than an empty screen.
async fn open_member(session: &Session, runtime: &Runtime, agent: String, events: &Events) {
    let (known, working) = member_state(session, &agent);
    let session_id = session
        .current_session
        .lock()
        .map(|id| id.clone())
        .unwrap_or_else(|poison| poison.into_inner().clone());
    let paths = runtime.paths.clone();
    let target = agent.clone();
    let view_session = session_id.clone().unwrap_or_default();

    let transcript = tokio::task::spawn_blocking(move || {
        member_transcript(&paths, session_id.as_deref(), known, &target, working)
    })
    .await;

    let transcript = match transcript {
        Ok(transcript) => transcript,
        Err(error) => Err(format!("cannot show @{agent}: {error}")),
    };

    answer_member_view(agent, view_session, transcript, events).await;
}

/// Whether the session knows `agent`, and whether it is inside a turn.
///
/// A member inside a call has a dispatch on disk and no result yet: that is a
/// running call, not an unknown outcome. A member that is not working has no call
/// in flight, so an unanswered dispatch in its journal was interrupted.
fn member_state(session: &Session, agent: &str) -> (bool, bool) {
    let Some(member) = session.agents.as_ref().and_then(|state| {
        state
            .registry
            .snapshots_of(&[])
            .into_iter()
            .find(|snapshot| snapshot.id.to_string() == agent)
    }) else {
        return (false, false);
    };

    (true, member.status == ChildStatus::Working)
}

/// A member view's answer: its transcript, and the usage records from the same
/// journal read.
type MemberViewCapture = (
    Vec<dx_core::event::HistoryEntry>,
    Vec<dx_core::journal::UsageRecord>,
);

/// Answer one member-view request with its history, or with why there is none.
///
/// A refusal still answers the view: an empty history clears the row that says
/// the transcript is loading, and the warning says why the transcript is empty.
async fn answer_member_view(
    agent: String,
    session_id: String,
    transcript: Result<MemberViewCapture, String>,
    events: &Events,
) {
    let (entries, usage) = match transcript {
        Ok(view) => view,
        Err(message) => {
            events.send(AgentEvent::Warning { message }).await;

            (Vec::new(), Vec::new())
        }
    };

    events.control(dx_tui::bridge::UiControl::MemberHistory {
        session_id,
        agent,
        entries,
        usage,
    });
}

/// The transcript of one member, or the warning that explains why there is none.
///
/// The three refusals are the ones a viewer would otherwise stare at an empty
/// screen for: a name this session never ran, a session with no recorded
/// journal, and a journal that cannot be rebuilt.
fn member_transcript(
    paths: &StatePaths,
    session_id: Option<&str>,
    known: bool,
    agent: &str,
    working: bool,
) -> Result<MemberViewCapture, String> {
    if !known {
        return Err(format!("@{agent} is not a member of this session"));
    }

    let Some(session_id) = session_id else {
        return Err(format!(
            "@{agent} has no journal: this session was never recorded"
        ));
    };

    member_history(paths, session_id, agent, working)
        .map_err(|error| format!("cannot show @{agent}: {error}"))
}

/// The transcript of one member, rebuilt from the journal that member wrote.
///
/// The usage records come with the same journal read, so the view's footer is
/// the member's own spend rather than the coordinator's, and the request ids in
/// them are what a live event for the same request is merged against.
fn member_history(
    paths: &StatePaths,
    session_id: &str,
    agent: &str,
    working: bool,
) -> Result<MemberViewCapture, String> {
    let view = crate::child_journal::ChildJournal::load_view(
        &paths.session_dir(session_id),
        agent,
        working,
    )
    .map_err(|error| error.to_string())?;

    Ok((
        frontend::history_entries_with_audit(
            &view.conversation,
            view.nested_audit,
            &view.reasoning_history,
        ),
        view.usage,
    ))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;
    use std::sync::Arc;

    use dx_core::agent::{TurnFinish, TurnOutcome};
    use dx_core::content::Content;
    use dx_core::event::HistoryRole;
    use dx_core::message::{Conversation, Message};
    use dx_core::tool::ToolResult;
    use dx_core::tool::ToolStatus;

    use super::events::Events;
    use super::frontend::{history_entries, skill_name};
    use super::handoff::{HANDOFF_INSTRUCTION, handoff_brief, handoff_seed};
    use super::processes::{PROCESS_PROGRESS_PENDING_CAP, push_pending};
    use crate::session::{LoadedSession, QueuedInput, SessionJournal};
    use crate::state::StatePaths;
    use dx_core::AgentJournal;
    use dx_tui::bridge::{TuiCommand, UiControl, UiEvent};
    use serde_json::json;

    /// A member runtime that starts a turn and never runs it.
    ///
    /// The turn stays in the member's channel, so the member is working for as
    /// long as the test needs it to be: that is the state a mode cutover and a
    /// session switch have to wait for.
    #[derive(Default)]
    struct HoldingMembers {
        handles: std::sync::Mutex<Vec<dx_core::subagent::MemberHandle>>,
    }

    impl dx_core::subagent::MemberLauncher for HoldingMembers {
        fn launch(
            &self,
            _request: dx_core::subagent::SpawnRequest,
            handle: dx_core::subagent::MemberHandle,
        ) {
            self.handles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(handle);
        }
    }

    /// A publication handle over the given agent stream, with a control channel
    /// no test reads. A test that asserts on control messages uses
    /// [`test_events_with_control`] instead.
    fn test_events(emitter: &dx_core::EventEmitter) -> Events {
        let (events, _control) = test_events_with_control(emitter);

        events
    }

    /// A publication handle plus the stamped control messages it publishes, for a
    /// test that asserts on frontend messages without running the whole loop.
    fn test_events_with_control(
        emitter: &dx_core::EventEmitter,
    ) -> (
        Events,
        tokio::sync::mpsc::UnboundedReceiver<super::events::StampedControl>,
    ) {
        let (control, control_rx) = tokio::sync::mpsc::unbounded_channel();

        (Events::new(emitter.clone(), control), control_rx)
    }

    #[tokio::test]
    async fn same_id_resume_recovers_after_background_failure_and_failed_reopen() {
        use crate::{config, root, session::SessionJournal, spawner::TaskWrite};
        use dx_core::{AgentEvent, EventEmitter, Mode, ReasoningEffort};
        use dx_tui::bridge::{TuiCommand, UiControl, UiEvent};
        use std::sync::Arc;

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let env = config::EnvSource::Map(std::collections::BTreeMap::new());
        let config_paths = config::ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let settings = config::resolve(
            root::RootInfo {
                path: project.clone(),
                source: root::RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &config::CliOverrides::default(),
            &env,
            false,
            (
                &config::ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                crate::trust::ProjectTrust::Restricted,
            ),
        )
        .unwrap();
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let journal = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:test/model".into()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        journal.record_user_message("disk history").await.unwrap();
        journal
            .queue_add("queued-id".to_owned(), "held input".to_owned())
            .await
            .unwrap();
        let id = journal.id().clone();
        let path = paths.journal_path(id.as_str());
        let original = std::fs::read(&path).unwrap();
        let (emitter, event_rx) = EventEmitter::channel();
        let mut conversation = Conversation::new();
        conversation.push(Message::user_text("live only"));
        let mut session = crate::compose::build_interactive(crate::compose::SessionInputs {
            settings: &settings,
            instructions: &crate::instructions::Instructions::default(),
            questions: None,
            model: Some("openrouter:test/model".to_owned()),
            mode: Mode::Coding,
            conversation,
            projection: None,
            journal: Some(Arc::clone(&journal)),
            recall: None,
            agents: Some(crate::compose::AgentEnv {
                paths: paths.clone(),
                ledger: Some(Arc::clone(&ledger)),
                events: emitter.clone(),
                publisher: None,
                tasks: vec![],
                members: Vec::new(),
                swarm: None,
            }),
        })
        .await
        .unwrap();
        session
            .agent
            .set_provider(Arc::new(ScriptedSideProvider(std::sync::Mutex::new(None))));
        let task_writer = session.agents.as_ref().unwrap().task_writer.clone();
        let old_task = || TaskWrite::Record {
            journal: Arc::clone(&journal),
            record: dx_core::task::TaskRecord::Created {
                id: None,
                title: "old update".to_owned(),
                deps: vec![],
            },
        };
        let (mut bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths: paths.clone(),
                ledger,
                project_root: project,
                queued: vec![],
                queue_paused: false,
                attachments: vec![],
                session_id: id.to_string(),
                max_image_encoded_bytes: 1024,
                notify_on_exit: true,
                sources: crate::AuthSources::default(),
            },
        ));
        async fn next(
            events: &mut tokio::sync::mpsc::UnboundedReceiver<dx_tui::bridge::UiEvent>,
        ) -> dx_tui::bridge::UiEvent {
            tokio::time::timeout(std::time::Duration::from_secs(5), events.recv())
                .await
                .unwrap()
                .unwrap()
        }
        let first = loop {
            let event = next(&mut bridge.event_rx).await;
            if let UiEvent::Control(UiControl::HistoryRestored { entries }) = event {
                break entries;
            }
        };
        assert_eq!(first[0].text, "live only");

        journal.fail_next_write_for_test();
        assert!(task_writer.send(old_task()).is_ok());
        loop {
            let event = next(&mut bridge.event_rx).await;
            assert!(!matches!(
                event,
                UiEvent::Agent(AgentEvent::TurnStarted { .. })
            ));
            if let UiEvent::Agent(AgentEvent::Error { message }) = event {
                assert!(
                    message.contains("injected journal write failure")
                        && message.contains(&format!("/resume {id}")),
                    "{message}"
                );
                break;
            }
        }

        let moved = path.with_extension("saved");
        std::fs::rename(&path, &moved).unwrap();
        bridge
            .command_tx
            .send(TuiCommand::ResumeSession(id.to_string()))
            .unwrap();
        loop {
            let event = next(&mut bridge.event_rx).await;
            assert!(!matches!(
                event,
                UiEvent::Control(UiControl::HistoryRestored { .. })
                    | UiEvent::Agent(AgentEvent::TurnStarted { .. })
            ));
            if let UiEvent::Agent(AgentEvent::Error { message }) = event {
                assert!(message.contains("cannot resume session"), "{message}");
                break;
            }
        }
        assert!(!path.exists());
        std::fs::rename(moved, &path).unwrap();
        assert!(task_writer.send(old_task()).is_ok());
        bridge
            .command_tx
            .send(TuiCommand::ResumeSession(id.to_string()))
            .unwrap();
        let mut restored = false;
        loop {
            match next(&mut bridge.event_rx).await {
                UiEvent::Control(UiControl::HistoryRestored { entries }) => {
                    assert_eq!(entries.len(), 1);
                    assert_eq!(entries[0].text, "disk history");
                    restored = true;
                }
                UiEvent::Control(UiControl::QueueUpdated { items, paused }) if restored => {
                    assert_eq!(items, ["held input"]);
                    assert!(paused);
                    break;
                }
                UiEvent::Agent(AgentEvent::TurnStarted { .. })
                | UiEvent::Agent(AgentEvent::ToolCallStarted { .. }) => {
                    panic!("recovery ran work")
                }
                _ => {}
            }
        }
        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();
        while let Ok(event) = bridge.event_rx.try_recv() {
            assert!(!matches!(
                event,
                UiEvent::Agent(AgentEvent::TurnStarted { .. })
                    | UiEvent::Agent(AgentEvent::ToolCallStarted { .. })
            ));
        }
        assert_eq!(std::fs::read(path).unwrap(), original);
    }

    #[tokio::test]
    async fn failed_queued_commit_neither_dispatches_nor_acknowledges_retraction() {
        use crate::session::{QueuedInput, SessionJournal};
        use dx_core::Mode;
        use dx_core::content::ImageInput;
        use dx_core::event::{AgentEvent, EventEmitter};
        use dx_tui::bridge::{TuiCommand, UiControl, UiEvent};
        use std::sync::Arc;

        let temp = tempfile::tempdir().unwrap();
        let project_root = temp.path().to_owned();
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let journal = Arc::new(
            SessionJournal::create(
                &paths,
                &project_root,
                Some("openrouter:test/model".into()),
                Mode::Coding,
                Default::default(),
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let id = journal.id().clone();
        let item = QueuedInput {
            id: uuid::Uuid::new_v4().to_string(),
            text: "held prompt".into(),
        };
        journal
            .queue_add(item.id.clone(), item.text.clone())
            .await
            .unwrap();
        let image = ImageInput::new("image/png", temp.path().join("pending.png"), 1, 1, 20);
        journal.record_attachment(image.clone()).await.unwrap();
        journal.fail_next_write_for_test();

        let mut session = mode_test_session(temp.path()).await;
        session.journal = Some(Arc::clone(&journal));
        let (emitter, event_rx) = EventEmitter::channel();
        let (mut bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths: paths.clone(),
                ledger,
                project_root,
                queued: vec![item.clone()],
                queue_paused: false,
                attachments: vec![image.clone()],
                session_id: id.to_string(),
                max_image_encoded_bytes: 1024,
                notify_on_exit: false,
                sources: crate::AuthSources::default(),
            },
        ));

        let mut saw_image = false;
        let mut saw_hold = false;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(event) = bridge.event_rx.recv().await {
                match event {
                    UiEvent::Control(UiControl::AttachmentAdded { path, .. }) => {
                        saw_image = path == image.path.display().to_string();
                    }
                    UiEvent::Control(UiControl::QueueUpdated {
                        items,
                        paused: true,
                    }) => {
                        assert_eq!(items, [item.text.as_str()]);
                        if !saw_hold {
                            saw_hold = true;
                            bridge.command_tx.send(TuiCommand::Dequeue).unwrap();
                        }
                    }
                    UiEvent::Agent(AgentEvent::Error { message })
                        if message.contains("could not retract") =>
                    {
                        break;
                    }
                    UiEvent::Control(UiControl::PendingInputRetracted { .. })
                    | UiEvent::Agent(AgentEvent::UserMessage { .. })
                    | UiEvent::Agent(AgentEvent::TurnStarted { .. }) => {
                        panic!("failed journal write confirmed input or ran inference")
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();
        assert!(saw_image && saw_hold);
        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let loaded = crate::session::load_read_only(&paths, &id).unwrap();
        assert!(loaded.conversation.messages().is_empty());
        assert_eq!(loaded.queued, [item]);
        assert_eq!(loaded.attachments, [image]);
    }

    /// A refused submission after the driver selected its images puts their
    /// tokens back in the composer instead of orphaning them in the runtime.
    #[tokio::test]
    async fn a_refused_submission_restores_its_attachment_tokens() {
        use crate::session::SessionJournal;
        use dx_core::Mode;
        use dx_core::content::ImageInput;
        use dx_core::event::{AgentEvent, EventEmitter};
        use dx_tui::bridge::{TuiCommand, UiControl, UiEvent};
        use std::sync::Arc;

        let temp = tempfile::tempdir().unwrap();
        let project_root = temp.path().to_owned();
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let journal = Arc::new(
            SessionJournal::create(
                &paths,
                &project_root,
                Some("openrouter:test/model".into()),
                Mode::Coding,
                Default::default(),
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let session_id = journal.id().clone();
        let image = ImageInput::new("image/png", temp.path().join("pending.png"), 1, 1, 20);
        let image_path = image.path.display().to_string();
        journal.record_attachment(image.clone()).await.unwrap();

        let mut session = mode_test_session(temp.path()).await;
        session.journal = Some(Arc::clone(&journal));
        let (emitter, event_rx) = EventEmitter::channel();
        let (mut bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths: paths.clone(),
                ledger,
                project_root,
                queued: vec![],
                queue_paused: false,
                attachments: vec![image.clone()],
                session_id: session_id.to_string(),
                max_image_encoded_bytes: 1024,
                notify_on_exit: false,
                sources: crate::AuthSources::default(),
            },
        ));

        journal.fail_next_write_for_test();

        let mut initial = false;
        let mut restored = false;
        let mut refused = false;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(event) = bridge.event_rx.recv().await {
                match event {
                    UiEvent::Control(UiControl::AttachmentAdded { path, .. })
                        if path == image_path =>
                    {
                        if initial {
                            restored = true;
                        } else {
                            initial = true;
                            bridge
                                .command_tx
                                .send(TuiCommand::Submit {
                                    prompt: "describe it".to_owned(),
                                    attachments: vec![image_path.clone()],
                                })
                                .unwrap();
                        }
                    }
                    UiEvent::Agent(AgentEvent::Error { message })
                        if message.contains("stopped accepting input") =>
                    {
                        refused = true;
                    }
                    UiEvent::Agent(AgentEvent::UserMessage { .. })
                    | UiEvent::Agent(AgentEvent::TurnStarted { .. }) => {
                        panic!("a refused submission ran or was acknowledged")
                    }
                    _ => {}
                }

                if initial && restored && refused {
                    break;
                }
            }
        })
        .await
        .unwrap();

        assert!(initial && restored && refused);
        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let loaded = crate::session::load_read_only(&paths, &session_id).unwrap();
        assert!(loaded.conversation.messages().is_empty());
        assert_eq!(loaded.attachments, [image]);
    }

    /// A select that fails closed starts no turn, so it must report the normal
    /// error that releases the composer's waiting state, not a warning.
    #[tokio::test]
    async fn a_stale_selected_image_is_an_error_and_starts_no_turn() {
        use crate::session::SessionJournal;
        use dx_core::Mode;
        use dx_core::content::ImageInput;
        use dx_core::event::{AgentEvent, EventEmitter};
        use dx_tui::bridge::{TuiCommand, UiEvent};
        use std::sync::Arc;

        let temp = tempfile::tempdir().unwrap();
        let project_root = temp.path().to_owned();
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let journal = Arc::new(
            SessionJournal::create(
                &paths,
                &project_root,
                Some("openrouter:test/model".into()),
                Mode::Coding,
                Default::default(),
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let session_id = journal.id().clone();
        let image = ImageInput::new("image/png", temp.path().join("pending.png"), 1, 1, 20);
        journal.record_attachment(image.clone()).await.unwrap();

        let mut session = mode_test_session(temp.path()).await;
        session.journal = Some(Arc::clone(&journal));
        let (emitter, event_rx) = EventEmitter::channel();
        let (mut bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths: paths.clone(),
                ledger,
                project_root,
                queued: vec![],
                queue_paused: false,
                attachments: vec![image.clone()],
                session_id: session_id.to_string(),
                max_image_encoded_bytes: 1024,
                notify_on_exit: false,
                sources: crate::AuthSources::default(),
            },
        ));

        let stale = temp.path().join("stale.png").display().to_string();

        bridge
            .command_tx
            .send(TuiCommand::Submit {
                prompt: "describe it".to_owned(),
                attachments: vec![stale],
            })
            .unwrap();

        let mut refused = false;
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while let Some(event) = bridge.event_rx.recv().await {
                match event {
                    UiEvent::Agent(AgentEvent::Error { message })
                        if message.contains("no longer pending") =>
                    {
                        refused = true;
                        break;
                    }
                    UiEvent::Agent(AgentEvent::Warning { message })
                        if message.contains("no longer pending") =>
                    {
                        panic!("a failed select was only a warning: {message}")
                    }
                    UiEvent::Agent(AgentEvent::UserMessage { .. })
                    | UiEvent::Agent(AgentEvent::TurnStarted { .. }) => {
                        panic!("a failed select ran or acknowledged a turn")
                    }
                    _ => {}
                }
            }
        })
        .await
        .unwrap();

        assert!(refused, "the stale select was never reported as an error");
        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let loaded = crate::session::load_read_only(&paths, &session_id).unwrap();
        assert!(loaded.conversation.messages().is_empty());
        assert_eq!(loaded.attachments, [image]);
    }

    /// A session whose journal already holds one queued follow-up, with no
    /// writer holding the file so a test can reopen it as the resume path does.
    struct QueuedJournal {
        temp: tempfile::TempDir,
        project: std::path::PathBuf,
        paths: crate::state::StatePaths,
        ledger: Arc<crate::usage::UsageLedger>,
        id: crate::session::SessionId,
        item: QueuedInput,
    }

    impl QueuedJournal {
        fn path(&self) -> std::path::PathBuf {
            self.paths.journal_path(self.id.as_str())
        }

        /// Reopen the journal the way a resume does, repairing the tail.
        async fn reopen(&self) -> (SessionJournal, LoadedSession) {
            SessionJournal::open(
                &self.paths,
                &self.id,
                &self.project,
                Arc::clone(&self.ledger),
            )
            .await
            .unwrap()
        }
    }

    async fn queued_journal() -> QueuedJournal {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let item = QueuedInput {
            id: uuid::Uuid::new_v4().to_string(),
            text: "the follow-up a crash must not lose".to_owned(),
        };
        let journal = SessionJournal::create(
            &paths,
            &project,
            Some("openrouter:test/model".into()),
            dx_core::Mode::Coding,
            dx_core::ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let id = journal.id().clone();
        journal
            .queue_add(item.id.clone(), item.text.clone())
            .await
            .unwrap();
        drop(journal);

        QueuedJournal {
            temp,
            project,
            paths,
            ledger,
            id,
            item,
        }
    }

    /// Answers one turn with nothing, so a queued prompt is consumed without a
    /// network and without tool work.
    struct SilentProvider;

    #[async_trait::async_trait]
    impl dx_core::Provider for SilentProvider {
        async fn list_models(&self) -> Result<Vec<dx_core::ModelInfo>, dx_core::ProviderError> {
            unreachable!("the test selects its model up front");
        }

        fn stream(&self, _request: dx_core::ProviderRequest) -> dx_core::ProviderStream {
            let answer: Vec<Result<dx_core::ProviderEvent, dx_core::ProviderError>> = vec![Ok(
                dx_core::ProviderEvent::Finished(dx_core::FinishReason::Stop),
            )];

            Box::pin(futures_util::stream::iter(answer))
        }
    }

    /// Consuming a queued follow-up removes it from the queue and records the
    /// user message. As two writes, a crash between them loses the prompt or
    /// sends it twice after resume, so the transition is one record: resuming
    /// from any byte the consumption wrote restores exactly one of the two.
    #[tokio::test]
    async fn a_crash_anywhere_in_queue_consumption_neither_loses_nor_duplicates_the_prompt() {
        use dx_core::event::UserMessageSource;
        use dx_core::message::Role;
        use dx_core::{AgentEvent, EventEmitter};
        use dx_tui::bridge::{TuiCommand, UiEvent};

        let queued = queued_journal().await;
        let before = std::fs::read(queued.path()).unwrap();
        let (journal, _loaded) = queued.reopen().await;
        let journal = Arc::new(journal);

        let mut session = mode_test_session(queued.temp.path()).await;
        session.journal = Some(Arc::clone(&journal));
        session.agent.set_provider(Arc::new(SilentProvider));
        let (emitter, event_rx) = EventEmitter::channel();
        let (mut bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths: queued.paths.clone(),
                ledger: Arc::clone(&queued.ledger),
                project_root: queued.project.clone(),
                queued: vec![queued.item.clone()],
                queue_paused: false,
                attachments: vec![],
                session_id: queued.id.to_string(),
                max_image_encoded_bytes: 1024,
                notify_on_exit: false,
                sources: crate::AuthSources::default(),
            },
        ));

        let timeout = std::time::Duration::from_secs(10);
        let mut consumed = false;
        loop {
            let event = tokio::time::timeout(timeout, bridge.event_rx.recv())
                .await
                .expect("the queued turn never finished")
                .unwrap();
            match event {
                UiEvent::Agent(AgentEvent::UserMessage {
                    source: UserMessageSource::Queued,
                    text,
                    ..
                }) => {
                    assert_eq!(text, queued.item.text);
                    consumed = true;
                }
                UiEvent::Agent(AgentEvent::TurnFinished { .. }) => break,
                UiEvent::Agent(AgentEvent::UserMessage { .. }) => {
                    panic!("the queued follow-up was delivered as a submitted prompt")
                }
                UiEvent::Agent(AgentEvent::Error { message }) => panic!("{message}"),
                _ => {}
            }
        }
        assert!(consumed, "the queued follow-up was never delivered");

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();
        drop(journal);

        let after = std::fs::read(queued.path()).unwrap();
        assert!(
            after.len() > before.len(),
            "consuming the queued follow-up wrote nothing"
        );

        for end in before.len()..=after.len() {
            std::fs::write(queued.path(), &after[..end]).unwrap();
            let (reopened, restored) = queued.reopen().await;
            drop(reopened);

            let sent = restored
                .conversation
                .messages()
                .iter()
                .filter(|message| message.role == Role::User && message.text() == queued.item.text)
                .count();
            let tail = restored
                .queued
                .iter()
                .filter(|entry| entry.id == queued.item.id)
                .count();

            assert!(
                sent <= 1,
                "a crash at byte {end} sends the prompt {sent} times"
            );
            assert_eq!(
                sent + tail,
                1,
                "a crash at byte {end} of {} leaves the prompt in both places or in neither",
                after.len()
            );
        }

        std::fs::write(queued.path(), &after).unwrap();
    }

    /// A journal that refuses the consumption record must be reported, and the
    /// follow-up must stay in the queue: the driver may not announce a user
    /// message the journal never accepted.
    #[tokio::test]
    async fn a_failed_consumption_write_reports_it_and_keeps_the_queued_prompt() {
        use dx_core::{AgentEvent, EventEmitter};
        use dx_tui::bridge::{TuiCommand, UiEvent};

        let queued = queued_journal().await;
        let (journal, _loaded) = queued.reopen().await;
        let journal = Arc::new(journal);
        journal.fail_next_write_for_test();

        let mut session = mode_test_session(queued.temp.path()).await;
        session.journal = Some(Arc::clone(&journal));
        session.agent.set_provider(Arc::new(SilentProvider));
        let (emitter, event_rx) = EventEmitter::channel();
        let (mut bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths: queued.paths.clone(),
                ledger: Arc::clone(&queued.ledger),
                project_root: queued.project.clone(),
                queued: vec![queued.item.clone()],
                queue_paused: false,
                attachments: vec![],
                session_id: queued.id.to_string(),
                max_image_encoded_bytes: 1024,
                notify_on_exit: false,
                sources: crate::AuthSources::default(),
            },
        ));

        let timeout = std::time::Duration::from_secs(10);
        loop {
            let event = tokio::time::timeout(timeout, bridge.event_rx.recv())
                .await
                .expect("the journal failure was never reported")
                .unwrap();
            match event {
                UiEvent::Agent(AgentEvent::Error { message })
                    if message.contains("stopped accepting input") =>
                {
                    break;
                }
                UiEvent::Agent(AgentEvent::UserMessage { .. })
                | UiEvent::Agent(AgentEvent::TurnStarted { .. }) => {
                    panic!("a prompt the journal refused was delivered and run")
                }
                _ => {}
            }
        }

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();
        drop(journal);

        let restored = crate::session::load_read_only(&queued.paths, &queued.id).unwrap();
        assert!(restored.conversation.messages().is_empty());
        assert_eq!(restored.queued, [queued.item]);
    }

    async fn mode_test_session(temp: &std::path::Path) -> crate::compose::Session {
        use crate::{config, root};
        let paths = config::ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.join("user.toml"),
            project: temp.join("project.toml"),
            explicit: None,
        };
        let settings = config::resolve(
            root::RootInfo {
                path: temp.to_owned(),
                source: root::RootSource::LaunchDir,
            },
            temp.to_owned(),
            &paths,
            &config::CliOverrides::default(),
            &config::EnvSource::Map(Default::default()),
            false,
            (
                &config::ProjectConfigSnapshot::load(&paths.project).unwrap(),
                crate::trust::ProjectTrust::Restricted,
            ),
        )
        .unwrap();
        crate::compose::build_interactive(crate::compose::SessionInputs {
            settings: &settings,
            instructions: &Default::default(),
            questions: None,
            model: Some("openrouter:test/model".into()),
            mode: dx_core::Mode::Coding,
            conversation: Conversation::new(),
            projection: None,
            journal: None,
            recall: None,
            agents: Some(crate::compose::AgentEnv {
                paths: crate::state::StatePaths {
                    root: temp.to_owned(),
                    sessions: temp.join("sessions"),
                    usage: temp.join("usage"),
                },
                ledger: None,
                events: dx_core::EventEmitter::channel().0,
                publisher: None,
                tasks: Vec::new(),
                members: Vec::new(),
                swarm: None,
            }),
        })
        .await
        .unwrap()
    }

    /// A session with one child whose turn never ends, so a cancel can be
    /// observed on the registry. In `swarm` when one is named, a plain child
    /// otherwise.
    async fn session_with_a_working_member(
        temp: &std::path::Path,
        in_swarm: bool,
    ) -> (crate::compose::Session, dx_core::subagent::AgentId) {
        use dx_core::subagent::AgentId;

        let session = mode_test_session(temp).await;
        let state = session.agents.as_ref().unwrap().clone();

        state
            .registry
            .set_launcher(Arc::new(HoldingMembers::default()));

        let swarm = match in_swarm {
            true => Some(
                state
                    .swarm
                    .start(
                        "audit the parser",
                        dx_core::usage::Decimal::parse("5").unwrap(),
                    )
                    .await
                    .expect("a swarm starts"),
            ),
            false => None,
        };

        let id = AgentId::new("a1");

        register_child(&state, &id, "worker-1", swarm);

        (session, id)
    }

    /// Register a second child that works and never finishes, so a tool can block
    /// on it. In `swarm` when one is named, a plain child otherwise.
    fn register_child(
        state: &crate::spawner::SpawnerState,
        id: &dx_core::subagent::AgentId,
        name: &str,
        swarm: Option<String>,
    ) {
        use dx_core::subagent::{Isolation, SpawnRequest};

        state
            .registry
            .register(SpawnRequest {
                id: id.clone(),
                role: "worker".into(),
                prompt: "work".into(),
                system_prompt: None,
                isolation: Isolation::Shared,
                tools: None,
                profile: dx_core::subagent::ChildProfile {
                    route: None,
                    model: "test/model".into(),
                    context_limit: 4096,
                    max_output_tokens: None,
                    supports_images: None,
                    supports_reasoning: None,
                    reasoning_effort: Default::default(),
                    reasoning_profile: Default::default(),
                },
                mode: dx_core::Mode::Coding,
                session_id: "test".into(),
                worktree: None,
                name: Some(name.into()),
                group: None,
                swarm,
                brief: None,
            })
            .unwrap();
    }

    /// Esc stops the coordinator's own turn; the members are independent and
    /// keep working, and the user is told what does stop them. A child that is
    /// not on the swarm's board is told apart: `/swarm finish` would not stop it.
    #[tokio::test]
    async fn interrupting_the_coordinators_turn_leaves_the_members_working() {
        use dx_core::subagent::ChildStatus;
        use dx_core::{AgentEvent, EventEmitter};

        // (member of the swarm, the one line the user reads)
        let cases = [
            (
                true,
                "1 member still working · ctrl-c stops them too · /swarm finish ends the swarm",
            ),
            (false, "1 child agent still working · ctrl-c stops it too"),
        ];

        for (in_swarm, expected) in cases {
            let temp = tempfile::tempdir().unwrap();
            let (session, member) = session_with_a_working_member(temp.path(), in_swarm).await;
            let state = session.agents.as_ref().unwrap().clone();

            let (emitter, mut rx) = EventEmitter::channel();
            let events = test_events(&emitter);

            super::turn::interrupt_turn(&session, &events).await;

            assert_eq!(
                state.registry.snapshots_of(std::slice::from_ref(&member))[0].status,
                ChildStatus::Working,
                "an interrupt of the coordinator's turn paused a child (swarm: {in_swarm})"
            );
            assert!(
                matches!(
                    rx.try_recv().map(|stamped| stamped.event),
                    Ok(AgentEvent::Warning { message }) if message == expected
                ),
                "the user is told what kept working and how to stop it: {expected}"
            );

            // Ctrl-C is the interrupt that stops them with the turn.
            super::turn::pause_children(&session, &events).await;

            assert_eq!(
                state.registry.snapshots_of(std::slice::from_ref(&member))[0].status,
                ChildStatus::Paused,
                "ctrl-c left a child working"
            );
        }
    }

    /// Whether the watchdog has chased the swarm, as the coordinator would see
    /// it on the board.
    fn chased(swarm: &crate::swarm_hub::SwarmHub) -> bool {
        swarm
            .read(None, Some("dx"), None)
            .iter()
            .any(|post| post.text.contains("quiet but not done"))
    }

    /// Let the tasks that share this test's paused clock act on a change.
    async fn let_tasks_run() {
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    }

    /// A pause the user caused is a decision, not a stall: the watchdog never
    /// chases a swarm they stopped, and the next post that moves the swarm takes
    /// the hold off.
    fn measured_text_reply(
        text: &str,
        generation: &str,
        cost: f64,
        delay: std::time::Duration,
    ) -> dx_openai::test_support::Reply {
        use dx_openai::test_support::{Reply, sse_frame};

        let text_frame = json!({
            "id": generation,
            "choices": [{ "index": 0, "delta": { "content": text } }]
        });
        let finish_frame = json!({
            "id": generation,
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            "usage": {
                "prompt_tokens": 120,
                "completion_tokens": 30,
                "cache_read_tokens": 20,
                "cost": cost,
                "generation_id": generation
            }
        });
        let first = sse_frame(&text_frame.to_string()).into_bytes();
        let second = format!(
            "{}{}",
            sse_frame(&finish_frame.to_string()),
            sse_frame("[DONE]")
        )
        .into_bytes();

        Reply::sse(vec![first, second]).with_delay(delay)
    }

    fn measured_no_text_reply(generation: &str, cost: f64) -> dx_openai::test_support::Reply {
        use dx_openai::test_support::{Reply, sse_frame};

        let finish_frame = json!({
            "id": generation,
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }],
            "usage": {
                "prompt_tokens": 8,
                "completion_tokens": 0,
                "cost": cost,
                "generation_id": generation
            }
        });
        let body = format!(
            "{}{}",
            sse_frame(&finish_frame.to_string()),
            sse_frame("[DONE]")
        );

        Reply::sse(vec![body.into_bytes()])
    }

    fn measured_partial_failure_reply(
        generation: &str,
        cost: f64,
    ) -> dx_openai::test_support::Reply {
        use dx_openai::test_support::{Reply, sse_frame};

        let usage_frame = json!({
            "id": generation,
            "choices": [],
            "usage": {
                "prompt_tokens": 7,
                "completion_tokens": 3,
                "cost": cost,
                "generation_id": generation
            }
        });

        Reply::sse(vec![sse_frame(&usage_frame.to_string()).into_bytes()])
    }

    #[tokio::test(start_paused = true)]
    async fn metrics_request_lifecycle() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use dx_core::agent::AgentConfig;
        use dx_core::metrics::{MeasurementV1, Outcome, Purpose};
        use dx_core::policy::Policy;
        use dx_core::provider::Provider;
        use dx_core::subagent::ChildFactory;
        use dx_core::tool::ToolRegistry;
        use dx_core::{Agent, EventEmitter, Mode, ReasoningEffort, ToolContext};
        use dx_openai::test_support::{FakeServer, Reply};
        use dx_tui::bridge::BtwUpdate;
        use tokio_util::sync::CancellationToken;

        use crate::usage::UsageLedger;

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let server = FakeServer::start(vec![
            Reply::status(429, "{}").with_header("Retry-After", "0"),
            measured_text_reply(
                "retry answer",
                "gen-retry",
                0.25,
                std::time::Duration::from_millis(25),
            ),
            measured_no_text_reply("gen-empty", 0.02),
            measured_partial_failure_reply("gen-partial", 0.03),
            measured_text_reply(
                "compact summary",
                "gen-summary",
                0.04,
                std::time::Duration::ZERO,
            ),
            measured_text_reply(
                "compact turn",
                "gen-summary-turn",
                0.045,
                std::time::Duration::ZERO,
            ),
            measured_text_reply(
                "after compaction",
                "gen-after",
                0.05,
                std::time::Duration::ZERO,
            ),
            measured_text_reply("child answer", "gen-child", 0.06, std::time::Duration::ZERO),
            measured_text_reply("side answer", "gen-btw", 0.07, std::time::Duration::ZERO),
            measured_text_reply("warm answer", "gen-warm", 0.08, std::time::Duration::ZERO),
        ])
        .await;
        let ledger = Arc::new(UsageLedger::open(&paths));
        let journal = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:test/model".into()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let session_id = journal.id().to_string();
        let provider: Arc<dyn Provider> = Arc::new(
            dx_openrouter::OpenRouterClient::with_base_url(server.base_url(), "test-key").unwrap(),
        );
        let compactor = Arc::new(crate::compaction::ModelCompactor::new(Arc::clone(
            &provider,
        )));
        compactor.set_session_id(Some(session_id.clone()));

        let mut config = AgentConfig::new("test/model", "you are a test agent");
        config.agent_id = "root".to_owned();
        config.session_id = session_id.clone();
        config.owning_session_id = session_id.clone();
        config.request_namespace = format!("{session_id}-metrics");
        config.model.context_limit = None;
        config.model.max_output_tokens = Some(20);

        let mut agent = Agent::builder(
            Arc::clone(&provider),
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            config,
            ToolContext::new(project.clone(), project.clone()),
        )
        .journal(Some(journal.clone() as Arc<dyn AgentJournal>))
        .metrics_sink(Some(journal.metrics_sink()))
        .compactor(compactor)
        .build();
        let (emitter, _events) = EventEmitter::channel();
        let mut conversation = Conversation::new();

        // One logical request with a permitted retry and one charged response.
        conversation.push_user_text("first");
        agent
            .run(&mut conversation, &emitter, &CancellationToken::new())
            .await
            .expect("retry turn");
        assert_eq!(
            server.requests().len(),
            2,
            "the retried logical request made two transport attempts"
        );

        // A response with no generated text still has one logical request.
        conversation.push_user_text("second");
        agent
            .run(&mut conversation, &emitter, &CancellationToken::new())
            .await
            .expect("no-text turn");

        // A stream failure with usage already observed stays an error with that
        // partial usage.
        conversation.push_user_text("third");
        let failure = agent
            .run(&mut conversation, &emitter, &CancellationToken::new())
            .await;
        assert!(matches!(
            failure,
            Err(dx_core::AgentError::Provider(
                dx_core::ProviderError::IncompleteStream(_)
            ))
        ));

        // Compaction is a separate purpose with its own logical request.
        for index in 0..5 {
            conversation.push_user_text(format!("history {index} {}", "x".repeat(12_000)));
            conversation.push(Message::assistant(vec![Content::text("y".repeat(12_000))]));
        }
        conversation.push_user_text("after compaction");
        agent.set_model_profile(dx_core::AgentModelProfile {
            model: "test/model".to_owned(),
            context_limit: Some(100_000),
            max_output_tokens: Some(20),
            compaction_threshold_percent: Some(1),
            supports_images: None,
            supports_reasoning: None,
        });
        agent
            .run(&mut conversation, &emitter, &CancellationToken::new())
            .await
            .expect("compaction turn");

        // A child agent writes into the same root sidecar, distinguished by its
        // agent id and carrying the owning root session rather than its wire id.
        let binding = Arc::new(std::sync::Mutex::new(crate::children::SessionBinding {
            id: session_id.clone(),
            journal: Some(journal.clone()),
        }));
        let registry = dx_core::AgentRegistry::new(dx_core::AgentLimits::default());
        let (child_emitter, _child_events) = EventEmitter::channel();
        let wake = Arc::new(std::sync::Mutex::new(None));
        let swarm = Arc::new(crate::swarm_hub::SwarmHub::new(
            registry.clone(),
            Arc::clone(&binding),
            child_emitter.clone(),
            Arc::clone(&wake),
            false,
            crate::config::SwarmSettings::default().budget,
        ));
        let runtime = Arc::new(crate::children::ChildRuntime {
            provider: Arc::clone(&provider),
            routing: None,
            root: Arc::new(std::sync::RwLock::new(crate::children::RootView {
                tools: Arc::new(ToolRegistry::new()),
                system_coding: "coding rules".to_owned(),
                system_plan: "plan rules".to_owned(),
            })),
            context: ToolContext::new(project.clone(), project.clone()),
            max_output_tokens: 1_024,
            roles: Arc::new(BTreeMap::new()),
            settings: Arc::new(crate::children::tests::test_settings()),
            paths: paths.clone(),
            binding,
            tasks: None,
            ledger: Some(Arc::clone(&ledger)),
            registry,
            events: child_emitter.clone(),
            publisher: None,
            wake,
            swarm,
        });
        let factory =
            crate::children::SessionChildFactory::new(runtime, dx_core::subagent::AgentId::root());
        let mut request =
            crate::children::tests::request(dx_core::subagent::Isolation::Shared, None);

        request.session_id = session_id.clone();
        request.prompt = "child work".to_owned();
        request.profile.model = "test/model".to_owned();
        request.profile.context_limit = 128_000;

        let mut child = factory.build(&request).await.expect("child builds");

        child.conversation.push_user_text("child work");
        child
            .agent
            .run(
                &mut child.conversation,
                &child_emitter,
                &CancellationToken::new(),
            )
            .await
            .expect("child turn");
        assert!(
            !paths
                .session_dir(&session_id)
                .join("agents/a1/metrics.v1.jsonl")
                .exists(),
            "children share the root metrics file"
        );

        // `/btw` and warming are requests outside the agent turn; each has one
        // logical observation and flushes at its own stop boundary.
        let side_request = dx_core::ProviderRequest {
            model: "test/model".into(),
            system: "side".into(),
            messages: vec![Message::user_text("side question")].into(),
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: Some(session_id.clone()),
            cache_policy: dx_core::CachePolicy::Default,
            measurement: None,
            automatic_retries: true,
        };
        let measurement = dx_core::metrics::MeasurementContext::new(
            Some(journal.metrics_sink()),
            session_id.clone(),
            Some(session_id.clone()),
            "root".to_owned(),
        );
        let (updates, mut side_updates) = tokio::sync::mpsc::unbounded_channel();
        let mut sides = super::btw::SideQuestions::new(updates);
        let (side_emitter, _side_events) = EventEmitter::channel();
        let side_events = test_events(&side_emitter);

        sides
            .start(
                1,
                Arc::clone(&provider),
                Some(side_request),
                Some(journal.clone()),
                &side_events,
                measurement.clone(),
            )
            .await;
        sides.active.take().unwrap().task.await.unwrap();
        let mut finished = false;

        while let Ok(update) = side_updates.try_recv() {
            if matches!(update, BtwUpdate::Finished { .. }) {
                finished = true;
            }
        }

        assert!(finished, "the side request finished");
        assert_eq!(
            server.requests().len(),
            9,
            "retry, no-text, partial, two compaction segments, root, child, and side"
        );

        let warming_request = dx_core::ProviderRequest {
            model: "test/model".into(),
            system: "warm".into(),
            messages: vec![Message::user_text("warm")].into(),
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: Some(session_id.clone()),
            cache_policy: dx_core::CachePolicy::Default,
            measurement: Some(measurement.start_request(
                "warming-metrics-1".to_owned(),
                "test/model".to_owned(),
                Purpose::Warming,
                None,
                None,
            )),
            automatic_retries: true,
        };
        let (warming_emitter, _warming_events) = EventEmitter::channel();
        let warming_events = test_events(&warming_emitter);
        let active = super::warming::spawn_warming(
            "warming-metrics-1".to_owned(),
            Arc::clone(&provider),
            warming_request,
            Some(journal.clone()),
            warming_events,
        );

        assert_eq!(
            active.task.await.unwrap(),
            super::warming::WarmingOutcome::Warmed
        );

        // Every source appears once and each logical request has one record.
        let records = std::fs::read(paths.metrics_path(&session_id))
            .expect("metrics sidecar exists")
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice::<MeasurementV1>(line).expect("measurement line"))
            .collect::<Vec<_>>();
        let requests = records
            .iter()
            .filter_map(|record| match record {
                MeasurementV1::Request(request) => Some(request.clone()),
                _ => None,
            })
            .collect::<Vec<_>>();
        let request_ids = requests
            .iter()
            .map(|request| request.request_id.clone())
            .collect::<std::collections::BTreeSet<_>>();

        assert_eq!(
            request_ids.len(),
            requests.len(),
            "no logical request is duplicated"
        );

        let retry = requests
            .iter()
            .find(|request| request.request_id.ends_with("-1-1"))
            .expect("first turn measurement");
        assert_eq!(retry.attempts, 2);
        assert_eq!(retry.envelope.outcome, Outcome::Ok);
        assert_eq!(retry.purpose, Purpose::Turn);
        assert_eq!(retry.route.as_deref(), Some("openrouter"));
        assert_eq!(retry.envelope.session_id, session_id);
        assert_eq!(
            retry.envelope.root_session_id.as_deref(),
            Some(session_id.as_str())
        );
        assert_eq!(retry.usage.charge_usd.as_deref(), Some("0.25"));
        assert_eq!(retry.generation_id.as_deref(), Some("gen-retry"));
        assert!(retry.first_delta_ms.is_some());
        assert!(retry.generation_ms.is_some());
        assert!(retry.usage.input_tokens.is_some());

        let no_text = requests
            .iter()
            .find(|request| request.request_id.ends_with("-2-1"))
            .expect("no-text measurement");
        assert_eq!(no_text.envelope.outcome, Outcome::Ok);
        assert_eq!(no_text.first_delta_ms, None);
        assert_eq!(no_text.generation_ms, None);
        assert_eq!(no_text.usage.output_tokens, Some(0));

        let partial = requests
            .iter()
            .find(|request| request.request_id.ends_with("-3-1"))
            .expect("partial failure measurement");
        assert_eq!(partial.envelope.outcome, Outcome::Error);
        assert_eq!(partial.usage.input_tokens, Some(7));
        assert_eq!(partial.usage.output_tokens, Some(3));

        let compaction = requests
            .iter()
            .filter(|request| request.purpose == Purpose::Compaction)
            .collect::<Vec<_>>();
        assert_eq!(compaction.len(), 2, "history and split-turn segments");
        for request in compaction {
            assert_eq!(request.envelope.outcome, Outcome::Ok);
            assert_eq!(request.envelope.agent, "root");
            assert_eq!(request.route.as_deref(), Some("openrouter"));
        }

        let child_request = requests
            .iter()
            .filter(|request| request.envelope.agent == "a1")
            .collect::<Vec<_>>();
        assert_eq!(child_request.len(), 1);
        assert_eq!(child_request[0].purpose, Purpose::Turn);
        assert_eq!(child_request[0].envelope.session_id, session_id);
        assert_eq!(
            child_request[0].envelope.root_session_id.as_deref(),
            Some(session_id.as_str())
        );
        assert_eq!(child_request[0].envelope.outcome, Outcome::Ok);

        let btw = requests
            .iter()
            .filter(|request| request.purpose == Purpose::Btw)
            .collect::<Vec<_>>();
        let warming = requests
            .iter()
            .filter(|request| request.purpose == Purpose::Warming)
            .collect::<Vec<_>>();
        assert_eq!(btw.len(), 1);
        assert_eq!(warming.len(), 1);
        assert_eq!(btw[0].envelope.outcome, Outcome::Ok);
        assert_eq!(warming[0].envelope.outcome, Outcome::Ok);
        assert_eq!(btw[0].route.as_deref(), Some("openrouter"));
        assert_eq!(warming[0].route.as_deref(), Some("openrouter"));
    }

    #[tokio::test(start_paused = true)]
    async fn a_swarm_the_user_paused_is_not_chased_by_the_watchdog() {
        use dx_core::EventEmitter;

        let temp = tempfile::tempdir().unwrap();
        let (session, _member) = session_with_a_working_member(temp.path(), true).await;
        let swarm = session.agents.as_ref().unwrap().swarm.clone();
        let (emitter, _rx) = EventEmitter::channel();
        let events = test_events(&emitter);

        // What Ctrl-C does: cancel the coordinator's turn and pause the members.
        super::turn::pause_children(&session, &events).await;

        assert!(swarm.user_paused(), "the pause did not hold the chase");

        // A paused swarm is quiet by definition, so without the hold this is
        // exactly when the watchdog would chase it.
        let_tasks_run().await;
        tokio::time::advance(dx_core::swarm::QUIET_GRACE).await;
        let_tasks_run().await;

        assert!(
            !chased(&swarm),
            "the watchdog chased a swarm the user paused: {:?}",
            swarm.read(None, None, None)
        );

        // A member's post says the swarm moved: the hold comes off, and the
        // chase comes back once that quiet period is over.
        swarm
            .post("a1", "@coordinator back on it".to_owned(), false)
            .await
            .expect("posted");

        assert!(!swarm.user_paused(), "the hold outlived the post");

        let_tasks_run().await;
        tokio::time::advance(dx_core::swarm::QUIET_GRACE).await;
        let_tasks_run().await;

        assert!(
            chased(&swarm),
            "the chase never came back after the swarm moved: {:?}",
            swarm.read(None, None, None)
        );
    }

    /// The watchdog's own post is the only thing that can end a wait in a quiet
    /// swarm, so a coordinator blocked in `agent_wait` must not read as a turn in
    /// flight: the chase is delivered into the wait it was sent to end.
    #[tokio::test(start_paused = true)]
    async fn the_watchdog_chases_a_coordinator_blocked_in_agent_wait() {
        use dx_core::subagent::{AgentId, AgentReport, ChildStatus};
        use dx_core::tool::{Tool, ToolCall, ToolContext};
        use dx_tools::agent_tools::{AgentSpawner, AgentWaitTool};

        let temp = tempfile::tempdir().unwrap();
        let (session, member) = session_with_a_working_member(temp.path(), true).await;
        let state = session.agents.as_ref().unwrap().clone();
        let swarm = state.swarm.clone();

        // The member's turn ends, so the swarm has nothing working: what the
        // coordinator waits for is a plain child beside it, which is quiet too
        // as far as the swarm is concerned.
        state.registry.end_turn(
            AgentReport {
                agent: member,
                role: "worker".to_owned(),
                status: ChildStatus::Sleeping,
                summary: "landed the parser".to_owned(),
                steps: 1,
                usage: Default::default(),
                worktree: None,
                elapsed_ms: 1,
            },
            &AgentId::root(),
        );

        let child = AgentId::new("a2");

        register_child(&state, &child, "outsider", None);

        // The coordinator's own turn covers the whole wait.
        swarm.set_root_turn(true);

        let spawner = Arc::new(crate::spawner::SessionSpawner::new(Arc::clone(&state)));
        let tool = AgentWaitTool::new(spawner as Arc<dyn AgentSpawner>)
            .with_board(Arc::clone(&swarm) as Arc<dyn dx_tools::board_tools::SwarmBoard>);
        let context = ToolContext::new(temp.path().to_path_buf(), temp.path().to_path_buf());
        let call = ToolCall::new(
            "c1",
            "agent_wait",
            serde_json::json!({ "agents": [child.as_str()], "timeout_ms": 0 }),
        );
        let waiting = tokio::spawn(async move { tool.execute(&call, &context).await });

        let_tasks_run().await;

        assert!(
            !swarm.watchdog_step().await,
            "the quiet period starts with this look"
        );
        tokio::time::advance(dx_core::swarm::QUIET_GRACE).await;
        assert!(
            swarm.watchdog_step().await,
            "a quiet swarm was not chased while its coordinator was blocked in agent_wait"
        );

        let output = tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("the chase ended the wait")
            .expect("the wait task finished")
            .expect("the wait succeeded");

        assert!(
            output.content.contains("quiet but not done"),
            "the chase is handed to the coordinator that was waiting for it: {}",
            output.content
        );
    }

    /// An interrupt with nothing to report says nothing.
    #[tokio::test]
    async fn an_interrupt_of_an_idle_session_is_silent() {
        use dx_core::EventEmitter;

        let temp = tempfile::tempdir().unwrap();
        let session = mode_test_session(temp.path()).await;
        let (emitter, mut rx) = EventEmitter::channel();
        let events = test_events(&emitter);

        super::turn::interrupt_turn(&session, &events).await;

        assert!(rx.try_recv().is_err(), "nothing was running to report");
    }

    #[tokio::test]
    async fn idle_and_queued_mode_switches_refuse_a_live_coding_process() {
        use dx_core::{AgentEvent, EventEmitter, Mode};

        for queued in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let mut session = mode_test_session(temp.path()).await;
            let (emitter, mut rx) = EventEmitter::channel();
            let events = test_events(&emitter);
            if queued {
                session.agent.request_mode(Mode::Plan);
            }
            // The process can be registered after the request stopped dispatch.
            let mut command = tokio::process::Command::new("sleep");
            command.arg("60");
            session
                .processes
                .spawn_background(command, "mode boundary test".into())
                .await
                .unwrap();

            let (tx, _) = tokio::sync::watch::channel(dx_tui::bridge::McpSnapshot::Pending);
            let mut mcp = super::mcp::McpRun::new(tx);
            super::mode::switch(&mut session, Mode::Plan, &mut mcp, &events).await;
            session.processes.shutdown().await;

            assert_eq!(session.mode, Mode::Coding, "queued={queued}");
            assert_eq!(session.agent.tool_context().mode, Mode::Coding);
            assert!(!session.agent.has_pending_mode_request());
            assert!(
                matches!(rx.try_recv().unwrap().event, AgentEvent::Warning { message } if message.contains("retry"))
            );
            assert!(rx.try_recv().is_err());
        }
    }

    /// Regression: entering plan mode in a fresh session felt slow because the
    /// switch waited for its own journal record. The first record of a session
    /// materializes the journal — its two directories, its owner-only lock, and
    /// the barrier behind its header lines — so the interface kept showing the old
    /// mode until the disk was done.
    #[tokio::test]
    async fn a_mode_switch_is_announced_before_its_journal_record_lands() {
        use std::sync::Arc;
        use std::time::Duration;

        use dx_core::provider::ReasoningEffort;
        use dx_core::{EventEmitter, Mode};

        let temp = tempfile::tempdir().unwrap();
        let mut session = mode_test_session(temp.path()).await;
        let paths = crate::state::StatePaths {
            root: temp.path().to_owned(),
            sessions: temp.path().join("sessions"),
            usage: temp.path().join("usage"),
        };
        let journal = Arc::new(
            crate::session::SessionJournal::pending(
                &paths,
                temp.path(),
                Some("openrouter:test/model".into()),
                Mode::Coding,
                ReasoningEffort::Default,
                None,
                None,
            )
            .unwrap(),
        );
        session.journal = Some(Arc::clone(&journal));

        // Hold the record this switch writes, so the announcement has to arrive
        // without it. The hold releases itself after its own ceiling, so a test
        // that fails early cannot park a blocking thread for good.
        let hold = journal.hold_next_write_for_test();

        let (emitter, _rx) = EventEmitter::channel();
        // The mode the header shows is a frontend message, so the announcement
        // is watched on the control bus.
        let (events, mut control_rx) = test_events_with_control(&emitter);
        let (tx, _) = tokio::sync::watch::channel(dx_tui::bridge::McpSnapshot::Pending);
        let mut mcp = super::mcp::McpRun::new(tx);
        let switching = tokio::spawn(async move {
            super::mode::switch(&mut session, Mode::Plan, &mut mcp, &events).await;

            session
        });

        let announced = tokio::time::timeout(Duration::from_secs(5), control_rx.recv())
            .await
            .ok()
            .flatten()
            .is_some_and(|(_, control)| {
                matches!(
                    control,
                    UiControl::ModeChanged {
                        mode: Mode::Plan,
                        previous: Some(Mode::Coding),
                    }
                )
            });

        // Releasing never blocks, so a failure cannot hang the test here.
        hold.release();

        let session = tokio::time::timeout(Duration::from_secs(30), switching)
            .await
            .expect("the switch never finished once its record was released")
            .unwrap();

        assert!(announced, "the mode change waited for the journal write");
        assert_eq!(session.mode, Mode::Plan);
        assert_eq!(session.agent.tool_context().mode, Mode::Plan);

        // The record still lands, and it is what a resume restores.
        let written = std::fs::read_to_string(paths.journal_path(journal.id().as_str())).unwrap();

        assert!(written.contains("\"mode\":\"plan\""), "{written}");
    }

    #[tokio::test]
    async fn a_member_view_rebuilds_the_conversation_the_member_journaled() {
        let temp = tempfile::tempdir().unwrap();
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let dir = paths.session_dir("session-1");
        std::fs::create_dir_all(&dir).unwrap();
        let journal = crate::child_journal::ChildJournal::new(&dir, "session-1", "a2", None);

        journal
            .record_message(&Message::user_text("check the parser"))
            .await
            .unwrap();
        journal
            .record_message(&Message::new(
                dx_core::message::Role::Assistant,
                vec![dx_core::content::Content::text("the parser is clean")],
            ))
            .await
            .unwrap();
        // A delivered message records its provenance, so the rebuilt view draws
        // a received block instead of a prompt the member typed.
        journal
            .record_message(&Message::delivered_user_text("also check the lexer"))
            .await
            .unwrap();
        journal
            .record_usage(&dx_core::journal::UsageRecord {
                request_id: "member-1".to_owned(),
                model: "test/model".to_owned(),
                agent: "a2".to_owned(),
                kind: "turn".to_owned(),
                usage: dx_core::usage::Usage {
                    input_tokens: Some(120),
                    output_tokens: Some(8),
                    cost_usd: Some("0.20".to_owned()),
                    ..dx_core::usage::Usage::default()
                },
            })
            .await
            .unwrap();

        let (entries, usage) = super::member_history(&paths, "session-1", "a2", false).unwrap();

        let texts: Vec<_> = entries.iter().map(|entry| entry.text.as_str()).collect();
        assert_eq!(
            texts,
            vec![
                "check the parser",
                "the parser is clean",
                "also check the lexer"
            ],
            "{entries:?}"
        );
        assert_eq!(
            entries[2].role,
            dx_core::event::HistoryRole::Message,
            "a delivered message was rebuilt as input the member typed: {entries:?}"
        );
        // The usage comes from the same journal read as the transcript, so the
        // view's footer describes the conversation it is showing.
        assert_eq!(usage.len(), 1, "{usage:?}");
        assert_eq!(usage[0].request_id, "member-1");
        assert_eq!(usage[0].usage.cost_usd.as_deref(), Some("0.20"));

        // A member that never ran a turn answers with an empty transcript
        // instead of failing the view.
        let (entries, usage) = super::member_history(&paths, "session-1", "a9", false).unwrap();

        assert!(entries.is_empty());
        assert!(usage.is_empty());
    }

    #[tokio::test]
    async fn a_member_view_rebuilds_every_reasoning_block_from_its_journal() {
        let temp = tempfile::tempdir().unwrap();
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let dir = paths.session_dir("session-1");
        std::fs::create_dir_all(&dir).unwrap();
        let journal = crate::child_journal::ChildJournal::new(&dir, "session-1", "a2", None);

        journal
            .record_message(&Message::user_text("check the parser"))
            .await
            .unwrap();
        journal
            .record_reasoning(&dx_core::ReasoningRecord {
                text: "first thought".to_owned(),
            })
            .await
            .unwrap();
        journal
            .record_message(&Message::assistant(vec![dx_core::Content::text(
                "first answer",
            )]))
            .await
            .unwrap();
        journal
            .record_reasoning(&dx_core::ReasoningRecord {
                text: "second thought".to_owned(),
            })
            .await
            .unwrap();
        journal
            .record_message(&Message::assistant(vec![dx_core::Content::text(
                "second answer",
            )]))
            .await
            .unwrap();

        let (entries, _usage) = super::member_history(&paths, "session-1", "a2", false).unwrap();
        let rows: Vec<_> = entries
            .iter()
            .map(|entry| (entry.role, entry.text.as_str()))
            .collect();

        assert_eq!(
            rows,
            vec![
                (dx_core::event::HistoryRole::User, "check the parser"),
                (dx_core::event::HistoryRole::Reasoning, "first thought"),
                (dx_core::event::HistoryRole::Assistant, "first answer"),
                (dx_core::event::HistoryRole::Reasoning, "second thought"),
                (dx_core::event::HistoryRole::Assistant, "second answer"),
            ],
            "a member view lost reasoning for earlier messages: {entries:?}"
        );
    }

    #[test]
    fn a_resumed_root_transcript_shows_reasoning_before_each_message() {
        use dx_core::event::{HistoryReasoning, HistoryRole};

        let mut conversation = Conversation::new();

        conversation.push(Message::user_text("hi"));
        conversation.push(Message::assistant(vec![dx_core::Content::text("one")]));
        conversation.push(Message::assistant(vec![dx_core::Content::text("two")]));

        let reasoning = vec![
            HistoryReasoning {
                before_message: 1,
                text: "first thought".to_owned(),
            },
            HistoryReasoning {
                before_message: 2,
                text: "second thought".to_owned(),
            },
            HistoryReasoning {
                before_message: 3,
                text: "trailing thought".to_owned(),
            },
        ];
        let entries =
            super::frontend::history_entries_with_audit(&conversation, Vec::new(), &reasoning);
        let rows: Vec<_> = entries
            .iter()
            .map(|entry| (entry.role, entry.text.as_str()))
            .collect();

        assert_eq!(
            rows,
            vec![
                (HistoryRole::User, "hi"),
                (HistoryRole::Reasoning, "first thought"),
                (HistoryRole::Assistant, "one"),
                (HistoryRole::Reasoning, "second thought"),
                (HistoryRole::Assistant, "two"),
                (HistoryRole::Reasoning, "trailing thought"),
            ],
            "the resumed root transcript lost or reordered reasoning: {entries:?}"
        );
        assert!(
            conversation
                .messages()
                .iter()
                .all(|message| !message.text().contains("thought")),
            "reasoning entered the restored conversation"
        );
    }

    #[tokio::test]
    async fn a_member_view_reports_why_it_has_nothing_to_show() {
        use std::io::Write as _;

        let temp = tempfile::tempdir().unwrap();
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let dir = paths.session_dir("session-1");
        std::fs::create_dir_all(&dir).unwrap();
        let journal = crate::child_journal::ChildJournal::new(&dir, "session-1", "a2", None);

        journal
            .record_message(&Message::user_text("check the parser"))
            .await
            .unwrap();

        let (entries, usage) =
            super::member_transcript(&paths, Some("session-1"), true, "a2", false).unwrap();

        assert_eq!(entries.len(), 1);
        assert!(usage.is_empty());

        // A member the session never gave a turn answers with an empty
        // transcript, not a warning.
        let (entries, _) =
            super::member_transcript(&paths, Some("session-1"), true, "a1", false).unwrap();

        assert!(entries.is_empty());

        assert_eq!(
            super::member_transcript(&paths, Some("session-1"), false, "a9", false).unwrap_err(),
            "@a9 is not a member of this session"
        );
        assert_eq!(
            super::member_transcript(&paths, None, true, "a2", false).unwrap_err(),
            "@a2 has no journal: this session was never recorded"
        );

        // A journal that cannot be rebuilt names the member and the reason.
        let path = crate::child_journal::ChildJournal::path_for(&dir, "a2");
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"not a record\n")
            .unwrap();

        let error =
            super::member_transcript(&paths, Some("session-1"), true, "a2", false).unwrap_err();
        assert!(error.starts_with("cannot show @a2: "), "{error}");
    }

    /// A refused member view still answers the request, so the interface can
    /// clear its loading row, and says why the transcript is empty.
    #[tokio::test]
    async fn a_refused_member_view_answers_with_an_empty_history_then_says_why() {
        use dx_tui::bridge::UiControl;

        let (emitter, mut rx) = dx_core::EventEmitter::channel();
        let (events, mut control) = test_events_with_control(&emitter);

        super::answer_member_view(
            "a9".to_owned(),
            "session-1".to_owned(),
            Err("@a9 is not a member of this session".to_owned()),
            &events,
        )
        .await;

        let (_, answer) = control.try_recv().expect("a member history answer");

        assert!(
            matches!(
                &answer,
                UiControl::MemberHistory { session_id, agent, entries, .. }
                    if session_id == "session-1" && agent == "a9" && entries.is_empty()
            ),
            "{answer:?}"
        );
        assert!(
            matches!(
                rx.try_recv().map(|event| event.event),
                Ok(dx_core::AgentEvent::Warning { message })
                    if message == "@a9 is not a member of this session"
            ),
            "the reason was not published"
        );
    }

    #[tokio::test]
    async fn a_member_history_answer_carries_the_entries_it_was_given() {
        use dx_tui::bridge::UiControl;

        let (emitter, _rx) = dx_core::EventEmitter::channel();
        let (events, mut control) = test_events_with_control(&emitter);
        let entries = vec![dx_core::event::HistoryEntry {
            nested_audit: Vec::new(),
            role: dx_core::event::HistoryRole::Assistant,
            text: "the parser is clean".to_owned(),
            images: Vec::new(),
            tool: None,
            arguments: None,
            status: None,
            truncated: false,
            call_id: None,
            running: false,
            delivery_id: None,
        }];
        let usage = vec![dx_core::journal::UsageRecord {
            request_id: "member-1".to_owned(),
            model: "test/model".to_owned(),
            agent: "a2".to_owned(),
            kind: "turn".to_owned(),
            usage: dx_core::usage::Usage {
                cost_usd: Some("0.20".to_owned()),
                ..dx_core::usage::Usage::default()
            },
        }];

        super::answer_member_view(
            "a2".to_owned(),
            "session-1".to_owned(),
            Ok((entries.clone(), usage.clone())),
            &events,
        )
        .await;

        let (_, answer) = control.try_recv().expect("a member history answer");

        assert!(
            matches!(
                &answer,
                UiControl::MemberHistory {
                    session_id,
                    agent,
                    entries: sent,
                    usage: sent_usage,
                } if session_id == "session-1"
                    && agent == "a2"
                    && sent == &entries
                    && sent_usage == &usage
            ),
            "{answer:?}"
        );
    }

    /// The verdict on a member's unanswered call comes from its own status: a
    /// member inside a turn is running, a member that is not was interrupted.
    #[tokio::test]
    async fn a_member_inside_a_turn_answers_its_view_with_a_running_call() {
        use dx_core::subagent::{AgentId, ChildStatus, Isolation, SpawnRequest};

        let temp = tempfile::tempdir().unwrap();
        let session = mode_test_session(temp.path()).await;
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let dir = paths.session_dir("session-1");

        std::fs::create_dir_all(&dir).unwrap();

        // A member whose turn is held in flight keeps a call in flight with it.
        let agents = session.agents.as_ref().expect("agents");
        agents
            .registry
            .set_launcher(Arc::new(HoldingMembers::default()));
        agents
            .registry
            .register(SpawnRequest {
                id: AgentId::new("a2"),
                role: "worker".into(),
                prompt: "run the tests".into(),
                system_prompt: None,
                isolation: Isolation::Shared,
                tools: None,
                profile: dx_core::subagent::ChildProfile {
                    route: None,
                    model: "test/model".into(),
                    context_limit: 4096,
                    max_output_tokens: None,
                    supports_images: None,
                    supports_reasoning: None,
                    reasoning_effort: Default::default(),
                    reasoning_profile: Default::default(),
                },
                mode: dx_core::Mode::Coding,
                session_id: "test".into(),
                worktree: None,
                name: None,
                group: None,
                swarm: None,
                brief: None,
            })
            .unwrap();

        assert_eq!(super::member_state(&session, "a2"), (true, true));
        assert_eq!(super::member_state(&session, "a9"), (false, false));

        // The member journaled the dispatch of a call it has not answered.
        let journal = crate::child_journal::ChildJournal::new(&dir, "session-1", "a2", None);
        let call = dx_core::tool::ToolCall::new(
            "call-1",
            "bash",
            serde_json::json!({ "command": "cargo test" }),
        );

        journal
            .record_message(&Message::assistant(vec![dx_core::Content::ToolCall(
                call.clone(),
            )]))
            .await
            .unwrap();
        journal.record_dispatch(&call).await.unwrap();

        let (known, working) = super::member_state(&session, "a2");
        let (entries, _) =
            super::member_transcript(&paths, Some("session-1"), known, "a2", working).unwrap();

        assert!(
            entries
                .iter()
                .any(|entry| entry.running && entry.call_id.as_deref() == Some("call-1")),
            "a working member's unanswered call is not running: {entries:?}"
        );

        // The same journal for a member that is not working reads as interrupted.
        let (idle, _) =
            super::member_transcript(&paths, Some("session-1"), true, "a2", false).unwrap();

        assert!(idle.iter().all(|entry| !entry.running), "{idle:?}");
        assert!(
            idle.iter().any(|entry| entry.text.contains("interrupted")),
            "an idle member's unanswered call does not say it was interrupted: {idle:?}"
        );
        assert_eq!(
            agents.registry.snapshots_of(&[])[0].status,
            ChildStatus::Working,
            "the fixture member is not in flight"
        );
    }

    /// A member keeps the mode it was spawned in, so a working child no longer
    /// holds the mode switch: it changes the parent and nothing else. Only work
    /// the new mode could not govern — a running managed process, a shared MCP
    /// server a child's turn holds — blocks a cutover.
    #[tokio::test]
    async fn a_working_child_does_not_block_a_mode_cutover() {
        use dx_core::{EventEmitter, Mode};

        for (current, target) in [(Mode::Coding, Mode::Plan), (Mode::Plan, Mode::Coding)] {
            let temp = tempfile::tempdir().unwrap();
            let (mut session, id) = session_with_a_working_member(temp.path(), false).await;

            session.mode = current;
            session.agent.set_mode(current);
            session.agent.request_mode(target);

            // No MCP generation to replace: this session configures none, so
            // the working child is the only thing that could block.
            let (tx, _snapshot) = tokio::sync::watch::channel(dx_tui::bridge::McpSnapshot::Pending);
            let mut mcp = super::mcp::McpRun::new(tx);
            let (emitter, mut rx) = EventEmitter::channel();
            let events = test_events(&emitter);
            super::mode::switch(&mut session, target, &mut mcp, &events).await;

            assert_eq!(session.mode, target, "the parent switched");
            assert!(!session.agent.has_pending_mode_request());
            assert_eq!(session.agent.tool_context().mode, target);
            assert!(rx.try_recv().is_err(), "the switch was not refused");

            // The member was started in the mode it was registered with, and
            // nothing in the cutover rewrote that: the fixture registers it as
            // coding, whatever mode the parent was in or switches to.
            let state = session.agents.as_ref().unwrap();
            let held = state.registry.snapshots_of(std::slice::from_ref(&id));

            assert_eq!(held.len(), 1, "the member is still registered");
            assert_eq!(
                state.registry.request(&id).map(|request| request.mode),
                Some(dx_core::Mode::Coding),
                "the member keeps the mode it was spawned in"
            );
            assert!(mcp.retire_startup().await.is_empty());
        }
    }

    /// The one thing a working child still blocks: a switch that replaces the
    /// MCP generation. A child holds the parent's tool objects, so the servers
    /// behind them are shared and cannot be retired under a turn in flight.
    #[tokio::test]
    async fn a_working_child_refuses_a_switch_that_replaces_the_mcp_servers() {
        use dx_core::{AgentEvent, EventEmitter, Mode};

        let temp = tempfile::tempdir().unwrap();
        let (mut session, _id) = session_with_a_working_member(temp.path(), false).await;
        let (mut mcp, snapshot) = pending_mcp();

        let (emitter, mut rx) = EventEmitter::channel();
        let events = test_events(&emitter);
        super::mode::switch(&mut session, Mode::Plan, &mut mcp, &events).await;

        assert_eq!(session.mode, Mode::Coding);
        assert!(!session.agent.has_pending_mode_request());
        assert!(
            matches!(
                rx.try_recv().unwrap().event,
                AgentEvent::Warning { message } if message.contains("MCP servers they share")
            ),
            "the refusal says what the switch would take from the child"
        );
        assert!(rx.try_recv().is_err());
        assert_eq!(*snapshot.borrow(), dx_tui::bridge::McpSnapshot::Pending);
        assert!(mcp.retire_startup().await.is_empty());
    }

    /// An active swarm locks the mode in both directions, whatever the switch
    /// path: the members were started in the swarm's mode and the swarm is
    /// finished before the mode may change.
    #[tokio::test]
    async fn an_active_swarm_refuses_a_mode_switch_both_ways() {
        use dx_core::{AgentEvent, EventEmitter, Mode};

        for (current, target) in [(Mode::Coding, Mode::Plan), (Mode::Plan, Mode::Coding)] {
            let temp = tempfile::tempdir().unwrap();
            let (mut session, _id) = session_with_a_working_member(temp.path(), true).await;

            session.mode = current;
            session.agent.set_mode(current);
            session.agent.request_mode(target);

            let (mut mcp, snapshot) = pending_mcp();
            let (emitter, mut rx) = EventEmitter::channel();
            let events = test_events(&emitter);
            super::mode::switch(&mut session, target, &mut mcp, &events).await;

            assert_eq!(
                session.mode, current,
                "{current:?} → {target:?} was refused"
            );
            assert!(!session.agent.has_pending_mode_request());
            assert!(
                matches!(
                    rx.try_recv().unwrap().event,
                    AgentEvent::Warning { message }
                        if message.contains("mode is locked while swarm")
                            && message.contains("/swarm finish")
                ),
                "the refusal names the swarm and the way out"
            );
            assert!(rx.try_recv().is_err());
            assert_eq!(*snapshot.borrow(), dx_tui::bridge::McpSnapshot::Pending);
            assert!(mcp.retire_startup().await.is_empty());
        }
    }

    /// The lock belongs to the live swarm: finishing it lifts the lock at once,
    /// even while a member is still working, because the member keeps the mode
    /// it was spawned in either way.
    #[tokio::test]
    async fn finishing_the_swarm_lifts_the_mode_lock() {
        use dx_core::{EventEmitter, Mode};

        let temp = tempfile::tempdir().unwrap();
        let (mut session, _id) = session_with_a_working_member(temp.path(), true).await;
        let state = session.agents.as_ref().unwrap().clone();

        assert!(
            state.swarm.finish().await.is_some(),
            "the fixture's swarm is live"
        );

        // No MCP generation to replace: the finished swarm is the only thing
        // that could have blocked the switch.
        let (tx, _snapshot) = tokio::sync::watch::channel(dx_tui::bridge::McpSnapshot::Pending);
        let mut mcp = super::mcp::McpRun::new(tx);
        let (emitter, mut rx) = EventEmitter::channel();
        let events = test_events(&emitter);
        super::mode::switch(&mut session, Mode::Plan, &mut mcp, &events).await;

        assert_eq!(session.mode, Mode::Plan, "the finished swarm locks nothing");
        assert!(
            rx.try_recv().is_err(),
            "a finished swarm refused the switch"
        );
    }

    /// One text answer as a chat-completions SSE response.
    fn text_reply(text: &str) -> dx_openai::test_support::Reply {
        use dx_openai::test_support::{Reply, sse_frame};

        let delta = serde_json::json!({
            "id": "gen-1",
            "choices": [{ "index": 0, "delta": { "content": text } }]
        });
        let finish = serde_json::json!({
            "id": "gen-1",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }]
        });
        let body = format!(
            "{}{}{}",
            sse_frame(&delta.to_string()),
            sse_frame(&finish.to_string()),
            sse_frame("[DONE]")
        );

        Reply::sse(vec![body.into_bytes()])
    }

    /// One tool call as a chat-completions SSE response.
    fn tool_reply(
        call_id: &str,
        name: &str,
        arguments: &serde_json::Value,
    ) -> dx_openai::test_support::Reply {
        use dx_openai::test_support::{Reply, sse_frame};

        let call = serde_json::json!({
            "id": "gen-1",
            "choices": [{ "index": 0, "delta": { "tool_calls": [{
                "index": 0,
                "id": call_id,
                "function": { "name": name, "arguments": arguments.to_string() }
            }] } }]
        });
        let finish = serde_json::json!({
            "id": "gen-1",
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
        });
        let body = format!(
            "{}{}{}",
            sse_frame(&call.to_string()),
            sse_frame(&finish.to_string()),
            sse_frame("[DONE]")
        );

        Reply::sse(vec![body.into_bytes()])
    }

    async fn wait_for_member(
        state: &crate::spawner::SpawnerState,
        id: &dx_core::subagent::AgentId,
        want: dx_core::subagent::ChildStatus,
    ) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);

        loop {
            let status = state
                .registry
                .snapshots_of(std::slice::from_ref(id))
                .into_iter()
                .next()
                .map(|view| view.status);

            if status == Some(want) {
                return;
            }

            assert!(
                tokio::time::Instant::now() < deadline,
                "the member did not reach {want:?}: {status:?}"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    /// Security tier: a plain member spawned while the parent is planning keeps
    /// the plan policy and prompt on a turn that starts after a real parent
    /// switch to coding. The runtime around the wake is coding, so a regression
    /// that reads the parent's mode per turn fails here.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_member_woken_after_a_parent_mode_switch_runs_its_spawn_mode() {
        use std::collections::BTreeMap;
        use std::sync::Arc;

        use dx_core::Mode;
        use dx_core::event::EventEmitter;
        use dx_core::message::Conversation;
        use dx_core::provider::{ReasoningEffort, ReasoningProfile};
        use dx_core::subagent::{AgentId, ChildProfile, ChildStatus, Isolation, SpawnRequest};
        use serde_json::json;

        use crate::{config, root, usage::UsageLedger};

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");

        std::fs::create_dir(&project).unwrap();

        let server = dx_openai::test_support::FakeServer::start(vec![
            text_reply("first look"),
            tool_reply(
                "call-write",
                "write_file",
                &json!({"path": "a.txt", "content": "x"}),
            ),
            text_reply("done"),
        ])
        .await;
        let env = config::EnvSource::Map(BTreeMap::from([
            ("OPENROUTER_API_KEY".to_owned(), "test-key".to_owned()),
            ("DX_BASE_URL".to_owned(), server.base_url()),
        ]));
        let config_paths = config::ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let settings = config::resolve(
            root::RootInfo {
                path: project.clone(),
                source: root::RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &config::CliOverrides::default(),
            &env,
            false,
            (
                &config::ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                crate::trust::ProjectTrust::Restricted,
            ),
        )
        .unwrap();
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(UsageLedger::open(&paths));
        let (emitter, _event_rx) = EventEmitter::channel();
        let mut session = crate::compose::build_interactive(crate::compose::SessionInputs {
            settings: &settings,
            instructions: &crate::instructions::Instructions::default(),
            questions: None,
            model: Some("openrouter:test/model".to_owned()),
            mode: Mode::Plan,
            conversation: Conversation::new(),
            projection: None,
            journal: None,
            recall: None,
            agents: Some(crate::compose::AgentEnv {
                paths,
                ledger: Some(Arc::clone(&ledger)),
                events: emitter.clone(),
                publisher: None,
                tasks: Vec::new(),
                members: Vec::new(),
                swarm: None,
            }),
        })
        .await
        .unwrap();
        let state = session.agents.as_ref().expect("agents are enabled").clone();
        let id = AgentId::new("a1");

        state
            .registry
            .register(SpawnRequest {
                id: id.clone(),
                role: "worker".to_owned(),
                name: Some("worker-1".to_owned()),
                group: None,
                prompt: "look at the parser".to_owned(),
                swarm: None,
                brief: None,
                system_prompt: None,
                isolation: Isolation::Shared,
                tools: None,
                profile: ChildProfile {
                    route: None,
                    model: "test/model".to_owned(),
                    context_limit: 128_000,
                    max_output_tokens: None,
                    supports_images: None,
                    supports_reasoning: None,
                    reasoning_effort: ReasoningEffort::Default,
                    reasoning_profile: ReasoningProfile::unknown(),
                },
                mode: Mode::Plan,
                session_id: state.runtime.session_id(),
                worktree: None,
            })
            .expect("the member starts");

        wait_for_member(&state, &id, ChildStatus::Sleeping).await;

        // The parent switches for real, with the member idle on its roster.
        let (tx, _snapshot) = tokio::sync::watch::channel(dx_tui::bridge::McpSnapshot::Pending);
        let mut mcp = super::mcp::McpRun::new(tx);
        let events = test_events(&emitter);

        super::mode::switch(&mut session, Mode::Coding, &mut mcp, &events).await;

        assert_eq!(session.mode, Mode::Coding, "the parent switched");

        state
            .registry
            .wake(&id, "write the file now".to_owned())
            .expect("the member wakes");

        wait_for_member(&state, &id, ChildStatus::Sleeping).await;

        let requests = server.requests();

        assert_eq!(requests.len(), 3, "{requests:?}");

        for (turn, request) in requests.iter().take(2).enumerate() {
            let system = request.body["messages"][0]["content"]
                .as_str()
                .unwrap_or_default();

            assert!(
                system.contains("You are in plan mode"),
                "turn {turn} lost the plan prompt: {system}"
            );
        }

        let body = requests[2].body.to_string();

        assert!(
            body.contains("plan mode does not allow file modification"),
            "the plan member's write was not denied: {body}"
        );
    }

    #[tokio::test]
    async fn mode_cutover_replaces_the_live_generation_and_revokes_old_handles() {
        use dx_core::tool::ToolCall;
        use dx_core::{EventEmitter, Mode};
        use std::time::Duration;

        let temp = tempfile::tempdir().unwrap();
        let mut session = mode_test_session(temp.path()).await;
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../dx-mcp/tests/support/fake_server.sh");
        let server = dx_mcp::ServerConfig {
            name: "fake".into(),
            transport: dx_mcp::Transport::Stdio {
                command: vec!["bash".into(), script.to_string_lossy().into_owned()],
                cwd: temp.path().to_owned(),
            },
            pass_env: Vec::new(),
            plan: dx_mcp::PlanTrust::ReadOnly,
        };
        let (tx, snapshot) = tokio::sync::watch::channel(dx_tui::bridge::McpSnapshot::Pending);
        let mut mcp = super::mcp::McpRun::new(tx);
        let (emitter, _) = EventEmitter::channel();
        let events = test_events(&emitter);
        let mut context = session.agent.tool_context().clone();
        context.sandbox = None;
        session.agent = dx_core::Agent::new(
            session.provider.clone(),
            session.base_tools.clone(),
            dx_core::policy::Policy::new(Mode::Coding),
            session.agent.config().clone(),
            context.clone(),
        );
        mcp.restart(
            crate::compose::McpStartup {
                configs: vec![server],
                timeout: Duration::from_secs(5),
                proxy: dx_http::ProxyPolicy::default(),
            },
            context,
        );
        settle_mcp(&mut mcp, &mut session).await;
        let name = "mcp__fake__echo";
        let old = session
            .mcp
            .tools()
            .into_iter()
            .find(|tool| tool.spec().name == name)
            .unwrap();
        let call = ToolCall::new("id", name, serde_json::json!({"text":"test"}));
        assert!(
            old.execute(&call, session.agent.tool_context())
                .await
                .is_ok()
        );

        session.agent.request_mode(Mode::Coding);
        super::mode::switch(&mut session, Mode::Coding, &mut mcp, &events).await;
        assert!(!session.agent.has_pending_mode_request());
        assert!(
            old.execute(&call, session.agent.tool_context())
                .await
                .is_ok()
        );

        super::mode::switch(&mut session, Mode::Plan, &mut mcp, &events).await;
        assert_eq!(*snapshot.borrow(), dx_tui::bridge::McpSnapshot::Pending);
        assert!(!session.agent.tool_names().contains(&name));
        let error = old
            .execute(&call, session.agent.tool_context())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not running"), "{error}");
        // Switch back before consuming the Plan result. The skipped Plan hub
        // cannot later replace the new Coding generation.
        super::mode::switch(&mut session, Mode::Coding, &mut mcp, &events).await;
        settle_mcp(&mut mcp, &mut session).await;
        assert!(session.agent.tool_names().contains(&name));
        mcp.retire(&mut session, &events).await;
    }

    async fn settle_mcp(mcp: &mut super::mcp::McpRun, session: &mut crate::compose::Session) {
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            mcp.result.take().unwrap(),
        )
        .await
        .unwrap();
        let (hub, warnings) = mcp.finish(result);
        session.install_mcp(hub, &warnings, None).await;
    }

    fn pending_mcp() -> (
        super::mcp::McpRun,
        tokio::sync::watch::Receiver<dx_tui::bridge::McpSnapshot>,
    ) {
        let (tx, rx) = tokio::sync::watch::channel(dx_tui::bridge::McpSnapshot::Ready {
            servers: Vec::new(),
        });
        let mut mcp = super::mcp::McpRun::new(tx);
        let configs = ["zeta", "alpha"]
            .into_iter()
            .map(|name| dx_mcp::ServerConfig {
                name: name.to_owned(),
                transport: dx_mcp::Transport::Stdio {
                    command: vec!["/nonexistent/dx-test-mcp".to_owned()],
                    cwd: std::env::temp_dir(),
                },
                pass_env: Vec::new(),
                plan: dx_mcp::PlanTrust::Mutating,
            })
            .collect();
        mcp.restart(
            crate::compose::McpStartup {
                configs,
                timeout: std::time::Duration::from_secs(5),
                proxy: dx_http::ProxyPolicy::default(),
            },
            dx_core::tool::ToolContext::new(std::env::temp_dir(), std::env::temp_dir()),
        );
        assert_eq!(*rx.borrow(), dx_tui::bridge::McpSnapshot::Pending);

        (mcp, rx)
    }

    fn assert_configured_mcp_rows(
        snapshot: &dx_tui::bridge::McpSnapshot,
        status: &str,
        detail: &str,
    ) {
        let dx_tui::bridge::McpSnapshot::Ready { servers } = snapshot else {
            panic!("expected settled MCP status, got {snapshot:?}");
        };
        assert_eq!(
            servers
                .iter()
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>(),
            ["alpha", "zeta"]
        );
        assert!(
            servers.iter().all(|row| row.state == status
                && row.tools.is_empty()
                && row.detail.contains(detail)),
            "{servers:?}"
        );
    }

    #[tokio::test]
    async fn switching_sessions_while_mcp_is_pending_reports_stopped_servers() {
        let (mut mcp, rx) = pending_mcp();
        let temp = tempfile::tempdir().unwrap();
        let mut session = mode_test_session(temp.path()).await;
        let (emitter, _) = dx_core::EventEmitter::channel();
        let events = test_events(&emitter);

        mcp.stop_for_session_switch(&mut session, &events).await;
        assert_configured_mcp_rows(&rx.borrow(), "stopped", "session switched");
        for mode in [dx_core::Mode::Plan, dx_core::Mode::Coding] {
            super::mode::switch(&mut session, mode, &mut mcp, &events).await;
            assert_eq!(session.mode, mode);
            assert_configured_mcp_rows(&rx.borrow(), "stopped", "session switched");
        }
    }

    #[tokio::test]
    async fn a_mode_switch_is_not_published_when_retirement_cannot_be_confirmed() {
        use dx_core::{AgentEvent, EventEmitter, Mode};

        let temp = tempfile::tempdir().unwrap();
        let mut session = mode_test_session(temp.path()).await;
        let (mut mcp, snapshot) = pending_mcp();
        let (emitter, mut rx) = EventEmitter::channel();
        let (events, mut control_rx) = test_events_with_control(&emitter);
        mcp.task.as_ref().unwrap().abort();
        session.agent.request_mode(Mode::Plan);

        super::mode::switch(&mut session, Mode::Plan, &mut mcp, &events).await;
        // A second request cannot silently proceed after losing the join result.
        super::mode::switch(&mut session, Mode::Plan, &mut mcp, &events).await;
        assert_eq!(session.mode, Mode::Coding);
        assert!(!session.agent.has_pending_mode_request());
        assert_configured_mcp_rows(&snapshot.borrow(), "failed", "retirement");
        let emitted: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|e| e.event)
            .collect();
        assert!(emitted.iter().any(|event| matches!(event, AgentEvent::Warning { message } if message.contains("restart dx"))));
        // A switch that could not confirm retirement announced nothing, so the
        // header must not show a mode the session never entered.
        let published: Vec<_> = std::iter::from_fn(|| control_rx.try_recv().ok())
            .map(|(_, control)| control)
            .collect();
        assert!(
            !published
                .iter()
                .any(|control| matches!(control, UiControl::ModeChanged { .. })),
            "{published:?}"
        );
    }

    #[tokio::test]
    async fn mcp_startup_task_failure_reports_each_configured_server() {
        let (mut mcp, rx) = pending_mcp();
        // Abort before the spawned task gets a poll on this current-thread runtime.
        mcp.task.as_ref().unwrap().abort();
        let result = mcp.result.take().unwrap().await;
        let (hub, _) = mcp.finish(result);

        assert!(hub.tool_names().is_empty());
        assert_configured_mcp_rows(&rx.borrow(), "failed", "startup task stopped unexpectedly");
    }

    #[tokio::test]
    async fn empty_mcp_configuration_stays_empty_on_session_switch() {
        let (tx, rx) = tokio::sync::watch::channel(dx_tui::bridge::McpSnapshot::Pending);
        let mut mcp = super::mcp::McpRun::new(tx);
        let expected = dx_tui::bridge::McpSnapshot::Ready {
            servers: Vec::new(),
        };
        mcp.publish_initial(&dx_mcp::McpHub::new());
        assert_eq!(*rx.borrow(), expected);

        let temp = tempfile::tempdir().unwrap();
        let mut session = mode_test_session(temp.path()).await;
        let (emitter, _) = dx_core::EventEmitter::channel();
        let events = test_events(&emitter);
        mcp.stop_for_session_switch(&mut session, &events).await;
        assert_eq!(*rx.borrow(), expected);
    }

    #[tokio::test]
    async fn an_undispatched_turn_fails_the_matching_side_panel() {
        let (updates, mut received) = tokio::sync::mpsc::unbounded_channel();
        let (emitter, _rx) = dx_core::EventEmitter::channel();
        let events = test_events(&emitter);
        let mut sides = super::btw::SideQuestions::new(updates);

        sides
            .start(
                7,
                std::sync::Arc::new(dx_core::UnavailableProvider),
                None,
                None,
                &events,
                dx_core::metrics::MeasurementContext::default(),
            )
            .await;

        assert!(matches!(
            received.try_recv(),
            Ok(dx_tui::bridge::BtwUpdate::Failed { id: 7, message }) if message.contains("has not reached the model")
        ));
    }

    struct ScriptedSideProvider(std::sync::Mutex<Option<dx_core::provider::ProviderStream>>);

    #[async_trait::async_trait]
    impl dx_core::Provider for ScriptedSideProvider {
        async fn list_models(&self) -> Result<Vec<dx_core::ModelInfo>, dx_core::ProviderError> {
            unreachable!("side answers do not discover models");
        }

        fn stream(&self, request: dx_core::ProviderRequest) -> dx_core::ProviderStream {
            assert!(request.tools.is_empty());
            self.0.lock().unwrap().take().expect("one side dispatch")
        }
    }

    struct NotifyOnDrop(std::sync::Arc<tokio::sync::Notify>);

    impl Drop for NotifyOnDrop {
        fn drop(&mut self) {
            self.0.notify_one();
        }
    }

    async fn check_side_usage(tokens: &[u64], cancel: bool) {
        use crate::session::JournalRecord;
        use dx_core::{AgentEvent, ProviderError, ProviderEvent, ReasoningEffort};
        use dx_tui::bridge::BtwUpdate;
        use std::sync::Arc;
        use std::task::Poll;

        let temp = tempfile::tempdir().unwrap();
        let paths = crate::state::StatePaths {
            root: temp.path().to_owned(),
            sessions: temp.path().join("sessions"),
            usage: temp.path().join("usage"),
        };
        let journal = Arc::new(
            crate::session::SessionJournal::pending(
                &paths,
                temp.path(),
                Some("openrouter:test/model".into()),
                dx_core::Mode::Coding,
                ReasoningEffort::Default,
                None,
                None,
            )
            .unwrap(),
        );
        let mut script = tokens
            .iter()
            .map(|count| {
                Ok(ProviderEvent::Usage(dx_core::usage::Usage {
                    input_tokens: Some(*count),
                    ..Default::default()
                }))
            })
            .collect::<Vec<_>>();
        if !cancel {
            script.push(Err(ProviderError::Transport("side stream failed".into())));
        }
        let mut script = script.into_iter();
        let pending = Arc::new(tokio::sync::Notify::new());
        let dropped = Arc::new(tokio::sync::Notify::new());
        let stream_pending = Arc::clone(&pending);
        let guard = NotifyOnDrop(Arc::clone(&dropped));
        let stream = futures_util::stream::poll_fn(move |_| {
            let _guard = &guard;
            match script.next() {
                Some(item) => Poll::Ready(Some(item)),
                None => {
                    stream_pending.notify_one();
                    Poll::Pending
                }
            }
        });
        let provider = Arc::new(ScriptedSideProvider(std::sync::Mutex::new(Some(Box::pin(
            stream,
        )))));
        let (emitter, mut event_rx) = dx_core::EventEmitter::channel();
        let events = test_events(&emitter);
        let (updates, mut panels) = tokio::sync::mpsc::unbounded_channel();
        let mut sides = super::btw::SideQuestions::new(updates);
        let id = 3;
        let request = dx_core::ProviderRequest {
            model: "test/model".into(),
            system: String::new(),
            messages: vec![Message::user_text("side question")].into(),
            tools: Vec::new(),
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: Some(journal.id().to_string()),
            cache_policy: dx_core::CachePolicy::Default,
            measurement: None,
            automatic_retries: true,
        };
        sides
            .start(
                id,
                provider,
                Some(request),
                Some(Arc::clone(&journal)),
                &events,
                dx_core::metrics::MeasurementContext::default(),
            )
            .await;

        let timeout = std::time::Duration::from_secs(5);
        if cancel {
            // This poll happens only after all scripted usage events have been consumed.
            tokio::time::timeout(timeout, pending.notified())
                .await
                .unwrap();
            assert_eq!(
                journal.barriers_for_test(),
                1,
                "attempt durable before dispatch"
            );
            tokio::time::timeout(timeout, sides.cancel(id))
                .await
                .unwrap();
        } else {
            tokio::time::timeout(timeout, sides.active.take().unwrap().task)
                .await
                .unwrap()
                .unwrap();
        }
        tokio::time::timeout(timeout, dropped.notified())
            .await
            .unwrap();

        let records = std::fs::read_to_string(paths.journal_path(journal.id().as_str())).unwrap();
        let mut attempts = Vec::new();
        let mut usage = Vec::new();
        for line in records.lines() {
            match serde_json::from_str::<JournalRecord>(line).unwrap() {
                JournalRecord::Header { .. } | JournalRecord::Settings { .. } => {}
                JournalRecord::ModelAttempt(attempt) => attempts.push(attempt),
                JournalRecord::Usage { record } => usage.push(record),
                other => panic!("unexpected side request record: {other:?}"),
            }
        }
        assert_eq!(attempts.len(), 1);
        assert_eq!(usage.len(), usize::from(!tokens.is_empty()));
        let emitted = std::iter::from_fn(|| event_rx.try_recv().ok())
            .filter_map(|event| match event.event {
                AgentEvent::UsageRecorded {
                    request_id,
                    kind,
                    input_tokens,
                    ..
                } => Some((request_id, kind, input_tokens)),
                _ => None,
            })
            .collect::<Vec<_>>();
        if let Some(record) = usage.first() {
            assert_eq!(record.request_id, attempts[0].request_id);
            assert_eq!(record.kind, "btw");
            assert_eq!(record.usage.input_tokens, tokens.last().copied());
            assert_eq!(
                emitted,
                vec![(
                    record.request_id.clone(),
                    dx_core::event::UsageKind::Btw,
                    tokens.last().copied()
                )]
            );
        } else {
            assert!(emitted.is_empty());
        }
        if !cancel {
            assert!(
                matches!(panels.try_recv(), Ok(BtwUpdate::Failed { id: 3, message }) if message.contains("side stream failed"))
            );
        }
        assert!(
            panels.try_recv().is_err(),
            "unexpected terminal panel update"
        );
    }

    #[tokio::test]
    async fn side_usage_survives_stream_error() {
        check_side_usage(&[7], false).await;
    }

    #[tokio::test]
    async fn side_usage_survives_cancellation_and_uses_the_latest_report() {
        check_side_usage(&[3, 9], true).await;
    }

    #[tokio::test]
    async fn side_cancellation_before_usage_does_not_invent_it() {
        check_side_usage(&[], true).await;
    }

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
        let conversation = handed_off("## Done\nship it");

        for error in [
            dx_core::AgentError::Cancelled,
            dx_core::AgentError::Provider(dx_core::ProviderError::Other("failed".into())),
        ] {
            assert_eq!(handoff_seed(&Err(error), &conversation, 2), None);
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

    fn skill_message() -> Message {
        let document = dx_tools::SkillDocument {
            name: "review".to_owned(),
            directory: std::path::PathBuf::from("/skills/review"),
            body: "SKILL-BODY-SENTINEL".to_owned(),
            files: Vec::new(),
            truncated: false,
        };
        let (text, _) =
            dx_tools::skill::format_skill(&document, dx_tools::SkillLoadSource::User, None, 4096)
                .expect("a skill without a value formats");

        Message::user_text(text)
    }

    #[test]
    fn a_journaled_skill_message_renders_as_a_skill_tool_card() {
        let mut conversation = Conversation::new();

        conversation.push(skill_message());
        conversation.push(Message::user_text("hello"));

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].role, HistoryRole::Tool);
        assert_eq!(entries[0].tool.as_deref(), Some("skill"));
        assert_eq!(
            entries[0]
                .arguments
                .as_ref()
                .and_then(|arguments| arguments.get("name"))
                .and_then(serde_json::Value::as_str),
            Some("review")
        );
        assert_eq!(entries[0].status, Some(ToolStatus::Ok));
        assert!(entries[0].text.contains("SKILL-BODY-SENTINEL"));
        assert!(!entries[0].truncated);
        assert_eq!(entries[1].role, HistoryRole::User);
        assert_eq!(entries[1].text, "hello");
    }

    #[test]
    fn journaled_notices_render_as_information_not_user_prompts() {
        let mut conversation = Conversation::new();

        conversation.push(Message::user_text(
            "<agent_notice agent=\"a1\" status=\"completed\">\nreport\n</agent_notice>\n",
        ));
        conversation.push(Message::user_text(
            "<process_notice id=\"process-1\" state=\"exited\">\noutput\n</process_notice>",
        ));
        conversation.push(Message::user_text("hello"));
        // A swarm member and the coordinator are woken with board posts; a
        // live run showed them restored as a user prompt with raw entities.
        conversation.push(Message::user_text(
            "<board_notice swarm=\"calc\">\n<post id=\"1\" from=\"coordinator\" mentions=\"lexer\" at=\"1\">a &quot;b&quot;</post>\nReply with board_post. Posts are shared with the whole swarm.\n</board_notice>",
        ));

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 4);
        assert_eq!(entries[0].role, HistoryRole::Info);
        assert_eq!(entries[1].role, HistoryRole::Info);
        assert_eq!(entries[2].role, HistoryRole::User);
        assert_eq!(entries[3].role, HistoryRole::Info);
        // The envelope reaches the frontend intact: the TUI decodes it back
        // into a notice card, and a reworded copy here would defeat that.
        assert!(entries[0].text.starts_with("<agent_notice agent=\"a1\""));
        assert!(
            entries[1]
                .text
                .starts_with("<process_notice id=\"process-1\"")
        );
        assert!(entries[1].text.contains("</process_notice>"));
    }

    /// A message another agent delivered carries its provenance in the journal,
    /// so a rebuilt member transcript draws a received block. Input recorded
    /// before that provenance existed stays the user row it was recorded as.
    #[test]
    fn a_delivered_message_renders_as_a_received_block_not_a_user_prompt() {
        let mut conversation = Conversation::new();

        conversation.push(Message::delivered_user_text("also check the lexer"));
        conversation.push(Message::user_text("a legacy steer"));

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].role, HistoryRole::Message);
        assert_eq!(entries[0].text, "also check the lexer");
        assert_eq!(entries[1].role, HistoryRole::User);
        assert_eq!(entries[1].text, "a legacy steer");
    }

    #[test]
    fn swarm_instructions_render_as_information_not_a_user_prompt() {
        let mut conversation = Conversation::new();

        conversation.push(
            Message::user_text("Start swarm \"audit\" for: check the parser")
                .with_source(dx_core::message::MessageSource::Swarm),
        );
        conversation.push(Message::user_text("actual prompt"));

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].role, HistoryRole::Info);
        assert!(entries[0].text.starts_with("Start swarm"));
        assert_eq!(entries[1].role, HistoryRole::User);
        assert_eq!(entries[1].text, "actual prompt");
    }

    #[test]
    fn a_resumed_continuation_renders_only_its_assistant_text() {
        // Resume rebuilds the transcript from messages, and a signature can ride
        // an empty text part. Neither may show up as content.
        let state = || {
            dx_core::Continuation::new(
                "signed-provider",
                "signed-model",
                serde_json::json!({ "opaque": "CONTINUATION-SENTINEL" }),
            )
        };
        let mut conversation = Conversation::new();

        conversation.push(Message::assistant(vec![
            Content::text("answer"),
            Content::continuation(state()),
        ]));
        conversation.push(Message::assistant(vec![Content::continuation(state())]));

        let entries = history_entries(&conversation);

        assert_eq!(entries.len(), 1, "{entries:?}");
        assert_eq!(entries[0].role, HistoryRole::Assistant);
        assert_eq!(entries[0].text, "answer");
        assert!(!entries[0].text.contains("CONTINUATION-SENTINEL"));
    }

    #[test]
    fn pending_process_progress_is_bounded_and_keeps_character_boundaries() {
        let mut pending = std::collections::BTreeMap::new();
        let chunk = "\u{e9}".repeat(PROCESS_PROGRESS_PENDING_CAP);

        push_pending(&mut pending, "process-1", &chunk, false);

        let entry = pending.get("process-1").expect("pending entry");

        assert!(entry.text.len() <= PROCESS_PROGRESS_PENDING_CAP);
        assert!(entry.text.is_char_boundary(entry.text.len()));
        assert!(entry.truncated);
    }

    /// A card's spinner must stop the moment its process ends, so the forwarder
    /// publishes the exit itself instead of waiting for the driver loop's next
    /// idle pass.
    #[tokio::test]
    async fn a_background_exit_is_reported_by_the_forwarder_alone() {
        use dx_core::event::{AgentEvent, EventEmitter, ProcessState};

        let processes = Arc::new(dx_tools::ManagedProcesses::new(4096));
        let (emitter, mut agent_stream) = EventEmitter::channel();
        let (events, mut control) = test_events_with_control(&emitter);
        let forwarder = tokio::spawn(super::processes::forward_progress(
            Arc::clone(&processes),
            events,
            processes.subscribe_progress(),
            processes.subscribe_exits(),
            super::processes::Reported::default(),
        ));

        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg("printf done");

        let id = processes
            .spawn_background(command, "printf done".to_owned())
            .await
            .expect("spawn the background process");

        // The supervisor records the outcome before it publishes the exit, so
        // the wait can return first; the status is awaited below with a bound.
        let (snapshot, exited) = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            processes.wait_for_exit(&id, Some(std::time::Duration::from_secs(30))),
        )
        .await
        .expect("the wait must return")
        .expect("wait for the exit");

        assert!(exited);
        assert_eq!(snapshot.state, ProcessState::Exited);

        let status = tokio::time::timeout(std::time::Duration::from_secs(10), agent_stream.recv())
            .await
            .expect("the forwarder must report the exit")
            .expect("the stream stays open");

        assert_eq!(
            status.event,
            AgentEvent::ProcessStatus {
                process_id: id.clone(),
                state: ProcessState::Exited,
                exit_code: Some(0),
            }
        );

        // The process's last words reach the card before it commits.
        let mut streamed = None;

        while let Ok((seq, message)) = control.try_recv() {
            if let UiControl::ProcessProgress {
                process_id, chunk, ..
            } = message
                && process_id == id
            {
                streamed = Some((seq, chunk));
            }
        }

        let (streamed_seq, chunk) = streamed.expect("the exit flushed the streamed output");

        assert!(chunk.contains("done"), "{chunk:?}");
        assert!(
            streamed_seq < status.seq,
            "the status overtook the output it commits"
        );

        forwarder.abort();
        processes.shutdown().await;
    }

    /// A lagged exits subscription recovers from the registry: once per exit of
    /// the session that is on screen, and never twice — the frontend parks a
    /// repeat where nothing consumes it.
    #[tokio::test]
    async fn a_lag_reports_only_the_exits_it_has_not_reported() {
        use dx_core::event::{AgentEvent, EventEmitter, ProcessState, SequencedEvent};

        /// Everything the stream holds right now.
        fn drain(
            stream: &mut tokio::sync::mpsc::UnboundedReceiver<SequencedEvent>,
        ) -> Vec<AgentEvent> {
            let mut events = Vec::new();

            while let Ok(event) = stream.try_recv() {
                events.push(event.event);
            }

            events
        }

        // `already_reported`: an earlier recovery saw the exit.
        // `session_advanced`: the process belongs to a session that is gone.
        // `redelivered`: the exit is still in the channel after the recovery.
        let cases = [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (false, false, true),
        ];

        for (already_reported, session_advanced, redelivered) in cases {
            let processes = Arc::new(dx_tools::ManagedProcesses::new(4096));
            // Subscribed before the spawn, so the exit it publishes is retained.
            let mut exits = processes.subscribe_exits();
            let mut command = tokio::process::Command::new("bash");

            command.arg("-c").arg("printf done");

            let id = processes
                .spawn_background(command, "printf done".to_owned())
                .await
                .expect("spawn the background process");

            let (_, exited) = tokio::time::timeout(
                std::time::Duration::from_secs(30),
                processes.wait_for_exit(&id, Some(std::time::Duration::from_secs(30))),
            )
            .await
            .expect("the wait must return")
            .expect("wait for the exit");

            assert!(exited);

            if session_advanced {
                processes.advance_session();
            }

            let redelivered = if redelivered {
                Some(
                    tokio::time::timeout(std::time::Duration::from_secs(10), exits.recv())
                        .await
                        .expect("the exit is published")
                        .expect("the sender stays alive"),
                )
            } else {
                None
            };

            let (emitter, mut agent_stream) = EventEmitter::channel();
            let (events, _control) = test_events_with_control(&emitter);
            let mut pending = std::collections::BTreeMap::new();
            let reported = super::processes::Reported::default();

            if already_reported {
                reported.insert(&id);
            }

            // A recovery runs twice, as it does after a second lag.
            for _recovery in 0..2 {
                super::processes::report_missed_exits(&processes, &events, &mut pending, &reported)
                    .await;
            }

            let expected = if already_reported || session_advanced {
                Vec::new()
            } else {
                vec![AgentEvent::ProcessStatus {
                    process_id: id.clone(),
                    state: ProcessState::Exited,
                    exit_code: Some(0),
                }]
            };
            let statuses = drain(&mut agent_stream);

            assert_eq!(
                statuses, expected,
                "already reported: {already_reported}, session advanced: {session_advanced}"
            );

            if let Some(exit) = redelivered {
                let mut progress = processes.subscribe_progress();

                super::processes::report_exit(
                    &processes,
                    &events,
                    &mut progress,
                    &mut pending,
                    &reported,
                    exit,
                )
                .await;

                let repeated = drain(&mut agent_stream);

                assert!(
                    repeated.is_empty(),
                    "the redelivered exit was announced again: {repeated:?}"
                );
            }

            processes.shutdown().await;
        }
    }

    /// A stop the loop asks for announces the outcome itself, so the exit still
    /// in the channel must not become a second status.
    #[tokio::test]
    async fn a_stopped_process_is_not_reported_again_by_its_exit() {
        use dx_core::event::{AgentEvent, EventEmitter, ProcessState};
        use dx_tui::bridge::ProcessSnapshot;

        let processes = Arc::new(dx_tools::ManagedProcesses::new(4096));
        // Subscribed before the stop, so the exit it publishes is retained.
        let mut exits = processes.subscribe_exits();
        let mut command = tokio::process::Command::new("bash");

        command.arg("-c").arg("sleep 30");

        let id = processes
            .spawn_background(command, "sleep 30".to_owned())
            .await
            .expect("spawn the background process");

        let epoch = dx_tui::bridge::SessionEpoch::new();
        let (snapshot, _snapshot_rx) = epoch.scoped(ProcessSnapshot::Pending);
        let (detail, _detail_rx) = tokio::sync::mpsc::unbounded_channel();
        let panels = super::processes::Processes::new(snapshot, detail, true);
        let (emitter, mut agent_stream) = EventEmitter::channel();
        let (events, _control) = test_events_with_control(&emitter);

        super::processes::stop(&processes, &panels, id.clone(), &events).await;

        let status = tokio::time::timeout(std::time::Duration::from_secs(10), agent_stream.recv())
            .await
            .expect("the stop reports its outcome")
            .expect("the stream stays open");

        assert!(
            matches!(
                &status.event,
                AgentEvent::ProcessStatus {
                    process_id,
                    state,
                    ..
                } if process_id == &id && *state != ProcessState::Running
            ),
            "the stop did not publish a terminal status: {:?}",
            status.event
        );

        let exit = tokio::time::timeout(std::time::Duration::from_secs(10), exits.recv())
            .await
            .expect("the exit is published")
            .expect("the sender stays alive");
        let mut progress = processes.subscribe_progress();
        let mut pending = std::collections::BTreeMap::new();

        super::processes::report_exit(
            &processes,
            &events,
            &mut progress,
            &mut pending,
            &panels.reported(),
            exit,
        )
        .await;

        let mut repeated = Vec::new();

        while let Ok(event) = agent_stream.try_recv() {
            repeated.push(event.event);
        }

        assert!(
            repeated.is_empty(),
            "the stopped process was reported again: {repeated:?}"
        );

        processes.shutdown().await;
    }

    /// The next emitted event, or a test failure when the driver stalls.
    /// The next message on the merged frontend bus.
    async fn next_emitted(
        events: &mut tokio::sync::mpsc::UnboundedReceiver<dx_tui::bridge::UiEvent>,
    ) -> dx_tui::bridge::UiEvent {
        tokio::time::timeout(std::time::Duration::from_secs(10), events.recv())
            .await
            .expect("the driver must keep publishing")
            .expect("the driver channel stays open")
    }

    #[tokio::test]
    async fn resume_republishes_the_restored_models_own_levels() {
        use std::sync::Arc;

        use dx_core::{AgentEvent, EventEmitter, Mode, ReasoningEffort};
        use dx_tui::bridge::ReasoningSnapshot;

        use crate::{config, root, session::SessionJournal, usage::UsageLedger};

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let models = serde_json::json!({"data": [
            {
                "id": "vendor/model-a",
                "name": "Model A",
                "context_length": 64000,
                "supported_parameters": ["reasoning"],
                "reasoning": {"supported_efforts": ["low"]}
            },
            {
                "id": "vendor/model-b",
                "name": "Model B",
                "context_length": 128000,
                "supported_parameters": ["reasoning"],
                "reasoning": {"supported_efforts": ["medium"]}
            }
        ]})
        .to_string();
        let server =
            dx_openai::test_support::FakeServer::start(vec![dx_openai::test_support::Reply::json(
                models,
            )])
            .await;
        let env = config::EnvSource::Map(std::collections::BTreeMap::from([
            ("OPENROUTER_API_KEY".to_owned(), "test-key".to_owned()),
            ("DX_BASE_URL".to_owned(), server.base_url()),
        ]));
        let config_paths = config::ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let settings = config::resolve(
            root::RootInfo {
                path: project.clone(),
                source: root::RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &config::CliOverrides::default(),
            &env,
            false,
            (
                &config::ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                crate::trust::ProjectTrust::Restricted,
            ),
        )
        .unwrap();
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(UsageLedger::open(&paths));
        let original = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:vendor/model-a".into()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let original_id = original.id().to_string();
        // The journal to resume was saved on the other model, with an effort
        // that model does not offer.
        let saved = SessionJournal::create(
            &paths,
            &project,
            Some("openrouter:vendor/model-b".into()),
            Mode::Coding,
            ReasoningEffort::Max,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        saved.record_user_message("saved on model b").await.unwrap();
        let saved_id = saved.id().to_string();
        drop(saved);

        let (emitter, event_rx) = EventEmitter::channel();
        let session = crate::compose::build_interactive(crate::compose::SessionInputs {
            settings: &settings,
            instructions: &crate::instructions::Instructions::default(),
            questions: None,
            model: Some("openrouter:vendor/model-a".to_owned()),
            mode: Mode::Coding,
            conversation: dx_core::message::Conversation::new(),
            projection: None,
            journal: Some(Arc::clone(&original)),
            recall: None,
            agents: Some(crate::compose::AgentEnv {
                paths: paths.clone(),
                ledger: Some(Arc::clone(&ledger)),
                events: emitter.clone(),
                publisher: None,
                tasks: vec![],
                members: Vec::new(),
                swarm: None,
            }),
        })
        .await
        .unwrap();
        let (mut bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths: paths.clone(),
                ledger: Arc::clone(&ledger),
                project_root: project.clone(),
                queued: vec![],
                queue_paused: false,
                attachments: vec![],
                session_id: original_id.clone(),
                max_image_encoded_bytes: 1024,
                notify_on_exit: true,
                sources: crate::AuthSources::default(),
            },
        ));

        // The startup catalog settles on model A before the resume.
        let started = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let levels = match bridge.reasoning_rx.borrow().clone().into_value() {
                    ReasoningSnapshot::Loaded { levels } => levels,
                    ReasoningSnapshot::Pending => Vec::new(),
                };
                if levels == [ReasoningEffort::Default, ReasoningEffort::Low] {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await;
        started.expect("the startup catalog publishes model A's levels");

        // The startup session is the first epoch the driver publishes for.
        let startup_epoch = bridge.reasoning_rx.borrow().epoch();

        bridge
            .command_tx
            .send(dx_tui::bridge::TuiCommand::ResumeSession(saved_id.clone()))
            .unwrap();

        // Startup events may still be in the queue, so the restored model only
        // counts once the switch to the resumed session has been announced.
        let mut restoring = false;
        let mut model = None;
        let mut effort = None;
        let mut clamped = false;
        while model.is_none() || effort.is_none() {
            match next_emitted(&mut bridge.event_rx).await {
                UiEvent::Control(UiControl::SessionChanged { session_id })
                    if session_id == saved_id =>
                {
                    restoring = true;
                }
                UiEvent::Control(UiControl::ModelChanged {
                    model: selected, ..
                }) if restoring => {
                    model = Some(selected);
                }
                UiEvent::Control(UiControl::ReasoningEffortChanged { effort: selected })
                    if restoring =>
                {
                    effort = Some(selected);
                }
                UiEvent::Agent(AgentEvent::Warning { message })
                    if message.contains("does not offer reasoning level") =>
                {
                    clamped = true;
                }
                UiEvent::Agent(AgentEvent::Error { message }) => {
                    panic!("resume failed: {message}")
                }
                _ => {}
            }
        }

        assert_eq!(model.as_deref(), Some("vendor/model-b"));
        assert!(
            clamped,
            "an effort the resumed model does not offer must be clamped"
        );
        assert_eq!(effort, Some(ReasoningEffort::Medium));
        assert_eq!(
            bridge.reasoning_rx.borrow().value(),
            &ReasoningSnapshot::Loaded {
                levels: vec![ReasoningEffort::Default, ReasoningEffort::Medium]
            },
            "the picker must offer the resumed model's levels, not the previous model's"
        );
        assert_eq!(
            bridge.reasoning_rx.borrow().epoch(),
            startup_epoch + 1,
            "the resume must publish its snapshots under a new session epoch"
        );

        // A resume that cannot open a journal changes nothing.
        bridge
            .command_tx
            .send(dx_tui::bridge::TuiCommand::ResumeSession(
                "ses_missing".to_owned(),
            ))
            .unwrap();
        loop {
            match next_emitted(&mut bridge.event_rx).await {
                UiEvent::Agent(AgentEvent::Error { message }) => {
                    assert!(message.contains("cannot resume session"), "{message}");

                    break;
                }
                UiEvent::Control(
                    UiControl::ModelChanged { .. } | UiControl::ReasoningEffortChanged { .. },
                ) => {
                    panic!("a rejected resume must not publish a new model or effort")
                }
                _ => {}
            }
        }
        assert_eq!(
            bridge.reasoning_rx.borrow().value(),
            &ReasoningSnapshot::Loaded {
                levels: vec![ReasoningEffort::Default, ReasoningEffort::Medium]
            }
        );
        assert_eq!(
            bridge.reasoning_rx.borrow().epoch(),
            startup_epoch + 1,
            "a rejected resume must not advance the session epoch"
        );

        bridge
            .command_tx
            .send(dx_tui::bridge::TuiCommand::Quit)
            .unwrap();
        handle.await.unwrap();
    }

    /// A session's published block: from its own `SessionChanged` through the
    /// reasoning effort that closes the transition.
    async fn published_block(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<dx_tui::bridge::UiEvent>,
        session_id: &str,
    ) -> Vec<dx_tui::bridge::UiEvent> {
        use dx_tui::bridge::{UiControl, UiEvent};

        let mut block: Vec<UiEvent> = Vec::new();

        loop {
            let event = next_emitted(rx).await;

            if block.is_empty() {
                if matches!(
                    &event,
                    UiEvent::Control(UiControl::SessionChanged { session_id: id })
                        if id == session_id
                ) {
                    block.push(event);
                }

                continue;
            }

            let closes = matches!(
                event,
                UiEvent::Control(UiControl::ReasoningEffortChanged { .. })
            );

            block.push(event);

            if closes {
                return block;
            }
        }
    }

    /// The epoch the driver's first reasoning snapshot is stamped with.
    ///
    /// The stamp, not the counter, is what the TUI files a snapshot under, so a
    /// transition is measured by the epoch its own snapshots carry.
    async fn published_epoch(bridge: &dx_tui::bridge::TuiBridge) -> u64 {
        use dx_tui::bridge::ReasoningSnapshot;

        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                let (epoch, pending) = {
                    let versioned = bridge.reasoning_rx.borrow();

                    (
                        versioned.epoch(),
                        matches!(versioned.value(), ReasoningSnapshot::Pending),
                    )
                };

                if !pending {
                    break epoch;
                }

                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the driver publishes reasoning levels")
    }

    /// A driver started on `journal`, with the conversation it already holds.
    async fn start_driver(
        settings: &crate::config::Settings,
        paths: &crate::state::StatePaths,
        project: &std::path::Path,
        ledger: &std::sync::Arc<crate::usage::UsageLedger>,
        journal: std::sync::Arc<crate::session::SessionJournal>,
        conversation: dx_core::message::Conversation,
        projection: Option<dx_core::context::Projection>,
    ) -> (dx_tui::bridge::TuiBridge, tokio::task::JoinHandle<()>) {
        use dx_core::{EventEmitter, Mode};

        let session_id = journal.id().to_string();
        let (emitter, event_rx) = EventEmitter::channel();
        let session = crate::compose::build_interactive(crate::compose::SessionInputs {
            settings,
            instructions: &Default::default(),
            questions: None,
            model: Some("openrouter:vendor/model-a".to_owned()),
            mode: Mode::Coding,
            conversation,
            projection,
            journal: Some(journal),
            recall: None,
            agents: None,
        })
        .await
        .unwrap();
        let (bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths: paths.clone(),
                ledger: std::sync::Arc::clone(ledger),
                project_root: project.to_owned(),
                queued: vec![],
                queue_paused: false,
                attachments: vec![],
                session_id: session_id.clone(),
                max_image_encoded_bytes: 1024,
                notify_on_exit: true,
                sources: crate::AuthSources::default(),
            },
        ));

        (bridge, handle)
    }

    /// The same driver, with child agents enabled: the hub that publishes the
    /// swarm snapshot only exists in a session that has one.
    async fn start_driver_with_agents(
        settings: &crate::config::Settings,
        paths: &crate::state::StatePaths,
        project: &std::path::Path,
        ledger: &std::sync::Arc<crate::usage::UsageLedger>,
        journal: std::sync::Arc<crate::session::SessionJournal>,
        conversation: dx_core::message::Conversation,
        projection: Option<dx_core::context::Projection>,
    ) -> (dx_tui::bridge::TuiBridge, tokio::task::JoinHandle<()>) {
        use dx_core::{EventEmitter, Mode};

        let session_id = journal.id().to_string();
        let (emitter, event_rx) = EventEmitter::channel();
        let session = crate::compose::build_interactive(crate::compose::SessionInputs {
            settings,
            instructions: &Default::default(),
            questions: None,
            model: Some("openrouter:vendor/model-a".to_owned()),
            mode: Mode::Coding,
            conversation,
            projection,
            journal: Some(journal),
            recall: None,
            agents: Some(crate::compose::AgentEnv {
                paths: paths.clone(),
                ledger: Some(std::sync::Arc::clone(ledger)),
                events: emitter.clone(),
                publisher: None,
                tasks: vec![],
                members: Vec::new(),
                swarm: None,
            }),
        })
        .await
        .unwrap();
        let (bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths: paths.clone(),
                ledger: std::sync::Arc::clone(ledger),
                project_root: project.to_owned(),
                queued: vec![],
                queue_paused: false,
                attachments: vec![],
                session_id,
                max_image_encoded_bytes: 1024,
                notify_on_exit: true,
                sources: crate::AuthSources::default(),
            },
        ));

        (bridge, handle)
    }

    /// A resume must publish exactly what a fresh start of the same session
    /// publishes: the same events, in the same order, under one new epoch.
    ///
    /// The session-scoped snapshots that settle later (the catalog's limits and
    /// reasoning levels) are pinned by `resume_republishes_the_restored_models_own_levels`;
    /// this test pins the transition itself.
    ///
    /// Startup restoration and `/resume` are different code paths, and drifting
    /// apart here is what left the composer, the picker, and the context footer
    /// disagreeing after a switch (M1, C7, E7).
    #[tokio::test]
    async fn a_resume_publishes_what_a_fresh_start_of_that_session_publishes() {
        use std::sync::Arc;

        use dx_core::{Mode, ReasoningEffort};
        use dx_tui::bridge::TuiCommand;

        use crate::{config, root, session::SessionJournal, usage::UsageLedger};

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let models = serde_json::json!({"data": [
            {
                "id": "vendor/model-a",
                "name": "Model A",
                "context_length": 64000,
                "supported_parameters": ["reasoning"],
                "reasoning": {"supported_efforts": ["low"]}
            }
        ]})
        .to_string();
        let server =
            dx_openai::test_support::FakeServer::start(vec![dx_openai::test_support::Reply::json(
                models,
            )])
            .await;
        let env = config::EnvSource::Map(std::collections::BTreeMap::from([
            ("OPENROUTER_API_KEY".to_owned(), "test-key".to_owned()),
            ("DX_BASE_URL".to_owned(), server.base_url()),
        ]));
        let config_paths = config::ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let settings = config::resolve(
            root::RootInfo {
                path: project.clone(),
                source: root::RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &config::CliOverrides::default(),
            &env,
            false,
            (
                &config::ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                crate::trust::ProjectTrust::Restricted,
            ),
        )
        .unwrap();
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(UsageLedger::open(&paths));

        // The session both runs must publish.
        let saved = SessionJournal::create(
            &paths,
            &project,
            Some("openrouter:vendor/model-a".into()),
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        saved.record_user_message("saved prompt").await.unwrap();
        let saved_id = saved.id().to_string();
        drop(saved);

        // Run one: start directly on the saved session, as `--resume` does.
        let (journal, loaded) = SessionJournal::open(
            &paths,
            &crate::session::SessionId::parse(&saved_id).unwrap(),
            &project,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let (mut started, started_task) = start_driver(
            &settings,
            &paths,
            &project,
            &ledger,
            Arc::new(journal),
            loaded.conversation.clone(),
            loaded.projection.clone(),
        )
        .await;
        let started_block = published_block(&mut started.event_rx, &saved_id).await;
        let started_epoch = published_epoch(&started).await;

        started.command_tx.send(TuiCommand::Quit).unwrap();
        started_task.await.unwrap();

        // Run two: start on another session, then resume the saved one.
        let other = SessionJournal::create(
            &paths,
            &project,
            Some("openrouter:vendor/model-a".into()),
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let other_id = other.id().to_string();
        let (mut resumed, resumed_task) = start_driver(
            &settings,
            &paths,
            &project,
            &ledger,
            Arc::new(other),
            dx_core::message::Conversation::new(),
            None,
        )
        .await;
        // Wait for the first session to be published, so the epoch below is the
        // one the resume has to advance past.
        published_block(&mut resumed.event_rx, &other_id).await;
        let before = published_epoch(&resumed).await;

        resumed
            .command_tx
            .send(TuiCommand::ResumeSession(saved_id.clone()))
            .unwrap();
        let resumed_block = published_block(&mut resumed.event_rx, &saved_id).await;
        let resumed_epoch = published_epoch(&resumed).await;

        resumed.command_tx.send(TuiCommand::Quit).unwrap();
        resumed_task.await.unwrap();

        assert_eq!(
            resumed_block, started_block,
            "a resume and a fresh start must publish the same events in the same order"
        );
        assert_eq!(
            resumed_epoch,
            before + 1,
            "the resume must open exactly one epoch"
        );
        assert_eq!(
            started_epoch, 1,
            "the fresh start must open exactly one epoch"
        );
    }

    /// A live swarm restored by `/resume` reaches the frontend as one snapshot,
    /// so its board is complete before any new event arrives.
    #[tokio::test]
    async fn a_resume_publishes_the_restored_swarm_as_a_snapshot() {
        use std::sync::Arc;

        use dx_core::board::Post;
        use dx_core::{Mode, ReasoningEffort};
        use dx_tui::bridge::{TuiCommand, UiControl, UiEvent};

        use crate::session::JournalRecord;
        use crate::{config, root, session::SessionJournal, usage::UsageLedger};

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let config_paths = config::ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let settings = config::resolve(
            root::RootInfo {
                path: project.clone(),
                source: root::RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &config::CliOverrides::default(),
            &config::EnvSource::Map(std::collections::BTreeMap::new()),
            false,
            (
                &config::ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                crate::trust::ProjectTrust::Restricted,
            ),
        )
        .unwrap();
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(UsageLedger::open(&paths));

        // A session that ran a swarm and went quiet with it still live.
        let saved = SessionJournal::create(
            &paths,
            &project,
            Some("openrouter:vendor/model-a".into()),
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        saved
            .append(JournalRecord::SwarmStarted {
                name: "audit".to_owned(),
                task: "audit the parser".to_owned(),
                budget_usd: "5".to_owned(),
                at_ms: 1_000,
            })
            .await
            .unwrap();
        saved
            .append(JournalRecord::BoardPost {
                swarm: "audit".to_owned(),
                post: Post {
                    id: 1,
                    at_ms: 1_000,
                    from: "coordinator".to_owned(),
                    to: vec!["all".to_owned()],
                    text: "the brief".to_owned(),
                    done: false,
                },
            })
            .await
            .unwrap();
        saved
            .append(JournalRecord::SwarmIntegration {
                name: "audit".to_owned(),
                branch: Some("dx/session/swarm-audit".to_owned()),
                path: temp
                    .path()
                    .join("worktrees/swarm-audit")
                    .display()
                    .to_string(),
                base_commit: Some("abc123".to_owned()),
            })
            .await
            .unwrap();
        let saved_id = saved.id().to_string();
        drop(saved);

        let other = SessionJournal::create(
            &paths,
            &project,
            Some("openrouter:vendor/model-a".into()),
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let other_id = other.id().to_string();
        let (mut bridge, task) = start_driver_with_agents(
            &settings,
            &paths,
            &project,
            &ledger,
            Arc::new(other),
            dx_core::message::Conversation::new(),
            None,
        )
        .await;
        published_block(&mut bridge.event_rx, &other_id).await;

        bridge
            .command_tx
            .send(TuiCommand::ResumeSession(saved_id.clone()))
            .unwrap();

        let snapshot = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let UiEvent::Control(UiControl::SwarmSnapshot {
                    name,
                    phase,
                    budget_usd,
                    spent_usd,
                    posts,
                    integration_branch,
                }) = next_emitted(&mut bridge.event_rx).await
                {
                    return (
                        name,
                        phase,
                        budget_usd,
                        spent_usd,
                        posts,
                        integration_branch,
                    );
                }
            }
        })
        .await
        .expect("the restored swarm is published");

        assert_eq!(snapshot.0, "audit");
        assert_eq!(snapshot.1, dx_core::swarm::SwarmPhase::Live);
        assert_eq!(snapshot.2, "5");
        assert_eq!(snapshot.3, "0");
        assert_eq!(snapshot.4.len(), 1, "the restored board is complete");
        assert_eq!(snapshot.4[0].text, "the brief");
        assert_eq!(snapshot.4[0].at_ms, 1_000, "the board's own stamp");
        assert_eq!(
            snapshot.5.as_deref(),
            Some("dx/session/swarm-audit"),
            "the board's branch is restored with it"
        );

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        task.await.unwrap();
    }

    /// A resume replays the journaled usage of the session it opens, so the
    /// switch to that session has to be on the bus first: the TUI's session
    /// reset clears the totals, and replaying them into it backwards emptied the
    /// footer (M12 review, C1).
    #[tokio::test]
    async fn a_resume_announces_the_session_before_replaying_its_usage() {
        use std::sync::Arc;

        use dx_core::event::AgentEvent;
        use dx_core::journal::{AgentJournal, UsageRecord};
        use dx_core::usage::Usage;
        use dx_core::{Mode, ReasoningEffort};
        use dx_tui::bridge::TuiCommand;

        use crate::{config, root, session::SessionJournal, usage::UsageLedger};

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let config_paths = config::ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let settings = config::resolve(
            root::RootInfo {
                path: project.clone(),
                source: root::RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &config::CliOverrides::default(),
            &config::EnvSource::Map(std::collections::BTreeMap::new()),
            false,
            (
                &config::ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                crate::trust::ProjectTrust::Restricted,
            ),
        )
        .unwrap();
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(UsageLedger::open(&paths));

        // The session to resume, with one journaled provider call.
        let saved = SessionJournal::create(
            &paths,
            &project,
            Some("openrouter:vendor/model-a".into()),
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        AgentJournal::record_usage(
            &saved,
            &UsageRecord {
                request_id: "request-1".to_owned(),
                model: "openrouter:vendor/model-a".to_owned(),
                agent: "root".to_owned(),
                kind: "turn".to_owned(),
                usage: Usage {
                    input_tokens: Some(100),
                    output_tokens: Some(10),
                    ..Usage::default()
                },
            },
        )
        .await
        .unwrap();
        let saved_id = saved.id().to_string();
        drop(saved);

        // Start somewhere else, then resume it, which is the path that replays.
        let other = SessionJournal::create(
            &paths,
            &project,
            Some("openrouter:vendor/model-a".into()),
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let other_id = other.id().to_string();
        let (mut bridge, handle) = start_driver(
            &settings,
            &paths,
            &project,
            &ledger,
            Arc::new(other),
            dx_core::message::Conversation::new(),
            None,
        )
        .await;
        published_block(&mut bridge.event_rx, &other_id).await;

        bridge
            .command_tx
            .send(TuiCommand::ResumeSession(saved_id.clone()))
            .unwrap();

        let mut switched = false;
        loop {
            match next_emitted(&mut bridge.event_rx).await {
                UiEvent::Control(UiControl::SessionChanged { session_id })
                    if session_id == saved_id =>
                {
                    switched = true;
                }
                UiEvent::Agent(AgentEvent::UsageRecorded { input_tokens, .. }) => {
                    assert_eq!(
                        input_tokens,
                        Some(100),
                        "the replayed usage is the journal's"
                    );
                    assert!(
                        switched,
                        "the usage reached the TUI before the switch that clears the totals"
                    );

                    break;
                }
                _ => {}
            }
        }

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();
    }

    #[test]
    fn skill_name_requires_the_exact_wrapper_prefix() {
        assert_eq!(
            skill_name("<skill name=\"review\" root=\"/skills/review\">\nbody"),
            Some("review")
        );
        assert_eq!(skill_name("earlier text <skill name=\"review\">"), None);
        assert_eq!(skill_name("plain prompt"), None);
    }

    /// Start a driver whose selected model is `model`. When `opencode_base` is
    /// set, the OpenCode Go client is built against that loopback origin and
    /// no startup catalog request is made: the test drives limits explicitly.
    async fn start_limits_driver(
        model: &str,
        opencode_base: Option<String>,
        openrouter_base: Option<String>,
    ) -> (
        tempfile::TempDir,
        dx_tui::bridge::TuiBridge,
        tokio::task::JoinHandle<()>,
    ) {
        use std::sync::Arc;

        use dx_core::{EventEmitter, Mode, ReasoningEffort};

        use crate::{config, root, session::SessionJournal, usage::UsageLedger};

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let mut env = std::collections::BTreeMap::new();
        if let Some(base) = &openrouter_base {
            env.insert("OPENROUTER_API_KEY".to_owned(), "test-key".to_owned());
            env.insert("DX_BASE_URL".to_owned(), base.clone());
        }
        let config_paths = config::ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let settings = config::resolve(
            root::RootInfo {
                path: project.clone(),
                source: root::RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &config::CliOverrides::default(),
            &config::EnvSource::Map(env),
            false,
            (
                &config::ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                crate::trust::ProjectTrust::Restricted,
            ),
        )
        .unwrap();
        let paths = crate::state::StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(UsageLedger::open(&paths));
        let journal = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some(model.to_owned()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let session_id = journal.id().to_string();
        let (emitter, event_rx) = EventEmitter::channel();
        let mut session = crate::compose::build_interactive(crate::compose::SessionInputs {
            settings: &settings,
            instructions: &Default::default(),
            questions: None,
            model: Some(model.to_owned()),
            mode: Mode::Coding,
            conversation: dx_core::message::Conversation::new(),
            projection: None,
            journal: Some(Arc::clone(&journal)),
            recall: None,
            agents: None,
        })
        .await
        .unwrap();
        if let Some(base) = opencode_base {
            session.routing = Some(Arc::new(
                crate::providers::RoutingProvider::for_loopback_opencode_go(base, "test-key"),
            ));
        }
        // Keep startup offline: these tests open the panel explicitly instead
        // of letting catalog discovery send a request to the fake server.
        session.has_credentials = false;
        let (bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths,
                ledger,
                project_root: project,
                queued: vec![],
                queue_paused: false,
                attachments: vec![],
                session_id,
                max_image_encoded_bytes: 1024,
                notify_on_exit: true,
                sources: crate::AuthSources::default(),
            },
        ));

        (temp, bridge, handle)
    }

    /// Wait until the driver publishes a limits snapshot for `panel` that
    /// satisfies `done`. The watch notification is the synchronization point;
    /// the timeout only keeps a broken driver from hanging the test.
    async fn wait_limits_until(
        bridge: &mut dx_tui::bridge::TuiBridge,
        panel: u64,
        mut done: impl FnMut(&dx_tui::bridge::LimitsSnapshot) -> bool,
    ) -> dx_tui::bridge::LimitsSnapshot {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let snapshot = bridge.limits_rx.borrow_and_update().clone();

                if snapshot.panel_generation == panel && done(&snapshot) {
                    return snapshot;
                }

                bridge
                    .limits_rx
                    .changed()
                    .await
                    .expect("the limits channel stays open");
            }
        })
        .await
        .expect("the limits snapshot is published")
    }

    /// Wait until the driver has published any limits snapshot for `panel`.
    async fn wait_limits_generation(
        bridge: &mut dx_tui::bridge::TuiBridge,
        panel: u64,
    ) -> dx_tui::bridge::LimitsSnapshot {
        wait_limits_until(bridge, panel, |_| true).await
    }

    /// Wait until `panel` has a settled (non-loading) limits view.
    async fn wait_limits_settled(
        bridge: &mut dx_tui::bridge::TuiBridge,
        panel: u64,
    ) -> dx_tui::bridge::LimitsSnapshot {
        use dx_tui::bridge::LimitsView;

        wait_limits_until(bridge, panel, |snapshot| {
            !matches!(snapshot.view, LimitsView::Loading)
        })
        .await
    }

    /// Wait for every command sent before this call to be handled by the
    /// driver. `ProcessList` publishes a control message synchronously.
    async fn fence_driver(bridge: &mut dx_tui::bridge::TuiBridge) {
        use dx_tui::bridge::{TuiCommand, UiControl, UiEvent};

        bridge.command_tx.send(TuiCommand::ProcessList).unwrap();

        loop {
            let event = next_emitted(&mut bridge.event_rx).await;

            if let UiEvent::Control(UiControl::ProcessSnapshot { .. }) = event {
                return;
            }
        }
    }

    async fn wait_requests(server: &dx_openai::test_support::FakeServer, count: usize) {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            server.wait_for_requests(count),
        )
        .await
        .expect("the fake server receives the expected request count");
    }

    async fn wait_served(server: &dx_openai::test_support::FakeServer, count: usize) {
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            server.wait_for_served(count),
        )
        .await
        .expect("the fake server finishes serving the expected replies");
    }

    /// Advance Tokio time without sleeping, so a Retry-After wait passes
    /// deterministically whether or not the host is busy.
    async fn advance_clock(duration: std::time::Duration) {
        tokio::time::pause();
        tokio::time::advance(duration).await;
        tokio::time::resume();
    }

    #[tokio::test]
    async fn metrics_limits_current_route() {
        use std::sync::Arc;
        use std::time::Duration;

        use dx_core::Secret;
        use dx_openai::test_support::{FakeServer, Reply};
        use dx_tui::bridge::{
            LimitStatus, LimitUnit, LimitsView, ModelRow, TuiCommand, UiControl, UiEvent,
        };
        use tokio::sync::Notify;

        let supported = |rolling: u8| {
            format!(
                r#"{{"usage":{{
                    "rolling":{{"status":"ok","percent":{rolling},"resetsAt":"2026-11-21T15:00:00.000Z"}},
                    "weekly":{{"status":"rate-limited","percent":100,"resetsAt":"2026-11-23T00:00:00.000Z"}},
                    "monthly":{{"status":"ok","percent":50}}
                }}}}"#
            )
        };

        // Supported windows, zero remaining, missing reset, duplicate
        // suppression, no polling, and a closed panel's response discarded.
        let first_gate = Arc::new(Notify::new());
        let second_gate = Arc::new(Notify::new());
        let server = FakeServer::start(vec![
            Reply::json(supported(30)).with_gate(Arc::clone(&first_gate)),
            Reply::json(supported(5)).with_gate(Arc::clone(&second_gate)),
        ])
        .await;
        let (_temp, mut bridge, handle) =
            start_limits_driver("opencode-go:vendor/model", Some(server.base_url()), None).await;
        assert!(
            server.requests().is_empty(),
            "opening the driver must not query limits before the panel opens"
        );

        let before = crate::metrics::limits::unix_now();
        bridge
            .command_tx
            .send(TuiCommand::UsageLimits {
                panel_generation: 1,
            })
            .unwrap();
        let loading = wait_limits_generation(&mut bridge, 1).await;
        assert_eq!(loading.route.as_deref(), Some("opencode-go"));
        assert_eq!(loading.view, LimitsView::Loading);
        wait_requests(&server, 1).await;

        // A duplicate open for the same panel does not start a second read.
        bridge
            .command_tx
            .send(TuiCommand::UsageLimits {
                panel_generation: 1,
            })
            .unwrap();
        fence_driver(&mut bridge).await;
        assert_eq!(
            server.requests().len(),
            1,
            "duplicate open shares the in-flight read"
        );

        first_gate.notify_one();
        let settled = wait_limits_settled(&mut bridge, 1).await;
        wait_served(&server, 1).await;
        let LimitsView::Available { windows } = settled.view else {
            panic!("expected available windows, got {:?}", settled.view);
        };
        assert_eq!(windows.len(), 3);
        assert_eq!(
            windows
                .iter()
                .map(|window| window.name.as_str())
                .collect::<Vec<_>>(),
            ["rolling", "weekly", "monthly"]
        );
        assert!(
            windows
                .iter()
                .all(|window| window.unit == LimitUnit::Percent)
        );
        assert_eq!(windows[0].used_percent, Some(30));
        assert_eq!(windows[0].remaining_percent, Some(70));
        assert_eq!(windows[0].status, LimitStatus::Ok);
        assert_eq!(windows[0].reset_at, Some(1_795_273_200));
        assert_eq!(windows[1].used_percent, Some(100));
        assert_eq!(
            windows[1].remaining_percent,
            Some(0),
            "zero remaining is known, not missing"
        );
        assert_eq!(windows[1].status, LimitStatus::RateLimited);
        assert_eq!(windows[1].reset_at, Some(1_795_392_000));
        assert_eq!(windows[2].used_percent, Some(50));
        assert_eq!(windows[2].remaining_percent, Some(50));
        assert_eq!(windows[2].reset_at, None, "a missing reset stays missing");
        assert!(
            windows.iter().all(|window| window.fetched_at >= before),
            "every window carries the fetch time"
        );

        let requests = server.requests();
        assert_eq!(
            requests.len(),
            1,
            "duplicate open shares the in-flight read"
        );
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/v1/usage");
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some("Bearer test-key")
        );
        assert!(
            requests[0]
                .header("user-agent")
                .is_some_and(|value| value.starts_with("dx/"))
        );

        // No polling: advancing time far ahead must not issue another read.
        advance_clock(Duration::from_secs(3_600)).await;
        fence_driver(&mut bridge).await;
        assert_eq!(server.requests().len(), 1, "limits are never polled");

        // A late response for a closed panel is discarded. The gate holds the
        // reply until the driver has processed the close command.
        bridge
            .command_tx
            .send(TuiCommand::UsageLimits {
                panel_generation: 2,
            })
            .unwrap();
        let loading = wait_limits_generation(&mut bridge, 2).await;
        assert_eq!(loading.view, LimitsView::Loading);
        wait_requests(&server, 2).await;
        bridge
            .command_tx
            .send(TuiCommand::UsageLimitsClosed {
                panel_generation: 2,
            })
            .unwrap();
        fence_driver(&mut bridge).await;
        second_gate.notify_one();
        wait_served(&server, 2).await;
        let after_close = bridge.limits_rx.borrow().clone();
        assert!(
            !matches!(after_close.view, LimitsView::Available { .. }),
            "a response for a closed panel must not be published: {:?}",
            after_close.view
        );
        assert_eq!(server.requests().len(), 2);

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        // 401 and 429: fixed diagnostics only, never the response body, and
        // Retry-After suppresses another read until its wait passes.
        let server = FakeServer::start(vec![
            Reply::status(401, r#"{"error":{"message":"RAW-BODY-CANARY-401"}}"#),
            Reply::status(429, r#"{"error":{"message":"RAW-BODY-CANARY-429"}}"#)
                .with_header("Retry-After", "1"),
            Reply::json(supported(20)),
        ])
        .await;
        let (_temp, mut bridge, handle) =
            start_limits_driver("opencode-go:vendor/model", Some(server.base_url()), None).await;
        bridge
            .command_tx
            .send(TuiCommand::UsageLimits {
                panel_generation: 1,
            })
            .unwrap();
        let rejected = wait_limits_settled(&mut bridge, 1).await;
        wait_served(&server, 1).await;
        let LimitsView::Failed { message } = rejected.view else {
            panic!("expected a failed limits view, got {:?}", rejected.view);
        };
        assert!(message.contains("credential"), "{message}");
        assert!(message.contains("/login opencode-go"), "{message}");
        assert!(!message.contains("RAW-BODY-CANARY"), "{message}");
        assert_eq!(server.requests().len(), 1);

        bridge
            .command_tx
            .send(TuiCommand::UsageLimits {
                panel_generation: 2,
            })
            .unwrap();
        let limited = wait_limits_settled(&mut bridge, 2).await;
        wait_served(&server, 2).await;
        let LimitsView::Failed { message } = limited.view else {
            panic!("expected a failed limits view, got {:?}", limited.view);
        };
        assert!(
            message.contains("rate limited") && message.contains("retry after"),
            "{message}"
        );
        assert!(!message.contains("RAW-BODY-CANARY"), "{message}");
        assert_eq!(server.requests().len(), 2);

        bridge
            .command_tx
            .send(TuiCommand::UsageLimits {
                panel_generation: 3,
            })
            .unwrap();
        let suppressed = wait_limits_settled(&mut bridge, 3).await;
        fence_driver(&mut bridge).await;
        assert!(
            matches!(suppressed.view, LimitsView::Failed { .. }),
            "the retry window suppresses a fresh read"
        );
        assert_eq!(
            server.requests().len(),
            2,
            "Retry-After must be respected before another read"
        );

        advance_clock(Duration::from_millis(1_001)).await;
        bridge
            .command_tx
            .send(TuiCommand::UsageLimits {
                panel_generation: 4,
            })
            .unwrap();
        let recovered = wait_limits_settled(&mut bridge, 4).await;
        wait_requests(&server, 3).await;
        wait_served(&server, 3).await;
        assert!(
            matches!(recovered.view, LimitsView::Available { .. }),
            "the read resumes after Retry-After: {:?}",
            recovered.view
        );
        assert_eq!(server.requests().len(), 3);

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        // Timeout is bounded: the gated fixture cannot reply early, so the
        // timeout fires regardless of scheduler stalls.
        let timeout_gate = Arc::new(Notify::new());
        let server = FakeServer::start(vec![
            Reply::json(supported(10)).with_gate(Arc::clone(&timeout_gate)),
        ])
        .await;
        let (_temp, mut bridge, handle) =
            start_limits_driver("opencode-go:vendor/model", Some(server.base_url()), None).await;
        bridge
            .command_tx
            .send(TuiCommand::UsageLimits {
                panel_generation: 1,
            })
            .unwrap();
        wait_requests(&server, 1).await;
        let timed_out = wait_limits_settled(&mut bridge, 1).await;
        let LimitsView::Failed { message } = timed_out.view else {
            panic!("expected a timeout failure, got {:?}", timed_out.view);
        };
        assert!(message.contains("timed out"), "{message}");
        timeout_gate.notify_one();
        wait_served(&server, 1).await;

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        // Unsupported routes make zero requests: no subscription endpoint, and
        // no credential to a project-controlled OpenRouter base URL.
        let inactive = FakeServer::start(vec![Reply::json(supported(1))]).await;
        let (_temp, mut bridge, handle) =
            start_limits_driver("openrouter:vendor/model", None, Some(inactive.base_url())).await;
        bridge
            .command_tx
            .send(TuiCommand::UsageLimits {
                panel_generation: 1,
            })
            .unwrap();
        let openrouter = wait_limits_settled(&mut bridge, 1).await;
        assert_eq!(openrouter.route.as_deref(), Some("openrouter"));
        let LimitsView::Unavailable { reason } = openrouter.view else {
            panic!("expected unavailable, got {:?}", openrouter.view);
        };
        assert!(reason.contains("OpenRouter"), "{reason}");
        assert!(
            inactive.requests().is_empty(),
            "OpenRouter limits must not be queried on panel open"
        );

        bridge
            .command_tx
            .send(TuiCommand::SelectModel(ModelRow::new(
                "gpt-test",
                Some("chatgpt".to_owned()),
            )))
            .unwrap();
        let invalidated = wait_limits_until(&mut bridge, 1, |snapshot| {
            matches!(
                &snapshot.view,
                LimitsView::Unavailable { reason } if reason.contains("model changed")
            )
        })
        .await;
        assert_eq!(invalidated.route.as_deref(), Some("chatgpt"));
        loop {
            let event = next_emitted(&mut bridge.event_rx).await;
            if let UiEvent::Control(UiControl::ModelChanged { model, .. }) = event
                && model == "gpt-test"
            {
                break;
            }
        }
        bridge
            .command_tx
            .send(TuiCommand::UsageLimits {
                panel_generation: 2,
            })
            .unwrap();
        let chatgpt = wait_limits_settled(&mut bridge, 2).await;
        assert_eq!(chatgpt.route.as_deref(), Some("chatgpt"));
        let LimitsView::Unavailable { reason } = chatgpt.view else {
            panic!("expected unavailable, got {:?}", chatgpt.view);
        };
        assert!(reason.contains("ChatGPT"), "{reason}");
        assert!(
            inactive.requests().is_empty(),
            "unsupported routes make no request"
        );

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        // A late response from the previous account cannot appear after the
        // credential changes, and the new panel reads the new account. The
        // old reply stays gated until the credential change has been handled.
        let old_gate = Arc::new(Notify::new());
        let server = FakeServer::start(vec![
            Reply::json(supported(30)).with_gate(Arc::clone(&old_gate)),
            Reply::json(r#"{"data":[]}"#),
            Reply::json(supported(5)),
        ])
        .await;
        let (_temp, mut bridge, handle) =
            start_limits_driver("opencode-go:vendor/model", Some(server.base_url()), None).await;
        bridge
            .command_tx
            .send(TuiCommand::UsageLimits {
                panel_generation: 1,
            })
            .unwrap();
        let loading = wait_limits_generation(&mut bridge, 1).await;
        assert_eq!(loading.view, LimitsView::Loading);
        wait_requests(&server, 1).await;
        bridge
            .command_tx
            .send(TuiCommand::SaveApiKey {
                provider: "opencode-go",
                key: Secret::new("new-account-key"),
            })
            .unwrap();
        let changed = wait_limits_until(&mut bridge, 1, |snapshot| {
            matches!(
                &snapshot.view,
                LimitsView::Unavailable { reason } if reason.contains("account changed")
            )
        })
        .await;
        let LimitsView::Unavailable { reason } = changed.view else {
            panic!(
                "expected an explicit stale/unavailable label, got {:?}",
                changed.view
            );
        };
        assert!(reason.contains("account changed"), "{reason}");

        fence_driver(&mut bridge).await;
        wait_requests(&server, 2).await;
        assert_eq!(server.requests()[1].path, "/v1/models");
        wait_served(&server, 1).await;

        old_gate.notify_one();
        wait_served(&server, 2).await;
        let after_old_response = bridge.limits_rx.borrow().clone();
        assert_eq!(after_old_response.panel_generation, 1);
        assert!(
            matches!(after_old_response.view, LimitsView::Unavailable { .. }),
            "the previous account's late response must not be published: {:?}",
            after_old_response.view
        );

        bridge
            .command_tx
            .send(TuiCommand::UsageLimits {
                panel_generation: 2,
            })
            .unwrap();
        let fresh = wait_limits_settled(&mut bridge, 2).await;
        wait_requests(&server, 3).await;
        wait_served(&server, 3).await;
        let LimitsView::Available { windows } = fresh.view else {
            panic!("expected the new account's limits, got {:?}", fresh.view);
        };
        assert_eq!(windows[0].used_percent, Some(5));
        assert_eq!(server.requests().len(), 3);

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();
    }

    /// Wait for one tagged usage-snapshot reply from the driver.
    async fn wait_usage_reply(
        bridge: &mut dx_tui::bridge::TuiBridge,
        panel: u64,
        request: u64,
    ) -> (
        u64,
        u64,
        dx_core::metrics::UsageScope,
        Result<Box<dx_core::metrics::UsageSnapshotV1>, String>,
    ) {
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let UiEvent::Control(UiControl::UsageSnapshot {
                    panel_generation,
                    request_generation,
                    scope,
                    result,
                }) = next_emitted(&mut bridge.event_rx).await
                    && panel_generation == panel
                    && request_generation == request
                {
                    return (panel_generation, request_generation, scope, result);
                }
            }
        })
        .await
        .expect("the usage snapshot reply is published")
    }

    #[tokio::test]
    async fn metrics_usage_snapshot_wiring_rejects_a_stale_scope() {
        use std::sync::Arc;

        use dx_core::journal::{AgentJournal, UsageRecord};
        use dx_core::metrics::UsageScope;
        use dx_core::usage::Usage;
        use dx_core::{Mode, ReasoningEffort};
        use dx_tui::bridge::{TuiCommand, UiControl};
        use dx_tui::state::{AppState, Header, UsagePanelScope};

        use crate::session::SessionJournal;
        use crate::state::StatePaths;
        use crate::usage::UsageLedger;

        let (temp, mut bridge, handle) =
            start_limits_driver("openrouter:vendor/model", None, None).await;
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let project = temp.path().join("project");
        let current_id = std::fs::read_dir(&paths.sessions)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .find(|path| path.join("journal.jsonl").is_file())
            .expect("the started session journal")
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();

        // An unrelated session on disk gives All time a different answer from
        // the empty current session, using only a local fixture.
        let ledger = Arc::new(UsageLedger::open(&paths));
        let other = SessionJournal::create(
            &paths,
            &project,
            Some("openrouter:vendor/model".to_owned()),
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        AgentJournal::record_usage(
            &other,
            &UsageRecord {
                request_id: "other-request".to_owned(),
                model: "openrouter:vendor/model".to_owned(),
                agent: "root".to_owned(),
                kind: "turn".to_owned(),
                usage: Usage {
                    input_tokens: Some(42),
                    output_tokens: Some(5),
                    cost_usd: Some("0.25".to_owned()),
                    ..Usage::default()
                },
            },
        )
        .await
        .unwrap();
        drop(other);

        bridge
            .command_tx
            .send(TuiCommand::UsageSnapshot {
                panel_generation: 1,
                request_generation: 1,
                scope: UsageScope::Session {
                    session_id: current_id.clone(),
                },
            })
            .unwrap();
        let (panel, request, session_scope, session_result) =
            wait_usage_reply(&mut bridge, 1, 1).await;
        let session_snapshot = session_result.expect("the session snapshot loads");
        assert_eq!(panel, 1);
        assert_eq!(request, 1);
        assert_eq!(
            session_scope,
            UsageScope::Session {
                session_id: current_id.clone()
            }
        );
        assert_eq!(session_snapshot.scope, session_scope);
        assert_eq!(
            session_snapshot.totals.logical_requests, 0,
            "the current session has no recorded usage"
        );

        bridge
            .command_tx
            .send(TuiCommand::UsageSnapshot {
                panel_generation: 1,
                request_generation: 2,
                scope: UsageScope::AllTime,
            })
            .unwrap();
        let (_, all_request, all_scope, all_result) = wait_usage_reply(&mut bridge, 1, 2).await;
        let all_snapshot = all_result.expect("the all-time snapshot loads");
        assert_eq!(all_request, 2);
        assert_eq!(all_scope, UsageScope::AllTime);
        assert_eq!(all_snapshot.scope, UsageScope::AllTime);
        assert!(
            all_snapshot.totals.logical_requests >= 1,
            "{all_snapshot:?}"
        );
        assert_eq!(all_snapshot.totals.input_tokens.value(), Some(42));

        // At this cutoff the panel and offline JSON export
        // must agree, including the provenance of the legacy charge.
        {
            let export = crate::metrics::load_snapshot(&paths, UsageScope::AllTime).unwrap();
            let json = serde_json::to_string_pretty(&export).unwrap();
            let decoded: dx_core::metrics::UsageSnapshotV1 = serde_json::from_str(&json).unwrap();
            assert_eq!(decoded.totals, all_snapshot.totals);
        }

        // The UI opens on Session, switches All time -> Session, and receives
        // the older all-time answer late. The session view must stay put.
        let (commands, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut tui = AppState::new(Header {
            model: "openrouter:vendor/model".to_owned(),
            mode: Mode::Coding,
            session_id: current_id.clone(),
            project_root: project.clone(),
            launch_dir: project,
            version: "0.1.0".to_owned(),
            branch: None,
        });
        tui.open_usage_panel(&commands);
        tui.apply_event(UiControl::UsageSnapshot {
            panel_generation: panel,
            request_generation: request,
            scope: session_scope.clone(),
            result: Ok(session_snapshot.clone()),
        });
        assert_eq!(
            tui.usage_panel_snapshot()
                .map(|snapshot| snapshot.totals.logical_requests),
            Some(0)
        );

        tui.toggle_usage_scope(&commands);
        tui.toggle_usage_scope(&commands);
        assert_eq!(tui.usage_panel_scope(), Some(UsagePanelScope::Session));
        let mut issued = Vec::new();
        while let Ok(command) = received.try_recv() {
            issued.push(command);
        }
        assert_eq!(issued.len(), 4, "{issued:?}");
        assert!(issued.iter().all(|command| matches!(
            command,
            TuiCommand::UsageLimits { .. } | TuiCommand::UsageSnapshot { .. }
        )));

        // The switched-back session answer lands first; then the stale
        // all-time reply arrives and must be ignored.
        let current_request = issued
            .iter()
            .rev()
            .find_map(|command| match command {
                TuiCommand::UsageSnapshot {
                    request_generation, ..
                } => Some(*request_generation),
                _ => None,
            })
            .expect("the latest snapshot request");
        assert!(current_request > all_request);
        tui.apply_event(UiControl::UsageSnapshot {
            panel_generation: panel,
            request_generation: current_request,
            scope: session_scope,
            result: Ok(session_snapshot),
        });
        let before_stale = tui
            .usage_panel_snapshot()
            .cloned()
            .expect("the current session snapshot is on screen");

        tui.apply_event(UiControl::UsageSnapshot {
            panel_generation: 1,
            request_generation: all_request,
            scope: all_scope,
            result: Ok(all_snapshot),
        });
        let view = tui
            .usage_panel_snapshot()
            .expect("the current session snapshot remains on screen");
        assert_eq!(view, &before_stale);
        assert_eq!(
            view.totals.logical_requests, 0,
            "a stale all-time response overwrote the session view"
        );

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();
    }

    fn fork_fixture(
        temp: &tempfile::TempDir,
    ) -> (
        crate::config::Settings,
        crate::state::StatePaths,
        std::path::PathBuf,
    ) {
        let project = temp.path().join("project");
        std::fs::create_dir(&project).unwrap();
        let config_paths = crate::config::ConfigPaths {
            system: vec![],
            system_dirs: vec![],
            user: temp.path().join("user.toml"),
            project: project.join("project.toml"),
            explicit: None,
        };
        let settings = crate::config::resolve(
            crate::root::RootInfo {
                path: project.clone(),
                source: crate::root::RootSource::LaunchDir,
            },
            project.clone(),
            &config_paths,
            &crate::config::CliOverrides::default(),
            &crate::config::EnvSource::Map(std::collections::BTreeMap::new()),
            false,
            (
                &crate::config::ProjectConfigSnapshot::load(&config_paths.project).unwrap(),
                crate::trust::ProjectTrust::Restricted,
            ),
        )
        .unwrap();
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };

        (settings, paths, project)
    }

    /// A four-by-four PNG whose bytes are enough to pass image validation.
    fn fork_png() -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();

        bytes.extend_from_slice(&13_u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&4_u32.to_be_bytes());
        bytes.extend_from_slice(&4_u32.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes.extend_from_slice(b"IEND");

        bytes
    }

    struct ForkDriver<'a> {
        settings: &'a crate::config::Settings,
        paths: &'a StatePaths,
        project: &'a std::path::Path,
        ledger: &'a Arc<crate::usage::UsageLedger>,
        queued: Vec<QueuedInput>,
        queue_paused: bool,
    }

    impl<'a> ForkDriver<'a> {
        fn new(
            settings: &'a crate::config::Settings,
            paths: &'a StatePaths,
            project: &'a std::path::Path,
            ledger: &'a Arc<crate::usage::UsageLedger>,
        ) -> Self {
            Self {
                settings,
                paths,
                project,
                ledger,
                queued: Vec::new(),
                queue_paused: false,
            }
        }

        fn with_queue(mut self, queued: Vec<QueuedInput>, paused: bool) -> Self {
            self.queued = queued;
            self.queue_paused = paused;
            self
        }
    }

    async fn spawn_fork_driver(
        driver: ForkDriver<'_>,
        journal: Arc<SessionJournal>,
        conversation: Conversation,
        projection: Option<dx_core::context::Projection>,
        mode: dx_core::Mode,
        configure: impl FnOnce(&mut crate::compose::Session),
    ) -> (dx_tui::bridge::TuiBridge, tokio::task::JoinHandle<()>) {
        use dx_core::EventEmitter;

        let session_id = journal.id().to_string();
        let (emitter, event_rx) = EventEmitter::channel();
        let mut session = crate::compose::build_interactive(crate::compose::SessionInputs {
            settings: driver.settings,
            instructions: &Default::default(),
            questions: None,
            model: Some("openrouter:vendor/model-a".to_owned()),
            mode,
            conversation,
            projection,
            journal: Some(journal),
            recall: None,
            agents: None,
        })
        .await
        .unwrap();

        configure(&mut session);

        let (bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths: driver.paths.clone(),
                ledger: Arc::clone(driver.ledger),
                project_root: driver.project.to_owned(),
                queued: driver.queued,
                queue_paused: driver.queue_paused,
                attachments: vec![],
                session_id,
                max_image_encoded_bytes: 1024,
                notify_on_exit: true,
                sources: crate::AuthSources::default(),
            },
        ));

        (bridge, handle)
    }

    /// Wait for a session transition block and return the new session id plus
    /// every event from `SessionChanged` through the closing reasoning effort.
    async fn fork_transition_block(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<dx_tui::bridge::UiEvent>,
        from: &str,
    ) -> (String, Vec<dx_tui::bridge::UiEvent>) {
        let mut block = Vec::new();
        let mut id = None;

        loop {
            let event = next_emitted(rx).await;

            if block.is_empty() {
                if let dx_tui::bridge::UiEvent::Control(dx_tui::bridge::UiControl::SessionChanged {
                    session_id,
                }) = &event
                    && session_id != from
                {
                    id = Some(session_id.clone());
                    block.push(event);
                }

                continue;
            }

            let closes = matches!(
                &event,
                dx_tui::bridge::UiEvent::Control(
                    dx_tui::bridge::UiControl::ReasoningEffortChanged { .. }
                )
            );
            block.push(event);

            if closes {
                return (id.expect("the block opened with a session id"), block);
            }
        }
    }

    fn fork_restored_entries(
        block: &[dx_tui::bridge::UiEvent],
    ) -> Vec<dx_core::event::HistoryEntry> {
        block
            .iter()
            .find_map(|event| match event {
                dx_tui::bridge::UiEvent::Control(dx_tui::bridge::UiControl::HistoryRestored {
                    entries,
                }) => Some(entries.clone()),
                _ => None,
            })
            .expect("a transition restores its history")
    }

    fn fork_journal_kinds(path: &std::path::Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| {
                serde_json::from_str::<serde_json::Value>(line).unwrap()["kind"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    #[tokio::test]
    async fn fork_creates_an_independent_copy_and_releases_the_source() {
        use crate::session::{JournalRecord, SessionId, summaries};
        use dx_core::{Mode, ReasoningEffort};
        use dx_tui::bridge::TuiCommand;

        let temp = tempfile::tempdir().unwrap();
        let (settings, paths, project) = fork_fixture(&temp);
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let source = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:vendor/model-a".into()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let source_id = source.id().clone();
        source
            .append(JournalRecord::Message {
                queue_id: None,
                message: Message::user_text("first prompt"),
            })
            .await
            .unwrap();
        source
            .append(JournalRecord::Message {
                queue_id: None,
                message: Message::assistant(vec![Content::text("first reply")]),
            })
            .await
            .unwrap();
        source.sync().await.unwrap();

        let loaded = crate::session::load_read_only(&paths, &source_id).unwrap();
        let expected_entries = history_entries(&loaded.conversation);
        let source_path = paths.journal_path(source_id.as_str());
        let original_bytes = std::fs::read(&source_path).unwrap();

        let (mut bridge, handle) = spawn_fork_driver(
            ForkDriver::new(&settings, &paths, &project, &ledger),
            Arc::clone(&source),
            loaded.conversation.clone(),
            loaded.projection.clone(),
            Mode::Coding,
            |_| {},
        )
        .await;
        drop(source);
        published_block(&mut bridge.event_rx, source_id.as_str()).await;

        bridge.command_tx.send(TuiCommand::Fork).unwrap();
        let (fork_id, fork_block) =
            fork_transition_block(&mut bridge.event_rx, source_id.as_str()).await;

        assert_ne!(fork_id, source_id.as_str());
        assert_eq!(
            fork_restored_entries(&fork_block),
            expected_entries,
            "the fork must restore the copied transcript"
        );
        let mut empty_queue = false;
        while !empty_queue {
            empty_queue = matches!(
                next_emitted(&mut bridge.event_rx).await,
                dx_tui::bridge::UiEvent::Control(dx_tui::bridge::UiControl::QueueUpdated {
                    items,
                    paused: false,
                }) if items.is_empty()
            );
        }

        // The source lock is released with the switch, while the driver keeps
        // running on the fork.
        let (reopened, reopened_loaded) =
            SessionJournal::open(&paths, &source_id, &project, Arc::clone(&ledger))
                .await
                .unwrap();
        assert_eq!(reopened_loaded.conversation, loaded.conversation);
        drop(reopened);

        // Fork of a fork works and keeps the same copied conversation.
        bridge.command_tx.send(TuiCommand::Fork).unwrap();
        let (fork2_id, fork2_block) = fork_transition_block(&mut bridge.event_rx, &fork_id).await;
        assert_ne!(fork2_id, fork_id);
        assert_ne!(fork2_id, source_id.as_str());
        assert_eq!(fork_restored_entries(&fork2_block), expected_entries);

        let (reopened_fork, fork_loaded) = SessionJournal::open(
            &paths,
            &SessionId::parse(&fork_id).unwrap(),
            &project,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        assert_eq!(fork_loaded.conversation, loaded.conversation);
        drop(reopened_fork);

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        assert_eq!(
            std::fs::read(&source_path).unwrap(),
            original_bytes,
            "the source journal bytes must stay unchanged"
        );

        let fork2_path = paths.journal_path(&fork2_id);
        let fork1_path = paths.journal_path(&fork_id);
        assert_ne!(fork1_path, source_path);
        assert_ne!(fork2_path, source_path);
        assert_ne!(fork2_path, fork1_path);
        assert!(!fork1_path.is_symlink() && !fork2_path.is_symlink());

        use std::os::unix::fs::MetadataExt;
        let inode = |path: &std::path::Path| std::fs::metadata(path).unwrap().ino();

        assert_ne!(inode(&fork1_path), inode(&source_path));
        assert_ne!(inode(&fork2_path), inode(&fork1_path));

        for id in [source_id.as_str(), fork_id.as_str(), fork2_id.as_str()] {
            let (journal, fork_loaded) = SessionJournal::open(
                &paths,
                &SessionId::parse(id).unwrap(),
                &project,
                Arc::clone(&ledger),
            )
            .await
            .unwrap();

            assert_eq!(fork_loaded.conversation, loaded.conversation, "{id}");
            if id != source_id.as_str() {
                assert!(fork_loaded.usage.is_empty());
                assert!(fork_loaded.queued.is_empty());
                assert!(fork_loaded.attachments.is_empty());
                assert!(fork_loaded.tasks.is_empty());
                assert!(fork_loaded.members.is_empty());
                assert!(fork_loaded.swarm.is_none());
            }
            drop(journal);
        }

        let wanted = [
            source_id.as_str().to_owned(),
            fork_id.clone(),
            fork2_id.clone(),
        ];
        let mut titles = summaries(&paths)
            .into_iter()
            .filter(|listing| wanted.contains(&listing.id.to_string()))
            .map(|listing| listing.title)
            .collect::<Vec<_>>();

        titles.sort();
        assert_eq!(
            titles,
            vec!["first prompt"; 3],
            "duplicate titles are expected for forked sessions and pinned here"
        );
    }

    #[tokio::test]
    async fn fork_copies_evidence_images_audit_and_projection_without_side_state() {
        use crate::session::{JournalRecord, SessionId};
        use dx_core::journal::{ModelAttempt, UsageRecord};
        use dx_core::tool::{ToolCall, ToolResult, ToolStatus};
        use dx_core::{Continuation, Mode, ReasoningEffort, Usage};
        use dx_tui::bridge::TuiCommand;

        let temp = tempfile::tempdir().unwrap();
        let (mut settings, paths, project) = fork_fixture(&temp);
        settings.reasoning_effort = ReasoningEffort::High;
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let source = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:vendor/model-a".into()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let source_id = source.id().clone();
        let source_user_image =
            crate::images::attach_bytes(&paths, &source_id, &fork_png(), Some("image/png"), 1024)
                .unwrap();
        let source_result_image =
            crate::images::attach_bytes(&paths, &source_id, &fork_png(), Some("image/png"), 1024)
                .unwrap();
        let pending_image =
            crate::images::attach_bytes(&paths, &source_id, &fork_png(), Some("image/png"), 1024)
                .unwrap();
        let outer_call = ToolCall::new(
            "outer-1",
            "read_file",
            serde_json::json!({ "path": "src/lib.rs" }),
        );
        let outer_result = ToolResult::new(&outer_call, ToolStatus::Ok, "file contents", false)
            .with_images(vec![source_result_image.clone()]);
        let nested_call = ToolCall::new(
            "nested-1",
            "read_file",
            serde_json::json!({ "path": "nested.txt" }),
        );
        let nested_result = ToolResult::new(&nested_call, ToolStatus::Ok, "nested contents", false);
        let continuation = Continuation::new(
            "openrouter",
            "vendor/model-a",
            serde_json::json!({ "opaque": "signature" }),
        );
        let user_message = Message::user_with_images(
            Some("first prompt".to_owned()),
            vec![source_user_image.clone()],
        );

        for record in [
            JournalRecord::Settings {
                model: Some("vendor/model-a".to_owned()),
                mode: Mode::Plan,
                reasoning_effort: ReasoningEffort::High,
                provider: Some("openrouter".to_owned()),
            },
            JournalRecord::Message {
                queue_id: None,
                message: user_message,
            },
            JournalRecord::Message {
                queue_id: None,
                message: Message::assistant(vec![
                    Content::text("checking"),
                    Content::ToolCall(outer_call.clone()),
                    Content::continuation(continuation.clone()),
                ]),
            },
            JournalRecord::Dispatch {
                call: outer_call.clone(),
                parent_call_id: None,
            },
            JournalRecord::ToolResult {
                result: outer_result.clone(),
                parent_call_id: None,
                arguments: None,
            },
            JournalRecord::Dispatch {
                call: nested_call.clone(),
                parent_call_id: Some(outer_call.id.clone()),
            },
            JournalRecord::ToolResult {
                result: nested_result,
                parent_call_id: Some(outer_call.id.clone()),
                arguments: Some(nested_call.arguments.clone()),
            },
            JournalRecord::Message {
                queue_id: None,
                message: Message::assistant(vec![Content::text("final answer")]),
            },
            JournalRecord::Compaction(dx_core::CompactionRecord {
                summary: "earlier summary".to_owned(),
                covered_messages: 2,
                model: "vendor/model-a".to_owned(),
                chunks: 1,
            }),
        ] {
            source.append(record).await.unwrap();
        }

        // Side state that a fork must not inherit.
        for record in [
            JournalRecord::Usage {
                record: UsageRecord {
                    request_id: "req-1".to_owned(),
                    model: "vendor/model-a".to_owned(),
                    agent: "root".to_owned(),
                    kind: "turn".to_owned(),
                    usage: Usage {
                        input_tokens: Some(10),
                        cost_usd: Some("0.50".to_owned()),
                        ..Default::default()
                    },
                },
            },
            JournalRecord::ModelAttempt(ModelAttempt {
                request_id: "req-1".to_owned(),
                model: "vendor/model-a".to_owned(),
                agent: "root".to_owned(),
                step: 1,
                max_output_tokens: None,
                message_count: 2,
            }),
            JournalRecord::QueueAdded {
                id: "queued-1".to_owned(),
                text: "follow up".to_owned(),
            },
            JournalRecord::Attachment {
                attachment: pending_image.clone(),
            },
            JournalRecord::Task(dx_core::TaskRecord::Created {
                id: None,
                title: "a task".to_owned(),
                deps: Vec::new(),
            }),
            JournalRecord::SwarmStarted {
                name: "audit".to_owned(),
                task: "audit it".to_owned(),
                budget_usd: "5".to_owned(),
                at_ms: 1_000,
            },
            JournalRecord::SwarmFinished {
                name: "audit".to_owned(),
                spent_usd: "0".to_owned(),
            },
            JournalRecord::AgentFinished {
                agent: "a1".to_owned(),
                status: "paused".to_owned(),
                steps: 1,
                elapsed_ms: 10,
                worktree: None,
                summary: "member report".to_owned(),
            },
        ] {
            source.append(record).await.unwrap();
        }
        source.sync().await.unwrap();

        let source_loaded = crate::session::load_read_only(&paths, &source_id).unwrap();

        assert_eq!(source_loaded.mode, Mode::Plan);
        assert_eq!(source_loaded.reasoning_effort, ReasoningEffort::High);
        assert_eq!(source_loaded.provider.as_deref(), Some("openrouter"));
        assert_eq!(source_loaded.model.as_deref(), Some("vendor/model-a"));
        assert_eq!(source_loaded.nested_audit.len(), 1);
        assert!(source_loaded.projection.is_some());
        assert_eq!(source_loaded.queued.len(), 1);
        assert_eq!(source_loaded.attachments.len(), 1);
        assert_eq!(source_loaded.usage.len(), 1);

        let source_path = paths.journal_path(source_id.as_str());
        let original_bytes = std::fs::read(&source_path).unwrap();
        let source_conversation = source_loaded.conversation.clone();

        let (mut bridge, handle) = spawn_fork_driver(
            ForkDriver::new(&settings, &paths, &project, &ledger),
            Arc::clone(&source),
            source_loaded.conversation.clone(),
            source_loaded.projection.clone(),
            Mode::Plan,
            |_| {},
        )
        .await;
        drop(source);
        published_block(&mut bridge.event_rx, source_id.as_str()).await;

        bridge.command_tx.send(TuiCommand::Fork).unwrap();
        let (fork_id, fork_block) =
            fork_transition_block(&mut bridge.event_rx, source_id.as_str()).await;

        assert!(
            fork_block.iter().any(|event| matches!(
                event,
                dx_tui::bridge::UiEvent::Control(dx_tui::bridge::UiControl::ModeChanged {
                    mode: Mode::Plan,
                    ..
                })
            )),
            "the fork must preserve the source mode: {fork_block:?}"
        );
        assert!(
            fork_block.iter().any(|event| matches!(
                event,
                dx_tui::bridge::UiEvent::Control(dx_tui::bridge::UiControl::ModelChanged {
                    model,
                    ..
                }) if model == "vendor/model-a"
            )),
            "the fork must preserve the source model: {fork_block:?}"
        );
        assert!(
            fork_block.iter().any(|event| matches!(
                event,
                dx_tui::bridge::UiEvent::Control(
                    dx_tui::bridge::UiControl::ReasoningEffortChanged { effort }
                ) if *effort == ReasoningEffort::High
            )),
            "the fork must preserve the source effort: {fork_block:?}"
        );
        let restored_entries = fork_restored_entries(&fork_block);

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        assert_eq!(std::fs::read(&source_path).unwrap(), original_bytes);
        assert!(
            pending_image.path.exists(),
            "the source session's pending attachment stays untouched"
        );

        let (fork_journal, fork_loaded) = SessionJournal::open(
            &paths,
            &SessionId::parse(&fork_id).unwrap(),
            &project,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();

        assert_eq!(fork_loaded.header.id.as_str(), fork_id);
        assert_eq!(fork_loaded.mode, Mode::Plan);
        assert_eq!(fork_loaded.model.as_deref(), Some("vendor/model-a"));
        assert_eq!(fork_loaded.provider.as_deref(), Some("openrouter"));
        assert_eq!(fork_loaded.reasoning_effort, ReasoningEffort::High);
        assert_eq!(fork_loaded.projection, source_loaded.projection);
        assert_eq!(fork_loaded.nested_audit, source_loaded.nested_audit);
        assert!(fork_loaded.usage.is_empty());
        assert!(fork_loaded.queued.is_empty());
        assert!(fork_loaded.attachments.is_empty());
        assert!(fork_loaded.tasks.is_empty());
        assert!(fork_loaded.members.is_empty());
        assert!(fork_loaded.swarm.is_none());

        let fork_conversation = &fork_loaded.conversation;
        assert_eq!(
            fork_conversation.messages().len(),
            source_conversation.messages().len()
        );
        let source_user = &source_conversation.messages()[0];
        let fork_user = &fork_conversation.messages()[0];
        assert_eq!(fork_user.role, dx_core::Role::User);
        assert_eq!(fork_user.text(), source_user.text());
        let source_image = source_user.images().next().expect("source user image");
        let fork_image = fork_user.images().next().expect("fork user image");
        assert_ne!(fork_image.path, source_image.path);
        assert!(fork_image.path.starts_with(paths.attachment_dir(&fork_id)));
        assert_eq!(fork_image.media_type, source_image.media_type);
        assert_eq!(
            (fork_image.width, fork_image.height, fork_image.bytes),
            (source_image.width, source_image.height, source_image.bytes)
        );
        assert_eq!(
            std::fs::read(&fork_image.path).unwrap(),
            std::fs::read(&source_image.path).unwrap()
        );

        let source_assistant = &source_conversation.messages()[1];
        let fork_assistant = &fork_conversation.messages()[1];
        assert_eq!(fork_assistant.text(), source_assistant.text());
        assert_eq!(
            fork_assistant.continuation(),
            Some(&continuation),
            "provider continuation state must survive the fork"
        );
        assert_eq!(
            fork_assistant
                .tool_calls()
                .next()
                .map(|call| call.id.clone()),
            Some(outer_call.id.clone())
        );

        let source_tool = &source_conversation.messages()[2];
        let fork_tool = &fork_conversation.messages()[2];
        let source_result = source_tool.results().next().expect("source result");
        let fork_result = fork_tool.results().next().expect("fork result");
        assert_eq!(fork_result.call_id, source_result.call_id);
        assert_eq!(fork_result.status, ToolStatus::Ok);
        assert_eq!(fork_result.content, source_result.content);
        let source_result_image = source_result.images.first().expect("source result image");
        let fork_result_image = fork_result.images.first().expect("fork result image");
        assert_ne!(fork_result_image.path, source_result_image.path);
        assert!(
            fork_result_image
                .path
                .starts_with(paths.attachment_dir(&fork_id))
        );
        assert_eq!(
            std::fs::read(&fork_result_image.path).unwrap(),
            std::fs::read(&source_result_image.path).unwrap()
        );
        assert_eq!(
            fork_conversation.messages()[3],
            source_conversation.messages()[3]
        );

        assert_eq!(
            restored_entries,
            super::frontend::history_entries_with_audit(
                &fork_loaded.conversation,
                fork_loaded.nested_audit.clone(),
                &fork_loaded.reasoning_history,
            ),
            "the restored transcript must match the forked session state"
        );

        let kinds = fork_journal_kinds(&paths.journal_path(&fork_id));
        let allowed = [
            "header",
            "settings",
            "message",
            "dispatch",
            "tool_result",
            "compaction",
        ];

        assert!(
            kinds.iter().all(|kind| allowed.contains(&kind.as_str())),
            "unexpected inherited records: {kinds:?}"
        );
        assert_eq!(kinds.iter().filter(|kind| *kind == "header").count(), 1);
        assert_eq!(kinds.iter().filter(|kind| *kind == "settings").count(), 1);
        assert!(kinds.iter().any(|kind| kind == "compaction"));
        assert!(kinds.iter().any(|kind| kind == "dispatch"));
        assert!(kinds.iter().any(|kind| kind == "tool_result"));
        drop(fork_journal);
    }

    struct BlockingProvider;

    #[async_trait::async_trait]
    impl dx_core::Provider for BlockingProvider {
        async fn list_models(&self) -> Result<Vec<dx_core::ModelInfo>, dx_core::ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: dx_core::ProviderRequest) -> dx_core::ProviderStream {
            Box::pin(futures_util::stream::pending::<
                Result<dx_core::ProviderEvent, dx_core::ProviderError>,
            >())
        }
    }

    struct CapturedRequest {
        model: String,
        session_id: Option<String>,
        reasoning: dx_core::ReasoningEffort,
        messages: Vec<Message>,
    }

    struct CaptureProvider {
        requests: Arc<std::sync::Mutex<Vec<CapturedRequest>>>,
    }

    #[async_trait::async_trait]
    impl dx_core::Provider for CaptureProvider {
        async fn list_models(&self) -> Result<Vec<dx_core::ModelInfo>, dx_core::ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, request: dx_core::ProviderRequest) -> dx_core::ProviderStream {
            self.requests
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(CapturedRequest {
                    model: request.model.clone(),
                    session_id: request.session_id.clone(),
                    reasoning: request.reasoning,
                    messages: request.messages.as_ref().clone(),
                });

            Box::pin(futures_util::stream::iter(vec![
                Ok(dx_core::ProviderEvent::TextDelta("forked reply".to_owned())),
                Ok(dx_core::ProviderEvent::Finished(
                    dx_core::FinishReason::Stop,
                )),
            ]))
        }
    }

    #[tokio::test]
    async fn fork_refusal_reasons_cover_swarm_children_queue_steering_and_empty() {
        let temp = tempfile::tempdir().unwrap();
        let session = mode_test_session(temp.path()).await;
        let state = session.agents.as_ref().unwrap();

        state
            .swarm
            .start(
                "audit the parser",
                dx_core::usage::Decimal::parse("5").unwrap(),
            )
            .await
            .unwrap();
        let message = super::session::fork_refusal(&session, false).unwrap();

        assert!(
            message.contains("swarm `audit-the-parser` is active"),
            "{message}"
        );
        drop(session);

        let temp = tempfile::tempdir().unwrap();
        let (session, _) = session_with_a_working_member(temp.path(), false).await;
        let message = super::session::fork_refusal(&session, false).unwrap();

        assert!(message.contains("working child agents"), "{message}");
        drop(session);

        let temp = tempfile::tempdir().unwrap();
        let mut session = mode_test_session(temp.path()).await;

        session.conversation.push_user_text("hello");
        assert!(super::session::fork_refusal(&session, false).is_none());

        let message = super::session::fork_refusal(&session, true).unwrap();
        assert!(
            message.contains("follow-up messages are queued"),
            "{message}"
        );

        session.agent.steer("pending steer");
        let message = super::session::fork_refusal(&session, false).unwrap();
        assert!(message.contains("pending steering"), "{message}");
        let _ = session.agent.take_pending_steering();

        session.conversation.clear();
        let message = super::session::fork_refusal(&session, false).unwrap();
        assert!(message.contains("no messages yet"), "{message}");
    }

    #[tokio::test]
    async fn fork_refuses_while_a_turn_is_running() {
        use crate::session::JournalRecord;
        use dx_core::{Mode, ReasoningEffort};
        use dx_tui::bridge::{TuiCommand, UiControl, UiEvent};

        let temp = tempfile::tempdir().unwrap();
        let (settings, paths, project) = fork_fixture(&temp);
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let source = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:vendor/model-a".into()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let source_id = source.id().clone();
        source
            .append(JournalRecord::Message {
                queue_id: None,
                message: Message::user_text("first prompt"),
            })
            .await
            .unwrap();
        source.sync().await.unwrap();
        let loaded = crate::session::load_read_only(&paths, &source_id).unwrap();

        let (mut bridge, handle) = spawn_fork_driver(
            ForkDriver::new(&settings, &paths, &project, &ledger),
            Arc::clone(&source),
            loaded.conversation,
            loaded.projection,
            Mode::Coding,
            |session| session.agent.set_provider(Arc::new(BlockingProvider)),
        )
        .await;
        drop(source);
        published_block(&mut bridge.event_rx, source_id.as_str()).await;

        bridge
            .command_tx
            .send(TuiCommand::Submit {
                prompt: "work".to_owned(),
                attachments: Vec::new(),
            })
            .unwrap();
        loop {
            if matches!(
                next_emitted(&mut bridge.event_rx).await,
                UiEvent::Agent(dx_core::AgentEvent::TurnStarted { .. })
            ) {
                break;
            }
        }

        bridge.command_tx.send(TuiCommand::Fork).unwrap();

        loop {
            match next_emitted(&mut bridge.event_rx).await {
                UiEvent::Agent(dx_core::AgentEvent::Warning { message })
                    if message.contains("finish the current turn before forking") =>
                {
                    break;
                }
                UiEvent::Control(UiControl::SessionChanged { .. }) => {
                    panic!("a fork was accepted while a turn was running")
                }
                _ => {}
            }
        }

        bridge.command_tx.send(TuiCommand::Cancel).unwrap();
        loop {
            if matches!(
                next_emitted(&mut bridge.event_rx).await,
                UiEvent::Agent(dx_core::AgentEvent::TurnFinished { .. })
            ) {
                break;
            }
        }
        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let ids = std::fs::read_dir(&paths.sessions)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();

        assert_eq!(ids, vec![source_id.to_string()]);
    }

    #[tokio::test]
    async fn fork_refuses_while_a_restored_swarm_is_active() {
        use crate::session::{JournalRecord, summaries};
        use dx_core::{Mode, ReasoningEffort};
        use dx_tui::bridge::{TuiCommand, UiControl, UiEvent};

        let temp = tempfile::tempdir().unwrap();
        let (settings, paths, project) = fork_fixture(&temp);
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let source = SessionJournal::create(
            &paths,
            &project,
            Some("openrouter:vendor/model-a".into()),
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let source_id = source.id().to_string();
        source
            .append(JournalRecord::Message {
                queue_id: None,
                message: Message::user_text("swarm session"),
            })
            .await
            .unwrap();
        source
            .append(JournalRecord::SwarmStarted {
                name: "audit".to_owned(),
                task: "audit the parser".to_owned(),
                budget_usd: "5".to_owned(),
                at_ms: 1_000,
            })
            .await
            .unwrap();
        source.sync().await.unwrap();
        drop(source);

        let other = SessionJournal::create(
            &paths,
            &project,
            Some("openrouter:vendor/model-a".into()),
            Mode::Coding,
            ReasoningEffort::Default,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        let other_id = other.id().to_string();
        let (mut bridge, handle) = start_driver_with_agents(
            &settings,
            &paths,
            &project,
            &ledger,
            Arc::new(other),
            Conversation::new(),
            None,
        )
        .await;
        published_block(&mut bridge.event_rx, &other_id).await;

        bridge
            .command_tx
            .send(TuiCommand::ResumeSession(source_id.clone()))
            .unwrap();
        published_block(&mut bridge.event_rx, &source_id).await;

        bridge.command_tx.send(TuiCommand::Fork).unwrap();

        loop {
            match next_emitted(&mut bridge.event_rx).await {
                UiEvent::Agent(dx_core::AgentEvent::Warning { message })
                    if message.contains("swarm `audit` is active") =>
                {
                    break;
                }
                UiEvent::Control(UiControl::SessionChanged { session_id })
                    if session_id != source_id =>
                {
                    panic!("a fork was accepted while the swarm was active")
                }
                _ => {}
            }
        }

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let listed = summaries(&paths)
            .into_iter()
            .map(|listing| listing.id.to_string())
            .collect::<Vec<_>>();

        assert_eq!(listed, vec![source_id]);
    }

    #[tokio::test]
    async fn fork_refuses_queued_followups_and_an_empty_conversation() {
        use crate::session::{JournalRecord, summaries};
        use dx_core::{Mode, ReasoningEffort};
        use dx_tui::bridge::{TuiCommand, UiControl, UiEvent};

        let temp = tempfile::tempdir().unwrap();
        let (settings, paths, project) = fork_fixture(&temp);
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let source = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:vendor/model-a".into()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let source_id = source.id().clone();
        source
            .append(JournalRecord::Message {
                queue_id: None,
                message: Message::user_text("first prompt"),
            })
            .await
            .unwrap();
        source.sync().await.unwrap();
        let loaded = crate::session::load_read_only(&paths, &source_id).unwrap();
        let (mut bridge, handle) = spawn_fork_driver(
            ForkDriver::new(&settings, &paths, &project, &ledger).with_queue(
                vec![QueuedInput {
                    id: "later-id".to_owned(),
                    text: "later".to_owned(),
                }],
                true,
            ),
            Arc::clone(&source),
            loaded.conversation,
            loaded.projection,
            Mode::Coding,
            |_| {},
        )
        .await;
        drop(source);
        published_block(&mut bridge.event_rx, source_id.as_str()).await;

        bridge.command_tx.send(TuiCommand::Fork).unwrap();
        loop {
            match next_emitted(&mut bridge.event_rx).await {
                UiEvent::Agent(dx_core::AgentEvent::Warning { message })
                    if message.contains("follow-up messages are queued") =>
                {
                    break;
                }
                UiEvent::Control(UiControl::SessionChanged { .. }) => {
                    panic!("a fork was accepted with queued follow-ups")
                }
                _ => {}
            }
        }
        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let listed = summaries(&paths);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, source_id);

        // An empty conversation has nothing to copy, so it does not create a
        // hidden session either.
        let temp = tempfile::tempdir().unwrap();
        let (settings, paths, project) = fork_fixture(&temp);
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let empty = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:vendor/model-a".into()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let empty_id = empty.id().clone();
        let (mut bridge, handle) = spawn_fork_driver(
            ForkDriver::new(&settings, &paths, &project, &ledger),
            Arc::clone(&empty),
            Conversation::new(),
            None,
            Mode::Coding,
            |_| {},
        )
        .await;
        drop(empty);
        published_block(&mut bridge.event_rx, empty_id.as_str()).await;

        bridge.command_tx.send(TuiCommand::Fork).unwrap();
        loop {
            match next_emitted(&mut bridge.event_rx).await {
                UiEvent::Agent(dx_core::AgentEvent::Warning { message })
                    if message.contains("nothing to fork") =>
                {
                    break;
                }
                UiEvent::Control(UiControl::SessionChanged { .. }) => {
                    panic!("an empty conversation was forked")
                }
                _ => {}
            }
        }
        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        assert!(summaries(&paths).is_empty());
        let dirs = std::fs::read_dir(&paths.sessions)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();

        assert_eq!(dirs, vec![empty_id.to_string()]);
    }

    #[tokio::test]
    async fn fork_refuses_a_blocked_journal_and_leaves_no_fork() {
        use crate::session::{JournalRecord, summaries};
        use dx_core::{AgentEvent, Mode, ReasoningEffort};
        use dx_tui::bridge::{TuiCommand, UiControl, UiEvent};

        let temp = tempfile::tempdir().unwrap();
        let (settings, paths, project) = fork_fixture(&temp);
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let source = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:vendor/model-a".into()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let source_id = source.id().clone();
        source
            .append(JournalRecord::Message {
                queue_id: None,
                message: Message::user_text("first prompt"),
            })
            .await
            .unwrap();
        source.sync().await.unwrap();
        let loaded = crate::session::load_read_only(&paths, &source_id).unwrap();
        let (mut bridge, handle) = spawn_fork_driver(
            ForkDriver::new(&settings, &paths, &project, &ledger),
            Arc::clone(&source),
            loaded.conversation,
            loaded.projection,
            Mode::Coding,
            |_| {},
        )
        .await;
        published_block(&mut bridge.event_rx, source_id.as_str()).await;

        source.fail_next_write_for_test();
        bridge
            .command_tx
            .send(TuiCommand::Queue("blocked".to_owned()))
            .unwrap();
        loop {
            match next_emitted(&mut bridge.event_rx).await {
                UiEvent::Agent(AgentEvent::Error { message })
                    if message.contains("Session writes are blocked") =>
                {
                    break;
                }
                _ => {}
            }
        }

        bridge.command_tx.send(TuiCommand::Fork).unwrap();
        loop {
            match next_emitted(&mut bridge.event_rx).await {
                UiEvent::Agent(AgentEvent::Warning { message })
                    if message.contains("Session writes are blocked") =>
                {
                    break;
                }
                UiEvent::Control(UiControl::SessionChanged { .. }) => {
                    panic!("a fork was accepted with a blocked journal")
                }
                _ => {}
            }
        }
        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();
        drop(source);

        let listed = summaries(&paths);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, source_id);
    }

    #[tokio::test]
    async fn fork_fails_cleanly_when_an_image_can_not_be_copied() {
        use crate::session::{JournalRecord, summaries};
        use dx_core::{AgentEvent, ImageInput, Mode, ReasoningEffort};
        use dx_tui::bridge::{TuiCommand, UiEvent};

        let temp = tempfile::tempdir().unwrap();
        let (settings, paths, project) = fork_fixture(&temp);
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let source = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:vendor/model-a".into()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let source_id = source.id().clone();
        let missing = ImageInput::new("image/png", temp.path().join("missing.png"), 1, 1, 10);
        source
            .append(JournalRecord::Message {
                queue_id: None,
                message: Message::user_with_images(Some("with image".to_owned()), vec![missing]),
            })
            .await
            .unwrap();
        source.sync().await.unwrap();
        let loaded = crate::session::load_read_only(&paths, &source_id).unwrap();
        let source_path = paths.journal_path(source_id.as_str());
        let source_bytes = std::fs::read(&source_path).unwrap();
        let (mut bridge, handle) = spawn_fork_driver(
            ForkDriver::new(&settings, &paths, &project, &ledger),
            Arc::clone(&source),
            loaded.conversation,
            loaded.projection,
            Mode::Coding,
            |_| {},
        )
        .await;
        drop(source);
        published_block(&mut bridge.event_rx, source_id.as_str()).await;

        bridge.command_tx.send(TuiCommand::Fork).unwrap();
        loop {
            match next_emitted(&mut bridge.event_rx).await {
                UiEvent::Agent(AgentEvent::Error { message })
                    if message.contains("cannot fork session") =>
                {
                    break;
                }
                UiEvent::Control(UiControl::SessionChanged { .. }) => {
                    panic!("a fork was accepted even though an image was missing")
                }
                _ => {}
            }
        }
        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        assert_eq!(std::fs::read(&source_path).unwrap(), source_bytes);
        let listed = summaries(&paths);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, source_id);
        let dirs = std::fs::read_dir(&paths.sessions)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();

        assert_eq!(dirs, vec![source_id.to_string()]);
    }

    #[tokio::test]
    async fn fork_updates_the_provider_session_id_for_the_next_request() {
        use crate::session::{JournalRecord, SessionId};
        use dx_core::{Mode, ReasoningEffort};
        use dx_tui::bridge::{TuiCommand, UiEvent};

        let temp = tempfile::tempdir().unwrap();
        let (mut settings, paths, project) = fork_fixture(&temp);
        settings.reasoning_effort = ReasoningEffort::High;
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let source = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:vendor/model-a".into()),
                Mode::Coding,
                ReasoningEffort::High,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let source_id = source.id().clone();
        for record in [
            JournalRecord::Message {
                queue_id: None,
                message: Message::user_text("first prompt"),
            },
            JournalRecord::Message {
                queue_id: None,
                message: Message::assistant(vec![Content::text("first reply")]),
            },
        ] {
            source.append(record).await.unwrap();
        }
        source.sync().await.unwrap();
        let loaded = crate::session::load_read_only(&paths, &source_id).unwrap();
        let source_path = paths.journal_path(source_id.as_str());
        let source_bytes = std::fs::read(&source_path).unwrap();

        let requests = Arc::new(std::sync::Mutex::new(Vec::<CapturedRequest>::new()));
        let capture = Arc::clone(&requests);
        let (mut bridge, handle) = spawn_fork_driver(
            ForkDriver::new(&settings, &paths, &project, &ledger),
            Arc::clone(&source),
            loaded.conversation,
            loaded.projection,
            Mode::Coding,
            move |session| {
                session
                    .agent
                    .set_provider(Arc::new(CaptureProvider { requests: capture }));
            },
        )
        .await;
        drop(source);
        published_block(&mut bridge.event_rx, source_id.as_str()).await;

        bridge.command_tx.send(TuiCommand::Fork).unwrap();
        let (fork_id, _) = fork_transition_block(&mut bridge.event_rx, source_id.as_str()).await;

        bridge
            .command_tx
            .send(TuiCommand::Submit {
                prompt: "next question".to_owned(),
                attachments: Vec::new(),
            })
            .unwrap();
        loop {
            match next_emitted(&mut bridge.event_rx).await {
                UiEvent::Agent(dx_core::AgentEvent::TurnFinished { .. }) => break,
                UiEvent::Agent(dx_core::AgentEvent::Error { message }) => {
                    panic!("the turn after the fork failed: {message}")
                }
                _ => {}
            }
        }
        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        {
            let captured = requests.lock().unwrap();
            assert_eq!(captured.len(), 1, "the next turn made one request");
            let request = &captured[0];

            assert_eq!(request.session_id.as_deref(), Some(fork_id.as_str()));
            assert_ne!(Some(fork_id.as_str()), Some(source_id.as_str()));
            assert_eq!(request.model, "vendor/model-a");
            assert_eq!(request.reasoning, ReasoningEffort::High);
            assert_eq!(
                request.messages.first().map(Message::text),
                Some("first prompt".to_owned())
            );
            assert!(
                request
                    .messages
                    .iter()
                    .any(|message| message.text() == "first reply"),
                "the copied prefix is part of the request"
            );
            assert_eq!(
                request.messages.last().map(Message::text),
                Some("next question".to_owned())
            );
        }

        assert_eq!(
            std::fs::read(&source_path).unwrap(),
            source_bytes,
            "the source journal must not receive the forked turn"
        );

        let (_, fork_loaded) = SessionJournal::open(
            &paths,
            &SessionId::parse(&fork_id).unwrap(),
            &project,
            Arc::clone(&ledger),
        )
        .await
        .unwrap();
        assert_eq!(fork_loaded.conversation.messages().len(), 4);
        assert_eq!(
            fork_loaded.conversation.messages()[2].text(),
            "next question"
        );
        assert_eq!(
            fork_loaded.conversation.messages()[3].text(),
            "forked reply"
        );
    }

    struct RecordingProvider {
        requests: std::sync::Mutex<Vec<Vec<Message>>>,
    }

    impl RecordingProvider {
        fn new() -> Self {
            Self {
                requests: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<Vec<Message>> {
            self.requests
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }
    }

    #[async_trait::async_trait]
    impl dx_core::Provider for RecordingProvider {
        async fn list_models(&self) -> Result<Vec<dx_core::ModelInfo>, dx_core::ProviderError> {
            unreachable!("the test selects its model up front");
        }

        fn stream(&self, request: dx_core::ProviderRequest) -> dx_core::ProviderStream {
            self.requests
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(request.messages.iter().cloned().collect());

            let answer: Vec<Result<dx_core::ProviderEvent, dx_core::ProviderError>> = vec![Ok(
                dx_core::ProviderEvent::Finished(dx_core::FinishReason::Stop),
            )];

            Box::pin(futures_util::stream::iter(answer))
        }
    }

    struct PendingProvider;

    #[async_trait::async_trait]
    impl dx_core::Provider for PendingProvider {
        async fn list_models(&self) -> Result<Vec<dx_core::ModelInfo>, dx_core::ProviderError> {
            unreachable!("the test selects its model up front");
        }

        fn stream(&self, _request: dx_core::ProviderRequest) -> dx_core::ProviderStream {
            Box::pin(futures_util::stream::pending())
        }
    }

    struct HangingCatalogProvider;

    #[async_trait::async_trait]
    impl dx_core::Provider for HangingCatalogProvider {
        async fn list_models(&self) -> Result<Vec<dx_core::ModelInfo>, dx_core::ProviderError> {
            std::future::pending::<()>().await;

            unreachable!("the catalog fetch never finishes")
        }

        fn stream(&self, _request: dx_core::ProviderRequest) -> dx_core::ProviderStream {
            Box::pin(futures_util::stream::pending())
        }
    }

    struct RewindFixture {
        temp: tempfile::TempDir,
        project: std::path::PathBuf,
        paths: StatePaths,
        ledger: Arc<crate::usage::UsageLedger>,
        id: crate::session::SessionId,
        journal: Arc<SessionJournal>,
        loaded: LoadedSession,
    }

    async fn rewind_fixture(records: Vec<crate::session::JournalRecord>) -> RewindFixture {
        use crate::session::JournalRecord;

        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_owned();
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let journal = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:test/model".into()),
                dx_core::Mode::Coding,
                dx_core::ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .unwrap(),
        );
        let id = journal.id().clone();

        for record in records {
            if let JournalRecord::Attachment { attachment } = record {
                journal.record_attachment(attachment).await.unwrap();
            } else {
                journal.append(record).await.unwrap();
            }
        }
        journal.sync().await.unwrap();

        let loaded = crate::session::load_read_only(&paths, &id).unwrap();

        RewindFixture {
            temp,
            project,
            paths,
            ledger,
            id,
            journal,
            loaded,
        }
    }

    fn user_record(text: &str) -> crate::session::JournalRecord {
        crate::session::JournalRecord::Message {
            queue_id: None,
            message: Message::user_text(text),
        }
    }

    fn assistant_record(text: &str) -> crate::session::JournalRecord {
        crate::session::JournalRecord::Message {
            queue_id: None,
            message: Message::assistant(vec![Content::text(text)]),
        }
    }

    fn reasoning_record(text: &str) -> crate::session::JournalRecord {
        crate::session::JournalRecord::Reasoning(dx_core::ReasoningRecord {
            text: text.to_owned(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn spawn_rewind_driver(
        temp_path: &std::path::Path,
        project: &std::path::Path,
        paths: &StatePaths,
        ledger: Arc<crate::usage::UsageLedger>,
        id: &crate::session::SessionId,
        journal: Arc<SessionJournal>,
        loaded: &LoadedSession,
        provider: Arc<dyn dx_core::Provider>,
        queued: Vec<QueuedInput>,
        queue_paused: bool,
        attachments: Vec<dx_core::content::ImageInput>,
    ) -> (dx_tui::bridge::TuiBridge, tokio::task::JoinHandle<()>) {
        let mut session = mode_test_session(temp_path).await;
        session.journal = Some(Arc::clone(&journal));
        session.conversation = loaded.conversation.clone();
        session.reasoning_history = loaded.reasoning_history.clone();
        session.nested_audit = loaded.nested_audit.clone();
        session
            .agent
            .set_journal(Arc::clone(&journal) as Arc<dyn dx_core::AgentJournal>);
        session.agent.set_session_id(id.to_string());
        session.agent.set_owning_session_id(id.to_string());
        session.agent.set_projection(loaded.projection.clone());
        session.agent.set_provider(provider);
        let (emitter, event_rx) = dx_core::event::EventEmitter::channel();
        let (bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths: paths.clone(),
                ledger,
                project_root: project.to_owned(),
                queued,
                queue_paused,
                attachments,
                session_id: id.to_string(),
                max_image_encoded_bytes: 1024,
                notify_on_exit: false,
                sources: crate::AuthSources::default(),
            },
        ));

        (bridge, handle)
    }

    async fn next_rewind_event(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<dx_tui::bridge::UiEvent>,
    ) -> dx_tui::bridge::UiEvent {
        tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
            .await
            .expect("a driver event arrived")
            .expect("the event stream stays open")
    }

    async fn initial_history(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<dx_tui::bridge::UiEvent>,
    ) -> Vec<dx_core::event::HistoryEntry> {
        loop {
            if let UiEvent::Control(UiControl::HistoryRestored { entries }) =
                next_rewind_event(rx).await
            {
                return entries;
            }
        }
    }

    async fn until_rewound(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<dx_tui::bridge::UiEvent>,
    ) -> (Vec<dx_core::event::HistoryEntry>, String) {
        loop {
            if let UiEvent::Control(UiControl::Rewound { entries, prompt }) =
                next_rewind_event(rx).await
            {
                return (entries, prompt);
            }
        }
    }

    async fn until_warning(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<dx_tui::bridge::UiEvent>,
        needle: &str,
    ) -> String {
        loop {
            if let UiEvent::Agent(dx_core::AgentEvent::Warning { message }) =
                next_rewind_event(rx).await
                && message.contains(needle)
            {
                return message;
            }
        }
    }

    async fn until_turn_finished(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<dx_tui::bridge::UiEvent>,
    ) {
        loop {
            if matches!(
                next_rewind_event(rx).await,
                UiEvent::Agent(dx_core::AgentEvent::TurnFinished { .. })
            ) {
                return;
            }
        }
    }

    fn history_rows(entries: &[dx_core::event::HistoryEntry]) -> Vec<(HistoryRole, String)> {
        entries
            .iter()
            .map(|entry| (entry.role, entry.text.clone()))
            .collect()
    }

    fn conversation_texts(conversation: &Conversation) -> Vec<String> {
        conversation.messages().iter().map(Message::text).collect()
    }

    fn journal_bytes(paths: &StatePaths, id: &crate::session::SessionId) -> Vec<u8> {
        std::fs::read(paths.journal_path(id.as_str())).unwrap()
    }

    #[tokio::test]
    async fn rewind_truncates_and_the_next_request_sees_only_the_retained_prefix() {
        use crate::session::JournalRecord;

        let fixture = rewind_fixture(vec![
            user_record("first"),
            assistant_record("reply one"),
            user_record("second"),
            assistant_record("reply two"),
            JournalRecord::Usage {
                record: dx_core::journal::UsageRecord {
                    request_id: "request-1".to_owned(),
                    model: "test/model".to_owned(),
                    agent: "root".to_owned(),
                    kind: "turn".to_owned(),
                    usage: dx_core::usage::Usage::default(),
                },
            },
        ])
        .await;
        let provider = Arc::new(RecordingProvider::new());
        let (mut bridge, handle) = spawn_rewind_driver(
            fixture.temp.path(),
            &fixture.project,
            &fixture.paths,
            Arc::clone(&fixture.ledger),
            &fixture.id,
            Arc::clone(&fixture.journal),
            &fixture.loaded,
            provider.clone(),
            Vec::new(),
            false,
            Vec::new(),
        )
        .await;

        let initial = initial_history(&mut bridge.event_rx).await;
        assert_eq!(
            history_rows(&initial),
            vec![
                (HistoryRole::User, "first".to_owned()),
                (HistoryRole::Assistant, "reply one".to_owned()),
                (HistoryRole::User, "second".to_owned()),
                (HistoryRole::Assistant, "reply two".to_owned()),
            ]
        );

        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 1 })
            .unwrap();
        let (entries, prompt) = until_rewound(&mut bridge.event_rx).await;

        assert_eq!(prompt, "second");
        assert_eq!(
            history_rows(&entries),
            vec![
                (HistoryRole::User, "first".to_owned()),
                (HistoryRole::Assistant, "reply one".to_owned()),
            ]
        );

        let now = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();

        assert_eq!(
            conversation_texts(&now.conversation),
            vec!["first", "reply one"]
        );
        assert_eq!(now.usage.len(), 1, "usage history survives a rewind");

        let raw = journal_bytes(&fixture.paths, &fixture.id);
        let text = String::from_utf8(raw).unwrap();

        assert!(text.contains("\"kind\":\"rewind\""), "{text}");
        assert!(text.contains("reply two"), "the journal stays append-only");

        bridge
            .command_tx
            .send(TuiCommand::Submit {
                prompt: "third".to_owned(),
                attachments: Vec::new(),
            })
            .unwrap();
        until_turn_finished(&mut bridge.event_rx).await;

        let requests = provider.requests();
        let last = requests.last().expect("a provider request was sent");
        let texts = last.iter().map(Message::text).collect::<Vec<_>>();

        assert_eq!(texts, vec!["first", "reply one", "third"]);

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let loaded = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();

        assert_eq!(
            conversation_texts(&loaded.conversation),
            vec!["first", "reply one", "third"]
        );
        assert!(
            loaded
                .usage
                .iter()
                .any(|record| record.request_id == "request-1"),
            "the usage recorded before the rewind was dropped"
        );
    }

    #[tokio::test]
    async fn rewind_to_oldest_leaves_an_empty_conversation_and_empty_entries() {
        let fixture = rewind_fixture(vec![user_record("first"), assistant_record("one")]).await;
        let provider = Arc::new(RecordingProvider::new());
        let (mut bridge, handle) = spawn_rewind_driver(
            fixture.temp.path(),
            &fixture.project,
            &fixture.paths,
            Arc::clone(&fixture.ledger),
            &fixture.id,
            Arc::clone(&fixture.journal),
            &fixture.loaded,
            provider.clone(),
            Vec::new(),
            false,
            Vec::new(),
        )
        .await;

        initial_history(&mut bridge.event_rx).await;
        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 0 })
            .unwrap();
        let (entries, prompt) = until_rewound(&mut bridge.event_rx).await;

        assert!(entries.is_empty(), "{entries:?}");
        assert_eq!(prompt, "first");

        let now = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();

        assert!(now.conversation.is_empty());

        bridge
            .command_tx
            .send(TuiCommand::Submit {
                prompt: "again".to_owned(),
                attachments: Vec::new(),
            })
            .unwrap();
        until_turn_finished(&mut bridge.event_rx).await;

        let requests = provider.requests();
        let last = requests.last().expect("a provider request was sent");

        assert_eq!(
            last.iter().map(Message::text).collect::<Vec<_>>(),
            vec!["again"]
        );

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let loaded = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();

        assert_eq!(conversation_texts(&loaded.conversation), vec!["again"]);
    }

    #[tokio::test]
    async fn multiple_rewinds_share_the_same_prefix_and_survive_resume() {
        let fixture = rewind_fixture(vec![
            user_record("first"),
            assistant_record("one"),
            user_record("second"),
            assistant_record("two"),
            user_record("third"),
            assistant_record("three"),
        ])
        .await;
        let provider = Arc::new(RecordingProvider::new());
        let (mut bridge, handle) = spawn_rewind_driver(
            fixture.temp.path(),
            &fixture.project,
            &fixture.paths,
            Arc::clone(&fixture.ledger),
            &fixture.id,
            Arc::clone(&fixture.journal),
            &fixture.loaded,
            provider.clone(),
            Vec::new(),
            false,
            Vec::new(),
        )
        .await;

        initial_history(&mut bridge.event_rx).await;
        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 2 })
            .unwrap();
        let (first_entries, first_prompt) = until_rewound(&mut bridge.event_rx).await;

        assert_eq!(first_prompt, "third");
        assert_eq!(
            history_rows(&first_entries),
            vec![
                (HistoryRole::User, "first".to_owned()),
                (HistoryRole::Assistant, "one".to_owned()),
                (HistoryRole::User, "second".to_owned()),
                (HistoryRole::Assistant, "two".to_owned()),
            ]
        );

        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 1 })
            .unwrap();
        let (entries, prompt) = until_rewound(&mut bridge.event_rx).await;

        assert_eq!(prompt, "second");
        assert_eq!(
            history_rows(&entries),
            vec![
                (HistoryRole::User, "first".to_owned()),
                (HistoryRole::Assistant, "one".to_owned()),
            ]
        );

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let loaded = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();
        let replayed = history_entries(&loaded.conversation);

        assert_eq!(history_rows(&replayed), history_rows(&entries));

        let RewindFixture {
            temp,
            project,
            paths,
            ledger,
            id,
            journal,
            loaded,
        } = fixture;

        drop(journal);
        let (resumed_journal, resumed) =
            SessionJournal::open(&paths, &id, &project, Arc::clone(&ledger))
                .await
                .unwrap();
        let (mut bridge, handle) = spawn_rewind_driver(
            temp.path(),
            &project,
            &paths,
            Arc::clone(&ledger),
            &id,
            Arc::new(resumed_journal),
            &resumed,
            provider,
            loaded.queued.clone(),
            loaded.queue_paused,
            loaded.attachments.clone(),
        )
        .await;

        let restored = initial_history(&mut bridge.event_rx).await;

        assert_eq!(history_rows(&restored), history_rows(&entries));

        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 0 })
            .unwrap();
        let (empty_entries, empty_prompt) = until_rewound(&mut bridge.event_rx).await;

        assert!(empty_entries.is_empty(), "{empty_entries:?}");
        assert_eq!(empty_prompt, "first");

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let loaded = crate::session::load_read_only(&paths, &id).unwrap();

        assert!(loaded.conversation.is_empty());
    }

    #[tokio::test]
    async fn rewind_counts_only_ordinary_user_prompts() {
        use crate::session::JournalRecord;
        use dx_core::content::ImageInput;
        use dx_core::message::MessageSource;

        let image = ImageInput::new("image/png", PathBuf::from("/state/shot.png"), 1, 1, 10);
        let fixture = rewind_fixture(vec![
            JournalRecord::Message {
                queue_id: None,
                message: Message::user_text("Start swarm \"audit\" for: check")
                    .with_source(MessageSource::Swarm),
            },
            JournalRecord::Message {
                queue_id: None,
                message: Message::user_text(
                    "<agent_notice agent=\"a1\" status=\"completed\">\nreport\n</agent_notice>",
                ),
            },
            JournalRecord::Message {
                queue_id: None,
                message: Message::user_with_images(None, vec![image.clone()]),
            },
            user_record("first"),
            assistant_record("one"),
            user_record("second"),
        ])
        .await;
        let provider = Arc::new(RecordingProvider::new());
        let (mut bridge, handle) = spawn_rewind_driver(
            fixture.temp.path(),
            &fixture.project,
            &fixture.paths,
            Arc::clone(&fixture.ledger),
            &fixture.id,
            Arc::clone(&fixture.journal),
            &fixture.loaded,
            provider,
            Vec::new(),
            false,
            Vec::new(),
        )
        .await;

        let initial = initial_history(&mut bridge.event_rx).await;

        assert_eq!(initial[0].role, HistoryRole::Info);
        assert_eq!(initial[1].role, HistoryRole::Info);
        assert_eq!(initial[2].role, HistoryRole::User);
        assert!(initial[2].text.is_empty());
        assert_eq!(initial[2].images, vec![image.clone()]);

        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 0 })
            .unwrap();
        let (entries, prompt) = until_rewound(&mut bridge.event_rx).await;

        assert_eq!(prompt, "first");
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert_eq!(entries[0].role, HistoryRole::Info);
        assert_eq!(entries[1].role, HistoryRole::Info);
        assert_eq!(entries[2].images, vec![image]);
        assert!(
            entries
                .iter()
                .all(|entry| entry.text != "first" && entry.text != "second")
        );

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn rewind_drops_selected_images_but_not_draft_attachments() {
        use crate::session::JournalRecord;
        use dx_core::content::ImageInput;

        let first = ImageInput::new("image/png", PathBuf::from("/state/one.png"), 1, 1, 2);
        let second = ImageInput::new("image/png", PathBuf::from("/state/two.png"), 1, 1, 3);
        let draft = ImageInput::new("image/png", PathBuf::from("/state/draft.png"), 1, 1, 4);
        let fixture = rewind_fixture(vec![
            JournalRecord::Attachment {
                attachment: first.clone(),
            },
            JournalRecord::Message {
                queue_id: None,
                message: Message::user_with_images(Some("first".to_owned()), vec![first.clone()]),
            },
            assistant_record("reply one"),
            JournalRecord::Attachment {
                attachment: second.clone(),
            },
            JournalRecord::Message {
                queue_id: None,
                message: Message::user_with_images(Some("second".to_owned()), vec![second.clone()]),
            },
            JournalRecord::Attachment {
                attachment: draft.clone(),
            },
        ])
        .await;
        let provider = Arc::new(RecordingProvider::new());
        let (mut bridge, handle) = spawn_rewind_driver(
            fixture.temp.path(),
            &fixture.project,
            &fixture.paths,
            Arc::clone(&fixture.ledger),
            &fixture.id,
            Arc::clone(&fixture.journal),
            &fixture.loaded,
            provider,
            Vec::new(),
            false,
            fixture.loaded.attachments.clone(),
        )
        .await;

        let initial = initial_history(&mut bridge.event_rx).await;

        assert_eq!(initial[0].images, vec![first.clone()]);
        assert_eq!(initial[2].images, vec![second.clone()]);

        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 1 })
            .unwrap();
        let (entries, prompt) = until_rewound(&mut bridge.event_rx).await;

        assert_eq!(prompt, "second");
        assert_eq!(history_rows(&entries)[0].1, "first");
        assert_eq!(entries[0].images, vec![first]);
        assert!(
            entries
                .iter()
                .all(|entry| entry.images != vec![second.clone()])
        );

        let now = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();

        assert_eq!(
            conversation_texts(&now.conversation),
            vec!["first", "reply one"]
        );
        assert_eq!(now.attachments, vec![draft.clone()]);
        assert!(
            !now.conversation
                .messages()
                .iter()
                .flat_map(Message::images)
                .any(|image| image.path == second.path),
            "the dropped prompt's image was retained"
        );

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let loaded = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();

        assert_eq!(loaded.attachments, vec![draft]);
    }

    #[tokio::test]
    async fn rewind_keeps_retained_reasoning_and_drops_dropped_reasoning() {
        let fixture = rewind_fixture(vec![
            user_record("first"),
            reasoning_record("kept thought"),
            assistant_record("one"),
            user_record("second"),
            reasoning_record("dropped thought"),
            assistant_record("two"),
        ])
        .await;
        let provider = Arc::new(RecordingProvider::new());
        let (mut bridge, handle) = spawn_rewind_driver(
            fixture.temp.path(),
            &fixture.project,
            &fixture.paths,
            Arc::clone(&fixture.ledger),
            &fixture.id,
            Arc::clone(&fixture.journal),
            &fixture.loaded,
            provider,
            Vec::new(),
            false,
            Vec::new(),
        )
        .await;

        let initial = initial_history(&mut bridge.event_rx).await;

        assert_eq!(
            history_rows(&initial),
            vec![
                (HistoryRole::User, "first".to_owned()),
                (HistoryRole::Reasoning, "kept thought".to_owned()),
                (HistoryRole::Assistant, "one".to_owned()),
                (HistoryRole::User, "second".to_owned()),
                (HistoryRole::Reasoning, "dropped thought".to_owned()),
                (HistoryRole::Assistant, "two".to_owned()),
            ]
        );

        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 1 })
            .unwrap();
        let (entries, prompt) = until_rewound(&mut bridge.event_rx).await;

        assert_eq!(prompt, "second");
        assert_eq!(
            history_rows(&entries),
            vec![
                (HistoryRole::User, "first".to_owned()),
                (HistoryRole::Reasoning, "kept thought".to_owned()),
                (HistoryRole::Assistant, "one".to_owned()),
            ]
        );

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let loaded = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();

        assert_eq!(
            loaded.reasoning_history,
            vec![dx_core::event::HistoryReasoning {
                before_message: 1,
                text: "kept thought".to_owned(),
            }]
        );
    }

    #[tokio::test]
    async fn rewind_refuses_an_ordinal_out_of_range_without_changing_anything() {
        let fixture = rewind_fixture(vec![user_record("first"), assistant_record("one")]).await;
        let provider = Arc::new(RecordingProvider::new());
        let (mut bridge, handle) = spawn_rewind_driver(
            fixture.temp.path(),
            &fixture.project,
            &fixture.paths,
            Arc::clone(&fixture.ledger),
            &fixture.id,
            Arc::clone(&fixture.journal),
            &fixture.loaded,
            provider,
            Vec::new(),
            false,
            Vec::new(),
        )
        .await;

        initial_history(&mut bridge.event_rx).await;
        let before = journal_bytes(&fixture.paths, &fixture.id);

        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 5 })
            .unwrap();
        let message = until_warning(&mut bridge.event_rx, "no user message at index 5").await;

        assert!(message.contains("cannot rewind"), "{message}");

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        assert_eq!(journal_bytes(&fixture.paths, &fixture.id), before);
        let loaded = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();

        assert_eq!(
            conversation_texts(&loaded.conversation),
            vec!["first", "one"]
        );
    }

    #[tokio::test]
    async fn rewind_refuses_while_a_turn_is_running() {
        let fixture = rewind_fixture(vec![user_record("first"), assistant_record("one")]).await;
        let (mut bridge, handle) = spawn_rewind_driver(
            fixture.temp.path(),
            &fixture.project,
            &fixture.paths,
            Arc::clone(&fixture.ledger),
            &fixture.id,
            Arc::clone(&fixture.journal),
            &fixture.loaded,
            Arc::new(PendingProvider),
            Vec::new(),
            false,
            Vec::new(),
        )
        .await;

        initial_history(&mut bridge.event_rx).await;
        bridge
            .command_tx
            .send(TuiCommand::Submit {
                prompt: "running".to_owned(),
                attachments: Vec::new(),
            })
            .unwrap();
        loop {
            if matches!(
                next_rewind_event(&mut bridge.event_rx).await,
                UiEvent::Agent(dx_core::AgentEvent::TurnStarted { .. })
            ) {
                break;
            }
        }

        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 0 })
            .unwrap();
        until_warning(
            &mut bridge.event_rx,
            "finish the current turn before rewinding",
        )
        .await;

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let loaded = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();
        let raw = String::from_utf8(journal_bytes(&fixture.paths, &fixture.id)).unwrap();

        assert!(!raw.contains("\"kind\":\"rewind\""), "{raw}");
        assert_eq!(
            conversation_texts(&loaded.conversation),
            vec!["first", "one", "running"]
        );
    }

    #[tokio::test]
    async fn rewind_refuses_while_discovery_is_pending() {
        let fixture = rewind_fixture(vec![user_record("first")]).await;
        let mut session = mode_test_session(fixture.temp.path()).await;

        session.has_credentials = true;
        session.catalog = crate::compose::CatalogState::Pending;
        session.conversation = fixture.loaded.conversation.clone();
        session.journal = Some(Arc::clone(&fixture.journal));
        session.agent.set_provider(Arc::new(HangingCatalogProvider));
        let (emitter, event_rx) = dx_core::event::EventEmitter::channel();
        let (mut bridge, endpoints) = dx_tui::bridge::bridge();
        let handle = tokio::spawn(super::drive(
            session,
            endpoints,
            super::DriverInit {
                emitter,
                event_rx,
                paths: fixture.paths.clone(),
                ledger: Arc::clone(&fixture.ledger),
                project_root: fixture.project.clone(),
                queued: Vec::new(),
                queue_paused: false,
                attachments: Vec::new(),
                session_id: fixture.id.to_string(),
                max_image_encoded_bytes: 1024,
                notify_on_exit: false,
                sources: crate::AuthSources::default(),
            },
        ));

        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 0 })
            .unwrap();
        let message = until_warning(&mut bridge.event_rx, "cannot rewind: waiting for model").await;

        assert!(message.contains("metadata"), "{message}");

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        let loaded = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();

        assert_eq!(conversation_texts(&loaded.conversation), vec!["first"]);
    }

    #[tokio::test]
    async fn rewind_refuses_while_the_follow_up_queue_is_held() {
        let fixture = rewind_fixture(vec![user_record("first"), assistant_record("one")]).await;
        let held = QueuedInput {
            id: uuid::Uuid::new_v4().to_string(),
            text: "held".to_owned(),
        };
        fixture
            .journal
            .queue_add(held.id.clone(), held.text.clone())
            .await
            .unwrap();
        let loaded = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();
        let provider = Arc::new(RecordingProvider::new());
        let (mut bridge, handle) = spawn_rewind_driver(
            fixture.temp.path(),
            &fixture.project,
            &fixture.paths,
            Arc::clone(&fixture.ledger),
            &fixture.id,
            Arc::clone(&fixture.journal),
            &loaded,
            provider,
            loaded.queued.clone(),
            loaded.queue_paused,
            loaded.attachments.clone(),
        )
        .await;

        initial_history(&mut bridge.event_rx).await;
        let before = journal_bytes(&fixture.paths, &fixture.id);

        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 0 })
            .unwrap();
        until_warning(
            &mut bridge.event_rx,
            "cannot rewind while follow-up messages are queued",
        )
        .await;

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        assert_eq!(journal_bytes(&fixture.paths, &fixture.id), before);
        let loaded = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();

        assert_eq!(loaded.queued, vec![held]);
        assert_eq!(
            conversation_texts(&loaded.conversation),
            vec!["first", "one"]
        );
    }

    #[tokio::test]
    async fn rewind_refuses_when_its_journal_write_fails() {
        let fixture = rewind_fixture(vec![user_record("first"), assistant_record("one")]).await;
        let provider = Arc::new(RecordingProvider::new());
        let (mut bridge, handle) = spawn_rewind_driver(
            fixture.temp.path(),
            &fixture.project,
            &fixture.paths,
            Arc::clone(&fixture.ledger),
            &fixture.id,
            Arc::clone(&fixture.journal),
            &fixture.loaded,
            provider,
            Vec::new(),
            false,
            Vec::new(),
        )
        .await;

        initial_history(&mut bridge.event_rx).await;
        let before = journal_bytes(&fixture.paths, &fixture.id);

        fixture.journal.fail_next_write_for_test();
        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 0 })
            .unwrap();
        let message = until_warning(&mut bridge.event_rx, "cannot rewind:").await;

        assert!(
            message.contains("injected journal write failure"),
            "{message}"
        );

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        assert_eq!(journal_bytes(&fixture.paths, &fixture.id), before);
        let loaded = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();

        assert_eq!(
            conversation_texts(&loaded.conversation),
            vec!["first", "one"]
        );
    }

    #[tokio::test]
    async fn rewind_refuses_after_the_journal_has_failed() {
        let fixture = rewind_fixture(vec![user_record("first"), assistant_record("one")]).await;
        let provider = Arc::new(RecordingProvider::new());
        let (mut bridge, handle) = spawn_rewind_driver(
            fixture.temp.path(),
            &fixture.project,
            &fixture.paths,
            Arc::clone(&fixture.ledger),
            &fixture.id,
            Arc::clone(&fixture.journal),
            &fixture.loaded,
            provider,
            Vec::new(),
            false,
            Vec::new(),
        )
        .await;

        initial_history(&mut bridge.event_rx).await;
        let before = journal_bytes(&fixture.paths, &fixture.id);

        fixture.journal.fail_next_write_for_test();
        bridge
            .command_tx
            .send(TuiCommand::Queue("trigger".to_owned()))
            .unwrap();
        loop {
            if let UiEvent::Agent(dx_core::AgentEvent::Error { message }) =
                next_rewind_event(&mut bridge.event_rx).await
                && message.contains("could not record the queued follow-up")
            {
                break;
            }
        }

        bridge
            .command_tx
            .send(TuiCommand::Rewind { user_index: 0 })
            .unwrap();
        until_warning(&mut bridge.event_rx, "Session writes are blocked").await;

        bridge.command_tx.send(TuiCommand::Quit).unwrap();
        handle.await.unwrap();

        assert_eq!(journal_bytes(&fixture.paths, &fixture.id), before);
        let loaded = crate::session::load_read_only(&fixture.paths, &fixture.id).unwrap();

        assert_eq!(
            conversation_texts(&loaded.conversation),
            vec!["first", "one"]
        );
    }
}
