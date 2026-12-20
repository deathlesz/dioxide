//! What `dx run` does with a `/swarm` prompt.
//!
//! `dx run` has no composer, so the prompt itself is the command: a prompt whose
//! first word is `/swarm` opens a swarm exactly as the terminal interface does,
//! and the run then keeps taking coordinator turns until the swarm is finished.
//! Everything the interface owns — the board drawer, the status report, a budget
//! change typed mid-run, `/swarm finish` — has no meaning without a user, so
//! those are refused with the usage line rather than half-supported.

use std::sync::Arc;
use std::time::Duration;

use dx_core::agent::TurnOutcome;
use dx_core::board::DX;
use dx_core::error::AgentError;
use dx_core::event::{AgentEvent, EventEmitter, SequencedEvent};
use dx_core::swarm::SwarmPhase;
use dx_session::swarm::{SwarmCommand, parse_swarm};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::compose::Session;
use crate::headless::OutputWriter;
use crate::spawner::SpawnerState;

/// The usage line a headless `/swarm` reports when it cannot act on the command.
const USAGE: &str = "usage: dx run \"/swarm [--budget <usd>] <task>\"";

/// How long a quiet swarm gets to produce its watchdog post.
///
/// The hub chases a swarm that has been quiet for `QUIET_GRACE`, so the run has
/// to outlast that chase to give the coordinator its last chance. On top of it
/// this bounds a lost wake, so a run never waits forever on a swarm that has
/// nothing left to do.
const WATCHDOG_GRACE: Duration =
    Duration::from_secs(dx_core::swarm::QUIET_GRACE.as_secs() + LOST_WAKE_SLACK.as_secs());

/// How much longer than the hub's own quiet period a run waits for its chase.
const LOST_WAKE_SLACK: Duration = Duration::from_secs(10);

/// The `[--budget <usd>] <task>` a headless prompt asked for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwarmStart {
    pub task: String,
    pub budget_usd: Option<String>,
}

/// What a headless prompt is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SwarmPrompt {
    /// An ordinary prompt: the run is one turn, exactly as it was before
    /// `/swarm` existed.
    Prompt,
    /// `/swarm [--budget <usd>] <task>`, or its `start` alias.
    Start(SwarmStart),
    /// A `/swarm` command this run cannot act on, with the reason to report.
    Refused(String),
}

/// Read the prompt as a `/swarm` command.
///
/// The whole prompt is the command, so a task may span lines. A prompt that only
/// looks like one (`/swarmx`, `/swarms`) stays an ordinary prompt, and a
/// subcommand keeps its meaning: the grammar is the composer's, parsed by the
/// same function, so the two frontends cannot disagree about it.
pub fn parse_prompt(prompt: &str) -> SwarmPrompt {
    let Some(argument) = swarm_argument(prompt.trim()) else {
        return SwarmPrompt::Prompt;
    };

    match parse_swarm(argument) {
        Ok(SwarmCommand::Start { task, budget_usd }) => {
            SwarmPrompt::Start(SwarmStart { task, budget_usd })
        }
        // A headless run cannot draw the board, change a live budget, or answer
        // a refused command with a notice: say what is allowed and stop.
        Ok(_) => SwarmPrompt::Refused(format!(
            "that /swarm command needs the terminal interface ({USAGE})"
        )),
        Err(error) => SwarmPrompt::Refused(format!("{error} ({USAGE})")),
    }
}

/// The argument of a `/swarm` command, when the prompt is one.
fn swarm_argument(prompt: &str) -> Option<&str> {
    let rest = prompt.strip_prefix("/swarm")?;

    match rest.is_empty() || rest.starts_with(char::is_whitespace) {
        true => Some(rest.trim()),
        false => None,
    }
}

/// Why a headless swarm run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwarmStop {
    /// The coordinator posted `done: true`.
    Done,
    /// Nothing is working, nothing is queued, and the coordinator had its chance
    /// after the watchdog chased the quiet.
    Quiescent,
    /// The budget is spent and no member is working.
    BudgetExhausted,
    /// The run needed an answer headless execution cannot give.
    InputRequired,
    /// The user interrupted the run.
    Interrupted,
    /// A turn failed.
    Failed,
}

impl SwarmStop {
    /// The word [`AgentEvent::RunFinished`] carries, and the exit code it maps to.
    pub fn reason(self) -> &'static str {
        match self {
            Self::Done => "done",
            Self::Quiescent => "quiescent",
            Self::BudgetExhausted => "budget_exhausted",
            Self::InputRequired => "input_required",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
        }
    }

    pub fn exit_code(self) -> i32 {
        match self {
            Self::Done | Self::Quiescent => crate::exit::SUCCESS,
            Self::BudgetExhausted => crate::exit::BUDGET_EXHAUSTED,
            Self::InputRequired => crate::exit::INPUT_REQUIRED,
            Self::Interrupted => crate::exit::INTERRUPTED,
            Self::Failed => crate::exit::FAILURE,
        }
    }
}

/// The watchdog's own clock, read from the board's traffic.
///
/// The watchdog posts once per quiet period and re-arms when a member posts, so a
/// run that mirrors those two transitions knows whether the coordinator has
/// already been chased for the quiet it is sitting in. A `@dx` post is a chase; a
/// member's post re-arms it; the coordinator's own posts do neither — exactly the
/// rule the hub applies when its watchdog posts.
#[derive(Debug, Default)]
pub struct WatchdogClock {
    fired: bool,
}

impl WatchdogClock {
    pub fn observe(&mut self, event: &AgentEvent) {
        let AgentEvent::BoardPosted { from, .. } = event else {
            return;
        };

        if from == DX {
            self.fired = true;
        } else if dx_core::swarm::re_arms_watchdog(from) {
            self.fired = false;
        }
    }

    /// Whether the watchdog has chased the swarm since a member last posted.
    pub fn fired(&self) -> bool {
        self.fired
    }
}

/// The stop a turn's own ending implies, when it ended the run.
///
/// A turn that asks a question, is interrupted, or fails ends a headless swarm
/// run: nobody can answer, and nothing about the swarm is worth more money.
pub fn ended_by_turn(outcome: &Result<TurnOutcome, AgentError>) -> Option<SwarmStop> {
    match outcome {
        Ok(turn) if turn.finish == dx_core::TurnFinish::InputRequired => {
            Some(SwarmStop::InputRequired)
        }
        Ok(_) => None,
        Err(AgentError::Cancelled) => Some(SwarmStop::Interrupted),
        Err(_) => Some(SwarmStop::Failed),
    }
}

/// A headless swarm run: the coordinator's turns, and what happens between them.
///
/// The terminal driver owns an idle loop that delivers notices and wakes the
/// coordinator; this is the same loop without a screen. It runs the coordinator's
/// instructions, then keeps going while the swarm is live: a post that mentions
/// the coordinator earns it another turn, members are waited for while they work,
/// and the run ends when the coordinator marks the swarm done, when the budget is
/// spent, or when a quiet swarm has had the watchdog's one chase and still has
/// nothing to say.
pub struct SwarmRun<'a> {
    session: &'a mut Session,
    /// The member runtime the swarm opened with, so the loop sees the hub, the
    /// roster, and the integration worktree the tools see.
    state: Arc<SpawnerState>,
    emitter: &'a EventEmitter,
    output: &'a OutputWriter,
    events: &'a mut mpsc::UnboundedReceiver<SequencedEvent>,
    cancel: &'a CancellationToken,
    write_error: &'a mut Option<i32>,
    /// The watchdog's clock, read from the board as the run streams it.
    watchdog: WatchdogClock,
    /// Signalled when a post queues a notice for the coordinator.
    wake: Arc<tokio::sync::Notify>,
}

impl<'a> SwarmRun<'a> {
    pub fn new(
        session: &'a mut Session,
        emitter: &'a EventEmitter,
        output: &'a OutputWriter,
        events: &'a mut mpsc::UnboundedReceiver<SequencedEvent>,
        cancel: &'a CancellationToken,
        write_error: &'a mut Option<i32>,
    ) -> Result<Self, String> {
        // A run only gets here after `open_headless_swarm` started a swarm, which
        // it cannot do without the member runtime. That is an invariant of the
        // composition root rather than of this type, so it is reported, not
        // asserted: a contradiction here must not take the process down.
        let state = session
            .agents
            .clone()
            .ok_or_else(|| "a headless swarm run needs the member runtime".to_owned())?;

        // The hub wakes the run when a post addresses the coordinator, exactly as
        // it wakes the idle driver in the terminal interface.
        let wake = Arc::new(tokio::sync::Notify::new());

        state.set_idle_wake(Arc::clone(&wake));

        Ok(Self {
            session,
            state,
            emitter,
            output,
            events,
            cancel,
            write_error,
            watchdog: WatchdogClock::default(),
            wake,
        })
    }

    /// Take coordinator turns until the swarm is over.
    ///
    /// The swarm is left as it is — live or done — because finishing it is the
    /// user's own command (`/swarm finish`): the run pauses the members that are
    /// still working and stops, so a resume finds a swarm it can still steer,
    /// answer, or finish.
    pub async fn run(mut self) -> (Result<TurnOutcome, AgentError>, SwarmStop) {
        loop {
            let outcome = self.turn().await;

            // A question nobody can answer, an interruption, and a failure all
            // end the run: the swarm is not worth more money after them.
            if let Some(stop) = ended_by_turn(&outcome) {
                return (outcome, stop);
            }

            if let Some(stop) = self.next_step().await {
                return (outcome, stop);
            }
        }
    }

    /// Run one coordinator turn, streaming its events.
    async fn turn(&mut self) -> Result<TurnOutcome, AgentError> {
        // The spawn limit is per turn, and a wake turn is a turn: without this
        // the coordinator could spawn `agents.max_spawns_per_turn` members for
        // the whole run instead of for each turn. The hub's watchdog reads the
        // same window: a quiet swarm is not stuck while this turn is thinking.
        self.state.registry.begin_turn();
        self.state.swarm.set_root_turn(true);

        let outcome = crate::drive_turn(
            self.session,
            self.emitter,
            self.output,
            self.events,
            self.cancel,
            self.write_error,
            &mut self.watchdog,
        )
        .await;

        self.state.swarm.set_root_turn(false);

        outcome
    }

    /// What the run does between turns: another turn, or a stop.
    ///
    /// `None` means the coordinator has something to read and should run.
    async fn next_step(&mut self) -> Option<SwarmStop> {
        loop {
            if self.cancel.is_cancelled() {
                return Some(SwarmStop::Interrupted);
            }

            // The coordinator marked the swarm done.
            if self
                .state
                .swarm
                .view()
                .is_some_and(|view| view.phase != SwarmPhase::Live)
            {
                return Some(SwarmStop::Done);
            }

            // A spent budget ends the run: nothing more is spent for the
            // coordinator either, so its members are waited out and the board
            // post that says the budget is gone is the last thing it is told.
            if self.state.swarm.is_exhausted() {
                if self.state.registry.pending(&[]).is_empty() {
                    return Some(SwarmStop::BudgetExhausted);
                }

                if let Some(stop) = self.wait_for_change().await {
                    return Some(stop);
                }

                continue;
            }

            // Unread posts are why the coordinator gets another turn.
            match crate::driver::deliver_board_notices(self.session, self.emitter).await {
                Ok(0) => {}
                Ok(_) => return None,
                Err(()) => return Some(SwarmStop::Failed),
            }

            // Members still owe something: wait for the swarm to go quiet, or for
            // a post that addresses the coordinator.
            if !self.state.registry.pending(&[]).is_empty() {
                if let Some(stop) = self.wait_for_change().await {
                    return Some(stop);
                }

                continue;
            }

            // Quiet: nothing works, nothing is queued, nothing is unread. With no
            // member at all there is nobody to chase and nothing to wait for.
            if self.state.swarm.roster().is_empty() {
                return Some(SwarmStop::Quiescent);
            }

            // The watchdog chases a quiet swarm once, and its post is the
            // coordinator's last chance to act. Once it has fired for this quiet
            // and the coordinator still did nothing, the run is over.
            if self.watchdog.fired() {
                return Some(SwarmStop::Quiescent);
            }

            let chased = tokio::select! {
                _ = self.cancel.cancelled() => return Some(SwarmStop::Interrupted),
                chased = tokio::time::timeout(WATCHDOG_GRACE, self.wake.notified()) => chased,
            };

            self.forward_pending().await;

            if chased.is_err() {
                // The watchdog had its grace and nothing came; a lost wake must
                // not keep a headless run alive.
                return Some(SwarmStop::Quiescent);
            }
        }
    }

    /// Wait for the swarm to change: a member reaching its end, or a post that
    /// addresses the coordinator.
    async fn wait_for_change(&mut self) -> Option<SwarmStop> {
        tokio::select! {
            _ = self.cancel.cancelled() => return Some(SwarmStop::Interrupted),
            _ = self.state.registry.wait_for_change(&[], None) => {}
            _ = self.wake.notified() => {}
        }

        self.forward_pending().await;

        None
    }

    /// Write out what was published while nothing was running.
    ///
    /// The board's traffic is also how the run knows whether the watchdog has
    /// already chased the swarm, so it is read here and not only inside a turn.
    async fn forward_pending(&mut self) {
        while let Ok(event) = self.events.try_recv() {
            crate::forward_event(
                self.output,
                self.cancel,
                self.write_error,
                &mut self.watchdog,
                event,
            )
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{SwarmPrompt, SwarmStart, parse_prompt};

    fn start(prompt: &str) -> SwarmStart {
        match parse_prompt(prompt) {
            SwarmPrompt::Start(start) => start,
            other => panic!("{prompt:?} is not a swarm start: {other:?}"),
        }
    }

    #[test]
    fn a_bare_swarm_prompt_and_its_start_alias_are_the_same_command() {
        let bare = start("/swarm audit the parser");
        let aliased = start("/swarm start audit the parser");

        assert_eq!(bare, aliased);
        assert_eq!(bare.task, "audit the parser");
        assert_eq!(bare.budget_usd, None);
    }

    #[test]
    fn a_named_budget_is_carried_and_a_task_may_span_lines() {
        let start = start("  /swarm --budget 2.50 audit the parser\n\nstart with the lexer  ");

        assert_eq!(start.budget_usd.as_deref(), Some("2.50"));
        assert_eq!(
            start.task, "audit the parser\n\nstart with the lexer",
            "the whole prompt is the command, so a task keeps every line"
        );
    }

    #[test]
    fn a_prompt_that_only_looks_like_a_swarm_command_stays_a_prompt() {
        for prompt in [
            "audit the parser",
            "/swarms are not a command",
            "/swarmy",
            "/ swarming",
            "/swarm-lane",
        ] {
            assert_eq!(parse_prompt(prompt), SwarmPrompt::Prompt, "{prompt:?}");
        }
    }

    #[test]
    fn everything_the_terminal_interface_owns_is_refused_with_the_usage() {
        for prompt in [
            "/swarm board",
            "/swarm status",
            "/swarm finish",
            "/swarm budget 3",
            "/swarm",
            "/swarm start",
            "/swarm --budget",
        ] {
            let SwarmPrompt::Refused(message) = parse_prompt(prompt) else {
                panic!("{prompt:?} was not refused");
            };

            assert!(
                message.contains("/swarm [--budget <usd>] <task>"),
                "{prompt:?}: {message}"
            );
        }
    }

    /// The board's traffic decides how many chances the coordinator gets, so the
    /// run must read it exactly as the watchdog does.
    #[test]
    fn the_watchdog_clock_follows_a_chase_and_a_member_post() {
        use dx_core::event::AgentEvent;

        use super::WatchdogClock;

        let posted = |from: &str| AgentEvent::BoardPosted {
            swarm: "audit".to_owned(),
            id: 1,
            at_ms: 1_000,
            from: from.to_owned(),
            to: vec!["coordinator".to_owned()],
            text: "work".to_owned(),
            done: false,
        };
        let mut clock = WatchdogClock::default();

        assert!(!clock.fired(), "a fresh swarm has not been chased");

        clock.observe(&posted("dx"));
        assert!(clock.fired());

        clock.observe(&posted("coordinator"));
        assert!(clock.fired(), "the coordinator's own post re-arms nothing");

        clock.observe(&posted("writer"));
        assert!(!clock.fired(), "a member's post re-arms the watchdog");

        clock.observe(&AgentEvent::TurnStarted { turn: 2 });
        assert!(
            !clock.fired(),
            "other events say nothing about the watchdog"
        );
    }
}
