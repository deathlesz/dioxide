//! The one owner of session transitions.
//!
//! The driver decides *when* a session starts, is restored, or is retired; this
//! module decides *what* a transition changes. Startup restoration, `/new`,
//! `/resume`, and a mode switch all end here, so no path can rebind one
//! session-scoped handle and forget another, and every path publishes the same
//! events and snapshots in the same order.
//!
//! The model, mode, and reasoning effort a restored session selects stay with
//! the caller: each path validates them differently and reports its own
//! warnings. Everything that is the same for every path — the journal, the
//! spawner binding, the pending input, the session epoch, and the publication
//! order — is decided in this file.

use std::path::Path;
use std::sync::Arc;

use dx_core::content::ImageInput;
use dx_core::event::HistoryEntry;
use dx_core::journal::{AgentJournal, UsageRecord};
use dx_core::policy::Mode;
use dx_core::subagent::RestoredMember;
use dx_tui::bridge::{
    ContextSnapshot, ReasoningSnapshot, ScopedSender, SessionEpoch, SessionSnapshot,
    SessionSummary, UiControl,
};
use tokio::sync::watch;

use super::Runtime;
use super::events::Events;
use super::frontend::{history_entries_with_audit, usage_event};
use crate::compose::Session;
use crate::session::{QueuedInput, SessionJournal};
use crate::state::StatePaths;

/// The session-scoped handles and the epoch every one of them stamps.
///
/// Only this file publishes through them, and only it advances the epoch, so a
/// session-scoped snapshot can never be filed under the wrong session and no
/// transition can announce a switch without opening a new epoch for it.
pub(super) struct Lifecycle {
    epoch: SessionEpoch,
    sessions: watch::Sender<SessionSnapshot>,
    context: ScopedSender<ContextSnapshot>,
    reasoning: ScopedSender<ReasoningSnapshot>,
}

impl Lifecycle {
    pub(super) fn new(
        epoch: SessionEpoch,
        sessions: watch::Sender<SessionSnapshot>,
        context: ScopedSender<ContextSnapshot>,
        reasoning: ScopedSender<ReasoningSnapshot>,
    ) -> Self {
        Self {
            epoch,
            sessions,
            context,
            reasoning,
        }
    }

    /// Open the epoch the session being published is stamped with.
    fn begin(&self) {
        self.epoch.advance();
    }

    /// Publish the context budget and route of the session now in effect.
    pub(super) fn publish_context(&self, session: &Session) {
        let _ = self.context.send(ContextSnapshot {
            limit: session.agent.config().model.context_limit,
            route: session_has_model(session).then(|| session.selected_route().id()),
        });
    }

    /// Publish the reasoning levels the selected model offers.
    pub(super) fn publish_reasoning(&self, session: &Session) {
        let _ = self.reasoning.send(ReasoningSnapshot::Loaded {
            levels: session.agent.reasoning_profile().levels(),
        });
    }

    /// Rescan saved sessions and publish the picker's list.
    ///
    /// The scan reads the ends of every journal on disk, so it runs on the
    /// blocking pool and publishes the list itself: a driver that scanned on its
    /// own task stopped answering the interface for as long as the disk took.
    /// The driver does not await the result, so the burst of messages one
    /// session transition publishes stays uninterrupted — the merge of control
    /// messages and agent events relies on it.
    pub(super) fn publish_session_list(&self, paths: &StatePaths, canonical_root: &Path) {
        let sessions = self.sessions.clone();
        let paths = paths.clone();
        let canonical_root = canonical_root.to_owned();

        tokio::task::spawn_blocking(move || {
            let listed = crate::session::summaries(&paths)
                .into_iter()
                .map(|listing| SessionSummary {
                    id: listing.id.to_string(),
                    title: listing.title,
                    last_message_at: listing.last_message_at,
                    project: listing
                        .project_root
                        .file_name()
                        .map(|name| name.to_string_lossy().into_owned())
                        .unwrap_or_else(|| listing.project_root.display().to_string()),
                    resumable: listing.project_root == canonical_root,
                })
                .collect();

            let _ = sessions.send(SessionSnapshot::Loaded { sessions: listed });
        });
    }
}

/// The state a transition installs, resolved by the caller.
pub(crate) struct Adoption {
    pub(crate) id: String,
    pub(crate) journal: Arc<SessionJournal>,
    pub(crate) projection: Option<dx_core::context::Projection>,
    pub(crate) conversation: dx_core::message::Conversation,
    pub(crate) nested_audit: Vec<dx_core::codemode::AuditCall>,
    pub(crate) reasoning_history: Vec<dx_core::event::HistoryReasoning>,
    pub(crate) tasks: Vec<dx_core::task::TaskRecord>,
    pub(crate) queued: Vec<QueuedInput>,
    pub(crate) queue_paused: bool,
    pub(crate) attachments: Vec<ImageInput>,
    /// Usage the restored journal already recorded.
    pub(crate) usage: Vec<UsageRecord>,
    /// The roster the session left behind. Nothing in it is running: a restored
    /// member continues only when something wakes it.
    pub(crate) members: Vec<RestoredMember>,
    /// The swarm the session left behind, rebuilt from its journal.
    pub(crate) swarm: Option<dx_core::swarm::Swarm>,
    /// Republish the restored model's reasoning levels. `/new` keeps the model
    /// and its profile, so only a restore asks for this.
    pub(crate) reasoning: bool,
}

/// The neutral part of an adoption: session data for the caller to publish.
pub(crate) struct BoundSession {
    pub(crate) id: String,
    pub(crate) queued: Vec<QueuedInput>,
    pub(crate) queue_paused: bool,
    pub(crate) attachments: Vec<ImageInput>,
    pub(crate) usage: Vec<UsageRecord>,
    pub(crate) reasoning: bool,
    pub(crate) paused: crate::spawner::PausedMembers,
}

/// What the frontend must show for the session a transition has installed.
pub(super) struct Publication {
    pub id: String,
    pub transcript: Vec<HistoryEntry>,
    pub usage: Vec<UsageRecord>,
    pub attachments: Vec<ImageInput>,
    pub reasoning: bool,
}

/// Install an adopted session and publish it.
///
/// Returns nothing to forget: the publication is derived here and sent
/// immediately, so the events and the handles can never disagree.
pub(super) async fn adopt(
    runtime: &mut Runtime,
    session: &mut Session,
    adoption: Adoption,
    events: &Events,
) {
    let publication = install(runtime, session, adoption, events).await;

    publish(runtime, session, publication, events).await;
}

/// Warn about every member the session restored as interrupted.
///
/// Called after the transcript is published, so the warning is not wiped by the
/// restored history it belongs next to.
pub(super) async fn warn_interrupted_members(session: &Session, events: &Events) {
    for label in crate::spawner::interrupted_members(&session.agents) {
        events
            .send(dx_core::event::AgentEvent::Warning {
                message: crate::spawner::interrupted_warning(&label),
            })
            .await;
    }
}

/// Rebind every session-scoped handle to the adopted session.
///
/// The spawner and the task tools move with the journal: a child left over from
/// the previous session must not mark the new one's task ids. The queue, the
/// pending images, and the process notices belong to the session that was
/// open, so they are replaced rather than merged.
async fn install(
    runtime: &mut Runtime,
    session: &mut Session,
    adoption: Adoption,
    events: &Events,
) -> Publication {
    let bound = bind(session, adoption).await;

    for event in bound.paused.events() {
        events.send(event).await;
    }
    runtime.queue.reset(bound.queued, bound.queue_paused);
    runtime.attachments.clear();
    runtime.processes.clear_notices();
    runtime.reported_journal_failure = false;

    Publication {
        id: bound.id,
        transcript: history_entries_with_audit(
            &session.conversation,
            session.nested_audit.clone(),
            &session.reasoning_history,
        ),
        usage: bound.usage,
        attachments: bound.attachments,
        reasoning: bound.reasoning,
    }
}

/// Rebind every session-scoped handle and return the data the caller publishes.
///
/// The session actor and the legacy driver both call this one installation so a
/// switch cannot leave one handle pointing at the previous journal.
pub(crate) async fn bind(session: &mut Session, adoption: Adoption) -> BoundSession {
    bind_with(session, adoption, false).await
}

/// Bind an adopted session whose previous producers the runtime already
/// quiesced and live-retired. The shared spawner does not repeat pause, sync,
/// or abandon work the runtime owns at that boundary.
pub(crate) async fn bind_prepared(session: &mut Session, adoption: Adoption) -> BoundSession {
    bind_with(session, adoption, true).await
}

async fn bind_with(
    session: &mut Session,
    adoption: Adoption,
    producers_quiesced: bool,
) -> BoundSession {
    let Adoption {
        id,
        journal,
        projection,
        conversation,
        nested_audit,
        reasoning_history,
        tasks,
        queued,
        queue_paused,
        attachments,
        usage,
        members,
        swarm,
        reasoning,
    } = adoption;

    session
        .agent
        .set_journal(Arc::clone(&journal) as Arc<dyn AgentJournal>);
    session.agent.set_metrics_sink(Some(journal.metrics_sink()));
    session.agent.set_owning_session_id(id.clone());
    session.agent.set_projection(projection);
    session.agent.set_session_id(id.clone());
    session
        .agent
        .set_request_namespace(format!("{id}-{}", uuid::Uuid::new_v4()));
    let paused = if let Some(state) = &session.agents {
        if producers_quiesced {
            state.rebind_prepared(Some(Arc::clone(&journal)), &tasks, members, swarm);
            Default::default()
        } else {
            state
                .rebind_collecting(Some(Arc::clone(&journal)), &tasks, members, swarm)
                .await
        }
    } else {
        Default::default()
    };

    session.conversation = conversation;
    session.nested_audit = nested_audit;
    session.reasoning_history = reasoning_history;
    session.journal = Some(journal);
    // Re-points recall, the image directory, and the process generation at the
    // session every later record belongs to.
    session.set_current_session(Some(id.clone()));

    BoundSession {
        id,
        queued,
        queue_paused,
        attachments,
        usage,
        reasoning,
        paused,
    }
}

/// Announce the session the driver is now showing.
///
/// Startup restoration and every transition share this block: one epoch, then
/// the session, its transcript, its recorded usage, its mode, model, and
/// effort, its pending attachments and queue, and the snapshots stamped with
/// the epoch opened above.
pub(super) async fn publish(
    runtime: &mut Runtime,
    session: &Session,
    publication: Publication,
    events: &Events,
) {
    let Publication {
        id,
        transcript,
        usage,
        attachments,
        reasoning,
    } = publication;

    // The switch is committed: everything published from here on carries the
    // new epoch, so the TUI files it under the session it is about to be told
    // about.
    runtime.lifecycle.begin();

    // `/resume` restores a different model, whose levels the picker must offer
    // before the events that show it. They are stamped with the epoch opened
    // above, so the TUI holds them until it applies `SessionChanged`.
    if reasoning {
        runtime.lifecycle.publish_reasoning(session);
    }

    events.control(UiControl::SessionChanged { session_id: id });
    events.control(UiControl::HistoryRestored {
        entries: transcript,
    });

    for record in &usage {
        events.send(usage_event(record)).await;
    }

    events.control(UiControl::ModeChanged {
        mode: session.mode,
        previous: None,
    });
    events.control(UiControl::ModelChanged {
        model: session.agent.model().to_owned(),
        supports_reasoning: session.agent.supports_reasoning(),
    });
    events.control(UiControl::ReasoningEffortChanged {
        effort: session.agent.reasoning_effort(),
    });

    runtime.attachments.restore(attachments, events);
    runtime.queue.emit(events);
    runtime
        .lifecycle
        .publish_session_list(&runtime.paths, &runtime.canonical_root);
    runtime.lifecycle.publish_context(session);
}

/// The one path that changes a session's mode.
///
/// The caller decides whether the switch is allowed and swaps the MCP
/// generation, which has its own failure handling; the mode itself, its journal
/// record, and the announcement are applied here so every path records the same
/// setting.
pub(super) async fn commit_mode(session: &mut Session, mode: Mode, events: &Events) {
    let previous = session.mode;
    session.agent.switch_mode(mode);
    session.mode = mode;

    // Announce before recording. The first record of a fresh session
    // materializes the journal — its directories, its owner-only lock, its
    // header, and the barrier that puts them on the disk — so recording first
    // kept the interface on the old mode until the disk was done. The write
    // still decides what a resume restores, and a failure is reported by the
    // driver's journal-failure path on the next pass, exactly as it was before.
    events.control(UiControl::ModeChanged {
        mode,
        previous: Some(previous),
    });

    if let Some(journal) = &session.journal {
        let _ = journal
            .record_settings(None, mode, session.agent.reasoning_effort())
            .await;
    }
}

/// Whether the session has a model the next request can use.
///
/// The TUI may start without one so `/model` and `/login` remain reachable;
/// prompts are held in the queue until a model is applied.
pub(crate) fn session_has_model(session: &Session) -> bool {
    !session.agent.model().trim().is_empty()
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use dx_tui::bridge::{ContextSnapshot, ReasoningSnapshot, SessionEpoch, SessionSnapshot};
    use tempfile::TempDir;

    use super::*;

    fn paths(dir: &TempDir) -> StatePaths {
        StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        }
    }

    fn fresh_lifecycle() -> (Lifecycle, watch::Receiver<SessionSnapshot>) {
        let epoch = SessionEpoch::new();
        let (sessions, sessions_rx) = watch::channel(SessionSnapshot::Pending);
        let (context, _context_rx) = epoch.scoped(ContextSnapshot {
            limit: None,
            route: None,
        });
        let (reasoning, _reasoning_rx) = epoch.scoped(ReasoningSnapshot::Pending);

        (
            Lifecycle::new(epoch, sessions, context, reasoning),
            sessions_rx,
        )
    }

    /// Wait for the scan's own publication, so a test can tell it arrived
    /// without being waited for.
    async fn published(rx: &mut watch::Receiver<SessionSnapshot>) -> SessionSnapshot {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                {
                    let snapshot = rx.borrow_and_update();

                    if let SessionSnapshot::Loaded { .. } = &*snapshot {
                        return snapshot.clone();
                    }
                }

                rx.changed()
                    .await
                    .expect("the scan publishes or the driver ends");
            }
        })
        .await
        .expect("the scan publishes its list")
    }

    #[tokio::test]
    async fn the_session_scan_does_not_run_on_the_driver_task() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let journal = paths.sessions.join("session-a").join("journal.jsonl");

        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();

        // A journal that is a pipe with no writer: reading it cannot complete
        // until the writer below opens its end, so a scan on the driver's own
        // task could not return before that.
        let status = std::process::Command::new("mkfifo")
            .arg(&journal)
            .status()
            .expect("mkfifo");

        assert!(status.success(), "mkfifo failed: {status}");

        let (opened, unblock) = std::sync::mpsc::channel();
        let writer = {
            let journal = journal.clone();

            std::thread::spawn(move || {
                // The test's go-ahead, or a bounded wait so a scan that did run
                // on the driver's task fails the assertion instead of hanging.
                let _ = unblock.recv_timeout(std::time::Duration::from_secs(5));

                let mut pipe = std::fs::OpenOptions::new()
                    .write(true)
                    .open(&journal)
                    .expect("the scan opens the pipe for reading");

                pipe.write_all(b"{}\n").expect("write");
            })
        };
        let (lifecycle, mut sessions_rx) = fresh_lifecycle();

        lifecycle.publish_session_list(&paths, &dir.path().join("project"));

        assert_eq!(
            *sessions_rx.borrow_and_update(),
            SessionSnapshot::Pending,
            "the scan ran on the driver task instead of the blocking pool"
        );

        opened.send(()).unwrap();

        assert_eq!(
            published(&mut sessions_rx).await,
            SessionSnapshot::Loaded { sessions: vec![] },
            "a journal that cannot be summarized is skipped"
        );

        writer.join().unwrap();
    }

    #[tokio::test]
    async fn the_session_list_names_the_project_and_marks_the_current_root() {
        let dir = TempDir::new().unwrap();
        let paths = paths(&dir);
        let project = dir.path().join("project");
        let journal = paths.sessions.join("session-a").join("journal.jsonl");

        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();

        let header = serde_json::json!({
            "v": 1,
            "at": 10,
            "kind": "header",
            "session_id": "session-a",
            "project_root": project.display().to_string(),
            "created_at": 10,
            "model": null,
            "mode": "coding",
        });
        let prompt = serde_json::json!({
            "v": 1,
            "at": 20,
            "kind": "message",
            "message": {"role": "user", "content": [{"kind": "text", "text": "list this"}]},
        });

        std::fs::write(&journal, format!("{header}\n{prompt}\n")).unwrap();

        let (lifecycle, mut sessions_rx) = fresh_lifecycle();
        let canonical = std::fs::canonicalize(&project).unwrap();

        lifecycle.publish_session_list(&paths, &canonical);

        assert_eq!(
            published(&mut sessions_rx).await,
            SessionSnapshot::Loaded {
                sessions: vec![SessionSummary {
                    id: "session-a".to_owned(),
                    title: "list this".to_owned(),
                    last_message_at: 20,
                    project: "project".to_owned(),
                    resumable: true,
                }],
            }
        );

        // Another project's session is listed but is not resumable from here.
        let (other_lifecycle, mut other_rx) = fresh_lifecycle();

        other_lifecycle.publish_session_list(&paths, Path::new("/elsewhere"));

        let SessionSnapshot::Loaded { sessions } = published(&mut other_rx).await else {
            panic!("the scan publishes a list");
        };

        assert!(!sessions[0].resumable, "{sessions:?}");
    }
}
