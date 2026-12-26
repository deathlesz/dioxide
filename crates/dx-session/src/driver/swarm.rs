//! The swarm commands the terminal interface sends: `/swarm start`, `/swarm
//! budget`, `/swarm finish`, and a composer message addressed to a member.
//!
//! The board and the status report never reach here: the TUI holds the swarm
//! view and drawing it needs nothing from the driver. What does reach here
//! changes live state, so every command answers through the session's hub and
//! reports a refusal as a warning rather than doing something the user did not
//! ask for.

use dx_core::notice::Notice;
use dx_core::swarm::parse_usd;

use crate::compose::Session;

/// The most of a task the opening message's headline and the transcript card
/// quote.
///
/// The whole task is carried in the `<task>` block that follows: this bounds only
/// the one-line echo, so a pasted file cannot flood the headline or the card.
const TASK_ECHO_CHARS: usize = 400;

/// Open a swarm and build the coordinator's opening message.
///
/// The runtime actor owns submission; this takes the hub and nothing from the
/// terminal. Returns the swarm's name and the message the coordinator must
/// receive.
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

pub(super) async fn record_board_notices(session: &mut Session) -> Result<usize, String> {
    let Some(state) = &session.agents else {
        return Ok(0);
    };

    // The read cursor moves with each delivery: a notice that reached the
    // conversation is never injected twice, and one that failed stays queued for
    // the next attempt.
    let swarm = std::sync::Arc::clone(&state.swarm);
    let notices = swarm.drain_notices();
    let mut delivered = 0;

    for notice in notices {
        let record = Notice::Board {
            swarm: notice.swarm.clone(),
            text: notice.text,
        };

        if let Err(error) = session
            .agent
            .record_notice(&record, &mut session.conversation)
            .await
        {
            swarm.requeue_notice(&notice.swarm);
            return Err(error.to_string());
        }

        swarm.mark_coordinator_read(notice.upto).await;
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

/// The `<swarm_start>` guidance block.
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

    use dx_core::subagent::{AgentLimits, AgentRegistry};

    use super::{TASK_ECHO_CHARS, card_task, coordinator_prompt};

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

    #[tokio::test]
    async fn a_failed_board_notice_is_delivered_on_retry_without_another_post() {
        use dx_core::message::Conversation;
        use dx_core::policy::Mode;

        use crate::compose::{AgentEnv, SessionInputs};
        use crate::instructions::Instructions;
        use crate::runtime::stream::Publisher;
        use crate::state::StatePaths;
        use crate::usage::UsageLedger;

        let dir = tempfile::TempDir::new().expect("temp dir");
        let project = dir.path().join("project");
        std::fs::create_dir_all(&project).expect("project dir");
        let paths = StatePaths {
            root: dir.path().join("state"),
            sessions: dir.path().join("state/sessions"),
            usage: dir.path().join("state/usage"),
        };
        let ledger = Arc::new(UsageLedger::open(&paths));
        let journal = Arc::new(
            crate::session::SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:vendor/model".to_owned()),
                Mode::Coding,
                Default::default(),
                Arc::clone(&ledger),
            )
            .await
            .expect("journal"),
        );
        let mut swarm = dx_core::swarm::Swarm::start(
            "audit",
            "audit the parser",
            dx_core::usage::Decimal::parse("5").expect("budget"),
            1_000,
        );
        swarm.board_mut().post(
            "a1",
            vec!["coordinator".to_owned()],
            "@coordinator the parser is done".to_owned(),
            false,
            1_000,
        );
        let (sink, _events) = dx_core::BoundedEventSink::new(256);
        let (publisher, _stream) = Publisher::open(32);
        let settings = crate::compose::tests::settings();
        let mut session = crate::compose::build(
            SessionInputs {
                settings: &settings,
                instructions: &Instructions::default(),
                questions: None,
                model: Some("openrouter:vendor/model".to_owned()),
                mode: Mode::Coding,
                conversation: Conversation::new(),
                projection: None,
                journal: Some(Arc::clone(&journal)),
                recall: Some(Arc::new(dx_tools::NoRecall)),
                agents: Some(AgentEnv {
                    paths: paths.clone(),
                    ledger: Some(Arc::clone(&ledger)),
                    events: sink.emitter(tokio_util::sync::CancellationToken::new()),
                    publisher,
                    tasks: Vec::new(),
                    members: Vec::new(),
                    swarm: Some(swarm),
                }),
            },
            None,
        )
        .await
        .expect("session");

        journal.fail_next_write_for_test();
        let error = super::record_board_notices(&mut session)
            .await
            .expect_err("the failed journal write is reported");
        assert!(error.contains("injected journal write failure"), "{error}");
        assert!(
            session.conversation.messages().is_empty(),
            "a notice that failed to journal is not in the conversation"
        );

        journal
            .release_failed()
            .await
            .expect("release sealed writer");
        let (reopened, _loaded) = crate::session::SessionJournal::open(
            &paths,
            journal.id(),
            &project,
            Arc::clone(&ledger),
        )
        .await
        .expect("reopen");
        let reopened = Arc::new(reopened);
        session.journal = Some(Arc::clone(&reopened));
        let agent_journal: Arc<dyn dx_core::journal::AgentJournal> = reopened;
        session.agent.set_journal(agent_journal);

        let delivered = super::record_board_notices(&mut session)
            .await
            .expect("the retry delivers the queued notice");
        assert_eq!(delivered, 1);
        let messages = session.conversation.messages();
        assert_eq!(messages.len(), 1);
        assert!(
            messages[0].text().contains("the parser is done"),
            "{messages:?}"
        );
        let hub = &session.agents.as_ref().expect("agents").swarm;
        assert!(
            hub.drain_notices().is_empty(),
            "the delivered notice is no longer queued"
        );
        assert_eq!(hub.unread_for_coordinator().len(), 0);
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
        let (sink, _received) = dx_core::BoundedEventSink::new(256);
        let events = sink.emitter(tokio_util::sync::CancellationToken::new());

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
}
