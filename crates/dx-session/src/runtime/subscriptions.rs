//! Replaceable session state observed through watch channels.
//!
//! A watcher receives a [`Versioned`] snapshot stamped with the session epoch.
//! Snapshots are computed only while at least one receiver is subscribed, so
//! opening a session never walks files, history, or process tables for nobody.

pub use dx_tools::ProcessSnapshot;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use dx_core::policy::Mode;
use dx_core::provider::ReasoningEffort;
use dx_core::subagent::ChildStatus;
use tokio::sync::{Notify, watch};

use super::requests::{CatalogModel, SideAnswerUpdate};

/// A domain snapshot with its change version and session epoch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Versioned<T> {
    /// Increases on each published change of this domain.
    pub version: u64,
    /// The session switched-to epoch this value belongs to.
    pub epoch: u64,
    pub value: T,
}

impl<T> Versioned<T> {
    pub fn new(epoch: u64, value: T) -> Self {
        Self {
            version: 0,
            epoch,
            value,
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn value(&self) -> &T {
        &self.value
    }

    pub fn into_value(self) -> T {
        self.value
    }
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
    pub processes: Vec<ProcessSnapshot>,
}

/// One child agent as a watcher sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentSnapshot {
    pub id: String,
    pub name: Option<String>,
    pub group: Option<String>,
    pub role: String,
    pub status: ChildStatus,
    pub queued: bool,
    pub model: String,
    pub turns: u64,
    pub elapsed_ms: u128,
    pub steps: u32,
    pub swarm: Option<String>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub report: Option<String>,
}

/// The session's child roster.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentsSnapshot {
    pub agents: Vec<AgentSnapshot>,
}

/// The session task graph.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TasksSnapshot {
    pub tasks: Vec<dx_core::task::TaskRow>,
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

/// The reasoning levels the selected model offers.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ReasoningSnapshot {
    /// The session has not published capabilities yet.
    #[default]
    Pending,
    Loaded {
        levels: Vec<ReasoningEffort>,
    },
}

/// The merged provider catalog.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum CatalogSnapshot {
    #[default]
    Pending,
    Loaded {
        models: Vec<CatalogModel>,
    },
    Failed {
        message: String,
    },
}

/// One configured MCP server, as the `/mcp` report shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpServerRow {
    pub name: String,
    /// `ready`, `skipped`, `failed`, or `stopped`.
    pub state: String,
    /// Model-visible tool names this server contributed, sorted.
    pub tools: Vec<String>,
    /// Why it is not ready; empty when it is.
    pub detail: String,
}

/// MCP startup and retirement state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum McpSnapshot {
    #[default]
    Pending,
    Ready {
        servers: Vec<McpServerRow>,
    },
}

/// Where one provider's active credential comes from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AuthKind {
    #[default]
    Missing,
    Environment,
    Stored,
}

/// Credential state, one entry per provider.
///
/// The LiteLLM fields carry the effective gateway so a frontend never has to
/// read the process environment or `auth.json` to learn where a key will be
/// sent: `litellm_endpoint` is the canonical `<root>/v1` URL in force,
/// `litellm_endpoint_from_env` is true when `LITELLM_BASE_URL` overrides it,
/// and `litellm_saved_url` is the canonical URL saved in `auth.json`, if any.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AuthSnapshot {
    pub openrouter: AuthKind,
    pub opencode_go: AuthKind,
    pub chatgpt: AuthKind,
    pub litellm: AuthKind,
    pub litellm_endpoint: Option<String>,
    pub litellm_endpoint_from_env: bool,
    pub litellm_saved_url: Option<String>,
}

/// The unit a provider reports a usage limit window in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitUnit {
    /// A percentage of a quota.
    Percent,
    /// US dollars against a budget.
    Usd,
}

/// Whether the provider reports a window as still usable or used up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitStatus {
    Ok,
    RateLimited,
    Unknown,
}

/// One usage window reported by a provider's quota endpoint.
///
/// `used_percent`/`remaining_percent` drive the bar: a `None` pair means the
/// window has no fill to draw (an uncapped LiteLLM budget). `amount_used` and
/// `amount_limit` carry exact decimal strings when the provider reports its
/// spend in currency; they are `None` for percentage-only routes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LimitWindow {
    pub name: String,
    pub unit: LimitUnit,
    pub used_percent: Option<u8>,
    pub remaining_percent: Option<u8>,
    pub amount_used: Option<String>,
    pub amount_limit: Option<String>,
    pub status: LimitStatus,
    pub reset_at: Option<u64>,
    pub fetched_at: u64,
}

/// The state of the active subscription's limits read.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum LimitsView {
    #[default]
    Loading,
    Available {
        windows: Vec<LimitWindow>,
    },
    Unavailable {
        reason: String,
    },
    Failed {
        message: String,
    },
}

/// One limits answer tagged with the opaque request generation it belongs to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LimitsSnapshot {
    pub request_id: u64,
    pub route: Option<String>,
    pub view: LimitsView,
}

/// Latest side-answer update, keyed by the caller's request identity.
pub type SideAnswerSnapshot = Option<SideAnswerUpdate>;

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
    reasoning: SnapshotSender<ReasoningSnapshot>,
    catalog: SnapshotSender<CatalogSnapshot>,
    mcp: SnapshotSender<McpSnapshot>,
    auth: SnapshotSender<AuthSnapshot>,
    chatgpt_login: SnapshotSender<Option<dx_core::Secret>>,
    limits: SnapshotSender<LimitsSnapshot>,
    btw: SnapshotSender<SideAnswerSnapshot>,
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
            reasoning: slot(epoch, ReasoningSnapshot::default()),
            catalog: slot(epoch, CatalogSnapshot::default()),
            mcp: slot(epoch, McpSnapshot::default()),
            auth: slot(epoch, AuthSnapshot::default()),
            chatgpt_login: slot(epoch, None),
            limits: slot(epoch, LimitsSnapshot::default()),
            btw: slot(epoch, None),
            notify: Arc::new(Notify::new()),
            #[cfg(test)]
            wake_observed: Notify::new(),
            refresh: AtomicBool::new(false),
            epoch: AtomicU64::new(epoch),
        }
    }

    pub(crate) fn set_epoch(&self, epoch: u64) {
        self.epoch.store(epoch, Ordering::Release);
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
        self.reasoning
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        self.catalog
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        self.mcp
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        self.auth
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        self.chatgpt_login
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        self.limits
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        self.btw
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
            epoch.fetch_max(frame_epoch, Ordering::Release);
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

    pub(crate) fn subscribe_reasoning(&self) -> watch::Receiver<Versioned<ReasoningSnapshot>> {
        let receiver = Self::subscribe(&self.reasoning, self.epoch.load(Ordering::Acquire));
        self.request_refresh();
        receiver
    }

    pub(crate) fn subscribe_catalog(&self) -> watch::Receiver<Versioned<CatalogSnapshot>> {
        let receiver = Self::subscribe(&self.catalog, self.epoch.load(Ordering::Acquire));
        self.request_refresh();
        receiver
    }

    pub(crate) fn subscribe_mcp(&self) -> watch::Receiver<Versioned<McpSnapshot>> {
        let receiver = Self::subscribe(&self.mcp, self.epoch.load(Ordering::Acquire));
        self.request_refresh();
        receiver
    }

    pub(crate) fn subscribe_auth(&self) -> watch::Receiver<Versioned<AuthSnapshot>> {
        let receiver = Self::subscribe(&self.auth, self.epoch.load(Ordering::Acquire));
        self.request_refresh();
        receiver
    }

    pub(crate) fn subscribe_chatgpt_login(
        &self,
    ) -> watch::Receiver<Versioned<Option<dx_core::Secret>>> {
        Self::subscribe(&self.chatgpt_login, self.epoch.load(Ordering::Acquire))
    }

    pub(crate) fn subscribe_limits(&self) -> watch::Receiver<Versioned<LimitsSnapshot>> {
        Self::subscribe(&self.limits, self.epoch.load(Ordering::Acquire))
    }

    pub(crate) fn subscribe_btw(&self) -> watch::Receiver<Versioned<SideAnswerSnapshot>> {
        Self::subscribe(&self.btw, self.epoch.load(Ordering::Acquire))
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

    pub(crate) fn reasoning_subscribed(&self) -> bool {
        Self::subscribed(&self.reasoning)
    }

    pub(crate) fn publish_reasoning(&self, epoch: u64, value: ReasoningSnapshot, force: bool) {
        Self::publish(&self.reasoning, &self.epoch, epoch, value, force);
    }

    pub(crate) fn publish_catalog(&self, value: CatalogSnapshot) {
        Self::publish(
            &self.catalog,
            &self.epoch,
            self.epoch.load(Ordering::Acquire),
            value,
            true,
        );
    }

    pub(crate) fn publish_mcp(&self, value: McpSnapshot) {
        Self::publish(
            &self.mcp,
            &self.epoch,
            self.epoch.load(Ordering::Acquire),
            value,
            true,
        );
    }

    pub(crate) fn publish_auth(&self, value: AuthSnapshot) {
        Self::publish(
            &self.auth,
            &self.epoch,
            self.epoch.load(Ordering::Acquire),
            value,
            true,
        );
    }

    /// Replace the stored auth snapshot before any receiver subscribes.
    ///
    /// The channel keeps its value when nobody is listening, so a frontend
    /// that subscribes immediately after open reads the composed session's
    /// actual credential state instead of the default placeholder.
    pub(crate) fn seed_auth(&self, value: AuthSnapshot) {
        let guard = self
            .auth
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if let Some(sender) = guard.as_ref() {
            sender.send_replace(initial(self.current_epoch(), value));
        }
    }

    pub(crate) fn publish_chatgpt_login(&self, value: Option<dx_core::Secret>) {
        Self::publish(
            &self.chatgpt_login,
            &self.epoch,
            self.epoch.load(Ordering::Acquire),
            value,
            true,
        );
    }

    pub(crate) fn current_epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    pub(crate) fn publish_limits(&self, epoch: u64, value: LimitsSnapshot) {
        if epoch != self.current_epoch() {
            return;
        }
        Self::publish(&self.limits, &self.epoch, epoch, value, true);
    }

    pub(crate) fn publish_btw(&self, value: SideAnswerSnapshot) {
        Self::publish(
            &self.btw,
            &self.epoch,
            self.epoch.load(Ordering::Acquire),
            value,
            true,
        );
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
