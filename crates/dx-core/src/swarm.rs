//! One swarm's lifecycle: phase, budget, watchdog, and its board.
//!
//! Money is [`Decimal`] throughout so a total stays exact however small the
//! charges are; a provider that reports no cost counts as zero and is warned
//! about once. The watchdog is code, not a model: it fires once per quiet
//! period and stays quiet until a member posts again.

use serde::{Deserialize, Serialize};

use crate::board::Board;
use crate::subagent::Worktree;
use crate::usage::Decimal;

/// Where a swarm is in its life. `Done` still accepts posts and members;
/// `Finished` is read-only history.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmPhase {
    Live,
    Done,
    Finished,
}

impl SwarmPhase {
    /// The word this phase is printed and serialized as.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Done => "done",
            Self::Finished => "finished",
        }
    }
}

/// What recording one request's cost did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpendOutcome {
    /// Counted, budget intact.
    Ok,
    /// The provider reported no cost. Counted as zero; reported once per swarm.
    UnknownCost,
    /// The budget is spent out. Reported once per exhaustion.
    Exhausted,
}

/// A swarm, its budget, its watchdog, and its board.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Swarm {
    name: String,
    task: String,
    phase: SwarmPhase,
    started_at_ms: u64,
    budget: Decimal,
    spent: Decimal,
    unknown_cost_seen: bool,
    exhausted_reported: bool,
    watchdog: Watchdog,
    board: Board,
    /// The worktree and branch the swarm's members land on, once the first
    /// worktree member needed one.
    integration: Option<Worktree>,
}

impl Swarm {
    /// Open a swarm at `at_ms` with an already-parsed budget.
    pub fn start(
        name: impl Into<String>,
        task: impl Into<String>,
        budget: Decimal,
        at_ms: u64,
    ) -> Self {
        let name = name.into();

        Self {
            board: Board::new(name.clone()),
            name,
            task: task.into(),
            phase: SwarmPhase::Live,
            started_at_ms: at_ms,
            budget,
            spent: Decimal::zero(),
            unknown_cost_seen: false,
            exhausted_reported: false,
            watchdog: Watchdog::default(),
            integration: None,
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn task(&self) -> &str {
        &self.task
    }

    pub fn phase(&self) -> SwarmPhase {
        self.phase
    }

    pub fn started_at_ms(&self) -> u64 {
        self.started_at_ms
    }

    pub fn budget(&self) -> Decimal {
        self.budget
    }

    pub fn spent(&self) -> Decimal {
        self.spent
    }

    pub fn board(&self) -> &Board {
        &self.board
    }

    pub fn board_mut(&mut self) -> &mut Board {
        &mut self.board
    }

    /// The worktree the swarm's members land on, when it has one.
    pub fn integration(&self) -> Option<&Worktree> {
        self.integration.as_ref()
    }

    /// Record the integration worktree this swarm lands on.
    ///
    /// The first worktree member creates it; every later member joins the same
    /// one, so this is a once-per-swarm record rather than a list.
    pub fn set_integration(&mut self, worktree: Worktree) {
        self.integration = Some(worktree);
    }

    pub fn watchdog_mut(&mut self) -> &mut Watchdog {
        &mut self.watchdog
    }

    /// A swarm that has not been finished still accepts posts and members.
    pub fn is_active(&self) -> bool {
        !matches!(self.phase, SwarmPhase::Finished)
    }

    /// Mark the swarm done. A finished swarm stays finished.
    pub fn mark_done(&mut self) {
        if self.phase == SwarmPhase::Live {
            self.phase = SwarmPhase::Done;
        }
    }

    pub fn finish(&mut self) {
        self.phase = SwarmPhase::Finished;
    }

    /// Replace the budget. A raise above what was spent re-arms the exhaustion
    /// notice; a lower one does not repeat it.
    pub fn raise_budget(&mut self, budget: Decimal) -> Result<(), String> {
        if budget <= Decimal::zero() {
            return Err("the swarm budget must be greater than zero".to_owned());
        }

        self.budget = budget;

        if self.budget > self.spent {
            self.exhausted_reported = false;
        }

        Ok(())
    }

    /// Record one request's cost.
    ///
    /// An unknown cost counts as zero and is reported the first time only.
    /// Exhaustion is reported exactly once, when the spend first reaches or
    /// passes the budget.
    pub fn record_spend(&mut self, cost: Option<Decimal>) -> SpendOutcome {
        let mut outcome = SpendOutcome::Ok;

        match cost {
            Some(cost) => self.spent = self.spent.plus(cost),
            None if !self.unknown_cost_seen => {
                self.unknown_cost_seen = true;
                outcome = SpendOutcome::UnknownCost;
            }
            None => {}
        }

        if self.is_exhausted() && !self.exhausted_reported {
            self.exhausted_reported = true;
            return SpendOutcome::Exhausted;
        }

        outcome
    }

    pub fn is_exhausted(&self) -> bool {
        self.spent >= self.budget
    }

    /// Restore a replayed spend total.
    ///
    /// The total only ever moves forward: two members whose requests land at the
    /// same moment record their totals out of order, so a replay can see a
    /// smaller total after a larger one. Taking the larger keeps the budget
    /// honest instead of handing the resumed swarm phantom headroom.
    ///
    /// A resumed swarm that was already over budget counts as reported, so the
    /// exhaustion notice is not posted twice for one budget.
    pub fn restore_spent(&mut self, spent: Decimal) {
        if spent > self.spent {
            self.spent = spent;
        }

        self.exhausted_reported = self.spent >= self.budget;
    }
}

/// How long a swarm has to stay quiet before the watchdog chases it.
///
/// A quiet swarm is not a finished one: a member's turn can end a moment before
/// something wakes it again, the coordinator's own turn leaves every member
/// idle, and a pause-all is a user's decision rather than a stalled swarm. The
/// chase is a paid coordinator turn, so it waits out all of those.
pub const QUIET_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// Fires the "everyone is quiet but the swarm is not done" post, once per quiet
/// period.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Watchdog {
    armed: bool,
    /// When the current quiet period began, while it is still too young to
    /// chase.
    quiet_since: Option<tokio::time::Instant>,
}

impl Default for Watchdog {
    fn default() -> Self {
        Self {
            armed: true,
            quiet_since: None,
        }
    }
}

impl Watchdog {
    /// Whether to post now: only while armed, only when every member is quiet
    /// and nothing is queued, never once the swarm is done, and only after the
    /// swarm has stayed quiet for [`QUIET_GRACE`].
    ///
    /// `now` is passed in so a caller can drive the clock: the hub reads it from
    /// the runtime's own clock, which a test can pause and advance.
    pub fn check(&mut self, quiescent: bool, done: bool, now: tokio::time::Instant) -> bool {
        if !self.armed || !quiescent || done {
            // A swarm that is working, or done, has no quiet period running.
            self.quiet_since = None;

            return false;
        }

        let since = *self.quiet_since.get_or_insert(now);

        if now.saturating_duration_since(since) < QUIET_GRACE {
            return false;
        }

        self.armed = false;
        self.quiet_since = None;

        true
    }

    /// Re-arm after a member posts: the swarm moved, so its next quiet period
    /// starts from there.
    pub fn rearm(&mut self) {
        self.armed = true;
        self.quiet_since = None;
    }
}

/// Whether a board post by `from` re-arms the watchdog.
///
/// Only a member's post does: it says the swarm moved. The coordinator writes
/// constantly, and a `@dx` post is the watchdog's own chase, so neither can
/// re-arm it. The hub and a headless run time their stops from this one rule.
pub fn re_arms_watchdog(from: &str) -> bool {
    from != crate::board::COORDINATOR && from != crate::board::DX
}

/// The body of the watchdog's post from `@dx`.
///
/// It opens by mentioning the coordinator, which is the only entity the chase is
/// for: it is the coordinator's turn that has to happen next.
pub fn watchdog_text(owed: &[(String, String)]) -> String {
    let mut text =
        String::from("@coordinator the swarm is quiet but not done. These members still owe work:");

    for (name, what) in owed {
        text.push_str(&format!("\n- @{name}: {what}"));
    }

    text.push_str(
        "\nPost a board message to wake someone, or post done when the work is complete.",
    );

    text
}

/// Parse a dollar amount a user typed: `5`, `2.50`, ` 0.01 `. Zero, negative,
/// and non-numeric values are refused.
pub fn parse_usd(value: &str) -> Result<Decimal, String> {
    let amount =
        Decimal::parse(value).ok_or_else(|| format!("`{value}` is not a dollar amount"))?;

    if amount < Decimal::zero() {
        return Err(format!("`{value}` is negative"));
    }

    if amount.is_zero() {
        return Err(format!("`{value}` must be greater than zero"));
    }

    Ok(amount)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usd(value: &str) -> Decimal {
        Decimal::parse(value).expect("a parseable amount")
    }

    fn swarm() -> Swarm {
        Swarm::start("auth-fix", "fix the auth flow", usd("5"), 1_000)
    }

    #[test]
    fn a_swarm_starts_live_and_only_finishing_retires_it() {
        let mut swarm = swarm();

        assert_eq!(swarm.name(), "auth-fix");
        assert_eq!(swarm.task(), "fix the auth flow");
        assert_eq!(swarm.started_at_ms(), 1_000);
        assert_eq!(swarm.phase(), SwarmPhase::Live);
        assert!(swarm.is_active());
        assert_eq!(swarm.board().name(), "auth-fix");

        swarm.mark_done();
        assert_eq!(swarm.phase(), SwarmPhase::Done);
        assert!(swarm.is_active(), "a done swarm still accepts posts");

        swarm.mark_done();
        assert_eq!(swarm.phase(), SwarmPhase::Done);

        swarm.finish();
        assert_eq!(swarm.phase(), SwarmPhase::Finished);
        assert!(!swarm.is_active());

        swarm.mark_done();
        assert_eq!(
            swarm.phase(),
            SwarmPhase::Finished,
            "finishing is final for this swarm"
        );
    }

    #[test]
    fn a_swarm_remembers_the_integration_worktree_it_lands_on() {
        let mut swarm = swarm();

        assert!(swarm.integration().is_none(), "no member needed one yet");

        swarm.set_integration(Worktree {
            path: "/state/worktrees/s1/swarm-auth-fix".into(),
            branch: Some("dx/s1/swarm-auth-fix".to_owned()),
            base_commit: Some("abc123".to_owned()),
            ignored_paths: Vec::new(),
        });

        let integration = swarm.integration().expect("the worktree");

        assert_eq!(integration.branch.as_deref(), Some("dx/s1/swarm-auth-fix"));

        // Finishing keeps it: the branch is the user's to review and merge.
        swarm.finish();
        assert!(swarm.integration().is_some());
    }

    #[test]
    fn exhaustion_is_reported_exactly_once_per_budget() {
        let mut swarm = swarm();

        assert_eq!(swarm.record_spend(Some(usd("2"))), SpendOutcome::Ok);
        assert!(!swarm.is_exhausted());
        assert_eq!(
            swarm.record_spend(Some(usd("3.50"))),
            SpendOutcome::Exhausted,
            "the request that passes the budget reports it"
        );
        assert!(swarm.is_exhausted());
        assert_eq!(swarm.spent(), usd("5.50"));
        assert_eq!(
            swarm.record_spend(Some(usd("1"))),
            SpendOutcome::Ok,
            "the second request over budget does not report it again"
        );
        assert_eq!(swarm.spent(), usd("6.50"));
    }

    #[test]
    fn spending_exactly_the_budget_exhausts_it() {
        let mut swarm = swarm();

        assert_eq!(swarm.record_spend(Some(usd("4.50"))), SpendOutcome::Ok);
        assert_eq!(
            swarm.record_spend(Some(usd("0.50"))),
            SpendOutcome::Exhausted,
            "reaching the budget exactly is exhaustion"
        );
        assert_eq!(swarm.spent(), swarm.budget());
        assert!(swarm.is_exhausted());
    }

    #[test]
    fn an_unknown_cost_counts_as_zero_and_is_reported_once() {
        let mut swarm = swarm();

        assert_eq!(swarm.record_spend(None), SpendOutcome::UnknownCost);
        assert_eq!(swarm.record_spend(None), SpendOutcome::Ok);
        assert_eq!(swarm.spent(), Decimal::zero());
        assert_eq!(swarm.record_spend(Some(usd("1"))), SpendOutcome::Ok);
        assert_eq!(swarm.spent(), usd("1"));
    }

    #[test]
    fn raising_the_budget_re_arms_exhaustion_only_above_the_spend() {
        let mut swarm = swarm();

        swarm.record_spend(Some(usd("6.50")));
        assert_eq!(swarm.record_spend(Some(usd("0"))), SpendOutcome::Ok);

        assert_eq!(
            swarm.raise_budget(usd("1")),
            Ok(()),
            "lowering a budget is allowed, it just stays exhausted"
        );
        assert_eq!(swarm.record_spend(Some(usd("1"))), SpendOutcome::Ok);

        assert_eq!(swarm.raise_budget(usd("10")), Ok(()));
        assert_eq!(swarm.budget(), usd("10"));
        assert!(!swarm.is_exhausted());
        assert_eq!(swarm.record_spend(Some(usd("1"))), SpendOutcome::Ok);
        assert_eq!(
            swarm.record_spend(Some(usd("2.50"))),
            SpendOutcome::Exhausted
        );

        assert!(swarm.raise_budget(usd("0")).is_err());
        assert!(swarm.raise_budget(usd("-5")).is_err());
    }

    #[test]
    fn a_restored_spend_over_budget_is_not_reported_again() {
        let mut swarm = swarm();

        swarm.restore_spent(usd("7"));

        assert!(swarm.is_exhausted());
        assert_eq!(swarm.record_spend(Some(usd("1"))), SpendOutcome::Ok);
    }

    /// Two requests finishing together record their totals in whatever order the
    /// journal writer sees them, so a replay can read a smaller total last. The
    /// larger one wins: a swarm never resumes with money it already spent.
    #[test]
    fn a_replayed_spend_only_ever_moves_forward() {
        let mut restored = swarm();

        restored.restore_spent(usd("1.50"));
        restored.restore_spent(usd("1.00"));

        assert_eq!(
            restored.spent(),
            usd("1.50"),
            "the out-of-order record did not rewind the spend"
        );

        restored.restore_spent(usd("2.00"));
        assert_eq!(restored.spent(), usd("2"));

        // Exhaustion follows the total the swarm holds, not the record read last.
        let mut exhausted = swarm();
        exhausted.restore_spent(usd("5"));
        exhausted.restore_spent(usd("1"));

        assert!(
            exhausted.is_exhausted(),
            "a resumed swarm stays over the budget it spent"
        );
        assert_eq!(
            exhausted.record_spend(Some(usd("1"))),
            SpendOutcome::Ok,
            "the exhaustion notice is not repeated for the same budget"
        );
    }

    #[test]
    fn the_watchdog_fires_once_per_quiet_period() {
        let mut watchdog = Watchdog::default();
        let quiet = tokio::time::Instant::now();
        let chased = quiet + QUIET_GRACE;

        assert!(
            !watchdog.check(false, false, quiet),
            "members are still working"
        );
        assert!(
            !watchdog.check(true, false, quiet),
            "a quiet period that just started is not chased"
        );
        assert!(watchdog.check(true, false, chased));
        assert!(
            !watchdog.check(true, false, chased + QUIET_GRACE),
            "it already posted this period"
        );

        watchdog.rearm();
        assert!(
            !watchdog.check(true, true, chased + QUIET_GRACE),
            "a done swarm is not chased"
        );

        watchdog.rearm();
        assert!(
            !watchdog.check(true, false, chased + QUIET_GRACE),
            "a member post starts a fresh quiet period"
        );
        assert!(
            watchdog.check(true, false, chased + QUIET_GRACE + QUIET_GRACE),
            "and the chase comes back once that period is over"
        );
    }

    /// A swarm is chased only after it stayed quiet for the whole grace period,
    /// and any work in between restarts the wait.
    #[test]
    fn the_watchdog_waits_out_a_quiet_period_and_starts_it_again_when_work_arrives() {
        let mut watchdog = Watchdog::default();
        let start = tokio::time::Instant::now();

        // Short of the grace period: nothing, however often it is asked.
        for elapsed in [0u64, 1, 29] {
            assert!(
                !watchdog.check(true, false, start + std::time::Duration::from_secs(elapsed)),
                "{elapsed}s of quiet is not a chase"
            );
        }

        // A member starts working again, then the swarm quiets down anew: the
        // grace period counts from the second quiet start, not the first. Without
        // the reset, the 40 seconds below would already be over the grace.
        let working = start + std::time::Duration::from_secs(40);

        assert!(!watchdog.check(false, false, working));
        assert!(
            !watchdog.check(true, false, working),
            "the earlier quiet period does not count"
        );
        assert!(
            !watchdog.check(true, false, working + QUIET_GRACE / 2),
            "half a grace period is still not a chase"
        );
        assert!(
            watchdog.check(true, false, working + QUIET_GRACE),
            "the swarm is chased once it has been quiet for the grace period"
        );
    }

    /// The hub's watchdog and a headless run's clock read the same rule: a post
    /// that moves the swarm — a member's, or the user's own message to one —
    /// re-arms it, while the coordinator's writing and `@dx`'s chase do not.
    #[test]
    fn a_members_or_the_users_post_re_arms_the_watchdog() {
        assert!(re_arms_watchdog("worker-1"));
        assert!(re_arms_watchdog("a3"));
        assert!(re_arms_watchdog("user"));
        assert!(!re_arms_watchdog("coordinator"));
        assert!(!re_arms_watchdog("dx"));
    }

    #[test]
    fn the_watchdog_post_names_who_owes_what() {
        let owed = vec![
            ("verifier".to_owned(), "review board.rs".to_owned()),
            ("a3".to_owned(), "finish the loader".to_owned()),
        ];

        let text = watchdog_text(&owed);

        assert!(text.starts_with("@coordinator "), "{text}");
        assert!(text.contains("- @verifier: review board.rs"), "{text}");
        assert!(text.contains("- @a3: finish the loader"), "{text}");
        assert!(text.contains("not done"), "{text}");
    }

    #[test]
    fn dollar_amounts_parse_or_are_refused() {
        let cases: Vec<(&str, Result<Decimal, String>)> = vec![
            ("5", Ok(usd("5"))),
            ("2.50", Ok(usd("2.5"))),
            (" 0.01 ", Ok(usd("0.01"))),
            ("0", Err("`0` must be greater than zero".to_owned())),
            ("0.00", Err("`0.00` must be greater than zero".to_owned())),
            ("-3", Err("`-3` is negative".to_owned())),
            ("abc", Err("`abc` is not a dollar amount".to_owned())),
            ("", Err("`` is not a dollar amount".to_owned())),
            ("5usd", Err("`5usd` is not a dollar amount".to_owned())),
            (
                "1e2147483647",
                Err("`1e2147483647` is not a dollar amount".to_owned()),
            ),
            (
                "1.0000000000000000001",
                Err("`1.0000000000000000001` is not a dollar amount".to_owned()),
            ),
        ];

        for (value, expected) in cases {
            assert_eq!(parse_usd(value), expected, "{value}");
        }
    }
}
