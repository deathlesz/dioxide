//! One bounded, ordered stream for a session's agent events and transitions.
//!
//! Capacity is reserved before a sequence number is assigned and the record is
//! committed under the same short lock, so cancellation can never strand a
//! number and controls cannot overtake the agent events around them.

use std::collections::{HashMap, VecDeque};
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use dx_core::error::ProviderFailure;
use dx_core::event::{
    AgentEvent, EventEmitter, EventIdentity, EventSink, HistoryRole, OccurrenceId, ScopedCallId,
    SkillInvocation,
};
use dx_core::policy::Mode;
use dx_core::subagent::ChildStatus;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;
use tokio_util::sync::CancellationToken;

/// How many records may wait in the production session stream.
pub const STREAM_CAPACITY: usize = 256;

/// The identity of one turn in a session's lifetime.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TurnId(u64);

impl TurnId {
    pub fn new(value: u64) -> Self {
        Self(value)
    }

    pub fn value(self) -> u64 {
        self.0
    }
}

/// Which producer published an agent event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Origin {
    Root,
    Member { agent: Arc<str> },
}

/// The provider failure paired with an error event, never serialized into it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProviderFailureMetadata {
    route: &'static str,
    category: ProviderFailure,
}

impl ProviderFailureMetadata {
    fn new(route: &'static str, category: ProviderFailure) -> Self {
        Self { route, category }
    }

    pub fn route(&self) -> &'static str {
        self.route
    }

    pub fn category(&self) -> ProviderFailure {
        self.category
    }
}

/// A neutral session transition that shares the agent event order.
///
/// Display-only terminal messages and request replies stay outside this type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionTransition {
    SessionChanged {
        session_id: String,
    },
    HistoryRestored {
        entries: Vec<dx_core::event::HistoryEntry>,
    },
    Rewound {
        entries: Vec<dx_core::event::HistoryEntry>,
        prompt: String,
    },
    ModeChanged {
        mode: Mode,
    },
    /// A user-initiated mode switch, with the mode it left for the divider.
    ModelChanged {
        model: String,
        supports_reasoning: Option<bool>,
    },
    ReasoningEffortChanged {
        effort: dx_core::provider::ReasoningEffort,
    },
    QueueUpdated {
        items: Vec<String>,
        paused: bool,
    },
    SkillLoaded {
        invocation: SkillInvocation,
        occurrence: OccurrenceId,
        content: String,
        truncated: bool,
    },
    AttachmentAdded {
        id: String,
        path: String,
        media_type: String,
        width: u32,
        height: u32,
        bytes: u64,
    },
    AttachmentRemoved {
        path: String,
    },
    PendingInputRetracted {
        steering: Vec<String>,
        follow_ups: Vec<String>,
    },
    MemberMessage {
        target: String,
        text: String,
    },
    SwarmCard {
        name: String,
        task: String,
    },
    SwarmSnapshot {
        view: super::requests::SwarmView,
    },
    ProcessProgress {
        process_id: String,
        chunk: String,
        truncated: bool,
        reset: bool,
    },
    /// Running process rows in the session's current process table.
    Processes {
        processes: Vec<dx_tools::ProcessSnapshot>,
    },
}

/// What one ordered record carries.
#[derive(Debug, Clone, PartialEq)]
pub enum EventKind {
    Agent {
        event: Box<AgentEvent>,
        origin: Origin,
        failure: Option<ProviderFailureMetadata>,
    },
    Transition(SessionTransition),
}

/// One record in a session's ordered stream.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionEvent {
    pub seq: u64,
    pub epoch: u64,
    pub turn: Option<TurnId>,
    pub kind: EventKind,
    /// Occurrence identity the producer stamped on a live agent event.
    pub identity: Option<EventIdentity>,
}

/// Per-view producer state assigning stable occurrence identities.
#[derive(Default)]
struct ViewTracker {
    current_turn: u64,
    ordinals: HashMap<(u64, HistoryRole), u64>,
    nested_ordinals: HashMap<(String, u64), u64>,
    reasoning: Option<IdentityBlock>,
    text: Option<IdentityBlock>,
    active_top: HashMap<String, VecDeque<ScopedCallId>>,
    active_nested: HashMap<(String, u64, String), VecDeque<ScopedCallId>>,
    progress_bytes: HashMap<ScopedCallId, u64>,
}

struct IdentityBlock {
    occurrence: OccurrenceId,
    offset: u64,
}

#[derive(Default)]
struct ViewTrackers {
    root: ViewTracker,
    members: HashMap<Arc<str>, ViewTracker>,
}

impl ViewTrackers {
    fn root_mut(&mut self) -> &mut ViewTracker {
        &mut self.root
    }

    fn member_mut(&mut self, agent: &str) -> &mut ViewTracker {
        if !self.members.contains_key(agent) {
            self.members
                .insert(Arc::<str>::from(agent), ViewTracker::default());
        }
        self.members
            .get_mut(agent)
            .expect("member tracker was inserted")
    }

    fn observe(&mut self, origin: &Origin, event: &AgentEvent) -> EventIdentity {
        match origin {
            Origin::Root => self.root_mut().observe(event),
            Origin::Member { agent } => self.member_mut(agent.as_ref()).observe(event),
        }
    }

    fn observe_transition(&mut self, origin: &Origin, transition: &SessionTransition) {
        match origin {
            Origin::Root => self.root_mut().observe_transition(transition),
            Origin::Member { agent } => self
                .member_mut(agent.as_ref())
                .observe_transition(transition),
        }
    }
}

fn forgets_member(event: &AgentEvent) -> Option<&str> {
    match event {
        AgentEvent::AgentFinished { agent, status, .. }
        | AgentEvent::MemberState { agent, status, .. }
            if matches!(status, ChildStatus::Failed | ChildStatus::Removed) =>
        {
            Some(agent)
        }
        AgentEvent::MemberRemoved { agent } => Some(agent),
        _ => None,
    }
}

impl ViewTracker {
    fn next_ordinal(&mut self, role: HistoryRole) -> OccurrenceId {
        let ordinal = self.ordinals.entry((self.current_turn, role)).or_insert(0);
        *ordinal += 1;

        OccurrenceId::new(self.current_turn, role, *ordinal)
    }

    /// Record one durable skill occurrence published as a control transition
    /// so a later live queued skill does not reuse its ordinal.
    fn record_skill_occurrence(&mut self, occurrence: OccurrenceId) {
        if occurrence.role != HistoryRole::Skill {
            return;
        }
        let ordinal = self
            .ordinals
            .entry((occurrence.turn, HistoryRole::Skill))
            .or_insert(0);
        *ordinal = (*ordinal).max(occurrence.ordinal);
    }

    /// Replace durable skill ordinals from a restored or rewound transcript.
    fn replace_skill_occurrences(&mut self, occurrences: impl Iterator<Item = OccurrenceId>) {
        self.ordinals
            .retain(|(_, role), _| *role != HistoryRole::Skill);
        for occurrence in occurrences {
            self.record_skill_occurrence(occurrence);
        }
    }

    /// Observe durable skill occurrences carried by a session transition.
    fn observe_transition(&mut self, transition: &SessionTransition) {
        match transition {
            SessionTransition::SkillLoaded { occurrence, .. } => {
                self.record_skill_occurrence(*occurrence);
            }
            SessionTransition::HistoryRestored { entries }
            | SessionTransition::Rewound { entries, .. } => {
                self.replace_skill_occurrences(
                    entries
                        .iter()
                        .filter(|entry| entry.role == HistoryRole::Skill)
                        .map(|entry| entry.identity.occurrence),
                );
            }
            _ => {}
        }
    }

    fn close_reasoning(&mut self) {
        self.reasoning = None;
    }

    fn close_blocks(&mut self) {
        self.reasoning = None;
        self.text = None;
    }

    fn find_parent(&self, parent: &str) -> Option<ScopedCallId> {
        self.active_top
            .iter()
            .filter(|(id, _)| id.as_str() == parent)
            .flat_map(|(_, calls)| calls.iter())
            .last()
            .cloned()
    }

    fn next_nested(
        &mut self,
        parent_call_id: &str,
        parent_occurrence: u64,
        call_id: &str,
    ) -> ScopedCallId {
        let ordinal = self
            .nested_ordinals
            .entry((parent_call_id.to_owned(), parent_occurrence))
            .or_insert(0);
        *ordinal += 1;

        ScopedCallId::nested(
            self.current_turn,
            parent_call_id,
            parent_occurrence,
            call_id,
            *ordinal,
        )
    }

    fn find_nested(&self, call_id: &str) -> Option<ScopedCallId> {
        self.active_nested
            .iter()
            .filter(|((_, _, id), _)| id == call_id)
            .flat_map(|(_, calls)| calls.iter())
            .last()
            .cloned()
    }

    fn finish_nested_parent(&mut self, parent_call_id: &str, parent_occurrence: u64) {
        self.nested_ordinals.retain(|(id, occurrence), _| {
            !(id == parent_call_id && (*occurrence == parent_occurrence || *occurrence == 0))
        });
    }

    fn observe(&mut self, event: &AgentEvent) -> EventIdentity {
        match event {
            AgentEvent::TurnStarted { turn } => {
                self.current_turn = *turn;
                self.close_blocks();
                self.active_top.clear();
                self.active_nested.clear();
                self.nested_ordinals.clear();
                self.progress_bytes.clear();

                EventIdentity::default()
            }
            AgentEvent::TurnFinished { .. } => {
                self.close_blocks();
                self.current_turn = 0;
                self.active_top.clear();
                self.active_nested.clear();
                self.nested_ordinals.clear();
                self.progress_bytes.clear();

                EventIdentity::default()
            }
            AgentEvent::ReasoningDelta { text } => {
                if text.is_empty() {
                    return match &mut self.reasoning {
                        Some(block) => EventIdentity {
                            occurrence: Some(block.occurrence),
                            byte_span: Some((block.offset, block.offset)),
                            call: None,
                        },
                        None => EventIdentity::default(),
                    };
                }

                if self.reasoning.is_none() {
                    let occurrence = self.next_ordinal(HistoryRole::Reasoning);
                    self.reasoning = Some(IdentityBlock {
                        occurrence,
                        offset: 0,
                    });
                }
                let block = self.reasoning.as_mut().expect("reasoning block");
                let start = block.offset;
                let end = start.saturating_add(text.len() as u64);
                block.offset = end;

                EventIdentity {
                    occurrence: Some(block.occurrence),
                    byte_span: Some((start, end)),
                    call: None,
                }
            }
            AgentEvent::TextDelta { text } => {
                self.close_reasoning();

                if text.is_empty() {
                    return match &mut self.text {
                        Some(block) => EventIdentity {
                            occurrence: Some(block.occurrence),
                            byte_span: Some((block.offset, block.offset)),
                            call: None,
                        },
                        None => EventIdentity::default(),
                    };
                }

                if self.text.is_none() {
                    let occurrence = self.next_ordinal(HistoryRole::Assistant);
                    self.text = Some(IdentityBlock {
                        occurrence,
                        offset: 0,
                    });
                }
                let block = self.text.as_mut().expect("text block");
                let start = block.offset;
                let end = start.saturating_add(text.len() as u64);
                block.offset = end;

                EventIdentity {
                    occurrence: Some(block.occurrence),
                    byte_span: Some((start, end)),
                    call: None,
                }
            }
            AgentEvent::TextCompleted { .. } => {
                self.close_reasoning();
                let occurrence = self
                    .text
                    .take()
                    .map(|block| block.occurrence)
                    .unwrap_or_else(|| self.next_ordinal(HistoryRole::Assistant));

                EventIdentity {
                    occurrence: Some(occurrence),
                    byte_span: None,
                    call: None,
                }
            }
            AgentEvent::ToolCallStarted {
                call_id,
                parent_call_id: None,
                ..
            } => {
                self.close_blocks();
                let occurrence = self.next_ordinal(HistoryRole::Tool);
                let scoped =
                    ScopedCallId::top_level(self.current_turn, call_id.clone(), occurrence.ordinal);
                self.active_top
                    .entry(call_id.clone())
                    .or_default()
                    .push_back(scoped.clone());

                EventIdentity {
                    occurrence: Some(occurrence),
                    byte_span: None,
                    call: Some(scoped),
                }
            }
            AgentEvent::ToolCallStarted {
                call_id,
                parent_call_id: Some(parent),
                ..
            } => {
                self.close_blocks();
                let (parent_occurrence, scoped) = match self.find_parent(parent) {
                    Some(parent_scope) => {
                        let nested = self.next_nested(parent, parent_scope.occurrence, call_id);

                        (parent_scope.occurrence, nested)
                    }
                    None => (0, self.next_nested(parent, 0, call_id)),
                };
                self.active_nested
                    .entry((parent.clone(), parent_occurrence, call_id.clone()))
                    .or_default()
                    .push_back(scoped.clone());

                EventIdentity {
                    occurrence: None,
                    byte_span: None,
                    call: Some(scoped),
                }
            }
            AgentEvent::ToolProgress { call_id, chunk, .. } => {
                let scoped = self
                    .active_top
                    .get(call_id)
                    .and_then(|calls| calls.front())
                    .cloned()
                    .or_else(|| self.find_nested(call_id));
                let Some(scoped) = scoped else {
                    return EventIdentity::default();
                };
                let start = *self.progress_bytes.get(&scoped).unwrap_or(&0);
                let end = start.saturating_add(chunk.len() as u64);
                self.progress_bytes.insert(scoped.clone(), end);
                let occurrence = (scoped.parent_call_id.is_none())
                    .then(|| OccurrenceId::new(scoped.turn, HistoryRole::Tool, scoped.occurrence));

                EventIdentity {
                    occurrence,
                    byte_span: Some((start, end)),
                    call: Some(scoped),
                }
            }
            AgentEvent::ToolResult {
                call_id,
                parent_call_id: None,
                ..
            } => {
                self.close_blocks();
                let scoped = self
                    .active_top
                    .get_mut(call_id)
                    .and_then(VecDeque::pop_front)
                    .unwrap_or_else(|| {
                        let occurrence = self.next_ordinal(HistoryRole::Tool);

                        ScopedCallId::top_level(
                            self.current_turn,
                            call_id.clone(),
                            occurrence.ordinal,
                        )
                    });
                let occurrence =
                    OccurrenceId::new(scoped.turn, HistoryRole::Tool, scoped.occurrence);
                self.progress_bytes.remove(&scoped);
                self.finish_nested_parent(call_id, scoped.occurrence);

                EventIdentity {
                    occurrence: Some(occurrence),
                    byte_span: None,
                    call: Some(scoped),
                }
            }
            AgentEvent::ToolResult {
                call_id,
                parent_call_id: Some(parent),
                ..
            } => {
                self.close_blocks();
                let parent_scope = self.find_parent(parent);
                let parent_occurrence = parent_scope
                    .as_ref()
                    .map(|scope| scope.occurrence)
                    .unwrap_or(0);
                let key = (parent.clone(), parent_occurrence, call_id.clone());
                let scoped = self
                    .active_nested
                    .get_mut(&key)
                    .and_then(VecDeque::pop_front)
                    .unwrap_or_else(|| self.next_nested(parent, parent_occurrence, call_id));
                self.progress_bytes.remove(&scoped);
                self.finish_nested_parent(call_id, 0);

                EventIdentity {
                    occurrence: None,
                    byte_span: None,
                    call: Some(scoped),
                }
            }
            AgentEvent::UserMessage {
                text,
                source,
                skill,
                ..
            } => {
                self.close_blocks();
                let role = message_role(text, *source, skill.as_ref());
                let occurrence = self.next_ordinal(role);

                EventIdentity {
                    occurrence: Some(occurrence),
                    byte_span: None,
                    call: None,
                }
            }
            AgentEvent::Error { .. } | AgentEvent::MemberFailure { .. } => {
                self.close_blocks();

                EventIdentity::default()
            }
            _ => EventIdentity::default(),
        }
    }
}

fn message_role(
    text: &str,
    source: dx_core::event::UserMessageSource,
    skill: Option<&SkillInvocation>,
) -> HistoryRole {
    if skill.is_some() {
        HistoryRole::Skill
    } else if source == dx_core::event::UserMessageSource::Swarm {
        HistoryRole::Swarm
    } else if dx_core::notice::is_notice(text) {
        HistoryRole::Info
    } else if source == dx_core::event::UserMessageSource::Delivered {
        HistoryRole::Message
    } else {
        HistoryRole::User
    }
}

struct Stream {
    sender: mpsc::Sender<SessionEvent>,
    /// Serializes identity observation, sequence assignment, epoch capture and
    /// publication so concurrent publishers cannot invert any of them. Lock
    /// order is publication -> identities -> next_seq.
    publish_lock: Mutex<()>,
    next_seq: Mutex<u64>,
    identities: Mutex<HashMap<u64, ViewTrackers>>,
    /// Members currently waiting for stream capacity, for actor-level
    /// backpressure tests. Never touched in production builds.
    #[cfg(test)]
    member_waiting: Arc<AtomicUsize>,
}

#[cfg(test)]
struct MemberWaitGuard(Arc<AtomicUsize>);

#[cfg(test)]
impl MemberWaitGuard {
    fn new(counter: Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(counter)
    }
}

#[cfg(test)]
impl Drop for MemberWaitGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Where a publisher's immutable epoch comes from.
///
/// The base publisher shares one epoch cell with its clones so a successful
/// session switch can advance the epoch for background session emitters too;
/// publishers created by `scoped`, `turn`, or `member` carry a fixed epoch.
#[derive(Clone)]
enum EpochSource {
    Fixed(u64),
    Shared(Arc<AtomicU64>),
}

impl EpochSource {
    fn get(&self) -> u64 {
        match self {
            Self::Fixed(epoch) => *epoch,
            Self::Shared(epoch) => epoch.load(Ordering::SeqCst),
        }
    }
}

/// The bounded publisher behind one scope of a session stream.
///
/// Cloning shares the sender and sequence lock while the epoch, optional turn
/// ID, and origin remain immutable metadata for that emitter. The base
/// publisher shares an epoch cell so a session switch advances every inherited
/// background metadata together.
#[derive(Clone)]
pub(crate) struct Publisher {
    stream: Arc<Stream>,
    epoch: EpochSource,
    turn: Option<TurnId>,
    origin: Origin,
}

impl std::fmt::Debug for Publisher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Publisher")
            .field("epoch", &self.epoch.get())
            .field("turn", &self.turn)
            .field("origin", &self.origin)
            .finish_non_exhaustive()
    }
}

impl Publisher {
    /// Open a bounded stream with an explicit capacity.
    ///
    /// # Panics
    ///
    /// Panics when `capacity` is zero, like [`mpsc::channel`].
    pub fn open(capacity: usize) -> (Self, mpsc::Receiver<SessionEvent>) {
        let (sender, receiver) = mpsc::channel(capacity);

        (
            Self {
                stream: Arc::new(Stream {
                    sender,
                    publish_lock: Mutex::new(()),
                    next_seq: Mutex::new(1),
                    identities: Mutex::new(HashMap::new()),
                    #[cfg(test)]
                    member_waiting: Arc::new(AtomicUsize::new(0)),
                }),
                epoch: EpochSource::Shared(Arc::new(AtomicU64::new(1))),
                turn: None,
                origin: Origin::Root,
            },
            receiver,
        )
    }

    /// The epoch this publisher stamps on its records.
    pub fn epoch(&self) -> u64 {
        self.epoch.get()
    }

    #[cfg(test)]
    pub(crate) fn member_waiting_counter(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.stream.member_waiting)
    }

    /// Advance the shared epoch once after a successful session switch.
    ///
    /// A fixed publisher is unaffected; the base session publisher is shared
    /// and returns the new epoch.
    pub fn advance_epoch(&self) -> u64 {
        match &self.epoch {
            EpochSource::Fixed(epoch) => *epoch,
            EpochSource::Shared(epoch) => {
                let _publish = self
                    .stream
                    .publish_lock
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());

                let epoch = epoch.fetch_add(1, Ordering::SeqCst) + 1;
                let mut identities = self
                    .stream
                    .identities
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                identities.retain(|tracker_epoch, _| *tracker_epoch == epoch);
                epoch
            }
        }
    }

    /// A publisher over the same stream with immutable scope metadata.
    pub fn scoped(&self, epoch: u64, turn: Option<TurnId>, origin: Origin) -> Self {
        Self {
            stream: Arc::clone(&self.stream),
            epoch: EpochSource::Fixed(epoch),
            turn,
            origin,
        }
    }

    /// A publisher for one turn, rooted in the session's origin.
    pub fn turn(&self, epoch: u64, turn: TurnId) -> Self {
        self.scoped(epoch, Some(turn), Origin::Root)
    }

    /// A publisher for one member's output over the same stream.
    pub fn member(&self, epoch: u64, agent: impl Into<Arc<str>>) -> Self {
        self.scoped(
            epoch,
            None,
            Origin::Member {
                agent: agent.into(),
            },
        )
    }

    /// A publisher for one member's output at this publisher's current epoch.
    pub fn member_for(&self, agent: impl Into<Arc<str>>) -> Self {
        let epoch = self.epoch.get();

        self.member(epoch, agent)
    }

    /// Seed one member scope's durable skill ordinals from restored history,
    /// so a later live skill event continues after the journaled occurrences
    /// instead of reusing one the view already applied.
    pub(crate) fn record_member_skill_occurrences(
        &self,
        epoch: u64,
        agent: &str,
        occurrences: impl IntoIterator<Item = OccurrenceId>,
    ) {
        let _publish = self
            .stream
            .publish_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let mut identities = self
            .stream
            .identities
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let tracker = identities.entry(epoch).or_default().member_mut(agent);

        for occurrence in occurrences {
            tracker.record_skill_occurrence(occurrence);
        }
    }

    /// Build an emitter scoped to `cancel` over this publisher.
    pub fn emitter(&self, cancel: CancellationToken) -> EventEmitter {
        EventEmitter::from_sink(Arc::new(self.clone()), cancel)
    }

    /// Publish a neutral session transition in the same stream as agent events.
    pub async fn publish_transition(
        &self,
        transition: SessionTransition,
        cancel: &CancellationToken,
    ) -> bool {
        self.send_record(EventKind::Transition(transition), cancel)
            .await
    }

    /// Publish an actor-prepared agent event in this publisher's scope.
    pub async fn publish_agent(&self, event: AgentEvent, cancel: &CancellationToken) -> bool {
        self.send_record(
            EventKind::Agent {
                event: Box::new(event),
                origin: self.origin.clone(),
                failure: None,
            },
            cancel,
        )
        .await
    }

    fn observe_event(&self, epoch: u64, event: &AgentEvent, origin: &Origin) -> EventIdentity {
        let mut event = event;
        while let AgentEvent::AgentEvent { event: inner, .. } = event {
            event = inner;
        }
        let mut identities = self
            .stream
            .identities
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let identity = identities.entry(epoch).or_default().observe(origin, event);
        if let Some(agent) = forgets_member(event) {
            for trackers in identities.values_mut() {
                trackers.members.remove(agent);
            }
        }
        identity
    }

    fn observe_transition(&self, epoch: u64, transition: &SessionTransition, origin: &Origin) {
        let mut identities = self
            .stream
            .identities
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        identities
            .entry(epoch)
            .or_default()
            .observe_transition(origin, transition);
    }

    async fn send_record(&self, kind: EventKind, cancel: &CancellationToken) -> bool {
        // The actor's pause announcement is the one member-pause record for a
        // cancellation; a paused member's own late state report must not
        // duplicate it on a healthy stream.
        let duplicate_member_pause = matches!(self.origin, Origin::Member { .. })
            && matches!(
                &kind,
                EventKind::Agent { event, .. }
                    if matches!(
                        event.as_ref(),
                        AgentEvent::MemberState {
                            status: dx_core::subagent::ChildStatus::Paused,
                            ..
                        }
                    )
            );
        if duplicate_member_pause && cancel.is_cancelled() {
            return false;
        }

        // Cancellation interrupts a blocked reservation, but an immediately
        // available slot still carries an event produced while the turn
        // settles, such as a cancelled tool result or final turn boundary.
        let permit = match self.stream.sender.try_reserve() {
            Ok(permit) => permit,
            Err(TrySendError::Closed(())) => return false,
            Err(TrySendError::Full(())) => {
                #[cfg(test)]
                let _member_wait = matches!(self.origin, Origin::Member { .. })
                    .then(|| MemberWaitGuard::new(Arc::clone(&self.stream.member_waiting)));
                tokio::select! {
                    biased;
                    () = cancel.cancelled() => return false,
                    permit = self.stream.sender.reserve() => match permit {
                        Ok(permit) => permit,
                        Err(_) => return false,
                    },
                }
            }
        };

        let publish = self
            .stream
            .publish_lock
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let epoch = self.epoch.get();
        let identity = match &kind {
            EventKind::Agent { event, origin, .. } => {
                Some(self.observe_event(epoch, event, origin))
            }
            EventKind::Transition(transition) => {
                self.observe_transition(epoch, transition, &self.origin);
                None
            }
        };
        let seq = {
            let mut next = self
                .stream
                .next_seq
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let seq = *next;
            *next += 1;
            seq
        };

        permit.send(SessionEvent {
            seq,
            epoch,
            turn: self.turn,
            kind,
            identity,
        });
        drop(publish);
        true
    }
}

#[async_trait]
impl EventSink for Publisher {
    async fn publish(
        &self,
        event: AgentEvent,
        failure: Option<(&'static str, ProviderFailure)>,
        cancel: &CancellationToken,
    ) -> bool {
        let kind = EventKind::Agent {
            event: Box::new(event),
            origin: self.origin.clone(),
            failure: failure.map(|(route, category)| ProviderFailureMetadata::new(route, category)),
        };

        self.send_record(kind, cancel).await
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use dx_core::provider::ReasoningEffort;
    use dx_core::subagent::{
        AgentId, AgentLimits, AgentRegistry, Isolation, MemberCommand, MemberHandle,
        MemberLauncher, SpawnRequest,
    };
    use dx_core::usage::{Decimal, Usage};
    use dx_core::{
        Agent, AgentConfig, AgentError, AgentJournal, CompactionRecord, Conversation, FinishReason,
        JournalError, Message, Mode, ModelAttempt, ModelInfo, Policy, Provider, ProviderError,
        ProviderEvent, ProviderRequest, ProviderStream, ToolCall, ToolContext, ToolRegistry,
        ToolResult, ToolStatus, UsageRecord,
    };
    use dx_tools::BashTool;
    use futures_util::StreamExt;
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn ordered_controls() {
        let (publisher, mut receiver) = Publisher::open(1);
        let turn = TurnId::new(7);
        let root = publisher.turn(4, turn);
        let cancel = CancellationToken::new();
        let emitter = root.emitter(cancel.clone());

        let first = AgentEvent::TurnStarted { turn: 1 };
        assert!(
            emitter.send(first.clone()).await,
            "the agent event takes the slot"
        );

        let interrupted_cancel = CancellationToken::new();
        let mut interrupted = Box::pin(root.publish_transition(
            SessionTransition::SessionChanged {
                session_id: "ses_late".to_owned(),
            },
            &interrupted_cancel,
        ));
        assert!(
            matches!(
                futures_util::poll!(interrupted.as_mut()),
                std::task::Poll::Pending
            ),
            "a full stream blocks the transition reservation"
        );
        interrupted_cancel.cancel();
        assert!(matches!(
            futures_util::poll!(interrupted.as_mut()),
            std::task::Poll::Ready(false)
        ));

        let first_record = receiver.recv().await.expect("first record");
        assert_eq!(first_record.seq, 1);
        assert_eq!(first_record.epoch, 4);
        assert_eq!(first_record.turn, Some(turn));
        assert!(matches!(
            &first_record.kind,
            EventKind::Agent {
                event,
                origin: Origin::Root,
                failure: None
            } if **event == first
        ));

        let session_changed = SessionTransition::SessionChanged {
            session_id: "ses_next".to_owned(),
        };
        assert!(
            root.publish_transition(session_changed.clone(), &cancel)
                .await
        );
        let transition = receiver.recv().await.expect("transition record");
        assert_eq!(
            transition.seq, 2,
            "an interrupted reserve consumes no sequence number"
        );
        assert_eq!(transition.epoch, 4);
        assert_eq!(transition.turn, Some(turn));
        assert_eq!(transition.kind, EventKind::Transition(session_changed));

        let last = AgentEvent::TurnFinished {
            turn: 1,
            reason: dx_core::agent::TurnFinishReason::Stop,
        };
        assert!(emitter.send(last.clone()).await);
        let second_record = receiver.recv().await.expect("last record");
        assert_eq!(second_record.seq, 3);
        assert!(matches!(
            &second_record.kind,
            EventKind::Agent {
                event,
                origin: Origin::Root,
                failure: None
            } if **event == last
        ));
    }

    #[tokio::test]
    async fn cancellation_keeps_final_events_when_the_stream_has_capacity() {
        let (publisher, mut receiver) = Publisher::open(4);
        let turn = TurnId::new(3);
        let scoped = publisher.turn(2, turn);
        let cancel = CancellationToken::new();
        let emitter = scoped.emitter(cancel.clone());
        cancel.cancel();

        let cancelled_tool = AgentEvent::ToolResult {
            call_id: "call-1".to_owned(),
            parent_call_id: None,
            nested_arguments: None,
            tool: "bash".to_owned(),
            status: ToolStatus::Indeterminate,
            content: "cancelled while running".to_owned(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        };
        let finished = AgentEvent::TurnFinished {
            turn: 1,
            reason: dx_core::agent::TurnFinishReason::Cancelled,
        };
        assert!(
            emitter.send(cancelled_tool.clone()).await,
            "an available slot still carries the cancelled tool settlement"
        );
        assert!(
            emitter.send(finished.clone()).await,
            "an available slot still carries the turn boundary"
        );

        let first = receiver.recv().await.expect("tool result record");
        assert!(matches!(
            first.kind,
            EventKind::Agent { event, .. } if *event == cancelled_tool
        ));
        let second = receiver.recv().await.expect("finished record");
        assert!(matches!(
            second.kind,
            EventKind::Agent { event, .. } if *event == finished
        ));
        assert!(
            receiver.try_recv().is_err(),
            "a cancelled turn carries no synthetic error record"
        );
    }

    #[tokio::test]
    async fn cancellation_suppresses_a_members_late_pause_announcement() {
        let (publisher, mut receiver) = Publisher::open(4);
        let cancel = CancellationToken::new();
        let emitter = publisher.member(2, "a1").emitter(cancel.clone());
        cancel.cancel();

        assert!(
            !emitter
                .send(AgentEvent::MemberState {
                    agent: "a1".to_owned(),
                    name: None,
                    status: dx_core::subagent::ChildStatus::Paused,
                    queued: false,
                })
                .await,
            "the actor's pause cursor is the member's only pause announcement"
        );
        assert!(
            receiver.try_recv().is_err(),
            "no suppressed event consumes stream capacity"
        );
    }

    #[tokio::test]
    async fn member_output_is_distinguished_from_root_completion() {
        let (publisher, mut receiver) = Publisher::open(2);
        let cancel = CancellationToken::new();
        let root = publisher.turn(3, TurnId::new(1));
        let member = publisher.member(3, "a1");
        let completion = AgentEvent::TurnFinished {
            turn: 1,
            reason: dx_core::agent::TurnFinishReason::Stop,
        };
        let progress = AgentEvent::ToolProgress {
            call_id: "call-1".to_owned(),
            chunk: "working".to_owned(),
            truncated: false,
        };

        assert!(root.emitter(cancel.clone()).send(completion.clone()).await);
        assert!(member.emitter(cancel.clone()).send(progress.clone()).await);

        let first = receiver.recv().await.expect("root record");
        let second = receiver.recv().await.expect("member record");

        assert_eq!(first.seq, 1);
        assert_eq!(second.seq, 2);
        assert_eq!(first.epoch, 3);
        assert_eq!(second.epoch, 3);
        assert_eq!(first.turn, Some(TurnId::new(1)));
        assert_eq!(second.turn, None);
        assert!(matches!(
            first.kind,
            EventKind::Agent {
                event,
                origin: Origin::Root,
                failure: None
            } if *event == completion
        ));
        assert!(matches!(
            &second.kind,
            EventKind::Agent {
                event,
                origin: Origin::Member { agent },
                failure: None
            } if **event == progress && agent.as_ref() == "a1"
        ));
    }

    struct ScriptedProvider {
        steps: Mutex<VecDeque<Vec<ProviderEvent>>>,
    }

    impl ScriptedProvider {
        fn new(steps: Vec<Vec<ProviderEvent>>) -> Self {
            Self {
                steps: Mutex::new(steps.into()),
            }
        }
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            let step = self
                .steps
                .lock()
                .expect("script lock")
                .pop_front()
                .unwrap_or_default();

            Box::pin(futures_util::stream::iter(step.into_iter().map(Ok)))
        }
    }

    #[derive(Default)]
    struct RecordingJournal {
        results: Mutex<Vec<ToolResult>>,
    }

    #[async_trait]
    impl AgentJournal for RecordingJournal {
        async fn record_message(&self, _message: &Message) -> Result<(), JournalError> {
            Ok(())
        }

        async fn record_model_attempt(&self, _attempt: &ModelAttempt) -> Result<(), JournalError> {
            Ok(())
        }

        async fn record_dispatch(&self, _call: &ToolCall) -> Result<(), JournalError> {
            Ok(())
        }

        async fn record_tool_result(&self, result: &ToolResult) -> Result<(), JournalError> {
            self.results
                .lock()
                .expect("result log")
                .push(result.clone());
            Ok(())
        }

        async fn record_usage(
            &self,
            _usage: &UsageRecord,
        ) -> Result<Vec<AgentEvent>, JournalError> {
            Ok(Vec::new())
        }

        async fn record_compaction(&self, _record: &CompactionRecord) -> Result<(), JournalError> {
            Ok(())
        }

        async fn sync(&self) -> Result<(), JournalError> {
            Ok(())
        }
    }

    fn shell_agent(
        provider: ScriptedProvider,
        processes: Arc<dx_tools::ManagedProcesses>,
        dir: &Path,
        journal: Arc<RecordingJournal>,
    ) -> Agent {
        let mut registry = ToolRegistry::new();
        registry.register(BashTool::new(processes));

        let mut context = ToolContext::new(dir.to_path_buf(), dir.to_path_buf());
        context.mode = Mode::Coding;
        context.default_timeout = Duration::from_secs(10);
        context.max_output_bytes = 4096;

        let mut agent = Agent::new(
            Arc::new(provider),
            Arc::new(registry),
            Policy::new(Mode::Coding),
            AgentConfig::new("test/model", "you are a test agent"),
            context,
        );
        agent.set_journal(journal);

        agent
    }

    fn tool_step(command: &str) -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::ToolCallComplete(ToolCall::new(
                "call-1",
                "bash",
                json!({ "command": command }),
            )),
            ProviderEvent::Finished(FinishReason::ToolCalls),
        ]
    }

    fn finished_step() -> Vec<ProviderEvent> {
        vec![
            ProviderEvent::TextDelta("done".to_owned()),
            ProviderEvent::Finished(FinishReason::Stop),
        ]
    }

    async fn observed_or_turn<T, F>(
        observed: &mut mpsc::UnboundedReceiver<T>,
        run: std::pin::Pin<&mut F>,
        what: &str,
    ) -> T
    where
        F: std::future::Future,
        F::Output: std::fmt::Debug,
    {
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                item = observed.recv() => item.expect("the observer is open"),
                result = run => panic!("the turn ended before {what}: {result:?}"),
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"))
    }

    fn journal_results(journal: &RecordingJournal) -> Vec<ToolResult> {
        journal.results.lock().expect("result log").clone()
    }

    struct ProgressBarrierSink {
        inner: Publisher,
        entered: tokio::sync::mpsc::UnboundedSender<String>,
        completed: tokio::sync::mpsc::UnboundedSender<String>,
    }

    #[async_trait]
    impl EventSink for ProgressBarrierSink {
        async fn publish(
            &self,
            event: AgentEvent,
            failure: Option<(&'static str, ProviderFailure)>,
            cancel: &CancellationToken,
        ) -> bool {
            let chunk = match &event {
                AgentEvent::ToolProgress { chunk, .. } => Some(chunk.clone()),
                _ => None,
            };

            if let Some(chunk) = &chunk {
                let _ = self.entered.send(chunk.clone());
            }

            let published = self.inner.publish(event, failure, cancel).await;

            if published && let Some(chunk) = chunk {
                let _ = self.completed.send(chunk);
            }

            published
        }
    }

    #[tokio::test]
    async fn shell_progress_waits_for_capacity_and_keeps_split_utf8_through_result() {
        let dir = tempfile::tempdir().expect("temp dir");
        let resume = dir.path().join("resume");
        let finish = dir.path().join("finish");
        let processes = Arc::new(dx_tools::ManagedProcesses::new(4096));
        let journal = Arc::new(RecordingJournal::default());
        let (publisher, mut receiver) = Publisher::open(4);
        let cancel = CancellationToken::new();
        let (entered_tx, mut entered) = mpsc::unbounded_channel();
        let (completed_tx, mut completed) = mpsc::unbounded_channel();
        let probe = Arc::new(ProgressBarrierSink {
            inner: publisher.turn(5, TurnId::new(11)),
            entered: entered_tx,
            completed: completed_tx,
        });
        let emitter = EventEmitter::from_sink(probe, cancel.clone());
        let command = format!(
            "printf 'before\\342'; while [ ! -e '{}' ]; do sleep 0.02; done; \
             printf '\\202\\254tail'; while [ ! -e '{}' ]; do sleep 0.02; done; \
             printf 'after'",
            resume.display(),
            finish.display()
        );
        let agent = shell_agent(
            ScriptedProvider::new(vec![tool_step(&command), finished_step()]),
            Arc::clone(&processes),
            dir.path(),
            Arc::clone(&journal),
        );
        let mut conversation = Conversation::new();

        let records = {
            let mut records = Vec::new();
            let run = agent.run(&mut conversation, &emitter, &cancel);
            tokio::pin!(run);

            let first = observed_or_turn(
                &mut entered,
                run.as_mut(),
                "the shell reporter reaches the sink",
            )
            .await;
            assert_eq!(first, "before", "the first complete UTF-8 prefix reports");
            assert_eq!(receiver.len(), 4, "the bounded stream is full");
            assert!(
                completed.try_recv().is_err(),
                "the reporter cannot pass the full stream"
            );
            assert!(
                matches!(futures_util::poll!(run.as_mut()), std::task::Poll::Pending),
                "the shell reporter is stalled at publication"
            );

            records.push(receiver.recv().await.expect("first queued record"));
            let first_completed = observed_or_turn(
                &mut completed,
                run.as_mut(),
                "capacity releases the first progress report",
            )
            .await;
            assert_eq!(first_completed, "before");

            std::fs::write(&resume, "go").expect("resume the shell");

            let resumed = observed_or_turn(
                &mut entered,
                run.as_mut(),
                "the shell reports its resumed UTF-8",
            )
            .await;
            assert_eq!(resumed, "€tail", "the split character resumes intact");
            assert_eq!(receiver.len(), 4, "the resumed report stalls on capacity");
            assert!(
                completed.try_recv().is_err(),
                "resumed output waits for stream capacity"
            );
            assert!(matches!(
                futures_util::poll!(run.as_mut()),
                std::task::Poll::Pending
            ));

            records.push(receiver.recv().await.expect("second queued record"));
            let resumed_completed = observed_or_turn(
                &mut completed,
                run.as_mut(),
                "capacity releases the resumed report",
            )
            .await;
            assert_eq!(resumed_completed, "€tail");

            std::fs::write(&finish, "go").expect("finish the shell");

            let last = observed_or_turn(
                &mut entered,
                run.as_mut(),
                "the shell reports its final output",
            )
            .await;
            assert_eq!(last, "after");
            assert_eq!(receiver.len(), 4, "the final report stalls on capacity");
            assert!(
                completed.try_recv().is_err(),
                "the final report waits for stream capacity"
            );
            assert!(matches!(
                futures_util::poll!(run.as_mut()),
                std::task::Poll::Pending
            ));

            records.push(receiver.recv().await.expect("third queued record"));
            let last_completed = observed_or_turn(
                &mut completed,
                run.as_mut(),
                "capacity releases the final report",
            )
            .await;
            assert_eq!(last_completed, "after");

            let mut outcome = None;

            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    tokio::select! {
                        record = receiver.recv() => {
                            match record {
                                Some(record) => records.push(record),
                                None => break,
                            }
                        }
                        result = &mut run => {
                            outcome = Some(result);
                            break;
                        }
                    }
                }
            })
            .await
            .expect("draining the stream lets the turn finish");

            let outcome = outcome.expect("the run completed");
            outcome.expect("the turn succeeds");

            while let Ok(record) = receiver.try_recv() {
                records.push(record);
            }

            records
        };

        let seqs: Vec<u64> = records.iter().map(|record| record.seq).collect();
        assert_eq!(seqs, (1..=records.len() as u64).collect::<Vec<_>>());

        let mut progress = String::new();
        let mut progress_seq = Vec::new();
        let mut result_content = None;
        let mut result_seq = None;

        for record in &records {
            assert_eq!(record.epoch, 5);
            assert_eq!(record.turn, Some(TurnId::new(11)));

            let EventKind::Agent {
                event,
                origin: Origin::Root,
                failure: None,
            } = &record.kind
            else {
                panic!("unexpected record kind: {:?}", record.kind);
            };

            match event.as_ref() {
                AgentEvent::ToolProgress { chunk, .. } => {
                    progress.push_str(chunk);
                    progress_seq.push(record.seq);
                }
                AgentEvent::ToolResult {
                    content, status, ..
                } => {
                    assert_eq!(*status, ToolStatus::Ok);
                    result_content = Some(content.clone());
                    result_seq = Some(record.seq);
                }
                _ => {}
            }
        }

        assert_eq!(
            progress, "before€tailafter",
            "the progress is the exact output, split across messages"
        );
        assert!(!progress.contains('\u{FFFD}'));

        let result_seq = result_seq.expect("a tool result event");
        assert!(
            progress_seq.iter().all(|seq| *seq < result_seq),
            "every progress report precedes the result: {progress_seq:?} vs {result_seq}"
        );

        let content = result_content.expect("a tool result event");
        assert!(
            content.ends_with("before€tailafter"),
            "the result carries the full output: {content:?}"
        );

        let results = journal_results(&journal);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, ToolStatus::Ok);
        assert!(
            results[0].content.ends_with("before€tailafter"),
            "{}",
            results[0].content
        );

        let final_results: Vec<_> = conversation
            .messages()
            .iter()
            .flat_map(Message::results)
            .collect();
        assert_eq!(final_results.len(), 1);
        assert_eq!(final_results[0].status, ToolStatus::Ok);

        processes.shutdown().await;
    }

    struct ProbeSink {
        inner: Publisher,
        started: tokio::sync::Notify,
        cancelled: AtomicBool,
    }

    #[async_trait]
    impl EventSink for ProbeSink {
        async fn publish(
            &self,
            event: AgentEvent,
            failure: Option<(&'static str, ProviderFailure)>,
            cancel: &CancellationToken,
        ) -> bool {
            let progress = matches!(event, AgentEvent::ToolProgress { .. });

            if progress {
                self.started.notify_one();
            }

            let published = self.inner.publish(event, failure, cancel).await;

            if progress && !published {
                self.cancelled.store(true, Ordering::SeqCst);
            }

            published
        }
    }

    #[tokio::test]
    async fn shell_progress_cancellation_reaps_child_and_journals_indeterminate() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pid_file = dir.path().join("pid");
        let processes = Arc::new(dx_tools::ManagedProcesses::new(4096));
        let journal = Arc::new(RecordingJournal::default());
        let (publisher, mut receiver) = Publisher::open(4);
        let cancel = CancellationToken::new();
        let probe = Arc::new(ProbeSink {
            inner: publisher.clone(),
            started: tokio::sync::Notify::new(),
            cancelled: AtomicBool::new(false),
        });
        let emitter = EventEmitter::from_sink(probe.clone(), cancel.clone());
        let command = "echo $$ > pid; printf 'blocked-output'; sleep 30";
        let agent = shell_agent(
            ScriptedProvider::new(vec![tool_step(command), finished_step()]),
            Arc::clone(&processes),
            dir.path(),
            Arc::clone(&journal),
        );
        let mut conversation = Conversation::new();

        let run = agent.run(&mut conversation, &emitter, &cancel);
        tokio::pin!(run);

        let started = probe.started.notified();
        tokio::pin!(started);

        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::select! {
                () = &mut started => {}
                result = &mut run => panic!("the turn ended before shell progress blocked: {result:?}"),
            }
        })
        .await
        .expect("the shell's progress report blocks on the full sink");

        assert!(!probe.cancelled.load(Ordering::SeqCst));
        cancel.cancel();

        let outcome = tokio::time::timeout(Duration::from_secs(5), &mut run)
            .await
            .expect("cancellation releases the turn")
            .expect_err("the turn is cancelled");
        assert!(matches!(outcome, AgentError::Cancelled), "{outcome:?}");
        let cancel_deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        while !probe.cancelled.load(Ordering::SeqCst) {
            assert!(
                tokio::time::Instant::now() < cancel_deadline,
                "cancellation must wake the blocked reporter with false"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let pid: u32 = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(text) = std::fs::read_to_string(&pid_file)
                    && let Ok(pid) = text.trim().parse::<u32>()
                {
                    break pid;
                }

                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the shell recorded its pid");

        let status = Path::new("/proc").join(pid.to_string());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);

        while status.exists() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the cancelled shell child was not reaped: pid {pid} still exists"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        let results = journal_results(&journal);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].status, ToolStatus::Indeterminate);
        assert_eq!(results[0].name, "bash");

        let mut records = Vec::new();
        while let Ok(record) = receiver.try_recv() {
            records.push(record);
        }
        assert_eq!(
            records.iter().map(|record| record.seq).collect::<Vec<_>>(),
            vec![1, 2, 3, 4]
        );
        assert!(records.iter().all(|record| matches!(
            record.kind,
            EventKind::Agent {
                origin: Origin::Root,
                failure: None,
                ..
            }
        )));
        assert!(records.iter().all(|record| !matches!(
            &record.kind,
            EventKind::Agent { event, .. }
                if matches!(event.as_ref(), AgentEvent::ToolProgress { .. })
        )));

        let next = publisher
            .publish_transition(
                SessionTransition::SessionChanged {
                    session_id: "next".to_owned(),
                },
                &CancellationToken::new(),
            )
            .await;
        assert!(next);
        let record = receiver.recv().await.expect("next record after cancel");
        assert_eq!(
            record.seq, 5,
            "the interrupted reserve consumed no sequence"
        );

        processes.shutdown().await;
    }
    struct UsageThenPendingProvider {
        usage: Usage,
    }

    #[async_trait]
    impl Provider for UsageThenPendingProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            let usage = self.usage.clone();

            Box::pin(
                futures_util::stream::once(async move { Ok(ProviderEvent::Usage(usage)) })
                    .chain(futures_util::stream::pending()),
            )
        }
    }

    struct RecordingLauncher {
        soft_stops: Arc<Mutex<Vec<tokio_util::sync::CancellationToken>>>,
    }

    impl MemberLauncher for RecordingLauncher {
        fn launch(&self, _request: SpawnRequest, mut handle: MemberHandle) {
            let soft_stops = Arc::clone(&self.soft_stops);

            tokio::spawn(async move {
                while let Some(command) = handle.commands.recv().await {
                    if let MemberCommand::Turn { soft_stop, .. } = command {
                        soft_stops.lock().expect("soft stops").push(soft_stop);
                    }
                }
            });
        }
    }

    #[tokio::test]
    async fn swarm_usage_accounting_cancels_with_a_full_capacity_one_stream() {
        let dir = tempfile::tempdir().expect("state dir");
        let paths = crate::state::StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        };
        let ledger = Arc::new(crate::usage::UsageLedger::open(&paths));
        let journal = Arc::new(
            crate::session::SessionJournal::create(
                &paths,
                dir.path(),
                Some("test/model".to_owned()),
                Mode::Coding,
                ReasoningEffort::Default,
                Arc::clone(&ledger),
            )
            .await
            .expect("journal"),
        );
        let registry = AgentRegistry::new(AgentLimits::default());
        let soft_stops = Arc::new(Mutex::new(Vec::new()));
        registry.set_launcher(Arc::new(RecordingLauncher {
            soft_stops: Arc::clone(&soft_stops),
        }));
        let binding = Arc::new(Mutex::new(crate::children::SessionBinding {
            id: journal.id().to_string(),
            journal: Some(Arc::clone(&journal)),
        }));
        let (publisher, receiver) = Publisher::open(1);
        let hub_events =
            EventEmitter::from_sink(Arc::new(publisher.clone()), CancellationToken::new());
        let hub = Arc::new(crate::swarm_hub::SwarmHub::new(
            registry.clone(),
            Arc::clone(&binding),
            hub_events,
            Arc::new(Mutex::new(None)),
            false,
            Decimal::parse("1").expect("budget"),
        ));
        journal.set_spend_tap(crate::swarm_hub::WeakSpendTap::tap(&hub));

        let swarm = hub
            .start("account for usage", Decimal::parse("1").expect("budget"))
            .await
            .expect("the swarm starts");
        let mut member = crate::children::tests::request(Isolation::Shared, None);
        member.id = AgentId::new("a1");
        member.session_id = journal.id().to_string();
        member.swarm = Some(swarm);
        registry.register(member).expect("member registers");
        assert_eq!(receiver.len(), 1, "the capacity-one hub stream is full");

        let mut agent = Agent::new(
            Arc::new(UsageThenPendingProvider {
                usage: Usage {
                    cost_usd: Some("2".to_owned()),
                    ..Usage::default()
                },
            }),
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            AgentConfig::new("test/model", "you are a test agent"),
            ToolContext::new(dir.path().to_path_buf(), dir.path().to_path_buf()),
        );
        let journal_trait: Arc<dyn AgentJournal> = Arc::clone(&journal) as Arc<dyn AgentJournal>;
        agent.set_journal(journal_trait);
        let (sink, _turn_receiver) = dx_core::BoundedEventSink::new(256);
        let turn_events = sink.emitter(tokio_util::sync::CancellationToken::new());
        let cancel = CancellationToken::new();
        let mut conversation = Conversation::new();
        let run = agent.run(&mut conversation, &turn_events, &cancel);
        tokio::pin!(run);

        // Wait until the usage record has updated the budget; from there the
        // old implementation blocked inside the hub's publication forever.
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if hub.is_exhausted() {
                    break;
                }

                tokio::select! {
                    () = tokio::time::sleep(Duration::from_millis(5)) => {}
                    result = &mut run => panic!("turn ended before accounting: {result:?}"),
                }
            }
        })
        .await
        .expect("the spend reaches the budget");
        assert_eq!(receiver.len(), 1, "the hub stream was never drained");

        cancel.cancel();
        let outcome = tokio::time::timeout(Duration::from_secs(5), &mut run)
            .await
            .expect("cancellation is not blocked by the full hub stream")
            .expect_err("the turn is cancelled");
        assert!(matches!(outcome, AgentError::Cancelled), "{outcome:?}");

        assert_eq!(
            ledger.entries().expect("ledger entries").len(),
            1,
            "the usage ledger append completes before publication"
        );
        assert_eq!(
            receiver.len(),
            1,
            "the capacity-one hub receiver was never drained"
        );

        let journal_text =
            std::fs::read_to_string(paths.journal_path(journal.id().as_str())).expect("journal");
        let kinds: Vec<String> = journal_text
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).expect("json line"))
            .filter_map(|line| line["kind"].as_str().map(str::to_owned))
            .collect();
        assert!(kinds.iter().any(|kind| kind == "usage"), "{kinds:?}");
        assert!(kinds.iter().any(|kind| kind == "swarm_spend"), "{kinds:?}");

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if soft_stops
                    .lock()
                    .expect("soft stops")
                    .iter()
                    .any(|stop| stop.is_cancelled())
                {
                    break;
                }

                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("exhaustion soft-stops the working member independently of publication");
    }
    #[tokio::test]
    async fn publisher_overlap_scopes_reused_call_ids_across_views() {
        use dx_core::event::{AgentEvent, ScopedCallId};

        let (publisher, mut receiver) = Publisher::open(64);
        let cancel = CancellationToken::new();
        let a_turn = publisher.scoped(1, None, Origin::Member { agent: "A".into() });
        let b_view = publisher.member(1, "B");
        let emitter = a_turn.emitter(cancel.clone());
        let b_emitter = b_view.emitter(cancel.clone());

        let started = |turn| AgentEvent::TurnStarted { turn };
        assert!(emitter.send(started(1)).await);
        assert!(
            emitter
                .send(AgentEvent::ReasoningDelta {
                    text: "part".to_owned(),
                })
                .await
        );
        assert!(
            emitter
                .send(AgentEvent::ReasoningDelta {
                    text: "ial".to_owned(),
                })
                .await
        );
        assert!(
            emitter
                .send(AgentEvent::TextDelta {
                    text: "lo".to_owned(),
                })
                .await
        );
        assert!(
            emitter
                .send(AgentEvent::TextDelta {
                    text: "wer".to_owned(),
                })
                .await
        );
        assert!(
            emitter
                .send(AgentEvent::ToolCallStarted {
                    call_id: "A".to_owned(),
                    parent_call_id: None,
                    tool: "bash".to_owned(),
                    arguments: serde_json::json!({ "command": "cargo test" }),
                })
                .await
        );
        for chunk in ["ab", "bcde"] {
            assert!(
                emitter
                    .send(AgentEvent::ToolProgress {
                        call_id: "A".to_owned(),
                        chunk: chunk.to_owned(),
                        truncated: false,
                    })
                    .await
            );
        }
        assert!(
            emitter
                .send(AgentEvent::ToolResult {
                    call_id: "A".to_owned(),
                    parent_call_id: None,
                    nested_arguments: None,
                    tool: "bash".to_owned(),
                    status: dx_core::ToolStatus::Ok,
                    content: "done".to_owned(),
                    truncated: false,
                    process_id: None,
                    images: Vec::new(),
                    facts: None,
                })
                .await
        );
        assert!(
            emitter
                .send(AgentEvent::TurnFinished {
                    turn: 1,
                    reason: dx_core::TurnFinishReason::Stop,
                })
                .await
        );
        assert!(emitter.send(started(2)).await);
        assert!(
            emitter
                .send(AgentEvent::ToolCallStarted {
                    call_id: "A".to_owned(),
                    parent_call_id: None,
                    tool: "bash".to_owned(),
                    arguments: serde_json::json!({ "command": "cargo test" }),
                })
                .await
        );
        assert!(
            emitter
                .send(AgentEvent::ToolResult {
                    call_id: "A".to_owned(),
                    parent_call_id: None,
                    nested_arguments: None,
                    tool: "bash".to_owned(),
                    status: dx_core::ToolStatus::Ok,
                    content: "new".to_owned(),
                    truncated: false,
                    process_id: None,
                    images: Vec::new(),
                    facts: None,
                })
                .await
        );

        // View B reuses the same provider call id in its own view.
        assert!(b_emitter.send(started(1)).await);
        assert!(
            b_emitter
                .send(AgentEvent::ToolCallStarted {
                    call_id: "A".to_owned(),
                    parent_call_id: None,
                    tool: "bash".to_owned(),
                    arguments: serde_json::json!({ "command": "other" }),
                })
                .await
        );

        let mut events = Vec::new();
        while let Ok(record) = receiver.try_recv() {
            events.push(record);
        }
        assert_eq!(events.len(), 15, "{}", events.len());

        let reasoning = events
            .iter()
            .filter_map(|record| match (&record.kind, &record.identity) {
                (EventKind::Agent { event, .. }, Some(identity))
                    if matches!(event.as_ref(), AgentEvent::ReasoningDelta { .. }) =>
                {
                    Some(identity.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(reasoning.len(), 2);
        assert_eq!(reasoning[0].occurrence, reasoning[1].occurrence);
        assert_eq!(reasoning[0].byte_span, Some((0, 4)));
        assert_eq!(reasoning[1].byte_span, Some((4, 7)));
        assert_ne!(
            reasoning[0].occurrence,
            Some(
                events
                    .iter()
                    .find_map(|record| match &record.identity {
                        Some(identity)
                            if matches!(
                                &record.kind,
                                EventKind::Agent { event, .. }
                                    if matches!(event.as_ref(), AgentEvent::TextDelta { .. })
                            ) =>
                        {
                            identity.occurrence
                        }
                        _ => None,
                    })
                    .expect("text occurrence")
            )
        );

        let tool_identities = events
            .iter()
            .filter_map(|record| match (&record.kind, &record.identity) {
                (EventKind::Agent { event, origin, .. }, Some(identity))
                    if matches!(event.as_ref(), AgentEvent::ToolCallStarted { .. }) =>
                {
                    Some((origin.clone(), identity.call.clone().unwrap()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(tool_identities.len(), 3, "{tool_identities:?}");
        assert_eq!(tool_identities[0].1, ScopedCallId::top_level(1, "A", 1));
        assert_eq!(tool_identities[1].1, ScopedCallId::top_level(2, "A", 1));
        assert_eq!(tool_identities[2].1, ScopedCallId::top_level(1, "A", 1));
        assert_ne!(tool_identities[0].1, tool_identities[1].1);
        assert_eq!(tool_identities[2].0, Origin::Member { agent: "B".into() });
        assert_eq!(tool_identities[0].0, Origin::Member { agent: "A".into() });

        let progress = events
            .iter()
            .filter_map(|record| match (&record.kind, &record.identity) {
                (EventKind::Agent { event, .. }, Some(identity))
                    if matches!(event.as_ref(), AgentEvent::ToolProgress { .. }) =>
                {
                    Some(identity.byte_span)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(progress, vec![Some((0, 2)), Some((2, 6))]);
    }
    #[tokio::test]
    async fn concurrent_publishers_keep_identity_and_sequence_order() {
        for _round in 0..8 {
            let (publisher, mut receiver) = Publisher::open(256);
            let cancel = CancellationToken::new();
            let barrier = Arc::new(tokio::sync::Barrier::new(5));
            let mut tasks = Vec::new();
            for task in 0..4 {
                let publisher = publisher.clone();
                let cancel = cancel.clone();
                let barrier = Arc::clone(&barrier);
                tasks.push(tokio::spawn(async move {
                    let emitter = publisher.emitter(cancel);
                    barrier.wait().await;
                    for index in 0..16 {
                        assert!(
                            emitter
                                .send(AgentEvent::TextDelta {
                                    text: format!("{task}:{index};"),
                                })
                                .await
                        );
                    }
                }));
            }
            let epoch_publisher = publisher.clone();
            let epoch_barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                epoch_barrier.wait().await;
                for _ in 0..16 {
                    let _ = epoch_publisher.advance_epoch();
                    tokio::task::yield_now().await;
                }
            }));
            for task in tasks {
                task.await.expect("publisher task");
            }

            let mut events = Vec::new();
            while let Ok(record) = receiver.try_recv() {
                events.push(record);
            }
            assert_eq!(events.len(), 64, "every event was published");
            for (offset, record) in events.iter().enumerate() {
                assert_eq!(record.seq, offset as u64 + 1, "sequence inverted");
                if offset > 0 {
                    assert!(
                        events[offset - 1].epoch <= record.epoch,
                        "epoch moved backwards in sequence order"
                    );
                }
            }

            let mut last_end = 0u64;
            let mut last_epoch = events[0].epoch;
            for record in &events {
                let Some(identity) = &record.identity else {
                    panic!("agent event has no identity");
                };
                let (start, end) = identity.byte_span.expect("text span");
                if record.epoch == last_epoch {
                    assert_eq!(
                        start, last_end,
                        "identity observation order inverted against sequence order"
                    );
                } else {
                    assert_eq!(start, 0, "a new epoch starts a fresh occurrence");
                    last_epoch = record.epoch;
                }
                last_end = end;
            }
        }
    }

    #[tokio::test]
    async fn tracker_clears_progress_and_nested_state() {
        let (publisher, mut receiver) = Publisher::open(64);
        let cancel = CancellationToken::new();
        let emitter = publisher.member(3, "a1").emitter(cancel.clone());

        assert!(emitter.send(AgentEvent::TurnStarted { turn: 1 }).await);
        assert!(
            emitter
                .send(AgentEvent::ToolCallStarted {
                    call_id: "parent".to_owned(),
                    parent_call_id: None,
                    tool: "codemode".to_owned(),
                    arguments: serde_json::json!({}),
                })
                .await
        );
        assert!(
            emitter
                .send(AgentEvent::ToolCallStarted {
                    call_id: "nested-1".to_owned(),
                    parent_call_id: Some("parent".to_owned()),
                    tool: "read_file".to_owned(),
                    arguments: serde_json::json!({ "path": "a" }),
                })
                .await
        );
        assert!(
            emitter
                .send(AgentEvent::ToolCallStarted {
                    call_id: "nested-2".to_owned(),
                    parent_call_id: Some("parent".to_owned()),
                    tool: "read_file".to_owned(),
                    arguments: serde_json::json!({ "path": "b" }),
                })
                .await
        );
        assert!(
            emitter
                .send(AgentEvent::ToolProgress {
                    call_id: "parent".to_owned(),
                    chunk: "ab".to_owned(),
                    truncated: false,
                })
                .await
        );
        {
            let identities = publisher
                .stream
                .identities
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let tracker = identities
                .get(&3)
                .and_then(|trackers| trackers.members.get("a1"))
                .expect("member tracker");
            assert_eq!(tracker.nested_ordinals.len(), 1);
            assert_eq!(
                tracker.nested_ordinals.get(&("parent".to_owned(), 1)),
                Some(&2)
            );
            assert_eq!(tracker.progress_bytes.len(), 1);
        }

        let nested_result = |call_id: &str| AgentEvent::ToolResult {
            call_id: call_id.to_owned(),
            parent_call_id: Some("parent".to_owned()),
            nested_arguments: None,
            tool: "read_file".to_owned(),
            status: ToolStatus::Ok,
            content: String::new(),
            truncated: false,
            process_id: None,
            images: Vec::new(),
            facts: None,
        };
        assert!(emitter.send(nested_result("nested-1")).await);
        assert!(emitter.send(nested_result("nested-2")).await);
        assert!(
            emitter
                .send(AgentEvent::ToolResult {
                    call_id: "parent".to_owned(),
                    parent_call_id: None,
                    nested_arguments: None,
                    tool: "codemode".to_owned(),
                    status: ToolStatus::Ok,
                    content: String::new(),
                    truncated: false,
                    process_id: None,
                    images: Vec::new(),
                    facts: None,
                })
                .await
        );
        {
            let identities = publisher
                .stream
                .identities
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let tracker = identities
                .get(&3)
                .and_then(|trackers| trackers.members.get("a1"))
                .expect("member tracker");
            assert!(
                tracker.nested_ordinals.is_empty(),
                "a finished parent call must drop its nested ordinals"
            );
            assert!(
                tracker.progress_bytes.is_empty(),
                "a finished call must drop its progress byte count"
            );
        }

        assert!(
            emitter
                .send(AgentEvent::ToolCallStarted {
                    call_id: "unfinished".to_owned(),
                    parent_call_id: None,
                    tool: "codemode".to_owned(),
                    arguments: serde_json::json!({}),
                })
                .await
        );
        assert!(
            emitter
                .send(AgentEvent::ToolCallStarted {
                    call_id: "child".to_owned(),
                    parent_call_id: Some("unfinished".to_owned()),
                    tool: "read_file".to_owned(),
                    arguments: serde_json::json!({ "path": "c" }),
                })
                .await
        );
        assert!(
            emitter
                .send(AgentEvent::ToolProgress {
                    call_id: "unfinished".to_owned(),
                    chunk: "cd".to_owned(),
                    truncated: false,
                })
                .await
        );
        assert!(
            emitter
                .send(AgentEvent::TurnFinished {
                    turn: 1,
                    reason: dx_core::agent::TurnFinishReason::Stop,
                })
                .await
        );
        {
            let identities = publisher
                .stream
                .identities
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let tracker = identities
                .get(&3)
                .and_then(|trackers| trackers.members.get("a1"))
                .expect("member tracker");
            assert!(tracker.nested_ordinals.is_empty());
            assert!(tracker.progress_bytes.is_empty());
            assert!(tracker.active_top.is_empty());
            assert!(tracker.active_nested.is_empty());
        }

        let mut events = Vec::new();
        while let Ok(record) = receiver.try_recv() {
            events.push(record);
        }
        let nested_calls: Vec<_> = events
            .iter()
            .filter_map(|record| match (&record.kind, &record.identity) {
                (EventKind::Agent { event, .. }, Some(identity))
                    if matches!(
                        event.as_ref(),
                        AgentEvent::ToolCallStarted { call_id, parent_call_id: Some(_), .. }
                            if call_id == "nested-2"
                    ) =>
                {
                    identity.call.clone()
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            nested_calls,
            vec![ScopedCallId::nested(1, "parent", 1, "nested-2", 2)],
            "nested identities keep their parent scope and ordinal"
        );
        let progress = events
            .iter()
            .filter_map(|record| match (&record.kind, &record.identity) {
                (EventKind::Agent { event, .. }, Some(identity))
                    if matches!(
                        event.as_ref(),
                        AgentEvent::ToolProgress { call_id, .. } if call_id == "parent"
                    ) =>
                {
                    Some(identity.byte_span)
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(progress, vec![Some((0, 2))]);
    }

    #[tokio::test]
    async fn identity_map_prunes_old_epochs_and_finished_members() {
        let (publisher, _receiver) = Publisher::open(64);
        let cancel = CancellationToken::new();
        let old_epoch = publisher.epoch();
        let old_member = publisher.member(old_epoch, "a1").emitter(cancel.clone());
        assert!(old_member.send(AgentEvent::TurnStarted { turn: 1 }).await);
        assert!(
            old_member
                .send(AgentEvent::TextDelta {
                    text: "old".to_owned(),
                })
                .await
        );
        {
            let identities = publisher
                .stream
                .identities
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            assert!(
                identities
                    .get(&old_epoch)
                    .is_some_and(|trackers| trackers.members.contains_key("a1"))
            );
        }

        let new_epoch = publisher.advance_epoch();
        assert_ne!(new_epoch, old_epoch);
        {
            let identities = publisher
                .stream
                .identities
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            assert!(
                !identities.contains_key(&old_epoch),
                "advancing the epoch must prune trackers from the old epoch"
            );
        }

        let member = publisher.member(new_epoch, "a2").emitter(cancel.clone());
        assert!(member.send(AgentEvent::TurnStarted { turn: 1 }).await);
        publisher.record_member_skill_occurrences(
            new_epoch,
            "a2",
            [OccurrenceId::new(1, HistoryRole::Skill, 4)],
        );
        {
            let identities = publisher
                .stream
                .identities
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let tracker = identities
                .get(&new_epoch)
                .and_then(|trackers| trackers.members.get("a2"))
                .expect("member tracker");
            assert_eq!(
                tracker.ordinals.get(&(1, HistoryRole::Skill)),
                Some(&4),
                "durable skill occurrences seed the member tracker"
            );
        }

        assert!(
            member
                .send(AgentEvent::MemberState {
                    agent: "a2".to_owned(),
                    name: None,
                    status: ChildStatus::Failed,
                    queued: false,
                })
                .await
        );
        assert!(
            publisher
                .stream
                .identities
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .get(&new_epoch)
                .is_some_and(|trackers| !trackers.members.contains_key("a2")),
            "a failed member tracker is forgotten"
        );

        let root = publisher.scoped(new_epoch, None, Origin::Root);
        let root_emitter = root.emitter(cancel.clone());
        let removed = publisher.member(new_epoch, "a3").emitter(cancel.clone());
        assert!(removed.send(AgentEvent::TurnStarted { turn: 1 }).await);
        assert!(
            root_emitter
                .send(AgentEvent::MemberRemoved {
                    agent: "a3".to_owned(),
                })
                .await
        );
        assert!(
            publisher
                .stream
                .identities
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .get(&new_epoch)
                .is_some_and(|trackers| !trackers.members.contains_key("a3")),
            "a removed member tracker is forgotten"
        );

        let finished = publisher.member(new_epoch, "a4").emitter(cancel.clone());
        assert!(finished.send(AgentEvent::TurnStarted { turn: 1 }).await);
        assert!(
            finished
                .send(AgentEvent::AgentFinished {
                    agent: "a4".to_owned(),
                    role: "worker".to_owned(),
                    status: ChildStatus::Failed,
                    summary: String::new(),
                    steps: 0,
                    worktree: None,
                    branch: None,
                    elapsed_ms: 0,
                })
                .await
        );
        assert!(
            publisher
                .stream
                .identities
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .get(&new_epoch)
                .is_some_and(|trackers| !trackers.members.contains_key("a4")),
            "a member finished with failure is forgotten"
        );
    }

    #[tokio::test]
    async fn member_origin_shares_agent_storage_and_keeps_visibility() {
        let (publisher, mut receiver) = Publisher::open(8);
        let cancel = CancellationToken::new();
        let agent: Arc<str> = Arc::from("a1");
        let member = publisher.member(2, Arc::clone(&agent));

        assert!(
            member
                .publish_agent(
                    AgentEvent::TextDelta {
                        text: "one".to_owned(),
                    },
                    &cancel,
                )
                .await
        );
        let emitter = member.emitter(cancel.clone());
        assert!(
            emitter
                .send(AgentEvent::TextDelta {
                    text: "two".to_owned(),
                })
                .await
        );

        let first = receiver.recv().await.expect("first member record");
        let second = receiver.recv().await.expect("second member record");
        let records = [first, second];
        let origins: Vec<_> = records
            .iter()
            .map(|record| match &record.kind {
                EventKind::Agent { origin, .. } => origin.clone(),
                other => panic!("unexpected record: {other:?}"),
            })
            .collect();
        for origin in &origins {
            let Origin::Member { agent: seen } = origin else {
                panic!("member origin expected: {origin:?}");
            };
            assert!(
                Arc::ptr_eq(seen, &agent),
                "publisher clones must share the agent identifier"
            );
            assert_eq!(seen.as_ref(), "a1");
        }
        assert_eq!(origins[0], origins[1]);
        let Origin::Member { agent: seen_first } = &origins[0] else {
            unreachable!("member origin");
        };
        assert!(seen_first.as_ref() == "a1");

        let equal_by_value = Origin::Member {
            agent: Arc::from("a1"),
        };
        assert_eq!(origins[0], equal_by_value);
        let Origin::Member {
            agent: separate_agent,
        } = &equal_by_value
        else {
            unreachable!("member origin");
        };
        assert!(!Arc::ptr_eq(&agent, separate_agent));

        let scoped = publisher.scoped(
            2,
            None,
            Origin::Member {
                agent: Arc::clone(&agent),
            },
        );
        assert!(
            scoped
                .publish_agent(
                    AgentEvent::TextDelta {
                        text: "three".to_owned(),
                    },
                    &cancel,
                )
                .await
        );
        let third = receiver.recv().await.expect("scoped record");
        match &third.kind {
            EventKind::Agent {
                origin: Origin::Member { agent: seen },
                event,
                ..
            } => {
                assert!(Arc::ptr_eq(seen, &agent));
                assert!(matches!(
                    event.as_ref(),
                    AgentEvent::TextDelta { text } if text == "three"
                ));
            }
            other => panic!("unexpected scoped record: {other:?}"),
        }
        assert!(
            records[0]
                .identity
                .as_ref()
                .and_then(|identity| identity.occurrence)
                .is_some(),
            "member text remains visible to identity tracking"
        );
        assert!(
            third
                .identity
                .as_ref()
                .and_then(|identity| identity.occurrence)
                .is_some()
        );
    }
}
