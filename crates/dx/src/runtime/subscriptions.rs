//! Replaceable session state observed through watch channels.
//!
//! A watcher receives a [`Versioned`] snapshot stamped with the session epoch.
//! Snapshots are computed only while at least one receiver is subscribed, so
//! opening a session never walks files, history, or process tables for nobody.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use dx_core::subagent::ChildStatus;
use tokio::sync::{Notify, watch};

/// A domain snapshot with its change version and session epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Versioned<T> {
    /// Increases on each published change of this domain.
    pub version: u64,
    /// The session switched-to epoch this value belongs to.
    pub epoch: u64,
    pub value: T,
}

/// Follow-ups waiting at the turn boundary, oldest first.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueueSnapshot {
    pub items: Vec<String>,
    pub paused: bool,
}

/// Managed processes currently known to the session.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProcessesSnapshot {
    pub processes: Vec<dx_tools::ProcessSnapshot>,
}

/// One child agent as a watcher sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSnapshot {
    pub id: String,
    pub name: Option<String>,
    pub role: String,
    pub status: ChildStatus,
    pub queued: bool,
    pub model: String,
    pub turns: u64,
    pub steps: u32,
    pub swarm: Option<String>,
}

/// The session's child roster.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentsSnapshot {
    pub agents: Vec<AgentSnapshot>,
}

/// The session task graph.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TasksSnapshot {
    pub tasks: Vec<dx_core::task::Task>,
}

/// The selected model, mode, and limits the session currently runs with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextSnapshot {
    pub session_id: Option<String>,
    pub model: String,
    pub route: Option<String>,
    pub mode: Mode,
    pub reasoning_effort: ReasoningEffort,
    pub context_limit: Option<u64>,
}

impl Default for ContextSnapshot {
    fn default() -> Self {
        Self {
            session_id: None,
            model: String::new(),
            route: None,
            mode: Mode::Coding,
            reasoning_effort: ReasoningEffort::Default,
            context_limit: None,
        }
    }
}

pub(crate) struct WatchHub {
    queue: watch::Sender<Versioned<QueueSnapshot>>,
    processes: watch::Sender<Versioned<ProcessesSnapshot>>,
    agents: watch::Sender<Versioned<AgentsSnapshot>>,
    tasks: watch::Sender<Versioned<TasksSnapshot>>,
    context: watch::Sender<Versioned<ContextSnapshot>>,
    pub(crate) notify: Arc<Notify>,
    #[cfg(test)]
    pub(crate) wake_observed: Notify,
    refresh: AtomicBool,
}

impl WatchHub {
    pub(crate) fn new(epoch: u64) -> Self {
        fn initial<T>(epoch: u64, value: T) -> Versioned<T> {
            Versioned {
                version: 0,
                epoch,
                value,
            }
        }

        Self {
            queue: watch::channel(initial(epoch, QueueSnapshot::default())).0,
            processes: watch::channel(initial(epoch, ProcessesSnapshot::default())).0,
            agents: watch::channel(initial(epoch, AgentsSnapshot::default())).0,
            tasks: watch::channel(initial(epoch, TasksSnapshot::default())).0,
            context: watch::channel(initial(epoch, ContextSnapshot::default())).0,
            notify: Arc::new(Notify::new()),
            #[cfg(test)]
            wake_observed: Notify::new(),
            refresh: AtomicBool::new(false),
        }
    }

    pub(crate) fn take_refresh(&self) -> bool {
        self.refresh.swap(false, Ordering::AcqRel)
    }

    fn request_refresh(&self) {
        self.refresh.store(true, Ordering::Release);
        self.notify.notify_one();
    }

    pub(crate) fn subscribe_queue(&self) -> watch::Receiver<Versioned<QueueSnapshot>> {
        let receiver = self.queue.subscribe();
        self.request_refresh();
        receiver
    }

    pub(crate) fn subscribe_processes(&self) -> watch::Receiver<Versioned<ProcessesSnapshot>> {
        let receiver = self.processes.subscribe();
        self.request_refresh();
        receiver
    }

    pub(crate) fn subscribe_agents(&self) -> watch::Receiver<Versioned<AgentsSnapshot>> {
        let receiver = self.agents.subscribe();
        self.request_refresh();
        receiver
    }

    pub(crate) fn subscribe_tasks(&self) -> watch::Receiver<Versioned<TasksSnapshot>> {
        let receiver = self.tasks.subscribe();
        self.request_refresh();
        receiver
    }

    pub(crate) fn subscribe_context(&self) -> watch::Receiver<Versioned<ContextSnapshot>> {
        let receiver = self.context.subscribe();
        self.request_refresh();
        receiver
    }

    pub(crate) fn queue_subscribed(&self) -> bool {
        self.queue.receiver_count() > 0
    }

    pub(crate) fn processes_subscribed(&self) -> bool {
        self.processes.receiver_count() > 0
    }

    pub(crate) fn agents_subscribed(&self) -> bool {
        self.agents.receiver_count() > 0
    }

    pub(crate) fn tasks_subscribed(&self) -> bool {
        self.tasks.receiver_count() > 0
    }

    pub(crate) fn context_subscribed(&self) -> bool {
        self.context.receiver_count() > 0
    }

    pub(crate) fn publish_queue(&self, epoch: u64, value: QueueSnapshot, force: bool) {
        publish(&self.queue, epoch, value, force);
    }

    pub(crate) fn publish_processes(&self, epoch: u64, value: ProcessesSnapshot, force: bool) {
        publish(&self.processes, epoch, value, force);
    }

    pub(crate) fn publish_agents(&self, epoch: u64, value: AgentsSnapshot, force: bool) {
        publish(&self.agents, epoch, value, force);
    }

    pub(crate) fn publish_tasks(&self, epoch: u64, value: TasksSnapshot, force: bool) {
        publish(&self.tasks, epoch, value, force);
    }

    pub(crate) fn publish_context(&self, epoch: u64, value: ContextSnapshot, force: bool) {
        publish(&self.context, epoch, value, force);
    }
}

fn publish<T: Clone + PartialEq>(
    sender: &watch::Sender<Versioned<T>>,
    epoch: u64,
    value: T,
    force: bool,
) {
    if sender.receiver_count() == 0 {
        return;
    }

    let current = sender.borrow().clone();
    if !force && current.epoch == epoch && current.value == value {
        return;
    }

    sender.send_replace(Versioned {
        version: current.version.saturating_add(1),
        epoch,
        value,
    });
}
