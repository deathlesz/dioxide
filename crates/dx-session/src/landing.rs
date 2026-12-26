//! The runtime side of `swarm_land`.
//!
//! A member's landing needs three things the tool cannot see: the roster entry
//! that says which worktree the member works in, the swarm that says which
//! branch it lands on, and the Git source that does it. This module joins them,
//! so the tool stays a pure renderer of outcomes.
//!
//! Nothing here touches the user's checkout: the landing commits in the member's
//! own worktree and fast-forwards the integration branch in its own worktree.

use async_trait::async_trait;
use dx_core::subagent::{AgentId, AgentRegistry};
use dx_core::worktree::{LandError, Worktrees};
use dx_tools::swarm_land::{Landed, LandingRequest, SwarmLanding, render_landing_post};

use crate::swarm_hub::SwarmHub;
use crate::worktrees::SessionWorktrees;

/// Lands swarm members' work on the integration branch.
pub struct SessionLanding {
    registry: AgentRegistry,
    swarm: std::sync::Arc<SwarmHub>,
    worktrees: std::sync::Arc<SessionWorktrees>,
}

impl std::fmt::Debug for SessionLanding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionLanding").finish_non_exhaustive()
    }
}

impl SessionLanding {
    pub fn new(
        registry: AgentRegistry,
        swarm: std::sync::Arc<SwarmHub>,
        worktrees: std::sync::Arc<SessionWorktrees>,
    ) -> Self {
        Self {
            registry,
            swarm,
            worktrees,
        }
    }

    /// The member's address: its name, or the id it was spawned with.
    fn address(&self, agent: &AgentId) -> String {
        self.registry
            .snapshots_of(std::slice::from_ref(agent))
            .first()
            .and_then(|snapshot| snapshot.name.clone())
            .unwrap_or_else(|| agent.to_string())
    }

    /// The member's own worktree, when it has one that is not the integration
    /// worktree itself.
    fn own_worktree(&self, caller: &AgentId) -> Option<dx_core::subagent::Worktree> {
        let member = self.swarm.member_worktree(caller)?;
        let integration = self.swarm.integration()?;

        match member.path == integration.path {
            true => None,
            false => Some(member),
        }
    }
}

#[async_trait]
impl SwarmLanding for SessionLanding {
    fn refusal(&self, caller: &AgentId) -> Option<String> {
        if caller.is_root() {
            return Some(
                "the coordinator does not land: each member lands its own worktree's work"
                    .to_owned(),
            );
        }

        if self.swarm.active_name().is_none() {
            return Some("no active swarm".to_owned());
        }

        if !self.swarm.is_member(caller) {
            return Some("only swarm members can land work".to_owned());
        }

        let Some(member) = self.swarm.member_worktree(caller) else {
            return Some(
                "you have no worktree, so there is nothing of yours to land; a member writes in \
                 one when it is spawned with isolation \"worktree\""
                    .to_owned(),
            );
        };

        match self.swarm.integration() {
            // A member that runs inside the integration worktree is already
            // there: what it would land is what it is looking at.
            Some(integration) if member.path == integration.path => Some(
                "you run inside the integration worktree, so there is nothing separate to land; \
                 report what you found to @coordinator"
                    .to_owned(),
            ),
            Some(_) => None,
            None => Some("the swarm has no integration branch yet".to_owned()),
        }
    }

    fn member_name(&self, caller: &AgentId) -> String {
        self.address(caller)
    }

    fn integration_branch(&self) -> Option<String> {
        self.swarm
            .integration()
            .and_then(|worktree| worktree.branch)
    }

    async fn land(&self, caller: &AgentId, request: LandingRequest) -> Result<Landed, LandError> {
        let member = self.own_worktree(caller).ok_or_else(|| {
            LandError::Failed("you have no worktree of your own to land".to_owned())
        })?;
        let integration = self.swarm.integration().ok_or_else(|| {
            LandError::Failed("the swarm has no integration branch yet".to_owned())
        })?;

        let landing = self
            .worktrees
            .land(&member, &integration, &request.message)
            .await?;
        let branch = self.integration_branch();
        let announcement = render_landing_post(
            &landing,
            branch.as_deref(),
            &request.summary,
            request.report.as_deref(),
        );

        // The landing is the member's announcement: the whole swarm learns what
        // landed and what the member's report adds to it, and the coordinator is
        // woken with the standard notice, without the member spending a second
        // turn to say the same thing again. It is addressed to the coordinator
        // however its summary reads: a summary that names another member is a
        // report about it, not a turn for it. Best effort — a landing that
        // happened is not undone because the board is gone.
        let address = self.address(caller);
        let to = vec![dx_core::board::COORDINATOR.to_owned()];
        let post = match self.swarm.post_to(&address, to, announcement, false).await {
            Ok(posted) => Some(posted.post.id),
            Err(_error) => {
                tracing::warn!(target: "dx::swarm", "cannot post the landing");

                None
            }
        };

        Ok(Landed { landing, post })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use dx_core::subagent::{
        AgentId, AgentLimits, AgentRegistry, ChildProfile, Isolation, MemberHandle, MemberLauncher,
        SpawnRequest, Worktree,
    };
    use dx_tools::swarm_land::SwarmLanding;

    use super::SessionLanding;
    use crate::children::SessionBinding;
    use crate::swarm_hub::SwarmHub;
    use crate::worktrees::SessionWorktrees;

    /// Starts each member and never runs it: these tests judge what the landing
    /// is offered to, not what a member does.
    #[derive(Default)]
    struct HoldingMembers {
        handles: std::sync::Mutex<Vec<MemberHandle>>,
    }

    impl MemberLauncher for HoldingMembers {
        fn launch(&self, _request: SpawnRequest, handle: MemberHandle) {
            self.handles
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(handle);
        }
    }

    struct Fixture {
        landing: SessionLanding,
        registry: AgentRegistry,
        hub: Arc<SwarmHub>,
    }

    fn worktree(path: &str, branch: &str) -> Worktree {
        Worktree {
            path: std::path::PathBuf::from(path),
            branch: Some(branch.to_owned()),
            base_commit: Some("abc123".to_owned()),
            ignored_paths: Vec::new(),
        }
    }

    fn fixture() -> Fixture {
        fixture_with(SessionWorktrees::unavailable())
    }

    fn fixture_with(worktrees: SessionWorktrees) -> Fixture {
        let registry = AgentRegistry::new(AgentLimits::default());

        registry.set_launcher(Arc::new(HoldingMembers::default()));

        let (sink, _received) = dx_core::BoundedEventSink::new(256);
        let events = sink.emitter(tokio_util::sync::CancellationToken::new());
        let hub = Arc::new(SwarmHub::new(
            registry.clone(),
            Arc::new(std::sync::Mutex::new(SessionBinding {
                id: "session-1".to_owned(),
                journal: None,
            })),
            events,
            Arc::new(std::sync::Mutex::new(None)),
            false,
            dx_core::usage::Decimal::parse("5").expect("budget"),
        ));
        let landing = SessionLanding::new(registry.clone(), Arc::clone(&hub), Arc::new(worktrees));

        Fixture {
            landing,
            registry,
            hub,
        }
    }

    fn request(id: &str, name: &str, swarm: Option<&str>, tree: Option<Worktree>) -> SpawnRequest {
        SpawnRequest {
            id: AgentId::new(id),
            name: Some(name.to_owned()),
            group: None,
            swarm: swarm.map(str::to_owned),
            brief: None,
            role: "general".to_owned(),
            prompt: "work".to_owned(),
            system_prompt: None,
            isolation: match tree.is_some() {
                true => Isolation::Worktree,
                false => Isolation::Shared,
            },
            tools: None,
            profile: ChildProfile {
                route: None,
                model: "vendor/model".to_owned(),
                context_limit: 8_192,
                max_output_tokens: Some(1_024),
                supports_images: None,
                supports_reasoning: None,
                supports_parallel_tool_calls: None,
                reasoning_effort: dx_core::provider::ReasoningEffort::Default,
                reasoning_profile: dx_core::provider::ReasoningProfile::unknown(),
            },
            mode: dx_core::policy::Mode::Coding,
            session_id: "session-1".to_owned(),
            worktree: tree,
        }
    }

    #[tokio::test]
    async fn the_landing_is_offered_only_to_a_member_with_a_worktree_of_its_own() {
        let fixture = fixture();

        // No swarm yet.
        assert_eq!(
            fixture.landing.refusal(&AgentId::new("a1")),
            Some("no active swarm".to_owned())
        );

        fixture
            .hub
            .start(
                "audit the parser",
                dx_core::usage::Decimal::parse("5").expect("budget"),
            )
            .await
            .expect("the swarm starts");

        // The root never lands, and neither does a plain child.
        assert!(
            fixture
                .landing
                .refusal(&AgentId::root())
                .is_some_and(|reason| reason.contains("the coordinator does not land")),
            "{:?}",
            fixture.landing.refusal(&AgentId::root())
        );
        assert_eq!(
            fixture.landing.refusal(&AgentId::new("a9")),
            Some("only swarm members can land work".to_owned())
        );

        // A shared member has nothing of its own.
        fixture
            .registry
            .register(request("a1", "worker", Some("audit-the-parser"), None))
            .expect("a member");
        assert!(
            fixture
                .landing
                .refusal(&AgentId::new("a1"))
                .is_some_and(|reason| reason.contains("no worktree")),
            "{:?}",
            fixture.landing.refusal(&AgentId::new("a1"))
        );

        // A member with a worktree still has no branch to land on until the
        // swarm has an integration worktree.
        fixture
            .registry
            .register(request(
                "a2",
                "writer",
                Some("audit-the-parser"),
                Some(worktree("/state/worktrees/s1/a2", "dx/s1/a2")),
            ))
            .expect("a member");
        assert_eq!(
            fixture.landing.refusal(&AgentId::new("a2")),
            Some("the swarm has no integration branch yet".to_owned())
        );

        fixture
            .hub
            .set_integration(worktree(
                "/state/worktrees/s1/swarm-audit-the-parser",
                "dx/s1/swarm-audit-the-parser",
            ))
            .await;

        assert_eq!(fixture.landing.refusal(&AgentId::new("a2")), None);

        // A member that runs inside the integration worktree has nothing
        // separate to land.
        fixture
            .registry
            .register(request(
                "a3",
                "verifier",
                Some("audit-the-parser"),
                Some(worktree(
                    "/state/worktrees/s1/swarm-audit-the-parser",
                    "dx/s1/swarm-audit-the-parser",
                )),
            ))
            .expect("a member");

        let refusal = fixture
            .landing
            .refusal(&AgentId::new("a3"))
            .expect("the integration worktree is not a landing target");

        assert!(
            refusal.contains("inside the integration worktree"),
            "{refusal}"
        );
        assert_eq!(
            fixture.landing.integration_branch().as_deref(),
            Some("dx/s1/swarm-audit-the-parser")
        );
    }

    /// A finished swarm offers nothing: its members are removed and the board is
    /// history.
    #[tokio::test]
    async fn a_finished_swarm_offers_no_landing() {
        let fixture = fixture();

        fixture
            .hub
            .start(
                "audit the parser",
                dx_core::usage::Decimal::parse("5").expect("budget"),
            )
            .await
            .expect("the swarm starts");
        fixture
            .registry
            .register(request(
                "a1",
                "writer",
                Some("audit-the-parser"),
                Some(worktree("/state/worktrees/s1/a1", "dx/s1/a1")),
            ))
            .expect("a member");
        fixture.hub.finish().await.expect("finished");

        assert_eq!(
            fixture.landing.refusal(&AgentId::new("a1")),
            Some("no active swarm".to_owned())
        );
    }

    /// The worktree source is still the one a landing uses, so an unavailable
    /// source fails the landing rather than reporting success.
    #[tokio::test]
    async fn an_unavailable_worktree_source_fails_the_landing() {
        let fixture = fixture();

        fixture
            .hub
            .start(
                "audit the parser",
                dx_core::usage::Decimal::parse("5").expect("budget"),
            )
            .await
            .expect("the swarm starts");
        fixture
            .registry
            .register(request(
                "a1",
                "writer",
                Some("audit-the-parser"),
                Some(worktree("/state/worktrees/s1/a1", "dx/s1/a1")),
            ))
            .expect("a member");
        fixture
            .hub
            .set_integration(worktree(
                "/state/worktrees/s1/swarm-audit-the-parser",
                "dx/s1/swarm-audit-the-parser",
            ))
            .await;

        let request = dx_tools::swarm_land::LandingRequest {
            message: "@writer: work".to_owned(),
            summary: "work".to_owned(),
            report: None,
        };
        let error = fixture
            .landing
            .land(&AgentId::new("a1"), request)
            .await
            .expect_err("no Git source");

        assert!(error.to_string().contains("unavailable"), "{error}");
    }

    /// A landing on a real repository posts exactly one board post — the
    /// member's own announcement, carrying its report — and mentions the
    /// coordinator, so the member owes no second post about the same landing.
    #[tokio::test]
    async fn a_landing_posts_the_report_once_on_the_board() {
        let repo = tempfile::tempdir().expect("repo");
        let state = tempfile::tempdir().expect("state dir");

        crate::worktrees::tests::commit_project(repo.path());

        let (trees, integration, member) =
            crate::worktrees::tests::swarm(repo.path(), state.path()).await;
        let fixture = fixture_with(SessionWorktrees::discovered(trees));

        fixture
            .hub
            .start(
                "alpha",
                dx_core::usage::Decimal::parse("5").expect("budget"),
            )
            .await
            .expect("the swarm starts");
        fixture.hub.set_integration(integration).await;
        fixture
            .registry
            .register(request("a1", "writer", Some("alpha"), Some(member.clone())))
            .expect("a member");

        std::fs::write(member.path.join("parser.rs"), "fn parse() {}\n")
            .expect("the member's work");

        let landed = fixture
            .landing
            .land(
                &AgentId::new("a1"),
                dx_tools::swarm_land::LandingRequest {
                    message: "@writer: tighten the parser".to_owned(),
                    summary: "tighten the parser".to_owned(),
                    report: Some("deviation: the lexer is unchanged".to_owned()),
                },
            )
            .await
            .expect("the work lands");

        let view = fixture.hub.view().expect("a swarm");

        assert_eq!(
            view.posts.len(),
            1,
            "one landing is one post: {:?}",
            view.posts
        );

        let post = &view.posts[0];

        assert_eq!(post.id, landed.post.expect("the landing is announced"));
        assert_eq!(post.from, "writer", "the member announces its own landing");
        assert_eq!(post.to, vec!["coordinator".to_owned()]);
        assert!(
            post.text.contains("tighten the parser"),
            "the headline quotes the summary: {}",
            post.text
        );
        assert!(
            post.text.contains("deviation: the lexer is unchanged"),
            "the report rides the landing: {}",
            post.text
        );
    }
}
