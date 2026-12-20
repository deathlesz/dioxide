//! Everything the driver publishes to the frontend and never reads back.
//!
//! The forwarder that merges the two publication streams, the cross-session
//! prompt ring, the `@` file index, the skill list, and the render helpers for
//! restored transcripts live here, so the loop keeps only the ordering decisions.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dx_core::content::ImageInput;
use dx_core::event::{
    AgentEvent, HistoryEntry, HistoryReasoning, HistoryRole, ProviderFailureSender, SequencedEvent,
    UsageKind,
};
use dx_core::journal::UsageRecord;
use dx_core::tool::ToolStatus;
use dx_tui::bridge::{
    AgentsSnapshot, HistorySnapshot, ProjectFilesSnapshot, ScopedSender, SkillView, SkillsSnapshot,
    TasksSnapshot, UiControl, UiEvent,
};
use tokio::sync::{mpsc, watch};

use super::events::{Events, StampedControl};
use crate::compose::Session;

/// The frontend handles the driver owns for the whole run.
pub(super) struct Frontend {
    history: watch::Sender<HistorySnapshot>,
    files: watch::Sender<ProjectFilesSnapshot>,
    skills: watch::Sender<SkillsSnapshot>,
    /// Filled by the forwarder; the agent reports a failure here when a
    /// provider error is not its own to describe.
    provider_failures: ProviderFailureSender,
    /// Guards against overlapping project walks when turns finish quickly.
    file_scan: Arc<AtomicBool>,
}

impl Frontend {
    pub(super) fn new(
        history: watch::Sender<HistorySnapshot>,
        files: watch::Sender<ProjectFilesSnapshot>,
        skills: watch::Sender<SkillsSnapshot>,
        provider_failures: ProviderFailureSender,
    ) -> Self {
        Self {
            history,
            files,
            skills,
            provider_failures,
            file_scan: Arc::new(AtomicBool::new(false)),
        }
    }

    pub(super) fn provider_failures(&self) -> ProviderFailureSender {
        self.provider_failures.clone()
    }

    /// Publish the cross-session prompt ring, once per driver run.
    ///
    /// The scan reads up to fifty journals, so it runs off the render loop; a
    /// driver that never receives the snapshot keeps the ring's live part only.
    pub(super) fn publish_prompt_history(
        &self,
        paths: &crate::state::StatePaths,
        project_root: &Path,
        current: Option<String>,
    ) {
        let sender = self.history.clone();
        let paths = paths.clone();
        let root = project_root.to_owned();

        tokio::task::spawn_blocking(move || {
            let prompts = crate::history::prompt_history(&paths, &root, current.as_deref());

            let _ = sender.send(dx_tui::bridge::HistorySnapshot {
                loaded: true,
                prompts,
            });
        });
    }

    /// Rebuild the `@` file index without blocking the driver.
    ///
    /// A scan already in flight keeps the newer result; a turn can finish faster
    /// than a large repository walk.
    pub(super) fn refresh_project_files(&self, project_root: &Path) {
        if self.file_scan.swap(true, Ordering::AcqRel) {
            return;
        }

        let sender = self.files.clone();
        let root: PathBuf = project_root.to_owned();
        let scanning = Arc::clone(&self.file_scan);

        tokio::task::spawn_blocking(move || {
            let files = crate::files::project_files(&root);
            let _ = sender.send(ProjectFilesSnapshot {
                loaded: true,
                files,
            });
            scanning.store(false, Ordering::Release);
        });
    }

    /// Publish the discovered skills once per driver run. Skills are discovered
    /// at session build time; there is no hot reload.
    pub(super) fn publish_skills(&self, session: &Session) {
        let skills = session
            .skills
            .skills()
            .iter()
            .map(|skill| SkillView {
                name: skill.name.clone(),
                description: skill.description.clone(),
                source: skill.source.label().to_owned(),
                commit: skill.managed.as_ref().map(|managed| managed.commit.clone()),
                accepts_value: skill.accepts_value,
            })
            .collect();

        let _ = self.skills.send(SkillsSnapshot {
            loaded: true,
            skills,
        });
    }
}

/// Start the one task that merges the two publication streams and keeps the
/// agent and task snapshots live.
///
/// Each stream arrives on its own channel, so this task is the single writer of
/// the frontend bus: a consumer still reads one order. Control messages carry the
/// stream position they were given when they were published, which is how the
/// merge puts them back where they belong instead of at whatever moment the two
/// channels happen to be polled. It sees every message, so it is also the one
/// place that can refresh the agent and task snapshots without the turn loop
/// polling, and it owns their senders after this task starts.
pub(super) fn spawn_forwarder(
    mut event_rx: mpsc::UnboundedReceiver<SequencedEvent>,
    mut control_rx: mpsc::UnboundedReceiver<StampedControl>,
    event_tx: mpsc::UnboundedSender<UiEvent>,
    snapshot_agents: Option<Arc<crate::spawner::SpawnerState>>,
    snapshot_tasks: Option<Arc<dx_tools::task_tools::SharedTasks>>,
    agents_tx: ScopedSender<AgentsSnapshot>,
    tasks_tx: ScopedSender<TasksSnapshot>,
) -> (ProviderFailureSender, tokio::task::JoinHandle<()>) {
    let (provider_failures, failures) = mpsc::unbounded_channel();

    let mut bus = Bus {
        event_tx,
        failures,
        pending_failures: std::collections::BTreeMap::new(),
        held: std::collections::VecDeque::new(),
        snapshot_agents,
        snapshot_tasks,
        agents_tx,
        tasks_tx,
    };

    let forwarder = tokio::spawn(async move {
        let mut events_open = true;
        let mut control_open = true;

        loop {
            // A second queued control may also belong before a held event.
            // Merge it before releasing the held events to the TUI.
            if !bus.held.is_empty() {
                if let Ok((stamp, control)) = control_rx.try_recv() {
                    if !bus.forward_stamped_control(stamp, control, &mut event_rx) {
                        return;
                    }
                } else if let Some(event) = bus.held.pop_front()
                    && !bus.forward_agent(event)
                {
                    return;
                }

                continue;
            }

            if !events_open && !control_open {
                break;
            }

            tokio::select! {
                biased;

                // Control first: on arrival it flushes the agent events it
                // belongs after and holds the ones it belongs before, so the
                // bias can only decide which channel is read next, never the
                // order the TUI sees.
                received = control_rx.recv(), if control_open => match received {
                    Some((stamp, control)) => {
                        if !bus.forward_stamped_control(stamp, control, &mut event_rx) {
                            return;
                        }
                    }
                    None => control_open = false,
                },
                received = event_rx.recv(), if events_open => match received {
                    Some(event) => {
                        if !bus.forward_agent(event) {
                            return;
                        }
                    }
                    None => events_open = false,
                },
            }
        }
    });

    (provider_failures, forwarder)
}

/// The merge state of one forwarder task.
struct Bus {
    event_tx: mpsc::UnboundedSender<UiEvent>,
    /// Provider failures the agent reported verbatim, keyed by the event they
    /// belong to.
    failures: mpsc::UnboundedReceiver<(u64, &'static str, dx_core::error::ProviderFailure)>,
    pending_failures:
        std::collections::BTreeMap<u64, (&'static str, dx_core::error::ProviderFailure)>,
    /// Agent events published after a control message that arrived first.
    held: std::collections::VecDeque<SequencedEvent>,
    snapshot_agents: Option<Arc<crate::spawner::SpawnerState>>,
    snapshot_tasks: Option<Arc<dx_tools::task_tools::SharedTasks>>,
    agents_tx: ScopedSender<AgentsSnapshot>,
    tasks_tx: ScopedSender<TasksSnapshot>,
}

impl Bus {
    /// Forward the agent events published before `stamp`, holding the rest.
    ///
    /// Draining stops as soon as the channel is empty: an event still in flight
    /// with a lower number cannot be waited for, and the stamp is a lower bound
    /// rather than a promise about a message that has not been sent yet.
    fn forward_stamped_control(
        &mut self,
        stamp: u64,
        control: UiControl,
        event_rx: &mut mpsc::UnboundedReceiver<SequencedEvent>,
    ) -> bool {
        let held = std::mem::take(&mut self.held);
        let received = std::iter::from_fn(|| event_rx.try_recv().ok());

        for event in held.into_iter().chain(received) {
            if event.seq >= stamp {
                self.held.push_back(event);
            } else if !self.forward_agent(event) {
                return false;
            }
        }

        self.forward_control(control)
    }

    /// Forward one public event, with the failure message the agent described it
    /// by. Returns `false` when the TUI has gone.
    fn forward_agent(&mut self, mut event: SequencedEvent) -> bool {
        while let Ok((seq, route, category)) = self.failures.try_recv() {
            self.pending_failures.insert(seq, (route, category));
        }

        if let Some((route, category)) = self.pending_failures.remove(&event.seq)
            && let AgentEvent::Error { message } = &mut event.event
        {
            *message = provider_failure_message(route, category);
        }

        let refresh = matches!(
            event.event,
            AgentEvent::AgentSpawned { .. }
                | AgentEvent::AgentFinished { .. }
                | AgentEvent::MemberState { .. }
                | AgentEvent::MemberRemoved { .. }
                | AgentEvent::MemberModel { .. }
                | AgentEvent::TaskChanged { .. }
        );

        // A post updates the board exactly; a swarm-level change (start, budget,
        // done, finish) is re-published in full after its event, so a frontend
        // that missed an earlier event still shows the whole swarm.
        let swarm_changed = matches!(
            event.event,
            AgentEvent::SwarmStarted { .. }
                | AgentEvent::SwarmBudget { .. }
                | AgentEvent::SwarmDone { .. }
                | AgentEvent::SwarmFinished { .. }
        );

        if self.event_tx.send(event.event.into()).is_err() {
            return false;
        }

        if refresh {
            self.publish_state();
        }

        if swarm_changed && let Some(control) = self.swarm_snapshot() {
            let _ = self.event_tx.send(control.into());
        }

        true
    }

    /// The whole swarm as a snapshot, when this session has one.
    fn swarm_snapshot(&self) -> Option<UiControl> {
        let state = self.snapshot_agents.as_ref()?;
        let view = state.swarm.view()?;
        let posts = view
            .posts
            .into_iter()
            .map(|post| dx_tui::PostView {
                id: post.id,
                from: post.from,
                to: post.to,
                text: post.text,
                at_ms: post.at_ms,
                done: post.done,
            })
            .collect();

        Some(UiControl::SwarmSnapshot {
            name: view.name,
            phase: view.phase,
            budget_usd: view.budget_usd,
            spent_usd: view.spent_usd,
            posts,
            integration_branch: view.integration.and_then(|worktree| worktree.branch),
        })
    }

    /// Forward one frontend message. Returns `false` when the TUI has gone.
    fn forward_control(&mut self, control: UiControl) -> bool {
        // A session switch replaces the task graph and the rows describing it,
        // so the dashboard is refreshed here too.
        let switch = matches!(control, UiControl::SessionChanged { .. });

        if self.event_tx.send(control.into()).is_err() {
            return false;
        }

        if switch {
            self.publish_state();

            // The session that was switched to may have restored a swarm; the
            // events that built it happened in the session the user left.
            if let Some(control) = self.swarm_snapshot() {
                let _ = self.event_tx.send(control.into());
            }
        }

        true
    }

    fn publish_state(&self) {
        publish_agent_state(
            &self.snapshot_agents,
            &self.snapshot_tasks,
            &self.agents_tx,
            &self.tasks_tx,
        );
    }
}

/// How a provider failure the agent reported verbatim is shown to the user.
fn provider_failure_message(route: &str, category: dx_core::error::ProviderFailure) -> String {
    use dx_core::error::ProviderFailure;
    let (headline, explanation, next) = match category {
        ProviderFailure::QuotaExhausted => (
            "Quota exhausted",
            "The provider reported a usage or capacity limit.",
            "Check the route's usage limits.",
        ),
        ProviderFailure::CreditsExhausted => (
            "Credits exhausted",
            "The provider reported that the account is out of credits.",
            "Check the route's credit balance.",
        ),
        ProviderFailure::PolicyBlocked => (
            "Policy blocked",
            "The provider blocked this request under its policy or eligibility rules.",
            "Review the route's policy or account settings.",
        ),
        ProviderFailure::ContextOverflow => (
            "Context overflow",
            "The provider rejected the request because it exceeds the model context window.",
            "Compact or start a new session, or choose a model with a larger window.",
        ),
    };

    format!("{headline} · {route}\n{explanation} {next}")
}

/// One image the conversation now holds, as the composer adds it.
pub(super) fn emit_attachment(events: &Events, attachment: &ImageInput) {
    events.control(UiControl::AttachmentAdded {
        path: attachment.path.display().to_string(),
        media_type: attachment.media_type.clone(),
        width: attachment.width,
        height: attachment.height,
        bytes: attachment.bytes,
    });
}

/// One journaled usage record as the event the footer already understands.
pub(super) fn usage_event(record: &UsageRecord) -> AgentEvent {
    AgentEvent::UsageRecorded {
        request_id: record.request_id.clone(),
        model: record.model.clone(),
        agent: record.agent.clone(),
        kind: UsageKind::parse(&record.kind),
        input_tokens: record.usage.input_tokens,
        output_tokens: record.usage.output_tokens,
        cost_usd: record.usage.cost_usd.clone(),
        generation_id: record
            .usage
            .generation_id
            .as_ref()
            .map(|id| id.as_str().to_owned()),
        cache_read_tokens: record.usage.cache_read_tokens,
        cache_write_tokens: record.usage.cache_write_tokens,
        reasoning_tokens: record.usage.reasoning_tokens,
    }
}

/// Render the persisted conversation for a frontend that has no transcript yet.
pub(super) fn history_entries_with_audit(
    conversation: &dx_core::message::Conversation,
    audit: Vec<dx_core::codemode::AuditCall>,
    reasoning: &[HistoryReasoning],
) -> Vec<HistoryEntry> {
    let mut by_parent = HashMap::<_, Vec<_>>::new();
    for call in audit {
        by_parent
            .entry(call.parent_call_id.as_str().to_owned())
            .or_default()
            .push(call);
    }

    let mut entries = history_entries_with_reasoning(conversation, reasoning);
    for entry in &mut entries {
        if entry.tool.as_deref() == Some(dx_core::codemode::NAME)
            && let Some(id) = &entry.call_id
            && let Some(children) = by_parent.remove(id)
        {
            entry.nested_audit = children;
        }
    }

    entries
}

#[cfg(test)]
pub(super) fn history_entries(conversation: &dx_core::message::Conversation) -> Vec<HistoryEntry> {
    history_entries_with_reasoning(conversation, &[])
}

fn history_entries_with_reasoning(
    conversation: &dx_core::message::Conversation,
    reasoning: &[HistoryReasoning],
) -> Vec<HistoryEntry> {
    let mut entries = Vec::new();
    let mut reasoning_cursor = 0;
    let mut arguments = HashMap::new();
    // A call the conversation holds no result for was still running when the
    // journal was read, which is how a member view opens mid-call. It renders
    // as a running row, and the live result for that id completes it.
    let answered = conversation
        .messages()
        .iter()
        .flat_map(|message| message.results())
        .map(|result| result.call_id.as_str().to_owned())
        .collect::<HashSet<_>>();

    for (index, message) in conversation.messages().iter().enumerate() {
        emit_reasoning_entries(&mut entries, reasoning, &mut reasoning_cursor, index);

        match message.role {
            dx_core::message::Role::User => {
                let text = message.text();
                let images = message.images().cloned().collect::<Vec<_>>();

                // A child report, process notice, or board notice is an
                // informational injection, not something the user typed.
                // Resume and the member view must not present it as a prompt.
                if dx_core::notice::is_notice(&text) {
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Info,
                        text,
                        images: Vec::new(),
                        tool: None,
                        arguments: None,
                        status: None,
                        truncated: false,
                        call_id: None,
                        running: false,
                        delivery_id: None,
                    });
                } else if message.source() == Some(dx_core::message::MessageSource::Delivered) {
                    // A message another agent or the user delivered to this
                    // member. The journal recorded the provenance, so a rebuilt
                    // view draws a received block instead of a prompt the member
                    // typed; input recorded before that stays a user row.
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Message,
                        text,
                        images: Vec::new(),
                        tool: None,
                        arguments: None,
                        status: None,
                        truncated: false,
                        call_id: None,
                        running: false,
                        delivery_id: message.delivery_id().map(str::to_owned),
                    });
                } else if message.source() == Some(dx_core::message::MessageSource::Swarm) {
                    // Instructions dx wrote for a coordinator swarm are not a
                    // prompt the user typed, so a resumed transcript must not
                    // echo them as one.
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Info,
                        text,
                        images: Vec::new(),
                        tool: None,
                        arguments: None,
                        status: None,
                        truncated: false,
                        call_id: None,
                        running: false,
                        delivery_id: None,
                    });
                } else if let Some(name) = skill_name(&text) {
                    let name = name.to_owned();

                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Tool,
                        text,
                        images: Vec::new(),
                        tool: Some("skill".to_owned()),
                        arguments: Some(serde_json::json!({ "name": name })),
                        status: Some(ToolStatus::Ok),
                        truncated: false,
                        call_id: None,
                        running: false,
                        delivery_id: None,
                    });
                } else if !text.trim().is_empty() || !images.is_empty() {
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::User,
                        text: if text.trim().is_empty() {
                            String::new()
                        } else {
                            text
                        },
                        images,
                        tool: None,
                        arguments: None,
                        status: None,
                        truncated: false,
                        call_id: None,
                        running: false,
                        delivery_id: None,
                    });
                }
            }
            dx_core::message::Role::Assistant => {
                let mut running = Vec::new();

                for call in message.tool_calls() {
                    arguments.insert(call.id.as_str().to_owned(), call.arguments.clone());

                    if !answered.contains(call.id.as_str()) {
                        running.push(call);
                    }
                }

                let text = message.text();

                if !text.is_empty() {
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Assistant,
                        text,
                        images: Vec::new(),
                        tool: None,
                        arguments: None,
                        status: None,
                        truncated: false,
                        call_id: None,
                        running: false,
                        delivery_id: None,
                    });
                }

                // A call with no result follows the message that dispatched it,
                // which is where its card belongs.
                for call in running {
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Tool,
                        text: String::new(),
                        images: Vec::new(),
                        tool: Some(call.name.clone()),
                        arguments: Some(call.arguments.clone()),
                        status: None,
                        truncated: false,
                        call_id: Some(call.id.as_str().to_owned()),
                        running: true,
                        delivery_id: None,
                    });
                }
            }
            dx_core::message::Role::Tool => {
                for result in message.results() {
                    entries.push(HistoryEntry {
                        nested_audit: Vec::new(),
                        role: HistoryRole::Tool,
                        text: result.content.clone(),
                        images: result.images.clone(),
                        tool: Some(result.name.clone()),
                        arguments: arguments.get(result.call_id.as_str()).cloned(),
                        status: Some(result.status),
                        truncated: result.truncated,
                        call_id: Some(result.call_id.as_str().to_owned()),
                        running: false,
                        delivery_id: None,
                    });
                }
            }
            dx_core::message::Role::System => {}
        }
    }

    emit_reasoning_entries(&mut entries, reasoning, &mut reasoning_cursor, usize::MAX);

    entries
}

/// Emit the restored reasoning blocks anchored before `before_message`.
fn emit_reasoning_entries(
    entries: &mut Vec<HistoryEntry>,
    reasoning: &[HistoryReasoning],
    cursor: &mut usize,
    before_message: usize,
) {
    while let Some(item) = reasoning.get(*cursor) {
        if item.before_message > before_message {
            break;
        }

        if !item.text.trim().is_empty() {
            entries.push(HistoryEntry {
                nested_audit: Vec::new(),
                role: HistoryRole::Reasoning,
                text: item.text.clone(),
                images: Vec::new(),
                tool: None,
                arguments: None,
                status: None,
                truncated: false,
                call_id: None,
                running: false,
                delivery_id: None,
            });
        }

        *cursor += 1;
    }
}

/// The skill name at the start of a journaled skill message.
pub(super) fn skill_name(text: &str) -> Option<&str> {
    let rest = text.strip_prefix("<skill name=\"")?;
    let end = rest.find('"')?;

    Some(&rest[..end])
}

/// Give the session's spawner the wake a finished child uses.
///
/// The spawner state is created before the driver exists, so the wake is
/// attached here rather than passed in at construction.
pub(crate) fn attach_idle_wake(
    state: &Arc<crate::spawner::SpawnerState>,
    wake: Arc<tokio::sync::Notify>,
) {
    state.set_idle_wake(wake);
}

/// Publish agent and task rows from the shared state.
pub(super) fn publish_agent_state(
    agents_state: &Option<Arc<crate::spawner::SpawnerState>>,
    tasks_state: &Option<Arc<dx_tools::task_tools::SharedTasks>>,
    agents_tx: &ScopedSender<AgentsSnapshot>,
    tasks_tx: &ScopedSender<TasksSnapshot>,
) {
    publish_agent_rows(agents_state, agents_tx);
    publish_task_rows(tasks_state, tasks_tx);
}

fn publish_agent_rows(
    state: &Option<Arc<crate::spawner::SpawnerState>>,
    tx: &ScopedSender<AgentsSnapshot>,
) {
    let Some(state) = state else {
        return;
    };

    let agents = state
        .registry
        .snapshots()
        .into_iter()
        .map(|snapshot| {
            let report = state
                .registry
                .report(&snapshot.id)
                .map(|report| report.render());

            dx_tui::bridge::AgentView {
                id: snapshot.id.to_string(),
                name: snapshot.name,
                group: snapshot.group,
                role: snapshot.role,
                model: snapshot.model,
                turns: snapshot.turns,
                queued: snapshot.queued,
                status: snapshot.status,
                elapsed_ms: snapshot.elapsed.as_millis(),
                steps: snapshot.steps,
                swarm: snapshot.swarm,
                worktree: snapshot
                    .worktree
                    .as_ref()
                    .map(|tree| tree.path.display().to_string()),
                branch: snapshot
                    .worktree
                    .as_ref()
                    .and_then(|tree| tree.branch.clone()),
                report,
            }
        })
        .collect();

    let _ = tx.send(dx_tui::bridge::AgentsSnapshot { agents });
}

fn publish_task_rows(
    tasks: &Option<Arc<dx_tools::task_tools::SharedTasks>>,
    tx: &ScopedSender<TasksSnapshot>,
) {
    let Some(tasks) = tasks else {
        return;
    };

    let graph = tasks.graph();
    let rows = graph
        .rows()
        .into_iter()
        .map(|row| dx_tui::bridge::TaskView {
            id: row.id.to_string(),
            title: row.title,
            state: row.state,
            blocked: row.blocked,
            deps: row.deps.iter().map(ToString::to_string).collect(),
        })
        .collect();

    let _ = tx.send(dx_tui::bridge::TasksSnapshot { tasks: rows });
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use dx_core::event::{AgentEvent, EventEmitter, UsageKind};
    use dx_tui::bridge::{AgentsSnapshot, SessionEpoch, TasksSnapshot, UiControl, UiEvent};
    use tokio::sync::mpsc;

    use super::{Events, spawn_forwarder};

    /// The order the TUI sees is decided by the stream position a control message
    /// carries, not by which channel the merge happens to poll first.
    ///
    /// Both messages are queued before the forwarder's first poll, and the agent
    /// event is the older-looking one to a poller that only looks at readiness.
    /// On a resume this is exactly the case that emptied the footer: the
    /// restored usage arrived before the session switch that clears it.
    #[tokio::test]
    async fn a_stamped_control_message_keeps_its_place_ahead_of_later_events() {
        let epoch = SessionEpoch::new();
        let (agents_tx, _agents_rx) = epoch.scoped(AgentsSnapshot::default());
        let (tasks_tx, _tasks_rx) = epoch.scoped(TasksSnapshot::default());
        let (emitter, event_rx) = EventEmitter::channel();
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let (bus_tx, mut bus_rx) = mpsc::unbounded_channel();
        let events = Events::new(emitter, control_tx);

        // Published in this order: the session switch first, then the usage the
        // resumed session replays.
        events.control(UiControl::SessionChanged {
            session_id: "ses_resumed".to_owned(),
        });
        events
            .send(AgentEvent::UsageRecorded {
                request_id: "request-1".to_owned(),
                model: "openrouter/test".to_owned(),
                agent: "root".to_owned(),
                kind: UsageKind::Turn,
                input_tokens: Some(10),
                output_tokens: Some(2),
                cost_usd: None,
                generation_id: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
            })
            .await;

        let (_failures, _forwarder) = spawn_forwarder(
            event_rx, control_rx, bus_tx, None, None, agents_tx, tasks_tx,
        );

        let first = next(&mut bus_rx).await;
        let second = next(&mut bus_rx).await;

        assert!(
            matches!(
                first,
                UiEvent::Control(UiControl::SessionChanged { ref session_id })
                    if session_id == "ses_resumed"
            ),
            "the session switch must come first: {first:?}"
        );
        assert!(
            matches!(second, UiEvent::Agent(AgentEvent::UsageRecorded { .. })),
            "the replayed usage follows the switch: {second:?}"
        );
    }

    #[tokio::test]
    async fn history_restore_does_not_clear_a_later_seed_message() {
        let epoch = SessionEpoch::new();
        let (agents_tx, _agents_rx) = epoch.scoped(AgentsSnapshot::default());
        let (tasks_tx, _tasks_rx) = epoch.scoped(TasksSnapshot::default());
        let (emitter, event_rx) = EventEmitter::channel();
        let (control_tx, control_rx) = mpsc::unbounded_channel();
        let (bus_tx, mut bus_rx) = mpsc::unbounded_channel();
        let events = Events::new(emitter, control_tx);

        events.control(UiControl::SessionChanged {
            session_id: "ses_seeded".to_owned(),
        });
        events.control(UiControl::HistoryRestored {
            entries: Vec::new(),
        });
        events
            .send(AgentEvent::UserMessage {
                text: "Approved plan".to_owned(),
                source: dx_core::event::UserMessageSource::Submitted,
                delivery_id: None,
                images: Vec::new(),
            })
            .await;

        let (_failures, _forwarder) = spawn_forwarder(
            event_rx, control_rx, bus_tx, None, None, agents_tx, tasks_tx,
        );

        assert!(matches!(
            next(&mut bus_rx).await,
            UiEvent::Control(UiControl::SessionChanged { .. })
        ));
        assert!(matches!(
            next(&mut bus_rx).await,
            UiEvent::Control(UiControl::HistoryRestored { .. })
        ));
        assert!(matches!(
            next(&mut bus_rx).await,
            UiEvent::Agent(AgentEvent::UserMessage { .. })
        ));
    }

    async fn next(rx: &mut mpsc::UnboundedReceiver<UiEvent>) -> UiEvent {
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("the forwarder keeps publishing")
            .expect("the bus stays open")
    }
}
