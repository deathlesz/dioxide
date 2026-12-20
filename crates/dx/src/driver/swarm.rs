//! The swarm commands the terminal interface sends: `/swarm start`, `/swarm
//! budget`, `/swarm finish`, and a composer message addressed to a member.
//!
//! The board and the status report never reach here: the TUI holds the swarm
//! view and drawing it needs nothing from the driver. What does reach here
//! changes live state, so every command answers through the session's hub and
//! reports a refusal as a warning rather than doing something the user did not
//! ask for.

use async_trait::async_trait;
use dx_core::board::USER;
use dx_core::event::{AgentEvent, EventEmitter};
use dx_core::notice::Notice;
use dx_core::subagent::{AgentId, AgentRegistry, WakeOutcome};
use dx_core::swarm::parse_usd;
use dx_tui::bridge::{SwarmCommand, TuiCommand, UiControl};
use tokio::sync::mpsc;

use super::events::Events;
use super::{Discovery, Runtime, lifecycle, turn};
use crate::compose::Session;
use crate::spawner::SpawnerState;
use crate::swarm_hub::BoardNotice;

/// The most of a task the opening message's headline and the transcript card
/// quote.
///
/// The whole task is carried in the `<task>` block that follows: this bounds only
/// the one-line echo, so a pasted file cannot flood the headline or the card.
const TASK_ECHO_CHARS: usize = 400;

/// Run one `/swarm` command that changes live state.
pub(super) async fn command(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    command: SwarmCommand,
    events: &Events,
) {
    match command {
        SwarmCommand::Start { task, budget_usd } => {
            start(
                session, runtime, discovery, command_rx, task, budget_usd, events,
            )
            .await
        }
        SwarmCommand::Budget { usd } => budget(session, &usd, events).await,
        SwarmCommand::Finish => finish(session, events).await,
        // Drawn from state the TUI already holds; a command that renders cannot
        // arrive here.
        SwarmCommand::Board | SwarmCommand::Status => {}
    }
}

/// `/swarm [--budget <usd>] <task>`: open the swarm, then give the coordinator
/// its instructions as one user turn.
async fn start(
    session: &mut Session,
    runtime: &mut Runtime,
    discovery: &mut Discovery,
    command_rx: &mut mpsc::UnboundedReceiver<TuiCommand>,
    task: String,
    budget_usd: Option<String>,
    events: &Events,
) {
    let task = task.trim().to_owned();

    if task.is_empty() {
        warn(events, "usage: /swarm [--budget <usd>] <task>".to_owned()).await;

        return;
    }

    let Some(agents) = session.agents.clone() else {
        warn(
            events,
            "this session cannot run a swarm: child agents are disabled".to_owned(),
        )
        .await;

        return;
    };

    // A swarm that opens without a coordinator turn would sit live and
    // unbriefed, blocking the next `/swarm` until the user finishes it, so the
    // turn's own preconditions are checked before anything is journaled.
    if !lifecycle::session_has_model(session) {
        warn(
            events,
            "no model is selected: choose one with /model before starting a swarm".to_owned(),
        )
        .await;

        return;
    }

    if let Some(pending) = discovery.pending() {
        warn(events, pending.message().to_owned()).await;

        return;
    }

    let (name, prompt) = match open_swarm(&agents.swarm, &task, budget_usd.as_deref()).await {
        Ok(opened) => opened,
        Err(error) => {
            warn(events, error).await;

            return;
        }
    };

    // The instructions are dx's, not the user's: the transcript draws a card for
    // them instead of echoing twenty lines as the user's own prompt.
    events.control(UiControl::SwarmCard {
        name: name.clone(),
        task: card_task(&task),
    });

    turn::submit_swarm(session, runtime, discovery, command_rx, prompt, events).await;
}

/// Open a swarm and build the coordinator's opening message.
///
/// This is the piece a headless run needs, so it takes the hub and nothing from
/// the terminal: the caller owns how the prompt is submitted. Returns the
/// swarm's name and the message the coordinator must receive.
pub(crate) async fn open_swarm(
    hub: &crate::swarm_hub::SwarmHub,
    task: &str,
    budget_usd: Option<&str>,
) -> Result<(String, String), String> {
    let budget = match budget_usd {
        Some(usd) => parse_usd(usd)?,
        None => hub.default_budget(),
    };
    let name = hub.start(task, budget).await?;

    Ok((
        name.clone(),
        coordinator_prompt(&name, task, &budget.render()),
    ))
}

/// Hand the coordinator every board post it has not read.
///
/// One path serves both frontends: the driver's idle wake and a headless swarm
/// run deliver the same notice the same way, so a post is journaled, announced,
/// injected into the conversation, and marked read exactly once wherever it is
/// delivered. Returns how many notices were delivered; a failed injection is
/// reported and never retried.
pub(crate) async fn deliver_board_notices(
    session: &mut Session,
    events: &EventEmitter,
) -> Result<usize, ()> {
    match record_board_notices(session).await {
        Ok(delivered) => Ok(delivered),
        Err(error) => {
            events
                .send(AgentEvent::Error {
                    message: format!("could not deliver a board post: {error}"),
                })
                .await;

            Err(())
        }
    }
}

pub(super) async fn record_board_notices(session: &mut Session) -> Result<usize, String> {
    let Some(state) = &session.agents else {
        return Ok(0);
    };

    // Board posts that mention the coordinator arrive one notice per turn, and
    // the read cursor moves with each delivery rather than after the batch: a
    // notice that reached the conversation is never injected twice, and one that
    // failed stays on the board for the next attempt.
    let board = state.swarm.drain_notices();
    let mut delivery = SessionDelivery {
        agent: &session.agent,
        conversation: &mut session.conversation,
        swarm: std::sync::Arc::clone(&state.swarm),
    };

    deliver_in_order(board, &mut delivery).await
}

/// Delivering one board notice, and the read cursor that goes with it.
///
/// The cursor belongs to the delivery, not to the batch: whatever reached the
/// conversation before a failure is marked read, so a later attempt cannot
/// inject it again, while the notice that failed stays unread.
#[async_trait]
trait BoardDelivery: Send {
    async fn deliver(&mut self, notice: BoardNotice) -> Result<(), String>;
}

/// The session's own delivery: the notice becomes a user-role message and the
/// coordinator's board cursor moves past it.
struct SessionDelivery<'a> {
    agent: &'a dx_core::agent::Agent,
    conversation: &'a mut dx_core::message::Conversation,
    swarm: std::sync::Arc<crate::swarm_hub::SwarmHub>,
}

#[async_trait]
impl BoardDelivery for SessionDelivery<'_> {
    async fn deliver(&mut self, notice: BoardNotice) -> Result<(), String> {
        self.agent
            .record_notice(
                &Notice::Board {
                    swarm: notice.swarm,
                    text: notice.text,
                },
                self.conversation,
            )
            .await
            .map_err(|error| error.to_string())?;

        self.swarm.mark_coordinator_read(notice.upto).await;

        Ok(())
    }
}

/// Deliver board notices in order, each one marked read as it lands.
async fn deliver_in_order(
    notices: Vec<BoardNotice>,
    delivery: &mut dyn BoardDelivery,
) -> Result<usize, String> {
    let mut delivered = 0;

    for notice in notices {
        delivery.deliver(notice).await?;
        delivered += 1;
    }

    Ok(delivered)
}

/// `/swarm budget <usd>`: raise the swarm's budget mid-run.
async fn budget(session: &Session, usd: &str, events: &Events) {
    let Some(agents) = session.agents.clone() else {
        warn(events, "this session cannot run a swarm".to_owned()).await;

        return;
    };

    let amount = match parse_usd(usd) {
        Ok(amount) => amount,
        Err(error) => {
            warn(events, format!("usage: /swarm budget <usd> ({error})")).await;

            return;
        }
    };

    if let Err(error) = agents.swarm.raise_budget(amount).await {
        warn(events, error).await;
    }
}

/// `/swarm finish`: retire the swarm, remove its members, keep everything.
///
/// Allowed while the session's own turn runs: it only cancels the members and
/// journals, and the user is entitled to end a swarm they are paying for.
pub(super) async fn finish(session: &Session, events: &Events) {
    let Some(agents) = session.agents.clone() else {
        warn(events, "this session cannot run a swarm".to_owned()).await;

        return;
    };

    if agents.finish_swarm().await.is_none() {
        warn(events, "no active swarm to finish".to_owned()).await;
    }
}

/// One composer message addressed to a member, a group, or the whole swarm.
///
/// Inside a swarm the message is a board post from `user`, so it lands on the
/// board and notifies what it mentions with the standard notice. Without a swarm
/// it wakes the members it names directly. The session's own agent never runs:
/// the user was writing to someone else.
pub(super) async fn message_member(session: &Session, target: &str, text: &str, events: &Events) {
    let Some(agents) = session.agents.clone() else {
        warn(
            events,
            format!("no agent named @{target}: this session has no child agents"),
        )
        .await;

        return;
    };

    if text.trim().is_empty() {
        warn(events, format!("nothing to send to @{target}")).await;

        return;
    }

    match agents.swarm.active_name() {
        // A swarm member is addressed through the board. A name the composer
        // accepted that the board does not know is a plain child of this
        // session, which is woken directly — and said, so the user knows which
        // of the two happened.
        Some(_) if agents.swarm.addresses(target) => {
            post_to_board(&agents, target, text, events).await
        }
        Some(swarm) => {
            warn(
                events,
                format!(
                    "@{target} is not a member of swarm `{swarm}`; the message was delivered to \
                     the child directly"
                ),
            )
            .await;
            wake_members(&agents.registry, target, text, events).await;
        }
        None => wake_members(&agents.registry, target, text, events).await,
    }
}

/// Post from the user to the board, which notifies what the post mentions.
///
/// The address the composer read leads the post, so the board shows the same
/// words the user typed and the member it names is the one that wakes. Every
/// other name in the text wakes too: a post is addressed by its mentions, and a
/// composer message is a post like any other.
async fn post_to_board(agents: &SpawnerState, target: &str, text: &str, events: &Events) {
    let post = format!("@{target} {text}");

    match agents.swarm.post(USER, post, false).await {
        Ok(posted) => {
            events.control(UiControl::MemberMessage {
                target: target.to_owned(),
                text: text.to_owned(),
            });

            for error in posted.errors {
                warn(events, error).await;
            }
        }
        Err(error) => warn(events, error).await,
    }
}

/// Wake the named members directly, as `agent_steer` does.
///
/// A group wakes every member of it and reports each one, because the user
/// addressed the group. The card is drawn only when at least one member took the
/// message, so a refused name never leaves a card claiming it was delivered.
async fn wake_members(registry: &AgentRegistry, target: &str, text: &str, events: &Events) {
    let ids = match registry.resolve(target) {
        Ok(ids) if !ids.is_empty() => ids,
        Ok(_) => {
            warn(events, format!("no agent named @{target}")).await;

            return;
        }
        Err(error) => {
            warn(events, error).await;

            return;
        }
    };

    let mut failures = Vec::new();

    let mut woken = 0;

    for id in &ids {
        match registry.wake(id, text.to_owned()) {
            Ok(outcome) => {
                woken += 1;
                warn(events, wake_report(registry, id, outcome)).await;
            }
            Err(error) => failures.push(error),
        }
    }

    if woken > 0 {
        events.control(UiControl::MemberMessage {
            target: target.to_owned(),
            text: text.to_owned(),
        });
    }

    for failure in failures {
        warn(events, failure).await;
    }
}

/// What one wake did, in words the user reads.
fn wake_report(registry: &AgentRegistry, id: &AgentId, outcome: WakeOutcome) -> String {
    let label = registry
        .snapshots_of(std::slice::from_ref(id))
        .first()
        .and_then(|snapshot| snapshot.name.clone())
        .unwrap_or_else(|| id.to_string());

    match outcome {
        WakeOutcome::Started => format!("@{label} is working on your message"),
        WakeOutcome::Queued => format!("@{label} is queued; it starts when a slot frees"),
        WakeOutcome::Steered => {
            format!(
                "@{label} is working; your message reaches it at its next step, or as its next \
                 turn's input if this one is finishing"
            )
        }
        WakeOutcome::Buffered => {
            format!("@{label} is working; your message becomes its next turn's input")
        }
    }
}

async fn warn(events: &Events, message: String) {
    events.send(AgentEvent::Warning { message }).await;
}

/// The user turn that starts a coordinator on a swarm.
///
/// It is a user message rather than a system-prompt section because it belongs
/// to this swarm, not to the session: the guidance arrives in the conversation
/// where the coordinator reads it once, and a resumed session still holds it.
pub(super) fn coordinator_prompt(name: &str, task: &str, budget_usd: &str) -> String {
    format!(
        "Start swarm \"{name}\" for: {}\n\n<task>\n{task}\n</task>\n\n{}",
        card_task(task),
        coordinator_block(name, budget_usd)
    )
}

/// The bounded form of a task, for a headline or a transcript card.
///
/// Only the display is bounded: the whole task travels in the prompt's
/// `<task>` block, so a long brief is never silently cut.
fn card_task(task: &str) -> String {
    if task.chars().count() <= TASK_ECHO_CHARS {
        return task.to_owned();
    }

    format!(
        "{}…",
        task.chars().take(TASK_ECHO_CHARS).collect::<String>()
    )
}

/// The `<swarm_start>` guidance block, kept under 25 lines.
fn coordinator_block(name: &str, budget_usd: &str) -> String {
    format!(
        "<swarm_start name=\"{name}\" budget_usd=\"{budget_usd}\">\n\
You coordinate swarm `{name}` with a budget of ${budget_usd}. Delegate the work; do not do it \
yourself.\n\
1. Break the task into non-colliding pieces and give each one a brief: what it owns, what it must \
not touch, and what done means.\n\
2. Spawn writers with spawn_agents, each with a `name`, a `brief`, and `isolation: \"worktree\"`: \
their checkout is cut from the integration branch and they land finished work with swarm_land. A \
`verifier` runs inside the integration worktree by default, so it checks what the swarm actually \
assembled; other read-only roles stay \"shared\". Add a verifier per two to four workers, and spawn it once \
work has landed (each landing posts to you), not with the writers: with nothing landed it has \
nothing to check.\n\
3. Coordinate only through board_post: every member reads every post, so there are no private \
notes. Write `@name` in the post to wake that member, `@all` only when every member must act, \
and `@user` for the user; a member you mention pays for a turn, so mention only who must act, \
and never mention anyone for an acknowledgement or a status note.\n\
4. Members land finished work on the integration branch themselves with swarm_land. Nothing is \
merged into the user's branch for them.\n\
5. After you spawn and post, end your turn instead of blocking in agent_wait: a post that \
mentions @coordinator or a member's report wakes you. Answer a member's question immediately and \
decisively; a swarm waiting on you is a swarm not working.\n\
6. Keep the board honest: when a member is quiet, ask it for status; when a piece is blocked, say \
so there.\n\
7. When everything is verified, post to @user with done: true, then stop posting: a closing note \
wakes every member it mentions. The user then reviews the integration branch and merges it by hand.\n\
</swarm_start>"
    )
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use dx_core::subagent::{AgentId, AgentRegistry, SpawnRequest};
    use dx_tui::bridge::UiControl;

    use super::super::events::Events;
    use super::{TASK_ECHO_CHARS, coordinator_block, coordinator_prompt};

    #[test]
    fn the_coordinator_prompt_names_the_swarm_its_task_and_its_budget() {
        let prompt = coordinator_prompt("audit", "audit the parser", "5");

        assert!(
            prompt.starts_with(
                "Start swarm \"audit\" for: audit the parser\n\n<task>\naudit the parser\n</task>"
            ),
            "{prompt}"
        );
        assert!(
            prompt.contains("swarm `audit` with a budget of $5"),
            "{prompt}"
        );
        assert!(prompt.contains("spawn_agents"), "{prompt}");
        assert!(prompt.contains("isolation: \"worktree\""), "{prompt}");
        assert!(
            prompt.contains("runs inside the integration worktree"),
            "{prompt}"
        );
        assert!(prompt.contains("board_post"), "{prompt}");
        // A coordinator that blocks in `agent_wait` cannot be reached by the
        // posts it is waiting for, so the guidance says to end its turn.
        assert!(
            prompt.contains("end your turn instead of blocking in agent_wait"),
            "{prompt}"
        );
        assert!(prompt.contains("a member's report wakes you"), "{prompt}");
        assert!(
            prompt.contains("Answer a member's question immediately"),
            "{prompt}"
        );
        assert!(prompt.contains("done: true"), "{prompt}");
        assert!(prompt.contains("spawn it once work has landed"), "{prompt}");
        assert!(prompt.contains("then stop posting"), "{prompt}");
        assert!(prompt.contains("every member reads every post"), "{prompt}");
        assert!(prompt.contains("mention only who must act"), "{prompt}");
        assert!(
            prompt.contains("a post that mentions @coordinator"),
            "{prompt}"
        );
        assert!(prompt.contains("merges it by hand"), "{prompt}");
        assert!(prompt.ends_with("</swarm_start>"), "{prompt}");
    }

    #[test]
    fn a_long_task_reaches_the_model_whole_and_is_only_bounded_in_the_headline() {
        let task = format!("{}\n\nand every detail that follows", "x".repeat(1_000));
        let prompt = coordinator_prompt("audit", &task, "2.50");

        assert!(
            prompt.contains(&task),
            "the whole task is in the prompt, not a truncated copy of it"
        );
        assert!(
            prompt.contains(&format!(
                "Start swarm \"audit\" for: {}…",
                "x".repeat(TASK_ECHO_CHARS)
            )),
            "the headline is the bounded part"
        );
        assert!(prompt.contains("$2.50"), "{prompt}");
    }

    /// The guidance is a user turn, so it has to stay readable: a wall of text
    /// here would be paid for on every request of the swarm.
    #[test]
    fn the_guidance_block_stays_short() {
        let block = coordinator_block("audit", "5");

        assert!(
            block.lines().count() <= 25,
            "{} lines",
            block.lines().count()
        );
    }

    /// A message with no swarm wakes the member by name, and the card the
    /// transcript draws is written only for a message that was actually taken.
    #[tokio::test]
    async fn a_message_without_a_swarm_wakes_the_member_it_names() {
        let registry = AgentRegistry::new(Default::default());
        let turns = Arc::new(Mutex::new(Vec::new()));

        registry.set_launcher(Arc::new(RecordingMembers {
            turns: Arc::clone(&turns),
        }));
        registry
            .register(request("a1", Some("parser")))
            .expect("a member");
        registry.end_turn(report("a1"), &AgentId::root());

        let (events, mut control, mut public) = events();

        super::wake_members(&registry, "parser", "check the loader", &events).await;

        // The wake launches a turn; the member loop records it as it starts.
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let woken = turns
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .contains(&"a1: check the loader".to_owned());

                if woken {
                    return;
                }

                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the member was woken with the message");
        assert_eq!(
            control.try_recv().map(|(_, control)| control),
            Ok(UiControl::MemberMessage {
                target: "parser".to_owned(),
                text: "check the loader".to_owned(),
            })
        );
        assert!(
            public_messages(&mut public)
                .iter()
                .any(|message| message.contains("@parser is working on your message")),
            "the user is told what happened to the message"
        );
    }

    /// An address that names nothing is reported and never turns into a prompt:
    /// the root agent does not run, and no card claims a delivery.
    #[tokio::test]
    async fn an_unknown_address_wakes_nobody_and_draws_no_card() {
        let registry = AgentRegistry::new(Default::default());
        let turns = Arc::new(Mutex::new(Vec::new()));

        registry.set_launcher(Arc::new(RecordingMembers {
            turns: Arc::clone(&turns),
        }));
        registry
            .register(request("a1", Some("parser")))
            .expect("a member");

        let (events, mut control, mut public) = events();

        super::wake_members(&registry, "nobody", "look here", &events).await;

        assert!(
            turns
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .is_empty(),
            "nobody was woken"
        );
        assert!(control.try_recv().is_err(), "no card was drawn");

        let messages = public_messages(&mut public);

        assert!(
            messages
                .iter()
                .any(|message| message.contains("no agent named `nobody`")),
            "{messages:?}"
        );
    }

    /// One dead member does not stop the others: the message is delivered to
    /// the members that can take it, the card says it was sent, and the failure
    /// is reported instead of silently dropping the recipient.
    #[tokio::test]
    async fn a_partial_wake_reports_the_failed_member_and_delivers_the_rest() {
        let registry = AgentRegistry::new(Default::default());
        let turns = Arc::new(Mutex::new(Vec::new()));

        registry.set_launcher(Arc::new(RecordingMembers {
            turns: Arc::clone(&turns),
        }));

        for (id, name) in [("a1", "parser"), ("a2", "verifier")] {
            let mut member = request(id, Some(name));

            member.group = Some("crew".to_owned());
            registry.register(member).expect("a member");
            registry.end_turn(report(id), &AgentId::root());
        }

        let mut failed = report("a1");

        failed.status = dx_core::subagent::ChildStatus::Failed;
        registry.end_turn(failed, &AgentId::root());

        let (events, mut control, mut public) = events();

        super::wake_members(&registry, "crew", "status", &events).await;

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let delivered = turns
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .iter()
                    .any(|turn| turn == "a2: status");

                if delivered {
                    return;
                }

                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the live member took the message");

        assert_eq!(
            control.try_recv().map(|(_, control)| control),
            Ok(UiControl::MemberMessage {
                target: "crew".to_owned(),
                text: "status".to_owned(),
            }),
            "the successful delivery did not draw its card"
        );

        let messages = public_messages(&mut public);

        assert!(
            messages
                .iter()
                .any(|message| message.contains("failed; it cannot be woken")),
            "the failed member was not reported: {messages:?}"
        );
        assert!(
            messages
                .iter()
                .any(|message| message.contains("@verifier is working on your message")),
            "the successful recipient was not reported: {messages:?}"
        );
    }

    /// A registry whose members record the turns they are given and never run
    /// them, so a wake is observable without a model.
    struct RecordingMembers {
        turns: Arc<Mutex<Vec<String>>>,
    }

    impl dx_core::subagent::MemberLauncher for RecordingMembers {
        fn launch(&self, request: SpawnRequest, mut handle: dx_core::subagent::MemberHandle) {
            let turns = Arc::clone(&self.turns);

            tokio::spawn(async move {
                while let Some(command) = handle.commands.recv().await {
                    let dx_core::subagent::MemberCommand::Turn { input, .. } = command else {
                        continue;
                    };

                    turns
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .push(format!("{}: {input}", request.id));
                }
            });
        }
    }

    fn request(id: &str, name: Option<&str>) -> SpawnRequest {
        SpawnRequest {
            id: AgentId::new(id),
            name: name.map(str::to_owned),
            group: None,
            swarm: None,
            brief: None,
            role: "general".to_owned(),
            prompt: "work".to_owned(),
            system_prompt: None,
            isolation: dx_core::subagent::Isolation::Shared,
            tools: None,
            profile: dx_core::subagent::ChildProfile {
                route: None,
                model: "vendor/model".to_owned(),
                context_limit: 8_192,
                max_output_tokens: Some(1_024),
                supports_images: None,
                supports_reasoning: None,
                reasoning_effort: dx_core::provider::ReasoningEffort::Default,
                reasoning_profile: dx_core::provider::ReasoningProfile::unknown(),
            },
            mode: dx_core::policy::Mode::Coding,
            session_id: "session-1".to_owned(),
            worktree: None,
        }
    }

    fn report(id: &str) -> dx_core::subagent::AgentReport {
        dx_core::subagent::AgentReport {
            agent: AgentId::new(id),
            role: "general".to_owned(),
            status: dx_core::subagent::ChildStatus::Sleeping,
            summary: "done".to_owned(),
            steps: 1,
            usage: dx_core::usage::Usage::default(),
            worktree: None,
            elapsed_ms: 1,
        }
    }

    /// A notice that reached the conversation is marked read as it lands, so a
    /// failure on a later one cannot re-inject the earlier posts on the next
    /// attempt. The failed notice itself stays unread.
    #[tokio::test]
    async fn a_notice_that_reached_the_conversation_is_never_delivered_twice() {
        let notices = (1..=3)
            .map(|upto| crate::swarm_hub::BoardNotice {
                swarm: "audit".to_owned(),
                text: format!("post #{upto}"),
                upto,
            })
            .collect::<Vec<_>>();
        let mut delivery = FailingDelivery {
            fail_at: 2,
            delivered: Vec::new(),
            marked: Vec::new(),
        };

        let result = super::deliver_in_order(notices, &mut delivery).await;

        assert!(result.is_err(), "the failure is reported to the caller");
        assert_eq!(
            delivery.delivered,
            vec![1],
            "only the first notice reached the conversation"
        );
        assert_eq!(
            delivery.marked,
            vec![1],
            "the delivered notice is marked read, and the failed one is not"
        );
    }

    /// A delivery that fails on one notice and records what it did.
    struct FailingDelivery {
        fail_at: u64,
        delivered: Vec<u64>,
        marked: Vec<u64>,
    }

    #[async_trait]
    impl super::BoardDelivery for FailingDelivery {
        async fn deliver(&mut self, notice: crate::swarm_hub::BoardNotice) -> Result<(), String> {
            if notice.upto == self.fail_at {
                return Err("the journal stopped accepting input".to_owned());
            }

            self.delivered.push(notice.upto);
            self.marked.push(notice.upto);

            Ok(())
        }
    }

    /// `open_swarm` is the seam a headless run uses: it takes the hub alone, and
    /// the budget it resolves is the amount the user named or the configured one.
    #[tokio::test]
    async fn open_swarm_uses_the_budget_the_user_named_or_the_configured_one() {
        use dx_core::usage::Decimal;

        let session_hub = hub();

        let (name, prompt) = super::open_swarm(&session_hub, "audit the parser", None)
            .await
            .expect("the swarm opens");

        assert_eq!(name, "audit-the-parser");
        assert!(
            session_hub
                .view()
                .is_some_and(|view| view.budget_usd == "5"),
            "the configured budget applies when the user names none"
        );
        assert!(
            prompt.contains("<task>\naudit the parser\n</task>"),
            "the coordinator receives the task itself: {prompt}"
        );

        // A second swarm is refused while the first is active.
        let error = super::open_swarm(&session_hub, "another", None)
            .await
            .expect_err("a swarm is already active");

        assert!(error.contains("already active"), "{error}");

        let fresh = hub();
        let (_, prompt) = super::open_swarm(&fresh, "audit it", Some("2.50"))
            .await
            .expect("the swarm opens");

        assert!(
            fresh.view().is_some_and(|view| view.budget_usd == "2.5"),
            "{:?}",
            fresh.view()
        );
        assert!(prompt.contains("budget of $2.5"), "{prompt}");

        let error = super::open_swarm(&hub(), "audit it", Some("free"))
            .await
            .expect_err("not a dollar amount");

        assert!(error.contains("not a dollar amount"), "{error}");
        assert!(
            Decimal::parse("free").is_none(),
            "the fixture really is not an amount"
        );
    }

    /// A hub of its own, the way a session's composition root builds one.
    fn hub() -> Arc<crate::swarm_hub::SwarmHub> {
        let registry = AgentRegistry::new(dx_core::subagent::AgentLimits::default());
        let (events, _received) = dx_core::event::EventEmitter::channel();

        Arc::new(crate::swarm_hub::SwarmHub::new(
            registry,
            Arc::new(Mutex::new(crate::children::SessionBinding {
                id: "session-1".to_owned(),
                journal: None,
            })),
            events,
            Arc::new(Mutex::new(None)),
            false,
            dx_core::usage::Decimal::parse("5").expect("the default budget"),
        ))
    }

    /// The driver's two channels, for a test that reads them.
    fn events() -> (
        Events,
        tokio::sync::mpsc::UnboundedReceiver<super::super::events::StampedControl>,
        tokio::sync::mpsc::UnboundedReceiver<dx_core::event::SequencedEvent>,
    ) {
        let (agent, public) = dx_core::event::EventEmitter::channel();
        let (control, control_rx) = tokio::sync::mpsc::unbounded_channel();

        (Events::new(agent, control), control_rx, public)
    }

    /// The warning texts a test's event stream holds.
    fn public_messages(
        received: &mut tokio::sync::mpsc::UnboundedReceiver<dx_core::event::SequencedEvent>,
    ) -> Vec<String> {
        let mut messages = Vec::new();

        while let Ok(sequenced) = received.try_recv() {
            if let dx_core::event::AgentEvent::Warning { message } = sequenced.event {
                messages.push(message);
            }
        }

        messages
    }
}
