//! The swarm runtime: one active swarm, its board, its members, its budget, and
//! its watchdog.
//!
//! The hub is the only writer of swarm records and the only deliverer of board
//! posts. It lives in [`crate::spawner::SpawnerState`], so the tools and the
//! driver reach the same swarm: `board_post` and `board_read` talk to it, the
//! two journal append points feed it spend, and the driver drains the notices it
//! queues for the coordinator.
//!
//! Nothing in here runs a member. The hub asks the registry to wake a member and
//! to soft-stop a turn; the registry decides who runs.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use dx_core::board::{
    self, ALL, Addressee, COORDINATOR, DX, Mentioned, Post, render_notice, resolve_mentions,
};
use dx_core::event::{AgentEvent, EventEmitter};
use dx_core::subagent::{
    AgentId, AgentRegistry, ChildSnapshot, ChildStatus, SpawnRequest, Worktree,
    validate_member_name,
};
use dx_core::swarm::{SpendOutcome, Swarm, SwarmPhase, re_arms_watchdog, watchdog_text};
use dx_core::usage::Decimal;
use tokio_util::sync::CancellationToken;

use crate::children::SessionBinding;
use crate::session::{JournalRecord, SessionJournal};

/// The longest brief the board carries, in bytes.
pub const BRIEF_BYTES: usize = 2_000;
/// The longest first line the watchdog quotes per member, in characters.
pub const WATCHDOG_LINE_CHARS: usize = 120;
/// Why a board operation was refused when no swarm is active.
pub const NO_SWARM: &str = "no active swarm";
/// The name a swarm falls back to when the task yields no usable one.
const FALLBACK_SWARM_NAME: &str = "swarm";
/// The most words of the task a derived swarm name keeps.
const SWARM_NAME_WORDS: usize = 4;
/// The longest derived swarm name, in bytes.
const SWARM_NAME_BYTES: usize = 24;

/// A board notice waiting for the coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardNotice {
    pub swarm: String,
    /// The rendered `<board_notice>` envelope.
    pub text: String,
    /// The newest post it carries, which is the coordinator's cursor once it is
    /// delivered.
    pub upto: u64,
}

/// The whole swarm as a frontend snapshot needs it.
///
/// Events build the view incrementally; this is what a frontend replaces it
/// with when a session is restored, and what the driver re-publishes when the
/// swarm's own state changes outside a post.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmView {
    pub name: String,
    pub phase: SwarmPhase,
    pub budget_usd: String,
    pub spent_usd: String,
    pub posts: Vec<Post>,
    /// The worktree the members land on, once one exists.
    pub integration: Option<Worktree>,
}

/// A swarm that was finished, as `/swarm finish` reports it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FinishedSwarm {
    pub name: String,
    pub spent: Decimal,
    /// The members the swarm had when it was finished, by display name. Finishing
    /// retires nobody: the caller removes them.
    pub members: Vec<String>,
}

/// A sink for the spend of one journal append.
///
/// The two journals that record usage — the root session journal and each
/// member's own — call this, so the budget is metered where cost is recorded and
/// nowhere else.
#[async_trait]
pub trait SpendTap: Send + Sync {
    /// Account for a spend and return display events for the caller to publish
    /// in its own cancellation scope.
    async fn record_spend(&self, agent: &AgentId, cost: Option<Decimal>) -> Vec<AgentEvent>;
}

/// The spend tap a journal holds.
///
/// The journal must not keep the hub alive: the hub reaches the same journal
/// through the session binding, so a strong reference here is a cycle that
/// outlives the session and keeps its writer lock, which makes a later resume
/// of the same session fail as in use.
#[derive(Clone)]
pub struct WeakSpendTap(Weak<SwarmHub>);

impl WeakSpendTap {
    /// The tap for `hub`, to be installed on a journal.
    pub fn tap(hub: &Arc<SwarmHub>) -> Arc<dyn SpendTap> {
        Arc::new(Self(Arc::downgrade(hub)))
    }
}

impl std::fmt::Debug for WeakSpendTap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WeakSpendTap")
    }
}

#[async_trait]
impl SpendTap for WeakSpendTap {
    async fn record_spend(&self, agent: &AgentId, cost: Option<Decimal>) -> Vec<AgentEvent> {
        if let Some(hub) = self.0.upgrade() {
            return hub.record_spend(agent, cost).await;
        }

        Vec::new()
    }
}

/// The live delivery half of one board post, after its durable state is
/// committed and before members or the coordinator are notified.
struct PostDelivery {
    swarm: String,
    roster: Vec<Addressee>,
    mentioned: Mentioned,
    wake_members: bool,
}

/// One swarm and everything that belongs to it.
pub struct SwarmHub {
    swarm: Mutex<Option<Swarm>>,
    registry: AgentRegistry,
    /// The root journal binding, so a session switch re-points it together with
    /// the spawner and the task graph.
    binding: Arc<Mutex<SessionBinding>>,
    events: EventEmitter,
    /// The driver's idle wake, shared with [`crate::spawner::SpawnerState`].
    wake: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
    wake_on_finish: bool,
    default_budget: Decimal,
    /// The swarm whose board has posts the coordinator has not been handed yet.
    ///
    /// Only the fact is queued: the notice text is rendered when the driver
    /// drains it, so posts that arrived while one was already waiting are not
    /// lost and an earlier post is never shown twice.
    notices: Mutex<Option<String>>,
    /// Root usage records seen, and the count at which the active swarm started:
    /// the coordinator's spend counts only past its `/swarm`.
    root_seen: AtomicU64,
    root_from: AtomicU64,
    /// Signalled when a board post or a swarm transition happens, so the
    /// watchdog waits without polling. Shared so the task can wait on it without
    /// holding the hub alive.
    changed: Arc<tokio::sync::Notify>,
    /// Signalled when a post lands on the board, for `agent_wait`: a coordinator
    /// blocked in that tool has to hear about the posts it is waiting for, and
    /// the watchdog's own signal is not its to consume.
    posts: tokio::sync::Notify,
    /// Whether the coordinator's own turn is running. The watchdog does not
    /// chase a swarm whose coordinator is working: the report or post that turn
    /// is about to produce is the chase, and a quiet swarm mid-turn is not stuck.
    root_turn: std::sync::atomic::AtomicBool,
    /// Whether the user stopped the swarm themselves. A pause-all is a decision,
    /// not a stall, so the watchdog stays quiet until someone posts again.
    user_paused: std::sync::atomic::AtomicBool,
    /// Whether the coordinator's turn is blocked in `agent_wait`. Such a turn
    /// waits for the post the watchdog would send, so it counts as quiet.
    root_waiting: std::sync::atomic::AtomicBool,
    shutdown: CancellationToken,
}

impl std::fmt::Debug for SwarmHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwarmHub")
            .field("swarm", &self.active_name())
            .field("notices", &self.pending_notices())
            .field("wake_on_finish", &self.wake_on_finish)
            .finish_non_exhaustive()
    }
}

impl SwarmHub {
    pub fn new(
        registry: AgentRegistry,
        binding: Arc<Mutex<SessionBinding>>,
        events: EventEmitter,
        wake: Arc<Mutex<Option<Arc<tokio::sync::Notify>>>>,
        wake_on_finish: bool,
        default_budget: Decimal,
    ) -> Self {
        Self {
            swarm: Mutex::new(None),
            registry,
            binding,
            events,
            wake,
            wake_on_finish,
            default_budget,
            notices: Mutex::new(None),
            root_seen: AtomicU64::new(0),
            root_from: AtomicU64::new(0),
            changed: Arc::new(tokio::sync::Notify::new()),
            posts: tokio::sync::Notify::new(),
            root_turn: std::sync::atomic::AtomicBool::new(false),
            user_paused: std::sync::atomic::AtomicBool::new(false),
            root_waiting: std::sync::atomic::AtomicBool::new(false),
            shutdown: CancellationToken::new(),
        }
    }

    /// Note whether the coordinator's own turn is running.
    ///
    /// A turn ending is what makes a quiet swarm chaseable, so the watchdog is
    /// told to look again instead of finding out on its next tick.
    pub fn set_root_turn(&self, running: bool) {
        if self.root_turn.swap(running, Ordering::SeqCst) != running {
            self.changed.notify_one();
        }
    }

    /// Whether the coordinator's own turn is running right now.
    pub fn root_turn_running(&self) -> bool {
        self.root_turn.load(Ordering::SeqCst)
    }

    /// Note that the coordinator's turn is blocked in `agent_wait`.
    ///
    /// A turn that waits for a report or a post is a turn the watchdog can end
    /// with its own post, so the swarm is chased while it waits. The tool marks
    /// it and takes the mark off with a drop guard, so a cancelled wait clears it
    /// too.
    pub fn set_root_waiting(&self, waiting: bool) {
        if self.root_waiting.swap(waiting, Ordering::SeqCst) != waiting {
            self.changed.notify_one();
        }
    }

    /// Whether the coordinator's turn is blocked in `agent_wait` right now.
    pub fn root_waiting(&self) -> bool {
        self.root_waiting.load(Ordering::SeqCst)
    }

    /// Note that the user stopped the members themselves: Ctrl-C, quit, or an
    /// interrupt while the session cannot record anything.
    ///
    /// A swarm the user paused is not a swarm that is stuck, so the watchdog
    /// does not chase it. The next post that moves the swarm — a member's, or
    /// the user's own message to one — takes the hold off again, and so does any
    /// wake that hands a member work.
    pub fn note_user_pause(&self) {
        self.user_paused.store(true, Ordering::SeqCst);
    }

    /// Note that the swarm moved again, which takes the hold off a pause the
    /// user caused.
    ///
    /// A member's post says so, and so does a wake that hands a member work — a
    /// turn that starts now, one that waits for a slot, one behind the running
    /// turn: a coordinator that posts `@all` after a `Ctrl-C` has restarted the
    /// swarm, so it is no longer a swarm the user stopped, and the chase has to
    /// come back for the turn that wake buys.
    pub fn note_swarm_moved(&self) {
        self.user_paused.store(false, Ordering::SeqCst);
    }

    /// Whether the user's own pause is still holding the watchdog off.
    pub fn user_paused(&self) -> bool {
        self.user_paused.load(Ordering::SeqCst)
    }

    /// The budget a `/swarm start` without a budget of its own begins with.
    pub fn default_budget(&self) -> Decimal {
        self.default_budget
    }

    fn lock_swarm(&self) -> std::sync::MutexGuard<'_, Option<Swarm>> {
        self.swarm
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn journal(&self) -> Option<Arc<SessionJournal>> {
        self.binding
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .journal
            .clone()
    }

    fn pending_notices(&self) -> usize {
        usize::from(
            self.notices
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .is_some(),
        )
    }

    /// Start a swarm for `task`, refusing while one is still active.
    pub async fn start(&self, task: &str, budget: Decimal) -> Result<String, String> {
        if budget <= Decimal::zero() {
            return Err("the swarm budget must be greater than zero".to_owned());
        }

        let name = derive_swarm_name(task);

        {
            let mut swarm = self.lock_swarm();

            if swarm.as_ref().is_some_and(|swarm| swarm.is_active()) {
                return Err(
                    "a swarm is already active; finish it with /swarm finish first".to_owned(),
                );
            }

            *swarm = Some(Swarm::start(&name, task, budget, now_ms()));
        }

        // A new swarm is not held by whatever the last one's user did.
        self.user_paused.store(false, Ordering::SeqCst);

        // The coordinator's spend counts from here: records the root journal
        // already holds belong to the turns before `/swarm`.
        self.root_from
            .store(self.root_seen.load(Ordering::SeqCst), Ordering::SeqCst);

        let budget_usd = budget.render();

        self.append(JournalRecord::SwarmStarted {
            name: name.clone(),
            task: task.to_owned(),
            budget_usd: budget_usd.clone(),
            at_ms: now_ms(),
        })
        .await;

        self.events
            .send(AgentEvent::SwarmStarted {
                name: name.clone(),
                budget_usd,
            })
            .await;
        self.changed.notify_one();

        Ok(name)
    }

    /// The name of the swarm that still accepts work, if any.
    pub fn active_name(&self) -> Option<String> {
        self.lock_swarm()
            .as_ref()
            .filter(|swarm| swarm.is_active())
            .map(|swarm| swarm.name().to_owned())
    }

    /// Whether the active swarm has spent its whole budget.
    ///
    /// A turn that would start now would outspend it, so the member pauses
    /// before its first request instead.
    pub fn is_exhausted(&self) -> bool {
        self.lock_swarm()
            .as_ref()
            .is_some_and(|swarm| swarm.is_active() && swarm.is_exhausted())
    }

    /// Whether `agent` is a member of the active swarm.
    pub fn is_member(&self, agent: &AgentId) -> bool {
        let Some(name) = self.active_name() else {
            return false;
        };

        self.registry
            .snapshots_of(std::slice::from_ref(agent))
            .first()
            .is_some_and(|snapshot| member_of(snapshot, &name))
    }

    /// Whether the board is offered to `caller`: the coordinator or a member.
    pub fn offered_to(&self, caller: &AgentId) -> bool {
        self.active_name().is_some() && (caller.is_root() || self.is_member(caller))
    }

    /// The name a post from `caller` is signed with.
    pub fn sender_of(&self, caller: &AgentId) -> String {
        if caller.is_root() {
            return COORDINATOR.to_owned();
        }

        self.registry
            .snapshots_of(std::slice::from_ref(caller))
            .first()
            .map(|snapshot| snapshot.name.clone().unwrap_or_else(|| caller.to_string()))
            .unwrap_or_else(|| caller.to_string())
    }

    /// Every non-removed member of the active swarm, in id order.
    pub fn roster(&self) -> Vec<Addressee> {
        let Some(name) = self.active_name() else {
            return Vec::new();
        };

        self.registry
            .snapshots()
            .into_iter()
            .filter(|snapshot| member_of(snapshot, &name))
            .map(|snapshot| Addressee {
                id: snapshot.id.clone(),
                name: snapshot.name.unwrap_or_else(|| snapshot.id.to_string()),
                group: snapshot.group,
            })
            .collect()
    }

    /// Post to the board, journaling before delivering.
    ///
    /// The post notifies whatever its text mentions: a member is woken with every
    /// post it has not read, and a mention of the coordinator queues a notice for
    /// its next turn. Delivery failures are collected, because one failed member
    /// must not stop the others from reading.
    pub async fn post(
        &self,
        from: &str,
        text: String,
        done: bool,
    ) -> Result<dx_tools::board_tools::Posted, String> {
        self.publish(from, text, done, true).await
    }

    /// Post to the board with fixed recipients, whatever the text names.
    ///
    /// For the runtime's own posts, whose text names the members it reports on
    /// without addressing them: a landing report is for the coordinator even
    /// though it quotes the swarm.
    pub async fn post_to(
        &self,
        from: &str,
        to: Vec<String>,
        text: String,
        done: bool,
    ) -> Result<dx_tools::board_tools::Posted, String> {
        self.publish_to(from, to, text, done, true).await
    }

    /// Post a note to fixed recipients that wakes nobody.
    ///
    /// For the board traffic dx writes on its own account after the work is
    /// done: the frontend renders it, and no member pays for a turn over a
    /// mention in it. `/swarm finish` reports to the user in a summary that names
    /// every member and its branch, so those names are the report and not an
    /// address.
    pub async fn note_to(
        &self,
        from: &str,
        to: Vec<String>,
        text: String,
    ) -> Result<dx_tools::board_tools::Posted, String> {
        self.publish_to(from, to, text, false, false).await
    }

    /// The whole swarm, or `None` when this session never ran one.
    pub fn view(&self) -> Option<SwarmView> {
        self.lock_swarm().as_ref().map(|swarm| SwarmView {
            name: swarm.name().to_owned(),
            phase: swarm.phase(),
            budget_usd: swarm.budget().render(),
            spent_usd: swarm.spent().render(),
            posts: swarm.board().posts().to_vec(),
            integration: swarm.integration().cloned(),
        })
    }

    /// The worktree the active swarm's members land on, once one exists.
    pub fn integration(&self) -> Option<Worktree> {
        self.lock_swarm()
            .as_ref()
            .and_then(|swarm| swarm.integration().cloned())
    }

    /// Record the integration worktree, journaling the first one.
    ///
    /// The first worktree member creates it; every later member joins it, so a
    /// resumed session needs the record once, not once per member.
    pub async fn set_integration(&self, worktree: Worktree) {
        let recorded = {
            let mut guard = self.lock_swarm();
            let Some(swarm) = guard.as_mut() else {
                return;
            };

            // The branch and its path are what this record says. A restored
            // worktree carries no ignored paths, so comparing the whole value
            // would journal the same branch again after a resume.
            if swarm
                .integration()
                .is_some_and(|known| known.path == worktree.path && known.branch == worktree.branch)
            {
                return;
            }

            swarm.set_integration(worktree.clone());

            (swarm.name().to_owned(), worktree)
        };
        let (name, worktree) = recorded;

        self.append(JournalRecord::SwarmIntegration {
            name,
            branch: worktree.branch.clone(),
            path: worktree.path.display().to_string(),
            base_commit: worktree.base_commit.clone(),
        })
        .await;
    }

    /// The worktree one member works in, when it has one.
    pub fn member_worktree(&self, agent: &AgentId) -> Option<Worktree> {
        if !self.is_member(agent) {
            return None;
        }

        self.registry
            .snapshots_of(std::slice::from_ref(agent))
            .first()
            .and_then(|snapshot| snapshot.worktree.clone())
    }

    /// Whether `address` names the board: `all`, or a member by id, name, or
    /// group.
    ///
    /// The composer uses this to tell a swarm member from a plain child while a
    /// swarm is live: only the first is delivered through the board.
    pub fn addresses(&self, address: &str) -> bool {
        if self.active_name().is_none() {
            return false;
        }

        if address == ALL {
            return true;
        }

        self.roster().iter().any(|member| {
            member.id.as_str() == address
                || member.name == address
                || member.group.as_deref() == Some(address)
        })
    }

    /// The ids of the active swarm's members, in id order.
    pub fn member_ids(&self) -> Vec<AgentId> {
        self.member_snapshots()
            .into_iter()
            .map(|snapshot| snapshot.id)
            .collect()
    }

    /// Each member's display name and state, in id order.
    pub fn members_by_status(&self) -> Vec<(String, ChildStatus)> {
        self.member_snapshots()
            .into_iter()
            .map(|snapshot| {
                let name = snapshot.name.unwrap_or_else(|| snapshot.id.to_string());

                (name, snapshot.status)
            })
            .collect()
    }

    /// The posts after `since`, sent by `from`, at most `limit`.
    pub fn read(&self, since: Option<u64>, from: Option<&str>, limit: Option<usize>) -> Vec<Post> {
        self.lock_swarm()
            .as_ref()
            .map(|swarm| {
                swarm
                    .board()
                    .read(since, from, limit)
                    .into_iter()
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Post the brief of a member that just joined.
    ///
    /// The member's first turn already carries the prompt, so the brief is
    /// recorded and marked read for it instead of waking it.
    pub async fn member_joined(&self, request: &SpawnRequest) -> Result<(), String> {
        let Some(swarm) = request.swarm.as_deref() else {
            return Ok(());
        };

        if self.active_name().as_deref() != Some(swarm) {
            return Ok(());
        }

        // An unnamed member is addressed by the id it was spawned with, so this
        // is always a real address.
        let target = request
            .name
            .clone()
            .unwrap_or_else(|| request.id.to_string());

        let brief = brief_for(request);

        // The brief is the member's own, so it opens with the member's address:
        // the post reads the way every other post does. It is addressed to that
        // member alone, whatever else its text names.
        let posted = self
            .publish_to(
                COORDINATOR,
                vec![target.clone()],
                format!("@{target} {brief}"),
                false,
                false,
            )
            .await?;

        // Its first turn already carries the prompt, so the brief is read, not
        // delivered: a wake here would burn a whole extra turn. Marking it read
        // is still a claim about what the member has seen, so it obeys the same
        // rule as any other read: a post that arrived while the member was
        // registering stays unread, and the end of its first turn hands it over.
        if let Ok(ids) = self.registry.resolve(&target) {
            for id in ids {
                self.record_board_read(&id, &[posted.post.id]).await;
            }
        }

        // A member that joins a quiet swarm changes what the watchdog watches,
        // and it may never post before going quiet itself.
        self.changed.notify_one();

        Ok(())
    }

    /// Record spend against the active swarm.
    ///
    /// The coordinator counts only for records after [`Self::start`], and a child
    /// only while it is a member. An unknown cost counts as zero and is warned
    /// about once; exhaustion is announced once and soft-stops the members that
    /// are working.
    /// Account for a spend against the active swarm.
    ///
    /// The budget, the journal records, the exhaustion post, and any soft stop
    /// all finish before this returns. Display events are returned for the
    /// caller to publish in its own cancellation scope, so a full stream can
    /// never hold accounting or enforcement back.
    pub async fn record_spend(&self, agent: &AgentId, cost: Option<Decimal>) -> Vec<AgentEvent> {
        let counted = if agent.is_root() {
            let seen = self.root_seen.fetch_add(1, Ordering::SeqCst) + 1;

            seen > self.root_from.load(Ordering::SeqCst)
        } else {
            self.is_member(agent)
        };

        if !counted {
            return Vec::new();
        }

        let recorded = {
            let mut guard = self.lock_swarm();
            let Some(swarm) = guard.as_mut().filter(|swarm| swarm.is_active()) else {
                return Vec::new();
            };

            let before = swarm.spent();
            let outcome = swarm.record_spend(cost);
            let spent = swarm.spent();
            let exhausted = swarm.is_exhausted();

            (
                swarm.name().to_owned(),
                outcome,
                swarm.budget(),
                spent,
                spent != before,
                exhausted,
            )
        };
        let (name, outcome, budget, spent, changed, exhausted) = recorded;

        // One record per request is one record too many: a request whose cost is
        // zero, or that the provider reports no cost for, leaves the total where
        // it was, and every record rebuilds the whole board in every frontend.
        // Only a spend that moved is worth either, and only a reported cost can
        // move it.
        if changed {
            self.append(JournalRecord::SwarmSpend {
                name: name.clone(),
                spent_usd: spent.render(),
            })
            .await;
        }

        let mut notifications = Vec::new();

        match outcome {
            SpendOutcome::Ok => {
                if changed {
                    notifications.push(AgentEvent::SwarmBudget {
                        name,
                        budget_usd: budget.render(),
                        spent_usd: spent.render(),
                        exhausted,
                    });
                }
            }
            SpendOutcome::UnknownCost => {
                notifications.push(AgentEvent::Warning {
                    message: "swarm spend excludes requests with unknown cost".to_owned(),
                });
            }
            SpendOutcome::Exhausted => {
                notifications.push(AgentEvent::SwarmBudget {
                    name: name.clone(),
                    budget_usd: budget.render(),
                    spent_usd: spent.render(),
                    exhausted,
                });

                // Enforcement is part of accounting, not of display: the soft
                // stop takes effect before anything waits for stream capacity.
                let working: Vec<AgentId> = self
                    .working_members()
                    .into_iter()
                    .map(|snapshot| snapshot.id)
                    .collect();

                self.registry.soft_stop(&working);

                let text = format!(
                    "@all budget of {} exhausted ({} spent); working members pause after their \
                     current step; raise it with /swarm budget <usd>",
                    dx_core::usage::format_usd(budget),
                    dx_core::usage::format_usd(spent)
                );

                // Nobody is woken by this one: at exhaustion a wake would be the
                // next turn's spend.
                if let Ok((_, posted)) = self.publish_owned(DX, text, false, false).await {
                    notifications.extend(posted);
                }
            }
        }

        notifications
    }

    /// Raise the budget, and tell the coordinator what is still paused.
    ///
    /// A budget below what the swarm already spent is refused: it would report
    /// every later request as an overspend and pause members for money that is
    /// already gone. Paused members are never woken by a raise: they continue
    /// when someone messages them.
    pub async fn raise_budget(&self, budget: Decimal) -> Result<(), String> {
        let (name, spent, exhausted) = {
            let mut guard = self.lock_swarm();
            let Some(swarm) = guard.as_mut().filter(|swarm| swarm.is_active()) else {
                return Err(NO_SWARM.to_owned());
            };

            if budget < swarm.spent() {
                return Err(format!(
                    "the swarm already spent {}; the budget cannot go below that",
                    dx_core::usage::format_usd(swarm.spent())
                ));
            }

            swarm.raise_budget(budget)?;

            (swarm.name().to_owned(), swarm.spent(), swarm.is_exhausted())
        };
        let budget_usd = budget.render();

        self.append(JournalRecord::SwarmBudget {
            name: name.clone(),
            budget_usd: budget_usd.clone(),
        })
        .await;

        let paused = self
            .paused_members()
            .into_iter()
            .map(|snapshot| {
                format!(
                    "@{}",
                    snapshot.name.unwrap_or_else(|| snapshot.id.to_string())
                )
            })
            .collect::<Vec<_>>();
        let text = format!(
            "@coordinator budget raised to {}; paused: {}",
            dx_core::usage::format_usd(budget),
            if paused.is_empty() {
                "nobody".to_owned()
            } else {
                paused.join(", ")
            }
        );

        // Authored by dx, the system sender, so the coordinator reads it as a
        // note about the budget and not as one of its own posts. The paused
        // members it names are told nothing: they continue when someone
        // messages them.
        let (_, posted) = self
            .publish_to_owned(DX, vec![COORDINATOR.to_owned()], text, false, false)
            .await?;
        let mut notifications = vec![AgentEvent::SwarmBudget {
            name,
            budget_usd,
            spent_usd: spent.render(),
            exhausted,
        }];
        notifications.extend(posted);
        self.publish_notifications(notifications).await;

        Ok(())
    }

    /// Mark the swarm done and journal the transition, returning its name.
    async fn mark_done_transition(&self) -> Option<String> {
        let name = {
            let mut guard = self.lock_swarm();
            let swarm = guard.as_mut()?;

            if swarm.phase() != SwarmPhase::Live {
                return None;
            }

            swarm.mark_done();
            swarm.name().to_owned()
        };

        self.append(JournalRecord::SwarmDone { name: name.clone() })
            .await;
        Some(name)
    }

    /// Mark the swarm done: it still accepts posts, and the watchdog stops.
    #[cfg(test)]
    pub async fn mark_done(&self) {
        if let Some(name) = self.mark_done_transition().await {
            self.events.send(AgentEvent::SwarmDone { name }).await;
        }
    }

    /// Finish the swarm, returning what `/swarm finish` reports.
    ///
    /// The board stays as read-only history: later posts are refused because the
    /// swarm is no longer active.
    pub async fn finish(&self) -> Option<FinishedSwarm> {
        let members = self
            .roster()
            .into_iter()
            .map(|member| member.name)
            .collect::<Vec<_>>();
        let (name, spent) = {
            let mut guard = self.lock_swarm();
            let swarm = guard.as_mut().filter(|swarm| swarm.is_active())?;

            swarm.finish();

            (swarm.name().to_owned(), swarm.spent())
        };

        self.append(JournalRecord::SwarmFinished {
            name: name.clone(),
            spent_usd: spent.render(),
        })
        .await;

        self.events
            .send(AgentEvent::SwarmFinished {
                name: name.clone(),
                spent_usd: spent.render(),
                integration_branch: self.integration().and_then(|worktree| worktree.branch),
            })
            .await;
        self.changed.notify_one();

        Some(FinishedSwarm {
            name,
            spent,
            members,
        })
    }

    /// Take over the swarm a resumed session left behind.
    ///
    /// A finished swarm comes back as history: it is present, and inactive. A
    /// live one comes back watching, with the posts its coordinator never read
    /// queued again for the next delivery.
    pub fn restore(&self, swarm: Option<Swarm>) {
        let unread = {
            let mut guard = self.lock_swarm();

            if let Some(swarm) = guard.as_mut() {
                // A restored live swarm watches for quiet again from here.
                swarm.watchdog_mut().rearm();
            }

            *guard = swarm;

            // A post the coordinator never read when the session ended is still
            // on the board, and the board's own cursor says so. It is queued
            // again for a live swarm, so a resume delivers what a crash between
            // the post and the notice would otherwise lose.
            guard
                .as_ref()
                .filter(|swarm| swarm.is_active())
                .filter(|swarm| {
                    !swarm
                        .board()
                        .unread_for(COORDINATOR, &[COORDINATOR])
                        .is_empty()
                })
                .map(|swarm| swarm.name().to_owned())
        };

        // Notices belong to the session that queued them: delivering one into
        // the session switched to would put another swarm's post in its
        // conversation and journal a cursor for a swarm that is gone. The one
        // exception is what the restored session's own board still holds unread.
        *self
            .notices
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = unread;

        // A pause the session left behind holds nothing off in this one: the
        // restored swarm is watched from its own records, not from the state a
        // previous process had when it stopped.
        self.user_paused.store(false, Ordering::SeqCst);

        self.root_from
            .store(self.root_seen.load(Ordering::SeqCst), Ordering::SeqCst);
        self.changed.notify_one();
    }

    /// Take the board notice the coordinator has not been handed yet.
    ///
    /// The posts are read now, against the persisted cursor: a post that arrived
    /// after the notice was queued is part of the same delivery, and nothing is
    /// rendered twice.
    pub fn drain_notices(&self) -> Vec<BoardNotice> {
        let queued = self
            .notices
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();

        let Some(swarm) = queued else {
            return Vec::new();
        };

        self.coordinator_notice(&swarm)
            .map(|(text, upto)| vec![BoardNotice { swarm, text, upto }])
            .unwrap_or_default()
    }

    /// Queue a notice again after its delivery failed.
    ///
    /// A post that arrived while delivery was failing already queued itself, so
    /// only an empty queue is restored.
    pub(crate) fn requeue_notice(&self, swarm: &str) {
        let mut notices = self
            .notices
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        if notices.is_none() && self.active_name().as_deref() == Some(swarm) {
            *notices = Some(swarm.to_owned());
        }
    }

    /// Move the coordinator's read cursor past a delivered notice.
    pub async fn mark_coordinator_read(&self, upto: u64) {
        self.mark_read(COORDINATOR, upto).await;
    }

    /// Move one member's read cursor past the posts a turn is starting with.
    ///
    /// The member loop calls this when a turn begins with a board notice, so the
    /// cursor records what the member was actually handed rather than what was
    /// queued for it.
    pub async fn mark_member_read(&self, agent: &AgentId, upto: u64) {
        self.mark_read(agent.as_str(), upto).await;
        self.registry.board_seen(agent, upto);
    }

    /// Move a reader's cursor past the posts it has seen itself.
    ///
    /// The cursor moves to the newest id seen only when every post that mentions
    /// the reader up to it has been seen: a read narrowed by `from`, paged past a
    /// gap with `since`, or cut off by `limit` shows part of the board, and
    /// marking the rest read would skip posts the reader never saw. The same rule
    /// keeps a member's joining brief from marking read a post that arrived while
    /// the member was registering and is still waiting in its inbox.
    pub async fn record_board_read(&self, reader: &AgentId, seen: &[u64]) {
        // The roster is read before the board lock: the registry lock is never
        // taken while the swarm lock is held.
        let addressee = if reader.is_root() {
            None
        } else {
            match self
                .roster()
                .into_iter()
                .find(|member| &member.id == reader)
            {
                Some(addressee) => Some(addressee),
                None => return,
            }
        };
        let key = addressee
            .as_ref()
            .map_or(COORDINATOR, |addressee| addressee.id.as_str());
        let keys = addressee
            .as_ref()
            .map_or_else(|| vec![COORDINATOR.to_owned()], reader_keys);

        let upto = {
            let guard = self.lock_swarm();
            let Some(swarm) = guard.as_ref() else {
                return;
            };

            let board = swarm.board();
            let cursor = board.last_read(key);
            let Some(highest) = seen.iter().copied().filter(|id| *id > cursor).max() else {
                return;
            };
            let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
            let skipped = board
                .unread_for(key, &keys)
                .into_iter()
                .any(|post| post.id <= highest && !seen.contains(&post.id));

            if skipped {
                return;
            }

            highest
        };

        if reader.is_root() {
            self.mark_coordinator_read(upto).await;
        } else {
            self.mark_member_read(reader, upto).await;
        }
    }

    /// Move one reader's read cursor and journal it.
    ///
    /// A cursor never moves backwards and re-reading what it already covers is
    /// not a new record, so the journal holds one record per real move.
    async fn mark_read(&self, reader: &str, upto: u64) {
        let name = {
            let mut guard = self.lock_swarm();
            let Some(swarm) = guard.as_mut() else {
                return;
            };

            if swarm.board().last_read(reader) >= upto {
                return;
            }

            swarm.board_mut().mark_read(reader, upto);
            swarm.name().to_owned()
        };

        self.append(JournalRecord::BoardRead {
            swarm: name,
            reader: reader.to_owned(),
            upto,
        })
        .await;
    }

    /// The board notice a member still owes, and its newest post id.
    ///
    /// A wake that is not a board post — `agent_steer` — carries it, so a member
    /// woken by a message is handed the posts it never saw instead of finding
    /// them only when someone posts next. `None` when nothing is unread.
    pub fn unread_notice(&self, agent: &AgentId) -> Option<(String, u64)> {
        let swarm = self.active_name()?;
        let reader = self
            .roster()
            .into_iter()
            .find(|member| &member.id == agent)?;

        self.notice_for(&swarm, &reader)
    }

    /// The board notice for one reader, and its newest post id.
    fn notice_for(&self, swarm: &str, reader: &Addressee) -> Option<(String, u64)> {
        // A post the member's running turn was handed at a step boundary is read
        // as far as this notice is concerned: the cursor moves when that turn
        // ends, and carrying the post again in the meantime would show it twice.
        let delivered = self.registry.delivered_board(&reader.id);
        let keys = reader_keys(reader);
        let keys: Vec<&str> = keys.iter().map(String::as_str).collect();
        let posts: Vec<Post> = self
            .lock_swarm()
            .as_ref()?
            .board()
            .unread_for(reader.id.as_str(), &keys)
            .into_iter()
            .filter(|post| post.id > delivered)
            .cloned()
            .collect();
        let upto = posts.last()?.id;
        let references: Vec<&Post> = posts.iter().collect();

        Some((render_notice(swarm, &references), upto))
    }

    /// The coordinator's notice, which is the root read cursor's keys.
    fn coordinator_notice(&self, swarm: &str) -> Option<(String, u64)> {
        let posts: Vec<Post> = self
            .lock_swarm()
            .as_ref()?
            .board()
            .unread_for(COORDINATOR, &[COORDINATOR])
            .into_iter()
            .cloned()
            .collect();
        let upto = posts.last()?.id;
        let references: Vec<&Post> = posts.iter().collect();

        Some((render_notice(swarm, &references), upto))
    }

    /// The newest post id on the active swarm's board, or zero.
    ///
    /// A waiter reads this before it waits, so a post that lands in between is
    /// part of the next wake instead of being missed.
    pub fn board_version(&self) -> u64 {
        self.lock_swarm()
            .as_ref()
            .and_then(|swarm| swarm.board().posts().last().map(|post| post.id))
            .unwrap_or(0)
    }

    /// The posts mentioning the coordinator that it has not read yet.
    pub fn unread_for_coordinator(&self) -> Vec<Post> {
        self.lock_swarm()
            .as_ref()
            .map(|swarm| {
                swarm
                    .board()
                    .unread_for(COORDINATOR, &[COORDINATOR])
                    .into_iter()
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Wait until the board holds a post newer than `version`.
    ///
    /// A post signals this before anything else happens with it, so a caller
    /// that read the cursor first cannot miss one that landed in between: the
    /// signal is stored until somebody waits for it.
    pub async fn wait_for_post(&self, version: u64) {
        loop {
            let signalled = self.posts.notified();

            if self.board_version() != version {
                return;
            }

            signalled.await;
        }
    }

    /// Take the posts mentioning the coordinator that it has not read, and
    /// move its read cursor past them.
    ///
    /// This is `agent_wait`'s delivery: the tool hands the text to the model, so
    /// the same posts must not also be delivered as a notice at the next turn
    /// boundary, and a resumed session must not hand them over again. Both come
    /// from the persisted cursor, and the notice queued for the boundary is
    /// dropped with them.
    ///
    /// The cursor moves here, before the tool's result reaches the conversation:
    /// a call cancelled in that window, or a process that dies in it, leaves the
    /// posts marked read without the model having acted on them. That is the
    /// same trade the reports make in `AgentRegistry::consume_notices`, but not
    /// the same window: the notice there is dropped last, with no write behind
    /// it, while the cursor costs one journal append every time it moves — once
    /// for the take `agent_wait` starts with, and again for each take in its
    /// wait loop.
    pub async fn take_coordinator_posts(&self) -> Vec<Post> {
        let posts = self.unread_for_coordinator();
        let Some(upto) = posts.last().map(|post| post.id) else {
            return Vec::new();
        };

        self.mark_coordinator_read(upto).await;

        // The queued notice only says "the coordinator has posts it has not been
        // handed": that is no longer true for this swarm, and leaving it queued
        // would keep the next post from waking an idle parent. The swarm lock is
        // taken inside the notices lock; nothing takes them the other way round.
        let active = self.active_name();

        {
            let mut notices = self
                .notices
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            if *notices == active && self.unread_for_coordinator().is_empty() {
                *notices = None;
            }
        }

        posts
    }

    /// Number, journal, announce, and deliver one post addressed by its text.
    ///
    /// The text is the post's only addressing: every `@mention` in it is resolved
    /// against the roster, so what the board stores, what wakes a member, and what
    /// a reader sees are the same words.
    async fn publish(
        &self,
        from: &str,
        text: String,
        done: bool,
        wake_members: bool,
    ) -> Result<dx_tools::board_tools::Posted, String> {
        let to = board::mentions(&text);

        self.publish_to(from, to, text, done, wake_members).await
    }

    /// Number, journal, announce, and deliver one post to fixed recipients.
    ///
    /// This is how dx addresses the posts it writes on its own account. Their
    /// text still names the members it talks about, because a reader has to see
    /// who owes what, but naming them must not hand the post to them: a chase
    /// addressed to the members it names quotes its own header on the next chase
    /// and delivers a coordinator-only instruction to them. A member's or the
    /// coordinator's own post is addressed by its text through [`Self::publish`].
    async fn publish_owned(
        &self,
        from: &str,
        text: String,
        done: bool,
        wake_members: bool,
    ) -> Result<(dx_tools::board_tools::Posted, Vec<AgentEvent>), String> {
        let to = board::mentions(&text);

        self.publish_to_owned(from, to, text, done, wake_members)
            .await
    }

    async fn publish_to(
        &self,
        from: &str,
        to: Vec<String>,
        text: String,
        done: bool,
        wake_members: bool,
    ) -> Result<dx_tools::board_tools::Posted, String> {
        let (mut posted, notifications, context) =
            self.post_owned(from, to, text, done, wake_members).await?;

        self.publish_notifications(notifications).await;
        self.deliver_post(&mut posted, context);

        Ok(posted)
    }

    async fn publish_notifications(&self, notifications: Vec<AgentEvent>) {
        for event in notifications {
            self.events.send(event).await;
        }
    }

    /// Publish notifications in order unless asked to stop first. Returns false
    /// when stop won the race; the caller must not deliver the post.
    async fn publish_notifications_until(
        &self,
        notifications: Vec<AgentEvent>,
        stop: &CancellationToken,
    ) -> bool {
        for event in notifications {
            if stop.is_cancelled() {
                return false;
            }

            // A closed display receiver does not cancel the durable post or
            // its notice delivery; only the owner's stop signal does.
            tokio::select! {
                biased;
                () = stop.cancelled() => return false,
                _ = self.events.send(event) => {}
            }
        }

        !stop.is_cancelled()
    }

    /// Number, journal, and deliver one post without awaiting display capacity.
    ///
    /// Every durable and live state change—including the `SwarmDone` transition
    /// of a final post—finishes before the returned notifications are published
    /// in their original order by the caller.
    async fn publish_to_owned(
        &self,
        from: &str,
        to: Vec<String>,
        text: String,
        done: bool,
        wake_members: bool,
    ) -> Result<(dx_tools::board_tools::Posted, Vec<AgentEvent>), String> {
        let (mut posted, notifications, context) =
            self.post_owned(from, to, text, done, wake_members).await?;

        self.deliver_post(&mut posted, context);

        Ok((posted, notifications))
    }

    /// Mutate the board, journal the post and any `SwarmDone` transition, and
    /// return the display events in their original order. Delivery to members
    /// and the coordinator happens after those events are published by the
    /// caller, or immediately for the notification-only callers.
    async fn post_owned(
        &self,
        from: &str,
        to: Vec<String>,
        text: String,
        done: bool,
        wake_members: bool,
    ) -> Result<(dx_tools::board_tools::Posted, Vec<AgentEvent>, PostDelivery), String> {
        // The roster is read before the board lock: the registry lock is never
        // taken while the swarm lock is held.
        let roster = self.roster();
        let published = {
            let mut guard = self.lock_swarm();
            let swarm = guard
                .as_mut()
                .filter(|swarm| swarm.is_active())
                .ok_or_else(|| NO_SWARM.to_owned())?;

            if done && from != COORDINATOR {
                return Err("only the coordinator can mark the swarm done".to_owned());
            }

            let mentioned = resolve_mentions(&to, from, &roster);
            let post = swarm
                .board_mut()
                .post(from, mentioned.named.clone(), text, done, now_ms());

            // Only a member's post re-arms the watchdog: it says the swarm moved.
            if re_arms_watchdog(from) {
                swarm.watchdog_mut().rearm();
            }

            (swarm.name().to_owned(), post, mentioned)
        };
        let (swarm, post, mentioned) = published;

        // Journaled before it is delivered, so a resumed session and a live one
        // see the same posts in the same order.
        self.append(JournalRecord::BoardPost {
            swarm: swarm.clone(),
            post: post.clone(),
        })
        .await;

        let mut notifications = vec![AgentEvent::BoardPosted {
            swarm: swarm.clone(),
            id: post.id,
            at_ms: post.at_ms,
            from: post.from.clone(),
            to: post.to.clone(),
            text: post.text.clone(),
            done: post.done,
        }];

        if done && let Some(name) = self.mark_done_transition().await {
            notifications.push(AgentEvent::SwarmDone { name });
        }

        let context = PostDelivery {
            swarm,
            roster,
            mentioned,
            wake_members,
        };

        Ok((
            dx_tools::board_tools::Posted {
                post,
                errors: Vec::new(),
                unmatched: Vec::new(),
            },
            notifications,
            context,
        ))
    }

    fn deliver_post(&self, posted: &mut dx_tools::board_tools::Posted, context: PostDelivery) {
        let PostDelivery {
            swarm,
            roster,
            mentioned,
            wake_members,
        } = context;

        posted.unmatched = mentioned.unmatched.clone();

        if wake_members {
            for member in &roster {
                if !mentioned.recipients.members.contains(&member.id) {
                    continue;
                }

                let Some((notice, upto)) = self.notice_for(&swarm, member) else {
                    continue;
                };

                // The cursor moves when a turn starts with the notice, not here:
                // a post buffered behind a working turn that is then interrupted
                // has not been read, and the next wake must carry it again.
                match self.registry.wake_board(&member.id, notice, upto) {
                    // An accepted wake is work the member now owes — a turn that
                    // starts, one that waits for a slot, or one behind the turn
                    // already running — so the swarm moved again.
                    Ok(_) => self.note_swarm_moved(),
                    Err(error) => posted.errors.push(error),
                }
            }
        }

        // One queued notice is enough: the text is rendered from the persisted
        // cursor when it is drained, so a later post is already inside it and an
        // earlier post is never shown twice.
        if mentioned.recipients.coordinator {
            let queued = {
                let mut notices = self
                    .notices
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                let fresh = notices.is_none();

                if fresh {
                    *notices = Some(swarm);
                }

                fresh
            };

            if queued && self.wake_on_finish {
                self.notify_idle();
            }
        }

        // A post that names `user` needs no delivery here: the frontend renders
        // the event this published above.

        self.changed.notify_one();
    }

    /// Wake the driver's idle loop, if it attached one.
    fn notify_idle(&self) {
        let wake = self
            .wake
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();

        if let Some(wake) = wake {
            wake.notify_one();
        }
    }

    fn working_members(&self) -> Vec<ChildSnapshot> {
        self.member_snapshots()
            .into_iter()
            .filter(|snapshot| snapshot.status.is_working() || snapshot.queued)
            .collect()
    }

    /// How many members of the active swarm are working right now.
    ///
    /// A plain child beside a swarm is not a member: `/swarm finish` would not
    /// stop it, so the two are counted apart.
    pub fn working_member_count(&self) -> usize {
        self.member_snapshots()
            .into_iter()
            .filter(|snapshot| snapshot.status.is_working())
            .count()
    }

    fn paused_members(&self) -> Vec<ChildSnapshot> {
        self.member_snapshots()
            .into_iter()
            .filter(|snapshot| snapshot.status == ChildStatus::Paused)
            .collect()
    }

    fn member_snapshots(&self) -> Vec<ChildSnapshot> {
        let Some(name) = self.active_name() else {
            return Vec::new();
        };

        self.registry
            .snapshots()
            .into_iter()
            .filter(|snapshot| member_of(snapshot, &name))
            .collect()
    }

    /// Whether every member of the active swarm is asleep, paused, or waiting
    /// for a slot: nothing is running and nothing is queued.
    fn members_quiet(&self) -> bool {
        self.member_snapshots()
            .iter()
            .all(|snapshot| !snapshot.status.is_working() && !snapshot.queued)
    }

    /// Fire the watchdog once if the swarm is quiet, live, not done, and still
    /// has money.
    ///
    /// A chased coordinator is a paid turn, so an exhausted swarm is never
    /// chased: its exhaustion notice has already said what to do about it. The
    /// swarm also has to have been quiet for [`dx_core::swarm::QUIET_GRACE`],
    /// and the coordinator's own turn has to be over: neither a coordinator that
    /// is thinking nor a member that just stopped is a stuck swarm. A turn
    /// blocked in `agent_wait` is over for this purpose — it waits for a report
    /// or a post, and the chase's own post is one. A swarm the user paused is
    /// never chased, however long it stays quiet.
    #[cfg(test)]
    pub(crate) async fn watchdog_step(&self) -> bool {
        self.watchdog_step_until(&CancellationToken::new()).await
    }

    /// One owner watchdog iteration that stops before delivering a post once
    /// its task is asked to stop.
    async fn watchdog_step_until(&self, stop: &CancellationToken) -> bool {
        if stop.is_cancelled() {
            return false;
        }

        let roster = self.roster();

        if roster.is_empty() || self.user_paused() {
            return false;
        }

        let quiet = self.members_quiet() && (!self.root_turn_running() || self.root_waiting());
        let owed = {
            let mut guard = self.lock_swarm();
            let Some(swarm) = guard
                .as_mut()
                .filter(|swarm| swarm.phase() == SwarmPhase::Live && !swarm.is_exhausted())
            else {
                return false;
            };

            if !swarm
                .watchdog_mut()
                .check(quiet, false, tokio::time::Instant::now())
            {
                return false;
            }

            owed_by(swarm.board(), &roster)
        };

        let text = watchdog_text(&owed);

        // The chase is the coordinator's, whatever members its text names: they
        // are quoted so the coordinator knows what to ask them for, not addressed
        // to be woken or handed a coordinator-only instruction.
        let (mut posted, notifications, context) = match self
            .post_owned(DX, vec![COORDINATOR.to_owned()], text, false, false)
            .await
        {
            Ok(posted) => posted,
            Err(_) => return false,
        };

        let delivered = self.publish_notifications_until(notifications, stop).await;
        if delivered && !stop.is_cancelled() {
            self.deliver_post(&mut posted, context);
            true
        } else {
            false
        }
    }

    async fn append(&self, record: JournalRecord) {
        if let JournalRecord::BoardPost { post, .. } = &record {
            // A post is on the board before it is journaled, and a coordinator
            // blocked in `agent_wait` is waiting for exactly that: it is
            // signalled whether or not this session has a journal to write.
            self.posts.notify_one();

            // The same rule that re-arms the watchdog takes the hold off a
            // pause the user made: the swarm moved again.
            if re_arms_watchdog(&post.from) {
                self.note_swarm_moved();
            }
        }

        let Some(journal) = self.journal() else {
            return;
        };

        if let Err(_error) = journal.append(record).await {
            tracing::warn!(target: "dx::swarm", "cannot journal a swarm record");
        }
    }
}

impl Drop for SwarmHub {
    fn drop(&mut self) {
        self.shutdown.cancel();
    }
}

#[async_trait]
impl dx_tools::board_tools::SwarmBoard for SwarmHub {
    fn active_name(&self) -> Option<String> {
        SwarmHub::active_name(self)
    }

    fn offered_to(&self, caller: &AgentId) -> bool {
        SwarmHub::offered_to(self, caller)
    }

    fn sender_of(&self, caller: &AgentId) -> String {
        SwarmHub::sender_of(self, caller)
    }

    async fn post(
        &self,
        from: &str,
        text: String,
        done: bool,
    ) -> Result<dx_tools::board_tools::Posted, String> {
        SwarmHub::post(self, from, text, done).await
    }

    fn read(&self, since: Option<u64>, from: Option<&str>, limit: Option<usize>) -> Vec<Post> {
        SwarmHub::read(self, since, from, limit)
    }

    fn version(&self) -> u64 {
        SwarmHub::board_version(self)
    }

    async fn wait_for_post(&self, version: u64) {
        SwarmHub::wait_for_post(self, version).await
    }

    async fn take_coordinator_posts(&self) -> Vec<Post> {
        SwarmHub::take_coordinator_posts(self).await
    }

    fn note_root_waiting(&self, waiting: bool) {
        self.set_root_waiting(waiting);
    }
}

#[async_trait]
impl dx_tools::board_tools::BoardReads for SwarmHub {
    async fn record_read(&self, reader: &AgentId, seen: &[u64]) {
        SwarmHub::record_board_read(self, reader, seen).await;
    }
}

/// Whether a snapshot is a live member of the named swarm.
fn member_of(snapshot: &ChildSnapshot, swarm: &str) -> bool {
    snapshot.swarm.as_deref() == Some(swarm) && snapshot.status != ChildStatus::Removed
}

/// The keys a member answers to on the board.
fn reader_keys(reader: &Addressee) -> Vec<String> {
    let mut keys = vec![reader.id.to_string(), reader.name.clone()];

    if let Some(group) = &reader.group {
        keys.push(group.clone());
    }

    keys
}

/// What each member was last told: the first line of the latest post that
/// mentions it, or that it has none.
fn owed_by(board: &board::Board, roster: &[Addressee]) -> Vec<(String, String)> {
    roster
        .iter()
        .map(|member| {
            let addressed = board.posts().iter().rev().find(|post| {
                post.to.iter().any(|target| {
                    target == ALL
                        || target == member.id.as_str()
                        || target == &member.name
                        || member.group.as_deref() == Some(target.as_str())
                })
            });
            let what = addressed
                .map(|post| first_line(&post.text))
                .unwrap_or_else(|| "has no instructions yet".to_owned());

            (member.name.clone(), what)
        })
        .collect()
}

/// The first line of what a member was told, without the address it opens with.
///
/// A post opens by mentioning who must act, and the chase already names the
/// member it quotes: repeating the member's own address inside its owed line
/// reads as a stutter.
fn first_line(text: &str) -> String {
    strip_leading_address(text.lines().next().unwrap_or_default())
        .chars()
        .take(WATCHDOG_LINE_CHARS)
        .collect()
}

/// `line` without one leading `@address` and the punctuation that follows it.
fn strip_leading_address(line: &str) -> &str {
    let Some(rest) = line.strip_prefix('@') else {
        return line;
    };
    let end = rest
        .find(|character: char| {
            !(character.is_ascii_lowercase() || character.is_ascii_digit() || character == '-')
        })
        .unwrap_or(rest.len());
    let address = &line[..end + 1];
    let quoted = rest[end..].trim_start_matches(|character: char| {
        character.is_whitespace() || matches!(character, ':' | ',' | ';' | '-')
    });

    match quoted.is_empty() {
        true => address,
        false => quoted,
    }
}

/// The brief a joining member's post carries.
fn brief_for(request: &SpawnRequest) -> String {
    let text = request
        .brief
        .as_deref()
        .map(str::trim)
        .filter(|brief| !brief.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            request
                .prompt
                .split("\n\n")
                .next()
                .map(str::trim)
                .filter(|paragraph| !paragraph.is_empty())
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "(no brief)".to_owned());

    truncate_bytes(&text, BRIEF_BYTES)
}

/// Cut `text` to at most `limit` bytes without splitting a character.
fn truncate_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }

    let mut end = limit;

    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }

    text[..end].to_owned()
}

/// Turn a task into the swarm's name.
///
/// Lowercase, non-alphanumerics become `-`, dashes collapse and are trimmed, the
/// first four words survive, and the result is at most 24 bytes and shaped like a
/// member name. A task that yields nothing usable names the swarm `swarm`.
pub fn derive_swarm_name(task: &str) -> String {
    let mut words = Vec::new();

    for word in task.split_whitespace() {
        let mut cleaned = String::new();
        let mut pending_dash = false;

        for character in word.chars() {
            if character.is_ascii_alphanumeric() {
                if pending_dash && !cleaned.is_empty() {
                    cleaned.push('-');
                }

                pending_dash = false;
                cleaned.push(character.to_ascii_lowercase());
            } else {
                pending_dash = true;
            }
        }

        if !cleaned.is_empty() {
            words.push(cleaned);
        }

        if words.len() == SWARM_NAME_WORDS {
            break;
        }
    }

    let mut name = words.join("-");

    if name.len() > SWARM_NAME_BYTES {
        name = truncate_bytes(&name, SWARM_NAME_BYTES);
        name = name.trim_end_matches('-').to_owned();
    }

    if validate_member_name(&name).is_ok() {
        return name;
    }

    FALLBACK_SWARM_NAME.to_owned()
}

/// Unix milliseconds now, for the board's post stamps.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or_default()
}

/// Handle to the one swarm watchdog task so its owner can stop and join it.
pub struct WatchdogTask {
    stop: CancellationToken,
    handle: Option<tokio::task::JoinHandle<()>>,
    #[cfg(test)]
    fail_next_stop: bool,
}

impl WatchdogTask {
    /// Cancel the task's stop token and await its exit.
    pub(crate) async fn stop(mut self) -> Result<(), tokio::task::JoinError> {
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };

        #[cfg(test)]
        if self.fail_next_stop {
            handle.abort();
        }
        self.stop.cancel();

        handle.await
    }

    #[cfg(test)]
    pub(crate) fn fail_next_stop_for_test(&mut self) {
        self.fail_next_stop = true;
    }

    /// Await the task without cancelling it; used by tests to observe that
    /// dropping the hub itself stops the watchdog.
    #[cfg(test)]
    pub async fn wait(mut self) -> Result<(), tokio::task::JoinError> {
        let Some(handle) = self.handle.take() else {
            return Ok(());
        };

        handle.await
    }
}

impl Drop for WatchdogTask {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// Run the swarm watchdog until its stop token or the hub's shutdown token is
/// cancelled.
///
/// It waits on the registry for members to go quiet and on the hub's signal for a
/// post, so a quiet swarm costs nothing. A quiet swarm is chased only after it has
/// been quiet for [`dx_core::swarm::QUIET_GRACE`], so the timer is a third reason
/// to wake: every wake re-evaluates, and the watchdog itself decides whether the
/// quiet period is old enough to chase. The task never holds the hub across a
/// wait for registry changes: it upgrades a `Weak` for one step and drops it again,
/// so a session that is closed releases its journal instead of staying alive
/// behind the watchdog. Its owner stops and joins the task during teardown; a
/// dropped hub also cancels the shutdown token, which ends the task.
pub fn spawn_watchdog(hub: &Arc<SwarmHub>) -> WatchdogTask {
    let weak = Arc::downgrade(hub);
    let registry = hub.registry.clone();
    let changed = Arc::clone(&hub.changed);
    let shutdown = hub.shutdown.clone();
    let stop = CancellationToken::new();
    let task_stop = stop.clone();

    let handle = tokio::spawn(async move {
        loop {
            if task_stop.is_cancelled() || shutdown.is_cancelled() {
                return;
            }

            let (ids, quiet) = {
                let Some(hub) = weak.upgrade() else {
                    return;
                };

                let ids: Vec<AgentId> = hub.roster().into_iter().map(|member| member.id).collect();

                if !ids.is_empty() {
                    // Every wake asks again: this arms the quiet period, keeps it
                    // running, or posts the chase once it is old enough.
                    hub.watchdog_step_until(&task_stop).await;
                }

                let quiet = hub.members_quiet();

                (ids, quiet)
            };

            if ids.is_empty() {
                tokio::select! {
                    biased;
                    () = task_stop.cancelled() => return,
                    () = shutdown.cancelled() => return,
                    () = changed.notified() => {}
                }
            } else if quiet {
                // The grace period is the boundary a quiet swarm is chased at,
                // so the timer is a third reason to look again.
                tokio::select! {
                    biased;
                    () = task_stop.cancelled() => return,
                    () = shutdown.cancelled() => return,
                    () = changed.notified() => {}
                    () = tokio::time::sleep(dx_core::swarm::QUIET_GRACE) => {}
                }
            } else {
                tokio::select! {
                    biased;
                    () = task_stop.cancelled() => return,
                    () = shutdown.cancelled() => return,
                    _ = registry.wait_for_change(&ids, None) => {}
                }
            }
        }
    });

    WatchdogTask {
        stop,
        handle: Some(handle),
        #[cfg(test)]
        fail_next_stop: false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use dx_core::event::{AgentEvent, BoundedEvent, EventEmitter};
    use dx_core::policy::Mode;
    use dx_core::provider::ReasoningEffort;
    use dx_core::subagent::{
        AgentId, AgentLimits, AgentRegistry, AgentReport, ChildProfile, ChildStatus, Isolation,
        MemberCommand, MemberHandle, MemberLauncher, SpawnRequest,
    };
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    use dx_core::swarm::SwarmPhase;

    use super::{COORDINATOR, DX, SwarmHub, derive_swarm_name};
    use crate::children::SessionBinding;
    use crate::runtime::stream::Publisher;
    use dx_core::board::USER;

    fn dollars(value: &str) -> dx_core::usage::Decimal {
        dx_core::usage::Decimal::parse(value).expect("a dollar amount")
    }

    fn profile() -> ChildProfile {
        ChildProfile {
            route: None,
            model: "test/model".to_owned(),
            context_limit: 128_000,
            max_output_tokens: Some(8_192),
            supports_images: None,
            supports_reasoning: None,
            supports_parallel_tool_calls: None,
            reasoning_effort: ReasoningEffort::Default,
            reasoning_profile: dx_core::provider::ReasoningProfile::unknown(),
        }
    }

    fn request(id: &str, name: Option<&str>, swarm: Option<&str>) -> SpawnRequest {
        SpawnRequest {
            id: AgentId::new(id),
            role: "general".to_owned(),
            prompt: "work on the parser".to_owned(),
            swarm: swarm.map(str::to_owned),
            brief: None,
            system_prompt: None,
            isolation: Isolation::Shared,
            tools: None,
            profile: profile(),
            mode: Mode::Coding,
            session_id: "session-1".to_owned(),
            worktree: None,
            name: name.map(str::to_owned),
            group: None,
        }
    }

    fn report(id: &str, status: ChildStatus) -> AgentReport {
        AgentReport {
            agent: AgentId::new(id),
            role: "general".to_owned(),
            status,
            summary: "done".to_owned(),
            steps: 1,
            usage: dx_core::usage::Usage::default(),
            worktree: None,
            elapsed_ms: 1,
        }
    }

    /// A turn a holding launcher kept in flight.
    struct HeldTurn {
        agent: String,
        input: String,
        soft_stop: CancellationToken,
    }

    /// Runs every turn to completion, recording what each member was given.
    ///
    /// It marks the board posts of a wake read when the turn starts, the way the
    /// member loop does, so these tests see the same read cursor as a live swarm.
    #[derive(Clone)]
    struct RunningMembers {
        registry: AgentRegistry,
        hub: std::sync::Weak<SwarmHub>,
        turns: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl MemberLauncher for RunningMembers {
        fn launch(&self, request: SpawnRequest, mut handle: MemberHandle) {
            let registry = self.registry.clone();
            let hub = self.hub.clone();
            let turns = Arc::clone(&self.turns);

            tokio::spawn(async move {
                while let Some(command) = handle.commands.recv().await {
                    let MemberCommand::Turn { notice, input, .. } = command else {
                        continue;
                    };

                    // The member loop journals the two parts as separate
                    // messages; these tests read one text, as the model sees it.
                    let board_upto = notice.as_ref().map(|(upto, _)| *upto);
                    let text = match notice {
                        Some((_, notice)) if input.is_empty() => notice,
                        Some((_, notice)) => format!("{notice}\n\n{input}"),
                        None => input,
                    };

                    turns
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .push((request.id.to_string(), text));

                    if let (Some(upto), Some(hub)) = (board_upto, hub.upgrade()) {
                        hub.mark_member_read(&request.id, upto).await;
                    }

                    registry.end_turn(
                        report(request.id.as_str(), ChildStatus::Sleeping),
                        &AgentId::root(),
                    );
                }
            });
        }
    }

    /// Keeps every turn in flight, so the members stay working.
    #[derive(Clone, Default)]
    struct HoldingMembers {
        turns: Arc<Mutex<Vec<HeldTurn>>>,
    }

    impl MemberLauncher for HoldingMembers {
        fn launch(&self, request: SpawnRequest, mut handle: MemberHandle) {
            let turns = Arc::clone(&self.turns);

            tokio::spawn(async move {
                while let Some(command) = handle.commands.recv().await {
                    let MemberCommand::Turn {
                        notice,
                        input,
                        soft_stop,
                        ..
                    } = command
                    else {
                        continue;
                    };

                    let input = match notice {
                        Some((_, notice)) if input.is_empty() => notice,
                        Some((_, notice)) => format!("{notice}\n\n{input}"),
                        None => input,
                    };

                    turns
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .push(HeldTurn {
                            agent: request.id.to_string(),
                            input,
                            soft_stop,
                        });
                }
            });
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Launcher {
        Running,
        Holding,
    }

    struct Fixture {
        hub: Arc<SwarmHub>,
        registry: AgentRegistry,
        turns: Arc<Mutex<Vec<(String, String)>>>,
        held: Arc<Mutex<Vec<HeldTurn>>>,
        events: mpsc::Receiver<BoundedEvent>,
        wake: Arc<tokio::sync::Notify>,
        journal: Option<(tempfile::TempDir, Arc<crate::session::SessionJournal>)>,
    }

    impl Fixture {
        fn running() -> Self {
            Self::build(Launcher::Running, false)
        }

        fn holding() -> Self {
            Self::build(Launcher::Holding, false)
        }

        fn running_with_journal() -> Self {
            Self::build(Launcher::Running, true)
        }

        fn holding_with_journal() -> Self {
            Self::build(Launcher::Holding, true)
        }

        fn build(launcher: Launcher, with_journal: bool) -> Self {
            let registry = AgentRegistry::new(AgentLimits::default());
            let (sink, events) = dx_core::BoundedEventSink::new(256);
            let emitter = sink.emitter(tokio_util::sync::CancellationToken::new());
            let wake = Arc::new(tokio::sync::Notify::new());
            let turns = Arc::new(Mutex::new(Vec::new()));
            let held = Arc::new(Mutex::new(Vec::new()));

            let journal = if with_journal {
                let dir = tempfile::TempDir::new().expect("temp dir");
                let paths = crate::state::StatePaths {
                    root: dir.path().to_path_buf(),
                    sessions: dir.path().join("sessions"),
                    usage: dir.path().join("usage"),
                };
                let journal = crate::session::SessionJournal::pending(
                    &paths,
                    dir.path(),
                    Some("openrouter:vendor/model".to_owned()),
                    Mode::Coding,
                    ReasoningEffort::Default,
                    None,
                    None,
                )
                .expect("journal");

                Some((dir, Arc::new(journal)))
            } else {
                None
            };

            let binding = Arc::new(Mutex::new(SessionBinding {
                id: "session-1".to_owned(),
                journal: journal.as_ref().map(|(_, journal)| Arc::clone(journal)),
            }));
            let hub = Arc::new(SwarmHub::new(
                registry.clone(),
                binding,
                emitter,
                Arc::new(Mutex::new(Some(Arc::clone(&wake)))),
                true,
                dollars("5"),
            ));

            match launcher {
                // The hub is built first: a member loop that marks its read
                // cursor needs the hub the registry belongs to.
                Launcher::Running => registry.set_launcher(Arc::new(RunningMembers {
                    registry: registry.clone(),
                    hub: Arc::downgrade(&hub),
                    turns: Arc::clone(&turns),
                })),
                Launcher::Holding => registry.set_launcher(Arc::new(HoldingMembers {
                    turns: Arc::clone(&held),
                })),
            }

            Self {
                hub,
                registry,
                turns,
                held,
                events,
                wake,
                journal,
            }
        }

        /// Start the one swarm these tests run, and return the name dx derived.
        async fn start(&self) -> String {
            self.hub
                .start("fix the auth flow", dollars("5"))
                .await
                .expect("started")
        }

        fn register(&self, id: &str, name: Option<&str>, swarm: Option<&str>) {
            self.register_grouped(id, name, None, swarm);
        }

        fn register_grouped(
            &self,
            id: &str,
            name: Option<&str>,
            group: Option<&str>,
            swarm: Option<&str>,
        ) {
            let mut request = request(id, name, swarm);

            request.group = group.map(str::to_owned);
            self.registry
                .register(request)
                .expect("a member registered");
        }

        /// Wait until the holding launcher has taken `count` turns.
        async fn held(&self, count: usize) {
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    if self
                        .held
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .len()
                        >= count
                    {
                        return;
                    }

                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the members started their turns");
        }

        /// Wait until no member is working.
        async fn quiet(&self) {
            assert!(
                self.registry.wait_for_change(&[], None).await,
                "the members settle"
            );
        }

        /// What the swarm has spent, as the tests read it off the view.
        fn spent(&self) -> Option<dx_core::usage::Decimal> {
            self.hub
                .view()
                .and_then(|view| dx_core::usage::Decimal::parse(&view.spent_usd))
        }

        /// Account for a spend and publish the display events in the fixture's
        /// stream, as an application producer does.
        async fn spend(&self, agent: &AgentId, cost: Option<dx_core::usage::Decimal>) {
            for event in self.hub.record_spend(agent, cost).await {
                self.hub.events.send(event).await;
            }
        }

        fn inputs(&self) -> Vec<(String, String)> {
            self.turns
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }

        fn woken(&self, agent: &str) -> Vec<String> {
            self.inputs()
                .into_iter()
                .filter(|(id, input)| id == agent && input.contains("<board_notice"))
                .map(|(_, input)| input)
                .collect()
        }

        /// The newest input a member was given by a launcher that keeps every
        /// turn in flight.
        fn last_held(&self, agent: &str) -> String {
            self.held
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .iter()
                .rev()
                .find(|turn| turn.agent == agent)
                .map(|turn| turn.input.clone())
                .expect("a turn in flight")
        }

        fn held_count(&self) -> usize {
            self.held
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .len()
        }

        /// How many records of one kind the journal holds.
        fn journaled(&self, kind: &str) -> usize {
            self.journal_kinds()
                .iter()
                .filter(|recorded| *recorded == kind)
                .count()
        }

        fn posts(&self) -> Vec<dx_core::board::Post> {
            self.hub.read(None, None, None)
        }

        fn events(&mut self) -> Vec<AgentEvent> {
            let mut collected = Vec::new();

            while let Ok(event) = self.events.try_recv() {
                collected.push(event.event);
            }

            collected
        }

        fn journal_kinds(&self) -> Vec<String> {
            let Some((dir, journal)) = &self.journal else {
                return Vec::new();
            };
            let path = dir
                .path()
                .join("sessions")
                .join(journal.id().as_str())
                .join("journal.jsonl");

            std::fs::read_to_string(path)
                .expect("journal")
                .lines()
                .map(|line| {
                    serde_json::from_str::<serde_json::Value>(line).expect("json line")["kind"]
                        .as_str()
                        .expect("a kind")
                        .to_owned()
                })
                .collect()
        }
    }

    #[tokio::test]
    async fn mention_wakes_only_the_members_it_addresses_and_groups_and_all_expand() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;

        fixture.register_grouped("a1", Some("worker-1"), Some("worker"), Some(&swarm));
        fixture.register_grouped("a2", Some("worker-2"), Some("worker"), Some(&swarm));
        fixture.register("a3", Some("verifier"), Some(&swarm));
        fixture.quiet().await;

        // One name.
        fixture
            .hub
            .post(COORDINATOR, "@worker-1 one".to_owned(), false)
            .await
            .expect("posted");
        fixture.quiet().await;

        assert_eq!(fixture.woken("a1").len(), 1);
        assert!(fixture.woken("a2").is_empty());
        assert!(fixture.woken("a3").is_empty());
        assert!(fixture.woken("a1")[0].contains("one"));

        // A group name expands to every member in it.
        fixture
            .hub
            .post(COORDINATOR, "@worker group".to_owned(), false)
            .await
            .expect("posted");
        fixture.quiet().await;

        assert_eq!(fixture.woken("a1").len(), 2);
        assert_eq!(fixture.woken("a2").len(), 1);
        assert!(fixture.woken("a3").is_empty());

        // `all` reaches everybody.
        fixture
            .hub
            .post(COORDINATOR, "@all everybody".to_owned(), false)
            .await
            .expect("posted");
        fixture.quiet().await;

        assert_eq!(fixture.woken("a1").len(), 3);
        assert_eq!(fixture.woken("a2").len(), 2);
        assert_eq!(fixture.woken("a3").len(), 1);
    }

    #[tokio::test]
    async fn directed_mentions_wake_a_sleeping_worker_once() {
        let fixture = Fixture::running();
        let swarm = fixture.start().await;

        fixture.register("a1", Some("peer"), Some(&swarm));
        fixture.register("a2", Some("worker"), Some(&swarm));
        fixture.register("a3", Some("src"), Some(&swarm));
        fixture.quiet().await;

        fixture
            .hub
            .post(USER, "please @worker check @worker again".to_owned(), false)
            .await
            .expect("posted");
        fixture.quiet().await;

        assert_eq!(fixture.woken("a2").len(), 1);
        assert!(
            fixture.woken("a2")[0].contains("please @worker check @worker again"),
            "the directed message is delivered: {:?}",
            fixture.woken("a2")
        );
        assert!(fixture.woken("a1").is_empty());
        assert!(fixture.woken("a3").is_empty());

        fixture
            .hub
            .post(
                "peer",
                "peer asks @worker to check @src/main.rs and `@src`".to_owned(),
                false,
            )
            .await
            .expect("posted");
        fixture.quiet().await;

        assert_eq!(fixture.woken("a2").len(), 2);
        assert!(
            fixture.woken("a2")[1].contains("peer asks @worker"),
            "{:?}",
            fixture.woken("a2")
        );
        assert!(fixture.woken("a1").is_empty());
        assert!(
            fixture.woken("a3").is_empty(),
            "a file path and a code span do not wake the src member"
        );
    }

    /// A post that mentions nobody is still a post: it is on the board for every
    /// member, and no member pays for a turn over it. A mention inside code is
    /// prose about the board, not a notification.
    #[tokio::test]
    async fn a_post_that_mentions_nobody_is_readable_and_wakes_nobody() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;

        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.register("a2", Some("verifier"), Some(&swarm));
        fixture.quiet().await;

        fixture
            .hub
            .post(
                COORDINATOR,
                "the parser lives in `@worker-1`'s crate; nothing to do yet".to_owned(),
                false,
            )
            .await
            .expect("posted");
        fixture.quiet().await;

        assert!(
            fixture.woken("a1").is_empty(),
            "a mention inside a code span wakes nobody"
        );
        assert!(fixture.woken("a2").is_empty());

        let posts = fixture.posts();
        let post = posts.last().expect("the post landed");

        assert!(post.to.is_empty(), "it is stored without a mention");
        assert!(
            post.text.contains("@worker-1"),
            "its text is kept as the poster wrote it: {}",
            post.text
        );
    }

    /// The mention list a post is stored with is what wakes a reader and what a
    /// member's notice is built from, so a member that is named by its id in the
    /// text hears about it as surely as one named by its address.
    #[tokio::test]
    async fn a_member_named_by_its_id_is_woken_too() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;

        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;

        fixture
            .hub
            .post(COORDINATOR, "@a1 take the parser".to_owned(), false)
            .await
            .expect("posted");
        fixture.quiet().await;

        assert_eq!(fixture.woken("a1").len(), 1);
        assert!(fixture.woken("a1")[0].contains("take the parser"));
    }

    /// A post that arrives between a member's registration and its brief must
    /// not be swallowed: marking the brief read may only move the cursor when
    /// nothing addressed to the member is left unseen below it.
    #[tokio::test]
    async fn a_post_addressed_while_a_member_joins_is_not_marked_read_by_the_brief() {
        let fixture = Fixture::holding();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.held(1).await;

        // A post to the whole swarm arrives while the member is still joining and
        // waits in its inbox.
        fixture
            .hub
            .post(COORDINATOR, "@all read the parser first".to_owned(), false)
            .await
            .expect("posted");

        let mut join = request("a1", Some("worker-1"), Some(&swarm));
        join.brief = Some("owns src/auth".to_owned());

        fixture.hub.member_joined(&join).await.expect("joined");

        fixture
            .registry
            .end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());
        fixture.held(2).await;

        let woken = fixture.last_held("a1");

        assert!(
            woken.contains("read the parser first"),
            "the post that arrived while the member joined is handed over: {woken}"
        );
    }

    #[tokio::test]
    async fn a_joining_members_brief_is_posted_and_marked_read_without_a_wake() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;

        let mut join = request("a1", Some("worker-1"), Some(&swarm));
        join.brief = Some("owns src/auth; done means the login test passes".to_owned());

        fixture.hub.member_joined(&join).await.expect("joined");

        let turns = fixture.inputs();
        let board_notices = turns
            .iter()
            .filter(|(_, input)| input.contains("<board_notice"))
            .count();

        assert_eq!(
            board_notices, 0,
            "the member's first turn already carries the prompt"
        );

        let posts = fixture.posts();
        let brief = posts.last().expect("a brief post");

        assert_eq!(brief.from, COORDINATOR);
        assert_eq!(brief.to, vec!["worker-1".to_owned()]);
        assert!(brief.text.contains("owns src/auth"));

        // It was marked read for the member, so the next post wakes it with the
        // next message only.
        fixture
            .hub
            .post(COORDINATOR, "@worker-1 next".to_owned(), false)
            .await
            .expect("posted");
        fixture.quiet().await;

        let woken = fixture.woken("a1");

        assert_eq!(woken.len(), 1);
        assert!(woken[0].contains("next"));
        assert!(
            !woken[0].contains("owns src/auth"),
            "the brief was marked read: {}",
            woken[0]
        );
    }

    /// A brief is the joining member's own: it may name the members it works
    /// with, and naming them must neither address it to them nor hand it over.
    #[tokio::test]
    async fn a_brief_is_addressed_to_its_member_whatever_its_text_names() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.register("a2", Some("verifier"), Some(&swarm));
        fixture.quiet().await;

        let mut join = request("a1", Some("worker-1"), Some(&swarm));
        join.brief = Some("owns src/auth; @verifier checks the login test".to_owned());

        fixture.hub.member_joined(&join).await.expect("joined");

        let brief = fixture.posts().last().cloned().expect("a brief post");

        assert_eq!(
            brief.to,
            vec!["worker-1".to_owned()],
            "the brief is the member's own address and nobody else's"
        );
        assert!(
            brief.text.contains("@verifier"),
            "its text is kept as the coordinator wrote it: {}",
            brief.text
        );
        assert!(
            fixture.hub.unread_notice(&AgentId::new("a2")).is_none(),
            "the member the brief names is not handed it: {:?}",
            fixture.hub.unread_notice(&AgentId::new("a2"))
        );
    }

    /// A post that arrives while a member is working only waits in its inbox, so
    /// a pause that drops the inbox leaves it unread: the next wake has to carry
    /// it again. The read cursor moves when a turn starts with the post, not when
    /// the post is delivered.
    #[tokio::test]
    async fn a_pause_keeps_the_posts_that_were_buffered_behind_the_turn() {
        let fixture = Fixture::holding_with_journal();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.held(1).await;

        fixture
            .hub
            .post(
                COORDINATOR,
                "@worker-1 read the parser first".to_owned(),
                false,
            )
            .await
            .expect("posted");

        assert_eq!(
            fixture.journaled("board_read"),
            0,
            "a post buffered behind a working turn has not been handed to the member: {:?}",
            fixture.journal_kinds()
        );

        let paused = fixture.registry.pause(&[AgentId::new("a1")]);

        assert_eq!(paused.len(), 1, "the member was working");

        // The pause dropped the buffered notice. The next post wakes the member,
        // and it is woken with every post it has not read.
        fixture
            .hub
            .post(COORDINATOR, "@worker-1 then the lexer".to_owned(), false)
            .await
            .expect("posted");
        fixture.held(2).await;

        let woken = fixture.last_held("a1");

        assert!(
            woken.contains("read the parser first"),
            "a post the member never saw survives the pause: {woken}"
        );
        assert!(woken.contains("then the lexer"), "{woken}");
    }

    /// A post the member read off the board during its turn must not buy another
    /// turn when the turn ends: the buffered wake is dropped instead.
    #[tokio::test]
    async fn a_post_the_member_already_read_does_not_start_another_turn() {
        let fixture = Fixture::holding_with_journal();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.held(1).await;

        fixture
            .hub
            .post(COORDINATOR, "@worker-1 status?".to_owned(), false)
            .await
            .expect("posted");

        let all: Vec<u64> = fixture.posts().iter().map(|post| post.id).collect();

        fixture
            .hub
            .record_board_read(&AgentId::new("a1"), &all)
            .await;

        assert_eq!(
            fixture.journaled("board_read"),
            1,
            "reading the board moves the member's cursor: {:?}",
            fixture.journal_kinds()
        );

        fixture
            .registry
            .end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());

        assert_eq!(
            fixture.held_count(),
            1,
            "a post the member already read does not buy a turn"
        );
    }

    /// A read that skips posts must not mark them read, or the member would never
    /// be woken with them.
    #[tokio::test]
    async fn a_paged_read_leaves_the_posts_it_skipped_unread() {
        let fixture = Fixture::holding();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.held(1).await;

        for text in ["one", "two", "three"] {
            fixture
                .hub
                .post(COORDINATOR, format!("@worker-1 {text}"), false)
                .await
                .expect("posted");
        }

        let newest = fixture.posts().last().expect("a post").id;

        fixture
            .hub
            .record_board_read(&AgentId::new("a1"), &[newest])
            .await;

        // The member read only the newest post, so the three before its cursor
        // stay unread and start the next turn.
        fixture
            .registry
            .end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());
        fixture.held(2).await;

        let woken = fixture.last_held("a1");

        assert!(
            woken.contains("one") && woken.contains("two") && woken.contains("three"),
            "a read that skipped posts leaves them unread: {woken}"
        );
    }

    /// Steering is not a board wake, so it always starts the next turn.
    #[tokio::test]
    async fn steering_text_still_starts_the_next_turn() {
        let fixture = Fixture::holding();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.held(1).await;

        fixture
            .registry
            .wake(&AgentId::new("a1"), "start with the tests".to_owned())
            .expect("buffered");
        fixture
            .registry
            .end_turn(report("a1", ChildStatus::Sleeping), &AgentId::root());
        fixture.held(2).await;

        assert!(
            fixture.last_held("a1").contains("start with the tests"),
            "{}",
            fixture.last_held("a1")
        );
    }

    /// Every request appends a spend record and rebuilds the board in every
    /// frontend. Only a change of the spend is worth both.
    #[tokio::test]
    async fn a_spend_that_does_not_change_is_neither_journaled_nor_announced() {
        let mut fixture = Fixture::running_with_journal();

        fixture.start().await;

        for _ in 0..3 {
            fixture.spend(&AgentId::root(), Some(dollars("0"))).await;
        }

        assert_eq!(
            fixture.journaled("swarm_spend"),
            0,
            "an unchanged spend is not recorded: {:?}",
            fixture.journal_kinds()
        );
        assert!(
            !fixture
                .events()
                .iter()
                .any(|event| matches!(event, AgentEvent::SwarmBudget { .. })),
            "an unchanged spend is not announced"
        );

        fixture.spend(&AgentId::root(), Some(dollars("1.20"))).await;

        assert_eq!(
            fixture.journaled("swarm_spend"),
            1,
            "a real spend is recorded"
        );

        let budgets: Vec<String> = fixture
            .events()
            .into_iter()
            .filter_map(|event| match event {
                AgentEvent::SwarmBudget { spent_usd, .. } => Some(spent_usd),
                _ => None,
            })
            .collect();

        assert_eq!(budgets, vec![dollars("1.20").render()]);
        assert_eq!(fixture.spent(), Some(dollars("1.20")));
    }

    #[tokio::test]
    async fn a_coordinator_notice_is_queued_once_and_moves_the_read_cursor() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;

        fixture
            .hub
            .post("a1", "@coordinator half done".to_owned(), false)
            .await
            .expect("posted");

        let notices = fixture.hub.drain_notices();

        assert_eq!(notices.len(), 1, "one notice carries the unread posts");
        assert_eq!(notices[0].swarm, swarm);
        assert!(notices[0].text.contains("half done"));
        assert!(fixture.hub.drain_notices().is_empty(), "drained once");

        // Delivering it is what moves the cursor.
        fixture.hub.mark_coordinator_read(notices[0].upto).await;

        assert!(
            fixture
                .hub
                .read(None, Some(COORDINATOR), None)
                .iter()
                .all(|post| post.id <= notices[0].upto)
        );

        fixture
            .hub
            .post("a1", "@coordinator all done".to_owned(), false)
            .await
            .expect("posted");

        let next = fixture.hub.drain_notices();

        assert_eq!(next.len(), 1);
        assert!(next[0].text.contains("all done"));
        assert!(!next[0].text.contains("half done"), "{}", next[0].text);
    }

    #[tokio::test]
    async fn a_post_for_the_coordinator_wakes_the_idle_parent() {
        let fixture = Fixture::running();

        fixture.start().await;

        fixture
            .hub
            .post("a1", "@coordinator half done".to_owned(), false)
            .await
            .expect("posted");

        tokio::time::timeout(Duration::from_secs(1), fixture.wake.notified())
            .await
            .expect("the idle parent is woken");
    }

    /// A coordinator blocked in `agent_wait` is woken by the post it is waiting
    /// for, not only by its members' reports.
    #[tokio::test]
    async fn a_post_wakes_a_coordinator_that_is_waiting_on_the_board() {
        let fixture = Fixture::running();

        fixture.start().await;

        let version = fixture.hub.board_version();
        let hub = Arc::clone(&fixture.hub);

        tokio::spawn(async move {
            hub.post("a1", "@coordinator the loader is fixed".to_owned(), false)
                .await
                .expect("posted");
        });

        tokio::time::timeout(Duration::from_secs(1), fixture.hub.wait_for_post(version))
            .await
            .expect("the waiter is woken by the post");
    }

    /// The posts `agent_wait` returns are the coordinator's copy: the cursor
    /// moves with them, so neither the next boundary nor a resume hands them
    /// over again, and the next post still wakes an idle parent.
    #[tokio::test]
    async fn taking_the_coordinators_posts_moves_the_cursor_and_drops_the_queued_notice() {
        let fixture = Fixture::running_with_journal();

        let swarm = fixture.start().await;

        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;

        fixture
            .hub
            .post("a1", "@coordinator half done".to_owned(), false)
            .await
            .expect("posted");

        let posts = fixture.hub.take_coordinator_posts().await;

        assert_eq!(posts.len(), 1, "the unread post is taken");
        assert_eq!(posts[0].text, "@coordinator half done");
        assert!(
            fixture.hub.drain_notices().is_empty(),
            "the same post must not also start a paid turn"
        );
        assert!(
            fixture.hub.take_coordinator_posts().await.is_empty(),
            "the posts were taken once"
        );

        let kinds = fixture.journal_kinds();

        assert!(
            kinds.iter().filter(|kind| *kind == "board_read").count() == 1,
            "the coalesced cursor move is journaled once: {kinds:?}"
        );

        // The next post is delivered normally: the queued notice was not left
        // behind to swallow it.
        fixture
            .hub
            .post("a1", "@coordinator all done".to_owned(), false)
            .await
            .expect("posted");

        let next = fixture.hub.drain_notices();

        assert_eq!(next.len(), 1, "the next post still reaches the parent");
        assert!(next[0].text.contains("all done"), "{}", next[0].text);
        assert!(!next[0].text.contains("half done"), "{}", next[0].text);
    }

    /// The chase needs a quiet period behind it, so a swarm that just went quiet
    /// is asked twice: once when the period starts, and once when it is over.
    #[tokio::test(start_paused = true)]
    async fn the_watchdog_posts_once_per_quiet_period_and_rearms_only_on_a_member_post() {
        let mut fixture = Fixture::running();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.register("a2", Some("verifier"), Some(&swarm));
        fixture.quiet().await;

        fixture
            .hub
            .post(COORDINATOR, "@worker-1 build the login".to_owned(), false)
            .await
            .expect("posted");
        fixture.quiet().await;

        assert!(
            !fixture.hub.watchdog_step().await,
            "a swarm that just went quiet is not chased yet"
        );
        tokio::time::advance(dx_core::swarm::QUIET_GRACE).await;

        // The coordinator's own post woke the member it named; the chase must
        // not buy it another turn.
        let woken_before = fixture.woken("a1").len();

        assert!(fixture.hub.watchdog_step().await, "the quiet swarm fires");

        let watchdog = fixture
            .posts()
            .into_iter()
            .rev()
            .find(|post| post.from == DX)
            .expect("a watchdog post");

        assert_eq!(
            watchdog.to,
            vec![COORDINATOR.to_owned()],
            "the chase is the coordinator's: the members it quotes are not addressed"
        );
        assert!(watchdog.text.contains("the swarm is quiet but not done"));
        assert!(
            watchdog.text.contains("@worker-1: build the login"),
            "the watchdog names who owes what: {}",
            watchdog.text
        );
        assert!(
            watchdog.text.contains("@verifier: has no instructions yet"),
            "{}",
            watchdog.text
        );

        // The members it quotes are told nothing: the chase is one coordinator's
        // business, and a member that read it would follow instructions that are
        // not its own.
        assert_eq!(
            fixture.woken("a1").len(),
            woken_before,
            "a chase wakes nobody: {:?}",
            fixture.woken("a1")
        );
        assert!(
            fixture
                .hub
                .unread_notice(&AgentId::new("a1"))
                .is_none_or(|(notice, _)| !notice.contains("the swarm is quiet")),
            "the chase is not delivered to the member it quotes: {:?}",
            fixture.hub.unread_notice(&AgentId::new("a1"))
        );

        assert!(
            !fixture.hub.watchdog_step().await,
            "it stays quiet until a member posts"
        );

        // A post from `dx` (here: a budget raise) does not re-arm it.
        fixture
            .hub
            .raise_budget(dollars("6"))
            .await
            .expect("raised");

        let raised = fixture
            .posts()
            .into_iter()
            .find(|post| post.text.contains("budget raised"))
            .expect("the raise is a board post");

        assert_eq!(raised.from, DX, "the note is authored by dx");
        assert_eq!(
            raised.to,
            vec![COORDINATOR.to_owned()],
            "and it is the coordinator's, whatever paused members its text names"
        );
        assert!(
            fixture
                .hub
                .unread_notice(&AgentId::new("a1"))
                .is_none_or(|(notice, _)| !notice.contains("budget raised")),
            "a paused member is named in the note, not handed it: {:?}",
            fixture.hub.unread_notice(&AgentId::new("a1"))
        );

        let notices = fixture.hub.drain_notices();

        assert_eq!(notices.len(), 1, "the coordinator is handed the note");
        assert!(notices[0].text.contains("budget raised to $6.00"));
        assert!(
            !fixture.hub.watchdog_step().await,
            "a dx post does not re-arm the watchdog"
        );

        // A member post does, with its own quiet period behind it.
        fixture
            .hub
            .post("worker-1", "@coordinator login works".to_owned(), false)
            .await
            .expect("posted");
        fixture.quiet().await;

        assert!(
            !fixture.hub.watchdog_step().await,
            "the post starts a fresh quiet period"
        );
        tokio::time::advance(dx_core::swarm::QUIET_GRACE).await;
        assert!(
            fixture.hub.watchdog_step().await,
            "a member post re-arms it"
        );
        assert!(
            fixture.events().iter().any(|event| matches!(
                event,
                AgentEvent::BoardPosted { from, .. } if from == DX
            )),
            "the watchdog post is announced"
        );

        // The second chase quotes what each member was last told, not the first
        // chase's own header: a chase addressed to the members it quotes would
        // find itself as the latest post naming them and quote that instead.
        let chase = fixture
            .posts()
            .into_iter()
            .rev()
            .find(|post| post.from == DX && post.text.contains("the swarm is quiet"))
            .expect("a second chase");

        assert!(
            chase.text.contains("- @worker-1: build the login"),
            "the owed line is what the member was last told: {}",
            chase.text
        );
        assert!(
            chase.text.contains("- @verifier: has no instructions yet"),
            "{}",
            chase.text
        );
        assert!(
            !chase.text.contains("- @worker-1: the swarm is quiet"),
            "the chase must not quote itself: {}",
            chase.text
        );
    }

    /// A coordinator post that restarts the paused members is the swarm moving
    /// again: the hold a `Ctrl-C` took off the watchdog comes off with it.
    ///
    /// Without that, a swarm the coordinator restarted after a pause runs, ends
    /// its turns without posting, and is never chased again — the exact state the
    /// watchdog exists for.
    #[tokio::test(start_paused = true)]
    async fn a_coordinator_post_that_restarts_a_paused_member_takes_the_user_pause_off() {
        let fixture = Fixture::running();
        let swarm = fixture.start().await;

        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;

        // What `Ctrl-C` leaves behind: the members paused, the chase on hold.
        fixture.registry.pause(&[AgentId::new("a1")]);
        fixture.hub.note_user_pause();

        fixture
            .hub
            .post(
                COORDINATOR,
                "@all carry on with the lexer".to_owned(),
                false,
            )
            .await
            .expect("posted");

        assert!(
            !fixture.hub.user_paused(),
            "the pause outlived the post that restarted the swarm"
        );

        // The restarted member does its work and ends its turn without posting,
        // which is what a member is allowed to do: the chase has to come back.
        fixture.quiet().await;

        assert!(
            !fixture.hub.watchdog_step().await,
            "the fresh quiet period is not over yet"
        );
        tokio::time::advance(dx_core::swarm::QUIET_GRACE).await;
        assert!(
            fixture.hub.watchdog_step().await,
            "a swarm restarted after a pause was never chased again"
        );
    }

    #[tokio::test]
    async fn spend_counts_the_coordinator_only_after_start_and_members_only() {
        let mut fixture = Fixture::running();

        // Before `/swarm`, the root's requests are not the swarm's spend.
        fixture.spend(&AgentId::root(), Some(dollars("4"))).await;
        assert_eq!(fixture.spent(), None);

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.register("a2", None, None);
        fixture.quiet().await;

        fixture.spend(&AgentId::root(), Some(dollars("1.50"))).await;
        fixture.spend(&AgentId::new("a1"), Some(dollars("1"))).await;
        // A plain child is not part of the swarm.
        fixture.spend(&AgentId::new("a2"), Some(dollars("3"))).await;

        assert_eq!(fixture.spent(), Some(dollars("2.50")));

        // An unknown cost counts as zero and is warned about once.
        fixture.spend(&AgentId::root(), None).await;
        fixture.spend(&AgentId::root(), None).await;

        let warnings = fixture
            .events()
            .into_iter()
            .filter(|event| matches!(event, AgentEvent::Warning { .. }))
            .count();

        assert_eq!(warnings, 1, "one warning for unknown cost");
        assert_eq!(fixture.spent(), Some(dollars("2.50")));
    }

    #[tokio::test]
    async fn exhaustion_posts_once_and_soft_stops_the_working_members() {
        let fixture = Fixture::holding();

        let swarm = fixture
            .hub
            .start("fix the auth flow", dollars("1"))
            .await
            .expect("started");

        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.register("a2", Some("verifier"), Some(&swarm));

        fixture.held(2).await;

        fixture.spend(&AgentId::root(), Some(dollars("1.20"))).await;

        let exhausted: Vec<_> = fixture
            .posts()
            .into_iter()
            .filter(|post| post.from == DX && post.text.contains("exhausted"))
            .collect();

        assert_eq!(exhausted.len(), 1, "the exhaustion is announced once");
        assert_eq!(
            exhausted[0].to,
            vec!["all".to_owned()],
            "the coordinator is told too"
        );
        assert!(
            exhausted[0]
                .text
                .contains("budget of $1.00 exhausted ($1.20 spent)"),
            "{}",
            exhausted[0].text
        );
        assert!(
            !fixture.hub.drain_notices().is_empty(),
            "the coordinator receives the notice"
        );

        let (agents, all_stopped, first_input) = {
            let held = fixture
                .held
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            (
                held.iter()
                    .map(|turn| turn.agent.clone())
                    .collect::<Vec<_>>(),
                held.iter().all(|turn| turn.soft_stop.is_cancelled()),
                held[0].input.clone(),
            )
        };

        assert!(all_stopped, "every working member is stopped");
        assert_eq!(agents, vec!["a1".to_owned(), "a2".to_owned()]);
        assert_eq!(first_input, "work on the parser");

        let events = fixture
            .hub
            .record_spend(&AgentId::root(), Some(dollars("0.10")))
            .await;
        assert!(
            matches!(events.as_slice(), [AgentEvent::SwarmBudget { exhausted: true, spent_usd, .. }] if spent_usd == "1.3")
        );

        // Raising the budget posts the paused list and does not wake anybody.
        fixture
            .hub
            .raise_budget(dollars("3"))
            .await
            .expect("raised");

        let notes = fixture.posts();
        let raised = notes
            .iter()
            .rev()
            .find(|post| post.text.contains("budget raised"));

        assert!(raised.is_some(), "the coordinator is told about the raise");
        assert_eq!(
            fixture
                .held
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .len(),
            2,
            "a raise wakes nobody"
        );

        // Spending past the new budget reports exhaustion again, once.
        fixture.spend(&AgentId::root(), Some(dollars("2"))).await;

        let exhausted = fixture
            .posts()
            .into_iter()
            .filter(|post| post.from == DX && post.text.contains("exhausted"))
            .count();

        assert_eq!(exhausted, 2, "a new budget can be exhausted once more");
    }

    #[tokio::test]
    async fn only_the_coordinator_can_mark_the_swarm_done() {
        let mut fixture = Fixture::running();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;

        let refused = fixture
            .hub
            .post("a1", "@all nothing left".to_owned(), true)
            .await;

        assert_eq!(
            refused.expect_err("a member cannot mark it done"),
            "only the coordinator can mark the swarm done"
        );

        fixture
            .hub
            .post(COORDINATOR, "@all nothing left".to_owned(), true)
            .await
            .expect("the coordinator may");

        assert!(
            fixture.posts().last().expect("the done post").done,
            "the done flag is on the board"
        );
        assert!(
            fixture
                .events()
                .iter()
                .any(|event| matches!(event, AgentEvent::SwarmDone { .. })),
            "marking done is announced"
        );
        assert_eq!(fixture.hub.active_name().as_deref(), Some(swarm.as_str()));
    }

    #[tokio::test]
    async fn a_post_to_a_failed_member_is_reported_not_fatal() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.register("a2", Some("worker-2"), Some(&swarm));
        fixture.quiet().await;

        // a1 cannot continue, so a post addressed to it is delivered to a2 only.
        fixture
            .registry
            .end_turn(report("a1", ChildStatus::Failed), &AgentId::root());

        let posted = fixture
            .hub
            .post(COORDINATOR, "@all status?".to_owned(), false)
            .await
            .expect("the post is numbered and delivered to the rest");

        assert_eq!(posted.errors.len(), 1, "{:?}", posted.errors);
        assert!(posted.errors[0].contains("failed"), "{:?}", posted.errors);
        fixture.quiet().await;
        assert_eq!(fixture.woken("a2").len(), 1);
    }

    #[tokio::test]
    async fn finishing_returns_the_summary_and_retires_the_board() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;
        fixture.spend(&AgentId::root(), Some(dollars("1.20"))).await;

        let finished = fixture.hub.finish().await.expect("finished");

        assert_eq!(finished.name, swarm);
        assert_eq!(finished.spent, dollars("1.20"));
        assert_eq!(finished.members, vec!["worker-1".to_owned()]);
        assert_eq!(fixture.hub.active_name(), None);

        let refused = fixture
            .hub
            .post(COORDINATOR, "@all late".to_owned(), false)
            .await;

        assert_eq!(refused.expect_err("history is read-only"), super::NO_SWARM);

        assert!(fixture.hub.finish().await.is_none(), "finishing is final");
    }

    /// A composer message is delivered through the board only for an address the
    /// board knows; a plain child of the session is woken directly instead.
    #[tokio::test]
    async fn only_a_board_address_is_delivered_through_the_board() {
        let fixture = Fixture::running();

        assert!(!fixture.hub.addresses("worker-1"), "no swarm yet");

        let swarm = fixture.start().await;

        fixture.register_grouped("a1", Some("worker-1"), Some("workers"), Some(&swarm));
        fixture.register("a2", Some("reviewer"), Some(&swarm));
        // A plain child of the session, not a swarm member.
        fixture.register("a3", Some("plain"), None);
        fixture.quiet().await;

        for address in ["worker-1", "a1", "workers", "reviewer", "all"] {
            assert!(fixture.hub.addresses(address), "{address}");
        }

        for address in ["plain", "a3", "nobody"] {
            assert!(!fixture.hub.addresses(address), "{address}");
        }
    }

    /// A composer message is a post from `@user`, and every post follows one
    /// rule: the mentions its text carries wake the members they name. A user
    /// turn that addresses one member and names another therefore wakes both,
    /// which is the rule and not a private message.
    #[tokio::test]
    async fn a_composer_post_wakes_every_member_its_text_names() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("planner"), Some(&swarm));
        fixture.register("a2", Some("verifier"), Some(&swarm));
        fixture.quiet().await;

        // What the composer submits: the address it read, then the text as the
        // user typed it.
        fixture
            .hub
            .post(
                USER,
                "@planner ask @verifier to re-check the login".to_owned(),
                false,
            )
            .await
            .expect("posted");
        fixture.quiet().await;

        assert_eq!(
            fixture.woken("a1").len(),
            1,
            "the member the user addressed is woken"
        );
        assert_eq!(
            fixture.woken("a2").len(),
            1,
            "the member the text names is woken by the same rule: {:?}",
            fixture.woken("a2")
        );

        let post = fixture.posts().last().cloned().expect("a post");

        assert_eq!(post.from, USER);
        assert_eq!(
            post.to,
            vec!["planner".to_owned(), "verifier".to_owned()],
            "both mentions are the post's address"
        );
    }

    /// The budget cannot be lowered below what the swarm already spent: every
    /// later request would look like an overspend for money that is gone.
    #[tokio::test]
    async fn lowering_the_budget_below_the_spend_is_refused() {
        let mut fixture = Fixture::running();

        let swarm = fixture.start().await;

        fixture.spend(&AgentId::root(), Some(dollars("3"))).await;

        let error = fixture
            .hub
            .raise_budget(dollars("2"))
            .await
            .expect_err("below the spend");

        assert!(error.contains("already spent $3.00"), "{error}");
        assert_eq!(fixture.spent(), Some(dollars("3")));

        // Raising it is fine, and so is lowering it to exactly the spend.
        fixture
            .hub
            .raise_budget(dollars("9"))
            .await
            .expect("a raise");

        let notices = fixture.hub.drain_notices();

        assert_eq!(notices.len(), 1, "the coordinator is told");
        assert!(
            notices[0].text.contains("budget raised to $9.00"),
            "{}",
            notices[0].text
        );
        fixture
            .hub
            .raise_budget(dollars("3"))
            .await
            .expect("the spend itself is a floor, not a ceiling");

        let view = fixture.hub.view().expect("the swarm");

        assert!(fixture.events().iter().any(|event| matches!(event,
            AgentEvent::SwarmBudget { budget_usd, exhausted: true, .. } if budget_usd == "3"
        )));
        assert_eq!(view.budget_usd, "3");
        assert_eq!(view.name, swarm);
    }

    /// The integration worktree is recorded once, on the swarm, so a resumed
    /// session restores the branch the members land on.
    #[tokio::test]
    async fn the_integration_worktree_is_recorded_once_and_restored() {
        let fixture = Fixture::running_with_journal();

        let swarm = fixture.start().await;
        let worktree = dx_core::subagent::Worktree {
            path: std::path::PathBuf::from("/state/worktrees/s1/swarm-audit"),
            branch: Some("dx/s1/swarm-audit".to_owned()),
            base_commit: Some("abc123".to_owned()),
            ignored_paths: Vec::new(),
        };

        fixture.hub.set_integration(worktree.clone()).await;

        assert_eq!(fixture.hub.integration().as_ref(), Some(&worktree));
        assert_eq!(
            fixture.hub.view().expect("the swarm").integration,
            Some(worktree.clone()),
            "the frontend draws the branch the members land on"
        );

        // Recording the same worktree again writes no second record.
        fixture.hub.set_integration(worktree.clone()).await;

        let (dir, journal) = fixture.journal.as_ref().expect("a journal");

        let text = std::fs::read_to_string(
            crate::state::StatePaths {
                root: dir.path().to_path_buf(),
                sessions: dir.path().join("sessions"),
                usage: dir.path().join("usage"),
            }
            .journal_path(journal.id().as_str()),
        )
        .expect("journal");

        let records = text
            .lines()
            .filter(|line| line.contains("swarm_integration"))
            .count();

        assert_eq!(records, 1, "{text}");

        // A resume folds the branch back onto the swarm.
        let loaded = crate::session::load_read_only(
            &crate::state::StatePaths {
                root: dir.path().to_path_buf(),
                sessions: dir.path().join("sessions"),
                usage: dir.path().join("usage"),
            },
            journal.id(),
        )
        .expect("the journal");
        let restored = loaded.swarm.expect("the swarm");

        assert_eq!(restored.name(), swarm);
        assert_eq!(
            restored
                .integration()
                .and_then(|tree| tree.branch.as_deref()),
            Some("dx/s1/swarm-audit")
        );

        // A resumed swarm carries the branch without the ignored paths the
        // record does not hold, and the next member's spawn must not journal the
        // same worktree again.
        let fixture = Fixture::running_with_journal();

        fixture.start().await;

        fixture.hub.restore(Some(restored));
        fixture
            .hub
            .set_integration(dx_core::subagent::Worktree {
                path: std::path::PathBuf::from("/state/worktrees/s1/swarm-audit"),
                branch: Some("dx/s1/swarm-audit".to_owned()),
                base_commit: Some("abc123".to_owned()),
                ignored_paths: vec!["target/".to_owned()],
            })
            .await;

        let (dir, journal) = fixture.journal.as_ref().expect("a journal");
        let text = std::fs::read_to_string(
            crate::state::StatePaths {
                root: dir.path().to_path_buf(),
                sessions: dir.path().join("sessions"),
                usage: dir.path().join("usage"),
            }
            .journal_path(journal.id().as_str()),
        )
        .expect("journal");

        assert_eq!(
            text.lines()
                .filter(|line| line.contains("swarm_integration"))
                .count(),
            0,
            "a restored record is not journaled a second time: {text}"
        );
        assert_eq!(
            fixture.hub.integration().and_then(|tree| tree.branch),
            Some("dx/s1/swarm-audit".to_owned()),
            "the restored branch is the one the swarm lands on"
        );
    }

    /// A chase is a paid coordinator turn, so a swarm that has spent its budget
    /// is never chased: the exhaustion notice has already said what to do.
    #[tokio::test(start_paused = true)]
    async fn the_watchdog_never_chases_a_swarm_that_spent_its_budget() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;

        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;
        tokio::time::advance(dx_core::swarm::QUIET_GRACE).await;

        // The coordinator spends the whole budget on its own turns.
        fixture.spend(&AgentId::root(), Some(dollars("5"))).await;
        assert!(fixture.hub.is_exhausted());

        assert!(
            !fixture.hub.watchdog_step().await,
            "a quiet swarm with no money left is not chased"
        );
        assert!(
            !fixture
                .posts()
                .iter()
                .any(|post| post.from == DX && post.text.contains("quiet but not done")),
            "no chase was posted to the coordinator"
        );

        // A raise gives it money again, so the chase comes back.
        fixture
            .hub
            .raise_budget(dollars("9"))
            .await
            .expect("a raise");

        assert!(
            !fixture.hub.watchdog_step().await,
            "the swarm has to be quiet for a grace period again"
        );
        tokio::time::advance(dx_core::swarm::QUIET_GRACE).await;
        assert!(
            fixture.hub.watchdog_step().await,
            "the chase resumes once the swarm has money again"
        );
    }

    /// Finishing reports the branch the user reviews, and a finished swarm is
    /// history: it can no longer be started over.
    #[tokio::test]
    async fn finishing_reports_the_integration_branch() {
        let mut fixture = Fixture::running();

        let swarm = fixture.start().await;

        fixture
            .hub
            .set_integration(dx_core::subagent::Worktree {
                path: std::path::PathBuf::from("/state/worktrees/s1/swarm-audit"),
                branch: Some("dx/s1/swarm-audit".to_owned()),
                base_commit: Some("abc123".to_owned()),
                ignored_paths: Vec::new(),
            })
            .await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;

        fixture.hub.finish().await.expect("finished");

        assert!(
            fixture.events().iter().any(|event| matches!(
                event,
                AgentEvent::SwarmFinished {
                    integration_branch: Some(branch),
                    ..
                } if branch == "dx/s1/swarm-audit"
            )),
            "the finish event names the branch: {:?}",
            fixture.events()
        );
    }

    #[tokio::test]
    async fn a_restored_swarm_keeps_its_board_and_spend() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;
        fixture
            .hub
            .post(COORDINATOR, "@all the brief".to_owned(), false)
            .await
            .expect("posted");
        fixture.spend(&AgentId::root(), Some(dollars("1"))).await;

        let restored = fixture.hub.lock_swarm().clone();
        let fresh = Fixture::running();

        fresh.hub.restore(restored);

        assert_eq!(fresh.hub.active_name().as_deref(), Some(swarm.as_str()));
        assert_eq!(fresh.spent(), Some(dollars("1")));
        assert_eq!(fresh.hub.read(None, None, None).len(), 1);
    }

    /// A post the coordinator never read when the session ended is still on the
    /// board. A resume queues it again, so a crash between the post and the
    /// notice loses nothing; a swarm whose coordinator read everything, or one
    /// that is finished, queues nothing.
    #[tokio::test]
    async fn restoring_a_live_swarm_queues_the_notice_its_coordinator_never_read() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;

        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;
        fixture
            .hub
            .post(
                "worker-1",
                "@coordinator the parser is done".to_owned(),
                false,
            )
            .await
            .expect("posted");

        let restored = fixture.hub.lock_swarm().clone();
        let fresh = Fixture::running();

        fresh.hub.restore(restored);

        let notices = fresh.hub.drain_notices();

        assert_eq!(notices.len(), 1, "the unread post is queued again");
        assert!(
            notices[0].text.contains("the parser is done"),
            "{}",
            notices[0].text
        );
        assert_eq!(notices[0].upto, 1, "the cursor is the post's own id");

        // Once the coordinator has read it, a restore has nothing to queue.
        let read = fixture.hub.lock_swarm().clone();
        let after = Fixture::running();

        after.hub.restore(read);
        after.hub.mark_coordinator_read(2).await;

        let mut read_back = after.hub.lock_swarm().clone();
        let again = Fixture::running();

        again.hub.restore(read_back.take());
        assert!(
            again.hub.drain_notices().is_empty(),
            "a read post is not queued again"
        );

        // A finished swarm is history: it delivers nothing.
        let finished = fixture.hub.lock_swarm().clone();
        let mut finished = finished.expect("the swarm");
        let history = Fixture::running();

        finished.finish();
        history.hub.restore(Some(finished));
        assert!(history.hub.drain_notices().is_empty());
    }

    #[test]
    fn a_swarm_name_is_derived_from_the_task_and_shaped_like_a_member_name() {
        type Case = (&'static str, &'static str);

        let cases: Vec<Case> = vec![
            ("Fix the auth flow, please", "fix-the-auth-flow"),
            (
                "add pagination to the session list and the CLI",
                "add-pagination-to-the",
            ),
            ("2024 cleanup", "swarm"),
            ("ALL", "swarm"),
            ("   ", "swarm"),
            ("!!!", "swarm"),
            (
                "an extremely long task about many things at once",
                "an-extremely-long-task",
            ),
        ];

        for (task, expected) in cases {
            assert_eq!(derive_swarm_name(task), expected, "{task:?}");
            assert!(
                dx_core::subagent::validate_member_name(&derive_swarm_name(task)).is_ok(),
                "{task:?}"
            );
        }
    }

    #[tokio::test]
    async fn swarm_records_are_journaled_before_and_after_the_post_is_delivered() {
        let fixture = Fixture::running_with_journal();

        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;

        // A post that wakes a member records the member's read cursor.
        fixture
            .hub
            .post(COORDINATOR, "@all the brief".to_owned(), false)
            .await
            .expect("posted");
        fixture.quiet().await;

        fixture.spend(&AgentId::root(), Some(dollars("1"))).await;
        fixture
            .hub
            .raise_budget(dollars("6"))
            .await
            .expect("raised");

        // A member's post to the coordinator queues a notice, and delivering it
        // records the coordinator's cursor.
        fixture
            .hub
            .post("worker-1", "@coordinator half done".to_owned(), false)
            .await
            .expect("posted");

        let upto = fixture
            .hub
            .drain_notices()
            .iter()
            .map(|notice| notice.upto)
            .max()
            .expect("notices");
        fixture.hub.mark_coordinator_read(upto).await;
        fixture.hub.mark_done().await;
        fixture.hub.finish().await.expect("finished");

        let kinds: Vec<String> = fixture
            .journal_kinds()
            .into_iter()
            .filter(|kind| !matches!(kind.as_str(), "header" | "settings"))
            .collect();

        assert_eq!(
            kinds,
            vec![
                "swarm_started",
                "board_post",
                "board_read",
                "swarm_spend",
                "swarm_budget",
                "board_post",
                "board_post",
                "board_read",
                "swarm_done",
                "swarm_finished",
            ],
            "{kinds:?}"
        );
    }

    #[tokio::test]
    async fn restoring_a_session_drops_the_notices_the_old_one_queued() {
        let fixture = Fixture::running();

        fixture.start().await;
        fixture
            .hub
            .post("a1", "@coordinator for the old session".to_owned(), false)
            .await
            .expect("posted");

        assert_eq!(
            fixture.hub.pending_notices(),
            1,
            "the old session has one queued notice"
        );

        // What `/new` does: there is no swarm in the session switched to, and
        // the notice belongs to the one left behind.
        fixture.hub.restore(None);

        assert!(
            fixture.hub.drain_notices().is_empty(),
            "a notice queued before the switch must not reach the new session"
        );

        // The same holds when the session switched to runs a different swarm.
        let other = Fixture::running();
        let other_name = other.start().await;

        other
            .hub
            .post("a1", "@coordinator for the other session".to_owned(), false)
            .await
            .expect("posted");
        fixture.hub.restore(other.hub.lock_swarm().clone());

        assert_eq!(
            fixture.hub.active_name().as_deref(),
            Some(other_name.as_str())
        );

        // The restored swarm queues its own unread post and nothing from the
        // session left behind.
        let notices = fixture.hub.drain_notices();

        assert_eq!(notices.len(), 1, "the restored swarm's own post is queued");
        assert!(
            notices[0].text.contains("for the other session"),
            "{}",
            notices[0].text
        );
        assert!(
            !notices[0].text.contains("for the old session"),
            "a notice queued before the switch must not reach the new session: {}",
            notices[0].text
        );
    }

    #[tokio::test]
    async fn two_rapid_posts_share_one_coordinator_notice_and_repeat_no_text() {
        let fixture = Fixture::running();

        fixture.start().await;

        for text in ["first report", "second report"] {
            fixture
                .hub
                .post("a1", format!("@coordinator {text}"), false)
                .await
                .expect("posted");
        }

        let notices = fixture.hub.drain_notices();

        assert_eq!(notices.len(), 1, "one queued notice is enough");
        assert_eq!(
            notices[0].text.matches("first report").count(),
            1,
            "the earlier post is not repeated: {}",
            notices[0].text
        );
        assert_eq!(notices[0].text.matches("second report").count(), 1);

        // The single notice already reaches the newest post, so one cursor move
        // covers both.
        fixture.hub.mark_coordinator_read(notices[0].upto).await;
        assert!(fixture.hub.drain_notices().is_empty());
    }

    #[tokio::test]
    async fn requeueing_a_failed_notice_does_not_replace_a_newer_queue() {
        let fixture = Fixture::running();
        let swarm = fixture.start().await;

        fixture
            .hub
            .post("a1", "@coordinator first".to_owned(), false)
            .await
            .expect("posted");
        assert_eq!(fixture.hub.drain_notices().len(), 1);

        // A session switch queues the other swarm's own unread post.
        let other = Fixture::running();
        let other_swarm = other
            .hub
            .start("other work", dollars("5"))
            .await
            .expect("started");
        other
            .hub
            .post("a1", "@coordinator from the other swarm".to_owned(), false)
            .await
            .expect("posted");
        fixture.hub.restore(other.hub.lock_swarm().clone());

        fixture.hub.requeue_notice(&swarm);

        let notices = fixture.hub.drain_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].swarm, other_swarm);
        assert!(
            notices[0].text.contains("from the other swarm"),
            "{}",
            notices[0].text
        );
        assert!(!notices[0].text.contains("first"));
    }

    #[tokio::test(start_paused = true)]
    async fn stopping_the_watchdog_joins_a_held_board_post_without_delivering_it() {
        let mut fixture = Fixture::running_with_journal();
        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;

        let member = request("a1", Some("worker-1"), Some(&swarm));
        fixture.hub.member_joined(&member).await.expect("joined");
        while fixture.events.try_recv().is_ok() {}

        let journal = fixture
            .journal
            .as_ref()
            .map(|(_, journal)| Arc::clone(journal))
            .expect("journal");
        let hold = journal.hold_next_write_containing_for_test("board_post");
        let watchdog = super::spawn_watchdog(&fixture.hub);

        // Let the task enter its quiet-period wait, then move the paused clock
        // to the chase boundary. With no timer left, the runtime parks waiting
        // for the held blocking write's notification.
        tokio::task::yield_now().await;
        tokio::time::advance(dx_core::swarm::QUIET_GRACE).await;
        hold.entered().await;

        let mut stopping = Box::pin(watchdog.stop());
        assert!(
            matches!(
                futures_util::poll!(stopping.as_mut()),
                std::task::Poll::Pending
            ),
            "stop awaits the in-flight durable append rather than detaching it"
        );
        hold.release();
        stopping
            .await
            .expect("the task stops after the append settles");

        assert!(
            fixture.events.try_recv().is_err(),
            "stop cancelled display publication before delivering the held post"
        );
        assert_eq!(fixture.hub.pending_notices(), 0);
    }

    #[tokio::test]
    async fn stopping_the_owned_watchdog_task_joins_it_while_the_hub_remains_usable() {
        let fixture = Fixture::running();
        let swarm = fixture.start().await;
        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;

        let watchdog = super::spawn_watchdog(&fixture.hub);
        tokio::time::timeout(Duration::from_secs(2), watchdog.stop())
            .await
            .expect("the watchdog task stops promptly")
            .expect("the task did not panic");

        assert_eq!(
            fixture.hub.roster().len(),
            1,
            "stopping the watchdog leaves the live hub and roster intact"
        );
        assert!(
            fixture
                .hub
                .post("worker-1", "still accepted".to_owned(), false)
                .await
                .is_ok(),
            "the hub remains usable after its watchdog is joined"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn the_watchdog_task_fires_once_when_quiet_and_ends_with_the_hub() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;

        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;

        // What the spawner does for a joining member; it is also the signal the
        // task needs to start watching a swarm that gained its first member.
        let member = request("a1", Some("worker-1"), Some(&swarm));

        fixture.hub.member_joined(&member).await.expect("joined");

        let handle = super::spawn_watchdog(&fixture.hub);

        // The task waits out the quiet period before it chases, so the deadline
        // here is the period plus room for the round trip.
        let fired = tokio::time::timeout(
            dx_core::swarm::QUIET_GRACE + Duration::from_secs(5),
            async {
                loop {
                    if fixture
                        .posts()
                        .iter()
                        .any(|post| post.from == DX && post.text.contains("quiet but not done"))
                    {
                        return;
                    }

                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            },
        )
        .await;

        fired.expect("the quiet swarm fires without a post to nudge the task");

        // It disarms itself: no second post appears while the swarm stays quiet.
        tokio::time::sleep(Duration::from_millis(100)).await;

        let watchdog_posts = fixture
            .posts()
            .iter()
            .filter(|post| post.from == DX)
            .count();

        assert_eq!(watchdog_posts, 1, "one post per quiet period");

        drop(fixture);

        tokio::time::timeout(Duration::from_secs(2), handle.wait())
            .await
            .expect("the watchdog ends when the hub is dropped")
            .expect("the task did not panic");
    }

    /// A coordinator that is thinking is not a stuck swarm: the chase waits
    /// until the coordinator's own turn is over.
    #[tokio::test(start_paused = true)]
    async fn the_watchdog_does_not_chase_a_swarm_while_the_coordinator_is_working() {
        let fixture = Fixture::running();

        let swarm = fixture.start().await;

        fixture.register("a1", Some("worker-1"), Some(&swarm));
        fixture.quiet().await;

        fixture.hub.set_root_turn(true);
        tokio::time::advance(dx_core::swarm::QUIET_GRACE).await;

        assert!(
            !fixture.hub.watchdog_step().await,
            "the coordinator is mid-turn"
        );
        assert!(
            !fixture
                .posts()
                .iter()
                .any(|post| post.from == DX && post.text.contains("quiet but not done")),
            "no chase was posted while the coordinator was working"
        );

        // The turn ends, and the swarm has to be quiet for the grace period
        // before it is chased.
        fixture.hub.set_root_turn(false);

        assert!(!fixture.hub.watchdog_step().await, "the period starts now");
        tokio::time::advance(dx_core::swarm::QUIET_GRACE).await;

        assert!(
            fixture.hub.watchdog_step().await,
            "the chase comes back once the coordinator is idle"
        );
    }
    /// Cancelling a final post while display capacity is full must not leave the
    /// journaled `BoardPost` without its matching `SwarmDone` transition.
    #[tokio::test]
    async fn saturated_final_post_cancellation_keeps_live_and_replayed_swarms_equal() {
        let dir = tempfile::tempdir().expect("state dir");
        let paths = crate::state::StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        };
        let journal = Arc::new(
            crate::session::SessionJournal::pending(
                &paths,
                dir.path(),
                Some("openrouter:vendor/model".to_owned()),
                Mode::Coding,
                ReasoningEffort::Default,
                None,
                None,
            )
            .expect("journal"),
        );
        let registry = AgentRegistry::new(AgentLimits::default());
        let binding = Arc::new(Mutex::new(SessionBinding {
            id: journal.id().to_string(),
            journal: Some(Arc::clone(&journal)),
        }));
        let (publisher, receiver) = Publisher::open(1);
        let session_cancel = CancellationToken::new();
        let events = EventEmitter::from_sink(Arc::new(publisher), session_cancel);
        let hub = Arc::new(SwarmHub::new(
            registry,
            binding,
            events,
            Arc::new(Mutex::new(None)),
            false,
            dollars("5"),
        ));

        let _ = hub
            .start("finish under backpressure", dollars("5"))
            .await
            .expect("the swarm starts");
        assert_eq!(receiver.len(), 1, "the capacity-one stream is full");

        let posting = Arc::clone(&hub);
        let task = tokio::spawn(async move {
            posting
                .post(COORDINATOR, "@all the work is done".to_owned(), true)
                .await
        });

        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let text = std::fs::read_to_string(paths.journal_path(journal.id().as_str()))
                    .unwrap_or_default();

                if text.contains("\"kind\":\"swarm_done\"")
                    || text.contains("\"kind\": \"swarm_done\"")
                {
                    break;
                }

                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the final transition is journaled before publication");

        task.abort();
        let _ = task.await;
        journal.sync().await.expect("journal sync");
        assert_eq!(receiver.len(), 1, "publication never got consumer progress");

        let live = hub.view().expect("the live swarm");
        assert_eq!(live.phase, SwarmPhase::Done, "live state is done");
        assert!(
            live.posts.last().is_some_and(|post| post.done),
            "the final post is live"
        );

        let replayed =
            crate::session::load_read_only(&paths, journal.id()).expect("the journal replays");
        let replayed = replayed.swarm.expect("the replayed swarm");
        assert_eq!(
            replayed.phase(),
            SwarmPhase::Done,
            "replay reaches the same done transition"
        );
        assert_eq!(replayed.board().posts(), live.posts);
    }
}
