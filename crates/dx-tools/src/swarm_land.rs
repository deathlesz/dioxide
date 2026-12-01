//! `swarm_land`: how a swarm member puts its finished work on the integration
//! branch.
//!
//! The Git work belongs to the runtime, so the tool never touches a repository:
//! it asks a [`SwarmLanding`], which dx implements over the swarm's hub and its
//! worktree source. The tool owns what the model reads — which worktree the
//! caller has, and what each outcome means — so every refusal is rendered in one
//! place.
//!
//! Landing is `Mutating`: it commits the member's worktree and fast-forwards a
//! branch, so plan mode refuses it like any other write. A plan-mode member
//! never has files to land anyway.

use std::sync::Arc;

use async_trait::async_trait;
use dx_core::subagent::AgentId;
use dx_core::tool::{
    Availability, Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolSpec,
};
use dx_core::worktree::{LandError, Landing};
use serde::Deserialize;
use serde_json::json;

/// How many characters of a landed commit the report shows.
const SHORT_COMMIT_CHARS: usize = 12;

/// The swarm's integration branch, as the land tool sees it.
///
/// Implemented by the runtime in dx. Every method answers from live state: a
/// member that was removed, or a swarm that was finished, refuses instead of
/// landing.
#[async_trait]
pub trait SwarmLanding: Send + Sync {
    /// Why `caller` cannot land right now, or `None` when it can.
    fn refusal(&self, caller: &AgentId) -> Option<String>;

    /// The address the landing commit is signed with: the member's name, or its
    /// id when the spawn gave it none.
    fn member_name(&self, caller: &AgentId) -> String;

    /// The branch landings fast-forward, when the swarm has one.
    fn integration_branch(&self) -> Option<String>;

    /// Commit what the caller's worktree holds as `message`, replay it on the
    /// integration tip, and fast-forward the integration branch.
    async fn land(&self, caller: &AgentId, message: String) -> Result<Landing, LandError>;
}

/// Put a member's finished work on the swarm's integration branch.
pub struct SwarmLandTool {
    landing: Arc<dyn SwarmLanding>,
}

impl std::fmt::Debug for SwarmLandTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SwarmLandTool").finish_non_exhaustive()
    }
}

impl SwarmLandTool {
    pub fn new(landing: Arc<dyn SwarmLanding>) -> Self {
        Self { landing }
    }
}

#[derive(Debug, Deserialize)]
struct LandArgs {
    summary: String,
}

#[async_trait]
impl Tool for SwarmLandTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "swarm_land".to_owned(),
            description: "Land the work in your own worktree on the swarm's integration branch. \
                          Everything you changed is committed as `@you: summary`, untracked files \
                          included, so delete build artifacts (`__pycache__`, `target/`) or \
                          ignore them first. It is replayed on top \
                          of the integration branch, and fast-forwarded onto it, so the other \
                          members and the verifier see it. The user's checkout and branch are \
                          never touched, and nothing is merged into them. Land when a piece is \
                          finished and worth reviewing, not after every edit: a conflicted landing \
                          leaves your branch exactly as it was, tells you which files clashed, and \
                          you can fix them and land again."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "summary": {
                        "type": "string",
                        "description": "One line saying what the landing does, used as the commit message: what changed and why."
                    }
                },
                "required": ["summary"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Mutating
    }

    fn denial_reason(&self) -> Option<String> {
        Some(
            "plan mode cannot land work: a landing commits and fast-forwards the swarm's \
             integration branch; leave plan mode to land"
                .to_owned(),
        )
    }

    fn availability(&self, caller: &AgentId) -> Availability {
        match self.landing.refusal(caller) {
            None => Availability::Offered,
            Some(reason) => Availability::Unavailable(reason),
        }
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: LandArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;
        let summary = args.summary.trim();

        if summary.is_empty() {
            return Err(ToolError::InvalidArguments(
                "a landing needs a summary of what it does".to_owned(),
            ));
        }

        let name = self.landing.member_name(&ctx.agent);
        let message = format!("@{name}: {}", unsigned(summary, &name));

        match self.landing.land(&ctx.agent, message).await {
            Ok(landing) => Ok(ToolOutput::text(render_landing(
                &landing,
                self.landing.integration_branch().as_deref(),
            ))),
            Err(LandError::Failed(message)) => Err(ToolError::Failed(message)),
            Err(other) => Ok(ToolOutput::text(render_refusal(&other))),
        }
    }
}

/// What a successful landing says: the commit, the branch, and what changed.
///
/// One renderer serves the member's tool result and the board post the runtime
/// makes of it, so the coordinator and the member read the same summary.
/// The summary without the member's own signature, when the model already
/// signed it (`@tests: …`, `tests: …`, `@tests …`), so the commit carries one.
///
/// A summary that is nothing but the signature is kept whole: stripping it would
/// leave an empty commit message.
fn unsigned<'a>(summary: &'a str, name: &str) -> &'a str {
    let rest = summary.strip_prefix('@').unwrap_or(summary);

    let Some(rest) = rest.strip_prefix(name) else {
        return summary;
    };

    let signed = rest.strip_prefix(':').or_else(|| {
        rest.starts_with(char::is_whitespace)
            .then_some(rest)
            .filter(|_| summary.starts_with('@'))
    });

    match signed.map(str::trim_start) {
        Some(text) if !text.is_empty() => text,
        _ => summary,
    }
}

pub fn render_landing(landing: &Landing, branch: Option<&str>) -> String {
    let commit = landing
        .commit
        .chars()
        .take(SHORT_COMMIT_CHARS)
        .collect::<String>();
    let branch = branch.unwrap_or("the integration branch");
    let untouched = "The user's checkout is untouched; the integration branch is what they review \
                     and merge.";

    // A summary that could not be read is said, not printed as a real, empty
    // landing: `0 file(s) changed` would read like a landing of nothing.
    if landing.stat.trim().is_empty()
        && landing.files_changed == 0
        && landing.insertions == 0
        && landing.deletions == 0
    {
        return format!("landed {commit} on {branch} (summary unavailable). {untouched}");
    }

    let mut text = format!(
        "landed {commit} on {branch}: {} file(s) changed, +{} -{}.",
        landing.files_changed, landing.insertions, landing.deletions
    );

    if !landing.stat.trim().is_empty() {
        text.push_str(&format!("\n{}", landing.stat.trim_end()));
    }

    text.push_str(&format!("\n{untouched}"));

    text
}

/// What the model reads when the landing did not happen.
fn render_refusal(error: &LandError) -> String {
    match error {
        LandError::Nothing => "nothing to land: your worktree holds no commit the integration \
                               branch lacks."
            .to_owned(),
        LandError::IntegrationDirty { paths } => format!(
            "land refused: the integration worktree has uncommitted changes ({paths}). Someone \
             edits it directly; land again once it is clean, or post to the board about it."
        ),
        LandError::Conflict { files } => format!(
            "conflicting files: {files}.\nyour branch is unchanged; rebase/merge main work \
             yourself, then call swarm_land again."
        ),
        // `Failed` is an error, not a rendered outcome.
        LandError::Failed(message) => message.clone(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use dx_core::subagent::AgentId;
    use dx_core::tool::{
        Availability, Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput,
    };
    use dx_core::worktree::{LandError, Landing};
    use serde_json::json;

    use super::{SwarmLandTool, SwarmLanding};

    /// A landing that answers from a canned outcome and records its commits.
    struct FakeLanding {
        refusal: Option<String>,
        name: &'static str,
        branch: Option<&'static str>,
        outcome: Result<Landing, LandError>,
        messages: Mutex<Vec<String>>,
    }

    impl FakeLanding {
        fn new(outcome: Result<Landing, LandError>) -> Self {
            Self {
                refusal: None,
                name: "worker-1",
                branch: Some("dx/s1/swarm-audit"),
                outcome,
                messages: Mutex::new(Vec::new()),
            }
        }

        fn messages(&self) -> Vec<String> {
            self.messages
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }
    }

    #[async_trait]
    impl SwarmLanding for FakeLanding {
        fn refusal(&self, _caller: &AgentId) -> Option<String> {
            self.refusal.clone()
        }

        fn member_name(&self, _caller: &AgentId) -> String {
            self.name.to_owned()
        }

        fn integration_branch(&self) -> Option<String> {
            self.branch.map(str::to_owned)
        }

        async fn land(&self, _caller: &AgentId, message: String) -> Result<Landing, LandError> {
            self.messages
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(message);

            self.outcome.clone()
        }
    }

    fn landed() -> Landing {
        Landing {
            commit: "0123456789abcdef0123456789abcdef".to_owned(),
            files_changed: 2,
            insertions: 7,
            deletions: 1,
            stat: " src/parser.rs | 8 ++++++--\n".to_owned(),
        }
    }

    fn context() -> ToolContext {
        ToolContext::new(
            std::path::PathBuf::from("/project"),
            std::path::PathBuf::from("/project"),
        )
    }

    fn call(summary: &str) -> ToolCall {
        ToolCall::new("call-land", "swarm_land", json!({ "summary": summary }))
    }

    /// The tool as a member, whose id the fake landing answers for.
    async fn run(landing: FakeLanding, summary: &str) -> Result<ToolOutput, ToolError> {
        let tool = SwarmLandTool::new(std::sync::Arc::new(landing));
        let mut context = context();

        context.agent = AgentId::new("a1");

        tool.execute(&call(summary), &context).await
    }

    /// The tool delegates the decision: whatever the runtime refuses is
    /// `Unavailable`, and an accepted caller is offered the tool. Which caller
    /// the runtime refuses is `SessionLanding::refusal`'s table, in dx.
    #[test]
    fn the_land_tool_offers_what_the_runtime_accepts() {
        let mut landing = FakeLanding::new(Ok(landed()));

        landing.refusal = Some("no active swarm".to_owned());

        let tool = SwarmLandTool::new(std::sync::Arc::new(landing));

        assert_eq!(
            tool.availability(&AgentId::new("a1")),
            Availability::Unavailable("no active swarm".to_owned())
        );

        let mut landing = FakeLanding::new(Ok(landed()));

        landing.refusal = None;

        let tool = SwarmLandTool::new(std::sync::Arc::new(landing));

        assert_eq!(
            tool.availability(&AgentId::new("a1")),
            Availability::Offered
        );
    }

    /// A landing whose diff summary could not be read says so instead of
    /// reporting an empty landing as a real one.
    #[tokio::test]
    async fn an_unreadable_summary_is_named_rather_than_reported_as_empty() {
        let landing = Landing {
            commit: "0123456789abcdef".to_owned(),
            files_changed: 0,
            insertions: 0,
            deletions: 0,
            stat: String::new(),
        };
        let output = run(FakeLanding::new(Ok(landing)), "add the guard")
            .await
            .expect("landed");

        assert!(
            output
                .content
                .contains("landed 0123456789ab on dx/s1/swarm-audit (summary unavailable)"),
            "{}",
            output.content
        );
        assert!(
            !output.content.contains("0 file(s) changed"),
            "{}",
            output.content
        );
    }

    #[test]
    fn a_landing_is_a_mutating_tool_that_says_why_plan_mode_refuses_it() {
        let tool = SwarmLandTool::new(std::sync::Arc::new(FakeLanding::new(Ok(landed()))));

        assert_eq!(tool.effect(), ToolEffect::Mutating);

        let reason = tool.denial_reason().expect("a specific denial");

        assert!(reason.contains("plan mode"), "{reason}");
        assert!(reason.contains("integration branch"), "{reason}");
    }

    #[tokio::test]
    async fn a_landing_is_signed_with_the_member_name_and_its_summary() {
        let landing = FakeLanding::new(Ok(landed()));
        let output = run(landing, " add the parser guard \n")
            .await
            .expect("landed");

        assert!(
            output
                .content
                .contains("landed 0123456789ab on dx/s1/swarm-audit"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("2 file(s) changed"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("src/parser.rs"),
            "{}",
            output.content
        );
        assert!(
            output.content.contains("The user's checkout is untouched"),
            "{}",
            output.content
        );
    }

    /// The commit message is built from the member's own address, so a board
    /// reader can tell whose work landed and what it does.
    #[tokio::test]
    async fn the_commit_message_names_the_member_and_its_summary() {
        let landing = std::sync::Arc::new(FakeLanding::new(Ok(landed())));
        let tool = SwarmLandTool::new(landing.clone());
        let mut context = context();

        context.agent = AgentId::new("a1");

        tool.execute(&call("  add the guard  "), &context)
            .await
            .expect("landed");

        assert_eq!(
            landing.messages(),
            vec!["@worker-1: add the guard".to_owned()]
        );
    }

    /// Models sign their own summaries (`@tests: add the suite`); the tool
    /// signs it again, so a summary that already carries the member's own
    /// address keeps one signature, not `@tests: @tests: …`.
    #[tokio::test]
    async fn a_summary_the_member_already_signed_is_signed_once() {
        let cases = [
            ("@worker-1: add the guard", "@worker-1: add the guard"),
            ("worker-1: add the guard", "@worker-1: add the guard"),
            ("@worker-1 add the guard", "@worker-1: add the guard"),
            (
                "@worker-2: add the guard",
                "@worker-1: @worker-2: add the guard",
            ),
            ("@worker-1:", "@worker-1: @worker-1:"),
        ];

        for (summary, expected) in cases {
            let landing = std::sync::Arc::new(FakeLanding::new(Ok(landed())));
            let tool = SwarmLandTool::new(landing.clone());

            tool.execute(&call(summary), &context())
                .await
                .expect("landed");

            assert_eq!(landing.messages(), vec![expected.to_owned()], "{summary}");
        }
    }

    #[tokio::test]
    async fn every_refusal_renders_what_the_member_has_to_do_next() {
        let cases = [
            (
                Err(LandError::Nothing),
                "nothing to land",
                "no commit the integration branch lacks",
            ),
            (
                Err(LandError::IntegrationDirty {
                    paths: "stray.txt".to_owned(),
                }),
                "land refused",
                "stray.txt",
            ),
            (
                Err(LandError::Conflict {
                    files: "shared.txt".to_owned(),
                }),
                "conflicting files: shared.txt",
                "your branch is unchanged; rebase/merge main work yourself, then call swarm_land \
                 again",
            ),
        ];

        for (outcome, expected, also) in cases {
            let output = run(FakeLanding::new(outcome), "work")
                .await
                .expect("a rendered outcome, not an error");

            assert!(output.content.contains(expected), "{}", output.content);
            assert!(output.content.contains(also), "{}", output.content);
        }
    }

    #[tokio::test]
    async fn a_failed_landing_is_a_tool_error() {
        let error = run(
            FakeLanding::new(Err(LandError::Failed(
                "git merge --ff-only failed".to_owned(),
            ))),
            "work",
        )
        .await
        .expect_err("a failed landing is an error");

        assert!(
            matches!(&error, ToolError::Failed(message) if message.contains("git merge")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn a_landing_needs_a_summary() {
        let error = run(FakeLanding::new(Ok(landed())), "   ")
            .await
            .expect_err("a landing without a summary is refused");

        assert!(
            matches!(&error, ToolError::InvalidArguments(message) if message.contains("summary")),
            "{error:?}"
        );
    }
}
