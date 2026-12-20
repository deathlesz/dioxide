//! Replaceable session state observed through watch channels.
//!
//! A watcher receives a [`Versioned`] snapshot stamped with the session epoch.
//! Snapshots are computed only while at least one receiver is subscribed, so
//! opening a session never walks files, history, or process tables for nobody.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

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

type SnapshotSender<T> = Mutex<Option<watch::Sender<Versioned<T>>>>;

fn initial<T>(epoch: u64, value: T) -> Versioned<T> {
    Versioned {
        version: 0,
        epoch,
        value,
    }
}

pub(crate) struct WatchHub {
    queue: SnapshotSender<QueueSnapshot>,
    processes: SnapshotSender<ProcessesSnapshot>,
    agents: SnapshotSender<AgentsSnapshot>,
    tasks: SnapshotSender<TasksSnapshot>,
    context: SnapshotSender<ContextSnapshot>,
    pub(crate) notify: Arc<Notify>,
    #[cfg(test)]
    pub(crate) wake_observed: Notify,
    refresh: AtomicBool,
    epoch: AtomicU64,
}

impl WatchHub {
    pub(crate) fn new(epoch: u64) -> Self {
        fn slot<T>(epoch: u64, value: T) -> SnapshotSender<T> {
            Mutex::new(Some(watch::channel(initial(epoch, value)).0))
        }

        Self {
            queue: slot(epoch, QueueSnapshot::default()),
            processes: slot(epoch, ProcessesSnapshot::default()),
            agents: slot(epoch, AgentsSnapshot::default()),
            tasks: slot(epoch, TasksSnapshot::default()),
            context: slot(epoch, ContextSnapshot::default()),
            notify: Arc::new(Notify::new()),
            #[cfg(test)]
            wake_observed: Notify::new(),
            refresh: AtomicBool::new(false),
            epoch: AtomicU64::new(epoch),
        }
    }

    pub(crate) fn take_refresh(&self) -> bool {
        self.refresh.swap(false, Ordering::AcqRel)
    }

    fn request_refresh(&self) {
        self.refresh.store(true, Ordering::Release);
        self.notify.notify_one();
    }

    /// Drop every watch sender so receivers observe closure even while the
    /// controller still holds the shared watch hub.
    pub(crate) fn close(&self) {
        self.queue
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        self.processes
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        self.agents
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        self.tasks
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        self.context
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
    }

    fn subscribe<T: Clone + Default>(
        sender: &SnapshotSender<T>,
        epoch: u64,
    ) -> watch::Receiver<Versioned<T>> {
        if let Some(sender) = sender
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
        {
            return sender.subscribe();
        }

        let (sender, receiver) = watch::channel(initial(epoch, T::default()));
        drop(sender);
        receiver
    }

    fn subscribed<T>(sender: &SnapshotSender<T>) -> bool {
        sender
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .as_ref()
            .is_some_and(|sender| sender.receiver_count() > 0)
    }

    fn publish<T: Clone + PartialEq>(
        sender: &SnapshotSender<T>,
        epoch: &AtomicU64,
        frame_epoch: u64,
        value: T,
        force: bool,
    ) {
        // Clone the watch sender under the slot guard, then release the outer
        // lock before touching the watch value or notifying receivers.
        let sender = {
            let guard = sender.lock().unwrap_or_else(|poison| poison.into_inner());
            let Some(sender) = guard.as_ref() else {
                return;
            };
            if sender.receiver_count() == 0 {
                return;
            }
            sender.clone()
        };

        let mut pending_value = Some(value);
        let mut changed_epoch = None;
        let changed = sender.send_if_modified(|current| {
            if !force
                && current.epoch == frame_epoch
                && pending_value
                    .as_ref()
                    .is_some_and(|value| current.value == *value)
            {
                return false;
            }

            current.version = current.version.saturating_add(1);
            current.epoch = frame_epoch;
            if let Some(value) = pending_value.take() {
                current.value = value;
            }
            changed_epoch = Some(frame_epoch);
            true
        });

        if changed && let Some(frame_epoch) = changed_epoch {
            epoch.store(frame_epoch, Ordering::Release);
        }
    }

    pub(crate) fn subscribe_queue(&self) -> watch::Receiver<Versioned<QueueSnapshot>> {
        let receiver = Self::subscribe(&self.queue, self.epoch.load(Ordering::Acquire));
        self.request_refresh();
        receiver
    }

    pub(crate) fn subscribe_processes(&self) -> watch::Receiver<Versioned<ProcessesSnapshot>> {
        let receiver = Self::subscribe(&self.processes, self.epoch.load(Ordering::Acquire));
        self.request_refresh();
        receiver
    }

    pub(crate) fn subscribe_agents(&self) -> watch::Receiver<Versioned<AgentsSnapshot>> {
        let receiver = Self::subscribe(&self.agents, self.epoch.load(Ordering::Acquire));
        self.request_refresh();
        receiver
    }

    pub(crate) fn subscribe_tasks(&self) -> watch::Receiver<Versioned<TasksSnapshot>> {
        let receiver = Self::subscribe(&self.tasks, self.epoch.load(Ordering::Acquire));
        self.request_refresh();
        receiver
    }

    pub(crate) fn subscribe_context(&self) -> watch::Receiver<Versioned<ContextSnapshot>> {
        let receiver = Self::subscribe(&self.context, self.epoch.load(Ordering::Acquire));
        self.request_refresh();
        receiver
    }

    pub(crate) fn queue_subscribed(&self) -> bool {
        Self::subscribed(&self.queue)
    }

    pub(crate) fn processes_subscribed(&self) -> bool {
        Self::subscribed(&self.processes)
    }

    pub(crate) fn agents_subscribed(&self) -> bool {
        Self::subscribed(&self.agents)
    }

    pub(crate) fn tasks_subscribed(&self) -> bool {
        Self::subscribed(&self.tasks)
    }

    pub(crate) fn context_subscribed(&self) -> bool {
        Self::subscribed(&self.context)
    }

    pub(crate) fn publish_queue(&self, epoch: u64, value: QueueSnapshot, force: bool) {
        Self::publish(&self.queue, &self.epoch, epoch, value, force);
    }

    pub(crate) fn publish_processes(&self, epoch: u64, value: ProcessesSnapshot, force: bool) {
        Self::publish(&self.processes, &self.epoch, epoch, value, force);
    }

    pub(crate) fn publish_agents(&self, epoch: u64, value: AgentsSnapshot, force: bool) {
        Self::publish(&self.agents, &self.epoch, epoch, value, force);
    }

    pub(crate) fn publish_tasks(&self, epoch: u64, value: TasksSnapshot, force: bool) {
        Self::publish(&self.tasks, &self.epoch, epoch, value, force);
    }

    pub(crate) fn publish_context(&self, epoch: u64, value: ContextSnapshot, force: bool) {
        Self::publish(&self.context, &self.epoch, epoch, value, force);
    }
}
