//! The swarm commands the terminal interface sends: `/swarm start`, `/swarm
//! budget`, `/swarm finish`, and a composer message addressed to a member.
//!
//! The board and the status report never reach here: the TUI holds the swarm
//! view and drawing it needs nothing from the driver. What does reach here
//! changes live state, so every command answers through the session's hub and
//! reports a refusal as a warning rather than doing something the user did not
//! ask for.

use async_trait::async_trait;
use dx_core::event::{AgentEvent, EventEmitter};
use dx_core::notice::Notice;
use dx_core::swarm::parse_usd;

use crate::compose::Session;
use crate::swarm_hub::BoardNotice;

/// The most of a task the opening message's headline and the transcript card
/// quote.
///
/// The whole task is carried in the `<task>` block that follows: this bounds only
/// the one-line echo, so a pasted file cannot flood the headline or the card.
const TASK_ECHO_CHARS: usize = 400;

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
pub(crate) fn card_task(task: &str) -> String {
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
    use dx_core::subagent::{AgentId, AgentLimits, AgentRegistry};

    use super::{TASK_ECHO_CHARS, card_task, coordinator_block, coordinator_prompt};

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

        assert!(prompt.contains(&task), "the whole task is in the prompt");
        assert!(prompt.contains(&format!(
            "Start swarm \"audit\" for: {}…",
            "x".repeat(TASK_ECHO_CHARS)
        )));
        assert!(prompt.contains("$2.50"), "{prompt}");
        assert_eq!(card_task(&task).chars().count(), TASK_ECHO_CHARS + 1);
    }

    #[test]
    fn the_guidance_block_stays_short() {
        let block = coordinator_block("audit", "5");

        assert!(
            block.lines().count() <= 25,
            "{} lines",
            block.lines().count()
        );
    }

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
        assert_eq!(delivery.delivered, vec![1]);
        assert_eq!(delivery.marked, vec![1]);
    }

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

    #[tokio::test]
    async fn open_swarm_uses_the_budget_the_user_named_or_the_configured_one() {
        let session_hub = hub();

        let (name, prompt) = super::open_swarm(&session_hub, "audit the parser", None)
            .await
            .expect("the swarm opens");

        assert_eq!(name, "audit-the-parser");
        assert!(
            session_hub
                .view()
                .is_some_and(|view| view.budget_usd == "5")
        );
        assert!(
            prompt.contains("<task>\naudit the parser\n</task>"),
            "{prompt}"
        );

        let error = super::open_swarm(&session_hub, "another", None)
            .await
            .expect_err("a swarm is already active");
        assert!(error.contains("already active"), "{error}");

        let fresh = hub();
        let (_, prompt) = super::open_swarm(&fresh, "audit it", Some("2.50"))
            .await
            .expect("the swarm opens");
        assert!(fresh.view().is_some_and(|view| view.budget_usd == "2.5"));
        assert!(prompt.contains("budget of $2.5"), "{prompt}");

        let error = super::open_swarm(&hub(), "audit it", Some("free"))
            .await
            .expect_err("not a dollar amount");
        assert!(error.contains("not a dollar amount"), "{error}");
    }

    fn hub() -> Arc<crate::swarm_hub::SwarmHub> {
        let registry = AgentRegistry::new(AgentLimits::default());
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

    #[test]
    fn the_card_task_bounds_only_the_display() {
        let short = "audit the parser";
        assert_eq!(card_task(short), short);

        let long = "x".repeat(TASK_ECHO_CHARS + 10);
        assert_eq!(
            card_task(&long),
            format!("{}…", "x".repeat(TASK_ECHO_CHARS))
        );
    }

    #[test]
    fn agent_id_helper_keeps_names_stable() {
        assert_eq!(AgentId::root().to_string(), "root");
    }
}
