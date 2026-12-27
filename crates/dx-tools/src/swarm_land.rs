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

use dx_core::tool::{BuiltinTool, ToolMetadata};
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

/// The most of a landing's report its board post carries.
///
/// A post's text has no limit of its own, but every member receives it in an
/// 8 KB notice, so a longer report would only arrive cut.
const LANDING_REPORT_BYTES: usize = dx_core::board::BOARD_NOTICE_POST_BYTES;

/// What a member asks the runtime to land.
///
/// The commit message and the summary line are the same words; the summary is
/// kept apart so the board post that announces the landing can quote it without
/// the member's own signature repeated inside its own post. The report is what
/// the summary has no room for and the coordinator still has to know.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LandingRequest {
    /// The commit message: the member's signature and its summary.
    pub message: String,
    /// The summary on its own, as the member wrote it.
    pub summary: String,
    /// Deviations, verification, anything the coordinator must act on. It rides
    /// the landing's own post, so a landed commit is still one announcement.
    pub report: Option<String>,
}

/// A landing that happened, and the board post the runtime made of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Landed {
    pub landing: Landing,
    /// The post announcing the landing, when the board took one. It already
    /// mentions `@coordinator`, so the member owes no announcement of its own.
    pub post: Option<u64>,
}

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

    /// Commit what the caller's worktree holds, replay it on the integration
    /// tip, fast-forward the integration branch, and post the landing to the
    /// board.
    async fn land(&self, caller: &AgentId, request: LandingRequest) -> Result<Landed, LandError>;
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
    #[serde(default)]
    report: Option<String>,
}

impl BuiltinTool for SwarmLandTool {
    const META: ToolMetadata = ToolMetadata {
        name: "swarm_land",
        label: "Land",
        action: None,
        guidance: Some((
            180,
            "Land your worktree's finished work on the swarm integration branch; its `report` carries \
         what the coordinator must know, so no separate post is needed",
        )),
        log_name: false,
    };
}

#[async_trait]
impl Tool for SwarmLandTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Land the work in your own worktree on the swarm's integration branch. \
                          Everything you changed is committed as `@you: summary`, untracked files \
                          included, so delete build artifacts (`__pycache__`, `target/`) or \
                          ignore them first. It is replayed on top \
                          of the integration branch, and fast-forwarded onto it, so the other \
                          members and the verifier see it. The landing posts itself to the board, \
                          mentioning @coordinator, so do not announce it again: put anything the \
                          coordinator must know — deviations from the brief, what you verified, \
                          what it must act on — in `report`, which is posted with the landing \
                          under the same headline. Land when a piece is \
                          finished and worth reviewing, not after every edit: a conflicted landing \
                          leaves your branch exactly as it was, tells you which files clashed, and \
                          you can fix them and land again."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "summary": {
                        "type": "string",
                        "description": "One line saying what the landing does: what changed and why. It is the commit message and the line the board post quotes, so it should say enough that the coordinator needs no explanation of it."
                    },
                    "report": {
                        "type": "string",
                        "description": "Optional, and only for what the summary cannot carry: deviations from the brief, what you verified and how, what the coordinator must act on. It is posted as markdown under the landing's headline, so a landing needs no second post about it."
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
        let summary = unsigned(summary, &name);
        let request = LandingRequest {
            message: format!("@{name}: {summary}"),
            summary: summary.to_owned(),
            report: args
                .report
                .as_deref()
                .map(str::trim)
                .filter(|report| !report.is_empty())
                .map(bounded_report),
        };

        match self.landing.land(&ctx.agent, request).await {
            Ok(landed) => Ok(ToolOutput::text(format!(
                "{}{}",
                render_landing(
                    &landed.landing,
                    self.landing.integration_branch().as_deref()
                ),
                announced(landed.post),
            ))),
            Err(LandError::Failed(message)) => Err(ToolError::Failed(message)),
            Err(other) => Ok(ToolOutput::text(render_refusal(&other))),
        }
    }
}

/// What a landed commit the runtime already posted owes its member: nothing.
///
/// The announcement is the landing's own, so a member that posted it again would
/// wake the coordinator a second time for one commit.
fn announced(post: Option<u64>) -> String {
    match post {
        Some(id) => format!(
            "\n\nThis landing is already on the board as post #{id}, mentioning @coordinator. Do \
             not announce it again: a detail the coordinator must know belongs in the landing's \
             `report`."
        ),
        None => String::new(),
    }
}

/// A report cut to what a member's notice can carry, marker included, on a
/// character boundary.
fn bounded_report(report: &str) -> String {
    if report.len() <= LANDING_REPORT_BYTES {
        return report.to_owned();
    }

    // The marker is part of what the board carries, so the cut leaves room for
    // it: a report that overshot would have its own truncation notice cut off.
    let marker = format!("\n[report truncated at {LANDING_REPORT_BYTES} bytes]");
    let mut end = LANDING_REPORT_BYTES.saturating_sub(marker.len());

    while end > 0 && !report.is_char_boundary(end) {
        end -= 1;
    }

    format!("{}{marker}", &report[..end])
}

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

/// What a successful landing says to the member that made it: the commit, the
/// branch, and what changed.
pub fn render_landing(landing: &Landing, branch: Option<&str>) -> String {
    let commit = short_commit(landing);
    let branch = branch.unwrap_or("the integration branch");
    let untouched = "The user's checkout is untouched; the integration branch is what they review \
                     and merge.";

    // A summary that could not be read is said, not printed as a real, empty
    // landing: `0 file(s) changed` would read like a landing of nothing.
    if unreadable(landing) {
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

/// The board post a landing makes: the member's announcement that its work is on
/// the integration branch.
///
/// It carries the summary the member passed to `swarm_land`, and the report that
/// says what the summary has no room for, so one landing is one post: the
/// coordinator reads what landed, why, and what it must know without the member
/// posting a second, explanatory message on top of it. What the member's own
/// result says about the user's checkout stays in the result: on a board with five
/// landings, five copies of the same sentence is noise.
pub fn render_landing_post(
    landing: &Landing,
    branch: Option<&str>,
    summary: &str,
    report: Option<&str>,
) -> String {
    let commit = short_commit(landing);
    let branch = branch.unwrap_or("the integration branch");

    if unreadable(landing) {
        let mut text =
            format!("@coordinator landed {commit} on {branch}: {summary} (summary unavailable).");

        if let Some(report) = report {
            text.push_str(&format!("\n\n{report}"));
        }

        return text;
    }

    let mut text = format!(
        "@coordinator landed {commit} on {branch}: {summary}; {} file(s) changed, +{} -{}.",
        landing.files_changed, landing.insertions, landing.deletions
    );

    if !landing.stat.trim().is_empty() {
        text.push_str(&format!("\n{}", landing.stat.trim_end()));
    }

    if let Some(report) = report {
        text.push_str(&format!("\n\n{report}"));
    }

    text
}

/// The commit as a report shows it.
fn short_commit(landing: &Landing) -> String {
    landing.commit.chars().take(SHORT_COMMIT_CHARS).collect()
}

/// Whether the landing's diff summary could not be read.
fn unreadable(landing: &Landing) -> bool {
    landing.stat.trim().is_empty()
        && landing.files_changed == 0
        && landing.insertions == 0
        && landing.deletions == 0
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

    use super::{Landed, LandingRequest, SwarmLandTool, SwarmLanding};

    /// A landing that answers from a canned outcome and records what it was
    /// asked to land.
    struct FakeLanding {
        refusal: Option<String>,
        name: &'static str,
        branch: Option<&'static str>,
        outcome: Result<Landing, LandError>,
        /// The board post the runtime made, as the fake runtime reports it.
        post: Option<u64>,
        asks: Mutex<Vec<LandingRequest>>,
    }

    impl FakeLanding {
        fn new(outcome: Result<Landing, LandError>) -> Self {
            Self {
                refusal: None,
                name: "worker-1",
                branch: Some("dx/s1/swarm-audit"),
                outcome,
                post: Some(12),
                asks: Mutex::new(Vec::new()),
            }
        }

        fn asks(&self) -> Vec<LandingRequest> {
            self.asks
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }

        fn messages(&self) -> Vec<String> {
            self.asks().into_iter().map(|ask| ask.message).collect()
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

        async fn land(
            &self,
            _caller: &AgentId,
            request: LandingRequest,
        ) -> Result<Landed, LandError> {
            self.asks
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push(request);

            self.outcome.clone().map(|landing| Landed {
                landing,
                post: self.post,
            })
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

    fn call_with_report(summary: &str, report: &str) -> ToolCall {
        ToolCall::new(
            "call-land",
            "swarm_land",
            json!({ "summary": summary, "report": report }),
        )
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

    /// A report goes to the runtime with the landing, so the member has no
    /// reason to post a second announcement about it. A call journaled before
    /// `report` existed still lands, without one.
    #[tokio::test]
    async fn a_report_rides_with_the_landing_and_an_old_call_still_lands() {
        let landing = std::sync::Arc::new(FakeLanding::new(Ok(landed())));
        let tool = SwarmLandTool::new(landing.clone());
        let mut context = context();

        context.agent = AgentId::new("a1");

        tool.execute(&call("add the guard"), &context)
            .await
            .expect("landed");

        assert_eq!(landing.asks()[0].report, None);

        tool.execute(
            &call_with_report(
                "add the guard",
                "deviation: the guard also logs; `cargo test -p parser` is green",
            ),
            &context,
        )
        .await
        .expect("landed");

        assert_eq!(
            landing.asks()[1].report.as_deref(),
            Some("deviation: the guard also logs; `cargo test -p parser` is green")
        );

        // A report of nothing is no report: it must not add an empty paragraph.
        tool.execute(&call_with_report("add the guard", "  "), &context)
            .await
            .expect("landed");

        assert_eq!(landing.asks()[2].report, None);
    }

    /// The report is bounded like a post body: a member's notice carries 8 KB, so
    /// a longer report would only arrive cut. The bound includes the marker that
    /// says it was cut, so the notice carries the whole report.
    #[tokio::test]
    async fn a_long_report_is_bounded_before_it_reaches_the_board() {
        let landing = std::sync::Arc::new(FakeLanding::new(Ok(landed())));
        let tool = SwarmLandTool::new(landing.clone());
        let mut context = context();
        let long = "é".repeat(dx_core::board::BOARD_NOTICE_POST_BYTES);

        context.agent = AgentId::new("a1");

        tool.execute(&call_with_report("add the guard", &long), &context)
            .await
            .expect("landed");

        let report = landing.asks()[0].report.clone().expect("a report");

        assert!(
            report.len() <= dx_core::board::BOARD_NOTICE_POST_BYTES,
            "the report and its marker fit the notice limit: {} bytes",
            report.len()
        );
        assert!(report.ends_with("bytes]"), "{report}");
        assert!(
            report.starts_with('é') && report.is_char_boundary(report.len()),
            "the cut lands on a character boundary"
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

    /// The landing is its own announcement: the runtime posts it, so the result
    /// has to tell the member the post exists and that a second one would wake
    /// the coordinator for nothing.
    #[tokio::test]
    async fn a_landed_commit_tells_the_member_the_board_already_has_it() {
        let output = run(FakeLanding::new(Ok(landed())), "add the guard")
            .await
            .expect("landed");

        assert!(
            output.content.contains(
                "already on the board as post #12, mentioning @coordinator. Do not announce it \
                 again"
            ),
            "{}",
            output.content
        );
    }

    /// A landing whose board post failed has nothing to point the member at, and
    /// ``no number is invented for it``.
    #[tokio::test]
    async fn a_landing_the_board_did_not_take_promises_no_post() {
        let mut landing = FakeLanding::new(Ok(landed()));

        landing.post = None;

        let output = run(landing, "add the guard").await.expect("landed");

        assert!(
            !output.content.contains("board"),
            "no post is named when none was made: {}",
            output.content
        );
        assert!(
            output.content.contains("landed 0123456789ab"),
            "{}",
            output.content
        );
    }

    /// The board post is the member's announcement and quotes the summary the
    /// member passed, so one landing is one post. A report is the rest of that
    /// announcement, not a second one.
    #[test]
    fn the_board_post_mentions_the_coordinator_and_quotes_the_summary() {
        let post = super::render_landing_post(
            &landed(),
            Some("dx/s1/swarm-audit"),
            "add the parser guard",
            None,
        );

        assert!(
            post.starts_with(
                "@coordinator landed 0123456789ab on dx/s1/swarm-audit: add the parser \
                             guard;"
            ),
            "{post}"
        );
        assert!(post.contains("2 file(s) changed, +7 -1"), "{post}");
        assert!(post.contains("src/parser.rs"), "{post}");
        assert!(
            !post.contains("The user's checkout is untouched"),
            "the post carries the landing, not the tool result's boilerplate: {post}"
        );

        let with_report = super::render_landing_post(
            &landed(),
            Some("dx/s1/swarm-audit"),
            "add the parser guard",
            Some("deviation: the guard is opt-in\n\nverified with `cargo test -p parser`"),
        );

        assert!(
            with_report.starts_with("@coordinator landed 0123456789ab on dx/s1/swarm-audit"),
            "{with_report}"
        );
        assert!(
            with_report.ends_with(
                "deviation: the guard is opt-in\n\nverified with `cargo test \
                                    -p parser`"
            ),
            "the report is posted under the landing headline: {with_report}"
        );

        // A landing whose diff could not be read still says what it was, and the
        // report rides the same headline.
        let unreadable = Landing {
            commit: "0123456789abcdef".to_owned(),
            files_changed: 0,
            insertions: 0,
            deletions: 0,
            stat: String::new(),
        };
        let post = super::render_landing_post(&unreadable, None, "add the guard", None);

        assert!(
            post.starts_with(
                "@coordinator landed 0123456789ab on the integration branch: add the \
                              guard (summary unavailable)"
            ),
            "{post}"
        );

        let post = super::render_landing_post(&unreadable, None, "add the guard", Some("note"));

        assert!(post.ends_with("\n\nnote"), "{post}");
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
