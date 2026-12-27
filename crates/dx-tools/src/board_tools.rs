//! The swarm board tools: `board_post` and `board_read`.
//!
//! The board belongs to the swarm runtime, so the tools never hold it: they
//! talk to a [`SwarmBoard`], which dx implements over the hub that owns the
//! board, the journal, and the members' notice queues. Both tools are offered
//! only while a swarm is active and only to its coordinator and members, and
//! both are read-only: a post changes no file, so plan mode keeps them.
//!
//! A post is for everyone; the `@mentions` its text carries are what notify the
//! members it concerns, and the runtime reads them with
//! [`dx_core::board::mentions`] when it journals the post.

use dx_core::tool::{BuiltinTool, ToolAction, ToolMetadata};
use std::sync::Arc;

use async_trait::async_trait;
use dx_core::board::Post;
use dx_core::subagent::AgentId;
use dx_core::tool::{
    Availability, Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolSpec,
};
use serde::Deserialize;
use serde_json::json;

/// How many posts `board_read` returns when the caller names no limit.
pub const DEFAULT_READ_LIMIT: usize = 20;
/// The most posts one `board_read` returns.
pub const MAX_READ_LIMIT: usize = 100;

/// What posting did: the numbered post, any delivery the runtime refused, and
/// the mentions that named nobody.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Posted {
    pub post: Post,
    /// One message per recipient that could not be woken (a removed or failed
    /// member). The post itself stays on the board for everyone else.
    pub errors: Vec<String>,
    /// The mentions that named no member, group, or keyword. The post still
    /// lands; the poster reads them back to catch a typo.
    pub unmatched: Vec<String>,
}

/// The board of the active swarm, as the tools see it.
///
/// Implemented by the swarm runtime in dx. Reads are synchronous apart from
/// [`SwarmBoard::post`], which journals before it delivers and therefore awaits
/// the journal, and the two wait methods, which block until the board moves.
#[async_trait]
pub trait SwarmBoard: Send + Sync {
    /// The name of the active swarm, or `None` when there is none.
    fn active_name(&self) -> Option<String>;

    /// Whether the board is offered to `caller`: the root (the coordinator) or
    /// a member of the active swarm.
    fn offered_to(&self, caller: &AgentId) -> bool;

    /// The name a post from `caller` is signed with: `coordinator` for the
    /// root, the member's name or id otherwise.
    fn sender_of(&self, caller: &AgentId) -> String;

    /// Journal a post, then deliver it to the entities its text mentions. A
    /// refusal that happened before the post was numbered is an `Err`; a
    /// delivery failure is in [`Posted::errors`], and a mention that names
    /// nobody is in [`Posted::unmatched`].
    async fn post(&self, from: &str, text: String, done: bool) -> Result<Posted, String>;

    /// The posts after `since`, sent by `from`, at most `limit`.
    fn read(&self, since: Option<u64>, from: Option<&str>, limit: Option<usize>) -> Vec<Post>;

    /// A ticket for the board's posts, which a waiter reads before it waits.
    ///
    /// Post ids only grow, so a post that lands between reading the ticket and
    /// waiting is seen by the waiter when [`Self::wait_for_post`] returns.
    fn version(&self) -> u64;

    /// Wait until a post newer than `version` is on the board.
    async fn wait_for_post(&self, version: u64);

    /// Take the posts mentioning the coordinator that it has not read, and
    /// move its read cursor past them.
    ///
    /// `agent_wait` hands these to the model, so the same posts must not also be
    /// delivered as a notice at the next turn boundary or again after a resume.
    async fn take_coordinator_posts(&self) -> Vec<Post>;

    /// Note that the coordinator is blocked in `agent_wait`, or no longer is.
    ///
    /// A root that is blocked there is waiting for exactly the post the swarm
    /// watchdog would send, so a runtime that chases a quiet swarm treats the
    /// wait as quiet rather than as a turn in flight. Only the runtime that owns
    /// the watchdog needs it; the default ignores it.
    fn note_root_waiting(&self, _waiting: bool) {}
}

/// Where `board_read` reports the posts it handed its caller.
///
/// A board read cannot tell who is reading it, so the tool passes the caller and
/// the ids it was shown. The runtime that owns the board moves that reader's
/// cursor from them, which is what keeps a wake from buying a turn for posts the
/// reader has already read itself.
#[async_trait]
pub trait BoardReads: Send + Sync {
    async fn record_read(&self, reader: &AgentId, seen: &[u64]);
}

/// Whether the board is offered to `caller` right now.
fn availability(board: &dyn SwarmBoard, caller: &AgentId) -> Availability {
    match board.active_name() {
        None => Availability::Unavailable("no active swarm".to_owned()),
        Some(_) if board.offered_to(caller) => Availability::Offered,
        Some(_) => Availability::Unavailable("only swarm members can use the board".to_owned()),
    }
}

/// Post one message to the swarm board.
pub struct BoardPostTool {
    board: Arc<dyn SwarmBoard>,
}

impl std::fmt::Debug for BoardPostTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoardPostTool").finish_non_exhaustive()
    }
}

impl BoardPostTool {
    pub fn new(board: Arc<dyn SwarmBoard>) -> Self {
        Self { board }
    }
}

#[derive(Debug, Deserialize)]
struct PostArgs {
    text: String,
    #[serde(default)]
    done: bool,
}

impl BuiltinTool for BoardPostTool {
    const META: ToolMetadata = ToolMetadata {
        name: "board_post",
        label: "Post",
        action: None,
        guidance: Some((
            160,
            "Post a message every swarm member reads; write `@name` to wake that entity",
        )),
        log_name: false,
    };
}

#[async_trait]
impl Tool for BoardPostTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Post one message to the swarm board. Every member sees every post, so \
                          there are no private messages. Write `@name` in the text — a member, a \
                          group, `@all`, `@coordinator`, or `@user` — to notify and wake that \
                          entity with the posts it has not read; a woken member pays for a turn, so \
                          mention only who must act. A post that mentions nobody is still on the \
                          board for everyone to read. The coordinator marks the swarm done with \
                          done: true."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "text": {
                        "type": "string",
                        "description": "The post. Say what you did, what you need, or what you owe, and name who must act with `@name`; a sleeping member wakes with the full text."
                    },
                    "done": {
                        "type": "boolean",
                        "description": "The coordinator only: mark the swarm done and awaiting /swarm finish. It does not retire members."
                    }
                },
                "required": ["text"],
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn availability(&self, caller: &AgentId) -> Availability {
        availability(self.board.as_ref(), caller)
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        // `to` is deliberately absent: a call journaled by a build that still
        // addressed a post is accepted and ignored rather than failing a
        // resumed conversation.
        let args: PostArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;

        if args.text.trim().is_empty() {
            return Err(ToolError::InvalidArguments(
                "a board post needs text".to_owned(),
            ));
        }

        let from = self.board.sender_of(&ctx.agent);
        let posted = self
            .board
            .post(&from, args.text, args.done)
            .await
            .map_err(ToolError::Failed)?;

        let mentioned = posted
            .post
            .to
            .iter()
            .map(|name| format!("@{name}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut content = match mentioned.is_empty() {
            true => format!(
                "posted #{} with no mention: every member can read it and nobody was woken.",
                posted.post.id
            ),
            false => format!("posted #{}, mentioning {mentioned}.", posted.post.id),
        };

        if posted.post.done {
            content.push_str(" The swarm is done, awaiting /swarm finish.");
        }

        for name in posted.unmatched {
            content.push_str(&format!(
                "\n@{name} matches no member, group, or keyword; nothing was woken by it."
            ));
        }

        for error in posted.errors {
            content.push_str(&format!("\nnot delivered: {error}"));
        }

        Ok(ToolOutput::text(content))
    }
}

/// Read posts off the swarm board, in full.
pub struct BoardReadTool {
    board: Arc<dyn SwarmBoard>,
    /// Where the caller's cursor is moved once it has seen what this returned.
    reads: Option<Arc<dyn BoardReads>>,
}

impl std::fmt::Debug for BoardReadTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BoardReadTool").finish_non_exhaustive()
    }
}

impl BoardReadTool {
    pub fn new(board: Arc<dyn SwarmBoard>) -> Self {
        Self { board, reads: None }
    }

    /// Report every read to `reads`, so the reader's board cursor follows what it
    /// has actually seen.
    pub fn with_reads(mut self, reads: Arc<dyn BoardReads>) -> Self {
        self.reads = Some(reads);

        self
    }
}

#[derive(Debug, Deserialize)]
struct ReadArgs {
    #[serde(default)]
    since: Option<u64>,
    #[serde(default)]
    from: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

impl BuiltinTool for BoardReadTool {
    const META: ToolMetadata = ToolMetadata {
        name: "board_read",
        label: "Read board",
        action: Some(&ToolAction::BoardRead),
        guidance: Some((
            170,
            "Read the swarm board in full, optionally after a cursor or from one author",
        )),
        log_name: false,
    };
}

#[async_trait]
impl Tool for BoardReadTool {
    fn metadata(&self) -> Option<&'static ToolMetadata> {
        Some(&Self::META)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: Self::META.name.to_owned(),
            description: "Read the swarm board: the posts after a cursor, optionally only those \
                          from one author, newest last. A wake notice carries every unread post \
                          truncated at 8000 bytes; this shows the full text. Use `since` with the \
                          newest id you already read to page forward."
                .to_owned(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "since": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Only posts with an id greater than this."
                    },
                    "from": {
                        "type": "string",
                        "description": "Only posts sent by this name, such as `coordinator` or a member name."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_READ_LIMIT,
                        "description": format!("How many posts to return, newest last. Default {DEFAULT_READ_LIMIT}, maximum {MAX_READ_LIMIT}.")
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn availability(&self, caller: &AgentId) -> Availability {
        availability(self.board.as_ref(), caller)
    }

    async fn execute(&self, call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        let args: ReadArgs = serde_json::from_value(call.arguments.clone())
            .map_err(|error| ToolError::InvalidArguments(error.to_string()))?;

        let limit = args.limit.unwrap_or(DEFAULT_READ_LIMIT).min(MAX_READ_LIMIT);

        if limit == 0 {
            return Err(ToolError::InvalidArguments(
                "`limit` must be at least 1".to_owned(),
            ));
        }

        let posts = self
            .board
            .read(args.since, args.from.as_deref(), Some(limit));

        if let Some(reads) = &self.reads {
            let seen: Vec<u64> = posts.iter().map(|post| post.id).collect();

            if !seen.is_empty() {
                reads.record_read(&ctx.agent, &seen).await;
            }
        }

        if posts.is_empty() {
            return Ok(ToolOutput::text("the board has no matching posts"));
        }

        let lines = posts
            .iter()
            .map(|post| {
                format!(
                    "#{} @{} ({}): {}",
                    post.id,
                    post.from,
                    clock(post.at_ms),
                    post.text
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");

        Ok(ToolOutput::text(lines))
    }
}

/// A post's time as UTC `hh:mm:ss`.
///
/// The board stores unix milliseconds and dx carries no timezone database, so a
/// post is shown in UTC rather than in a local time it cannot compute.
fn clock(at_ms: u64) -> String {
    let seconds = (at_ms / 1_000) % 86_400;

    format!(
        "{:02}:{:02}:{:02} UTC",
        seconds / 3_600,
        (seconds % 3_600) / 60,
        seconds % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use dx_core::provider::ReasoningEffort;

    /// A board with one swarm and one member, and no runtime behind it.
    #[derive(Default)]
    struct FakeBoard {
        swarm: std::sync::Mutex<Option<String>>,
        member: AgentId,
        posts: std::sync::Mutex<Vec<Post>>,
        refusal: std::sync::Mutex<Option<String>>,
        errors: std::sync::Mutex<Vec<String>>,
    }

    impl FakeBoard {
        fn active() -> Self {
            Self {
                member: AgentId::new("a1"),
                swarm: std::sync::Mutex::new(Some("auth-fix".to_owned())),
                ..Self::default()
            }
        }
    }

    #[async_trait]
    impl SwarmBoard for FakeBoard {
        fn active_name(&self) -> Option<String> {
            self.swarm
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
        }

        fn offered_to(&self, caller: &AgentId) -> bool {
            caller.is_root() || caller == &self.member
        }

        fn sender_of(&self, caller: &AgentId) -> String {
            if caller.is_root() {
                "coordinator".to_owned()
            } else {
                caller.to_string()
            }
        }

        async fn post(&self, from: &str, text: String, done: bool) -> Result<Posted, String> {
            if let Some(refusal) = self
                .refusal
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone()
            {
                return Err(refusal);
            }

            // The board's own rule, not a second copy of it: the fake has no
            // roster, so every non-keyword mention names nobody.
            let mentioned =
                dx_core::board::resolve_mentions(&dx_core::board::mentions(&text), from, &[]);
            let mut posts = self
                .posts
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let post = Post {
                id: posts.len() as u64 + 1,
                at_ms: 1_000,
                from: from.to_owned(),
                to: mentioned.named,
                text,
                done,
            };

            posts.push(post.clone());

            Ok(Posted {
                post,
                errors: self
                    .errors
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner())
                    .clone(),
                unmatched: mentioned.unmatched,
            })
        }

        fn read(&self, since: Option<u64>, from: Option<&str>, limit: Option<usize>) -> Vec<Post> {
            self.posts
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .iter()
                .filter(|post| since.is_none_or(|since| post.id > since))
                .filter(|post| from.is_none_or(|from| post.from == from))
                .take(limit.unwrap_or(usize::MAX))
                .cloned()
                .collect()
        }

        fn version(&self) -> u64 {
            self.posts
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .last()
                .map_or(0, |post| post.id)
        }

        async fn wait_for_post(&self, _version: u64) {
            std::future::pending().await
        }

        async fn take_coordinator_posts(&self) -> Vec<Post> {
            let posts = self
                .posts
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            posts
                .iter()
                .filter(|post| {
                    post.to
                        .iter()
                        .any(|target| target == "coordinator" || target == "all")
                })
                .cloned()
                .collect()
        }
    }

    fn context(agent: &str) -> ToolContext {
        let mut context = ToolContext::new("/work".into(), "/work".into());

        context.agent = AgentId::new(agent);
        context.spawn.reasoning_effort = ReasoningEffort::Default;

        context
    }

    fn tool(name: &str, board: Arc<FakeBoard>) -> Arc<dyn Tool> {
        match name {
            "board_post" => Arc::new(BoardPostTool::new(board)),
            "board_read" => Arc::new(BoardReadTool::new(board)),
            other => panic!("no board tool named {other}"),
        }
    }

    #[tokio::test]
    async fn the_board_tools_are_offered_only_to_the_coordinator_and_swarm_members() {
        let board = Arc::new(FakeBoard::active());

        // (caller, availability, described)
        let cases = [
            ("root", Availability::Offered, "the coordinator"),
            ("a1", Availability::Offered, "a swarm member"),
            (
                "a2",
                Availability::Unavailable("only swarm members can use the board".to_owned()),
                "a plain child",
            ),
        ];

        for name in ["board_post", "board_read"] {
            for (caller, expected, described) in &cases {
                let tool = tool(name, Arc::clone(&board));

                assert_eq!(
                    tool.availability(&AgentId::new(*caller)),
                    *expected,
                    "{name} for {described}"
                );
            }
        }

        // With no active swarm neither tool is offered to anybody.
        let idle = Arc::new(FakeBoard::default());

        for name in ["board_post", "board_read"] {
            let tool = tool(name, Arc::clone(&idle));

            assert_eq!(
                tool.availability(&AgentId::root()),
                Availability::Unavailable("no active swarm".to_owned()),
                "{name}"
            );
        }
    }

    #[tokio::test]
    async fn a_member_post_is_signed_with_its_own_id_and_reports_a_delivery_failure() {
        let board = Arc::new(FakeBoard::active());

        board
            .errors
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .push("`a3` was removed; it cannot be woken".to_owned());

        let tool = tool("board_post", Arc::clone(&board));
        let call = ToolCall::new(
            "call-1",
            "board_post",
            json!({ "text": "half done; @coordinator the parser is next" }),
        );
        let output = tool.execute(&call, &context("a1")).await.expect("posted");

        assert_eq!(
            output.content,
            "posted #1, mentioning @coordinator.\nnot delivered: `a3` was removed; it cannot be \
             woken"
        );

        let posts = board
            .posts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        assert_eq!(posts[0].from, "a1", "a member's post carries its own id");
        assert_eq!(posts[0].to, vec!["coordinator".to_owned()]);
    }

    /// A post that mentions nobody is still a post: every member can read it,
    /// and nobody pays for a turn over it.
    #[tokio::test]
    async fn a_post_with_no_mention_lands_and_wakes_nobody() {
        let board = Arc::new(FakeBoard::active());
        let tool = tool("board_post", Arc::clone(&board));
        let output = tool
            .execute(
                &ToolCall::new(
                    "call-1",
                    "board_post",
                    json!({ "text": "nobody in particular" }),
                ),
                &context("root"),
            )
            .await
            .expect("posted");

        assert_eq!(
            output.content,
            "posted #1 with no mention: every member can read it and nobody was woken."
        );
        assert_eq!(board.posts.lock().unwrap().len(), 1);
    }

    /// A typo in a mention must not lose the post, and the poster has to hear
    /// about it or it will never be fixed.
    #[tokio::test]
    async fn a_mention_that_names_nobody_is_reported_back() {
        let board = Arc::new(FakeBoard::active());
        let tool = tool("board_post", Arc::clone(&board));
        let output = tool
            .execute(
                &ToolCall::new(
                    "call-1",
                    "board_post",
                    json!({ "text": "@parsr the loader is done; @all read it" }),
                ),
                &context("root"),
            )
            .await
            .expect("posted");

        assert_eq!(
            output.content,
            "posted #1, mentioning @all.\n@parsr matches no member, group, or keyword; nothing was \
             woken by it."
        );
    }

    /// A conversation journaled by a build that still addressed its posts holds
    /// calls carrying `to`; replaying one must post, not fail.
    #[tokio::test]
    async fn a_legacy_to_argument_is_accepted_and_ignored() {
        let board = Arc::new(FakeBoard::active());
        let tool = tool("board_post", Arc::clone(&board));
        let output = tool
            .execute(
                &ToolCall::new(
                    "call-1",
                    "board_post",
                    json!({ "to": ["coordinator"], "text": "half done" }),
                ),
                &context("a1"),
            )
            .await
            .expect("posted");

        assert!(
            output.content.contains("no mention"),
            "the text is what notifies, and it mentions nobody: {}",
            output.content
        );
        assert_eq!(
            board.posts.lock().unwrap()[0].to,
            Vec::<String>::new(),
            "`to` no longer addresses anyone"
        );
    }

    #[tokio::test]
    async fn a_refused_post_is_a_tool_error_and_a_done_post_says_so() {
        let board = Arc::new(FakeBoard::active());
        let tool = tool("board_post", Arc::clone(&board));

        *board
            .refusal
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) =
            Some("only the coordinator can mark the swarm done".to_owned());

        let call = ToolCall::new(
            "call-1",
            "board_post",
            json!({ "text": "@all nothing left", "done": true }),
        );
        let error = tool
            .execute(&call, &context("a1"))
            .await
            .expect_err("refused");

        assert!(
            matches!(&error, ToolError::Failed(message) if message.contains("only the coordinator")),
            "{error}"
        );

        *board
            .refusal
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = None;

        let output = tool
            .execute(&call, &context("root"))
            .await
            .expect("the coordinator may mark it done");

        assert_eq!(
            output.content,
            "posted #1, mentioning @all. The swarm is done, awaiting /swarm finish."
        );
    }

    /// What `board_read` handed the caller, so the runtime can move the reader's
    /// cursor: a page it never saw must not be marked read.
    #[derive(Default)]
    struct ReportedReads {
        reads: std::sync::Mutex<Vec<(String, Vec<u64>)>>,
    }

    #[async_trait]
    impl BoardReads for ReportedReads {
        async fn record_read(&self, reader: &AgentId, seen: &[u64]) {
            self.reads
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .push((reader.to_string(), seen.to_vec()));
        }
    }

    #[tokio::test]
    async fn a_read_reports_the_posts_it_showed_its_caller() {
        let board = Arc::new(FakeBoard::active());
        let reads = Arc::new(ReportedReads::default());
        let post = tool("board_post", Arc::clone(&board));

        for (call, text) in [(1, "one"), (2, "two")] {
            post.execute(
                &ToolCall::new(
                    format!("call-{call}"),
                    "board_post",
                    json!({ "text": format!("@all {text}") }),
                ),
                &context("root"),
            )
            .await
            .expect("posted");
        }

        let read = BoardReadTool::new(Arc::clone(&board) as Arc<dyn SwarmBoard>)
            .with_reads(Arc::clone(&reads) as Arc<dyn BoardReads>);

        read.execute(
            &ToolCall::new("call-3", "board_read", json!({ "since": 1 })),
            &context("a1"),
        )
        .await
        .expect("read");

        assert_eq!(
            reads
                .reads
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .clone(),
            vec![("a1".to_owned(), vec![2])],
            "only the post this read returned is reported"
        );

        // A read that matches nothing reports nothing: there is no post to move
        // a cursor past.
        read.execute(
            &ToolCall::new("call-4", "board_read", json!({ "since": 9 })),
            &context("a1"),
        )
        .await
        .expect("read");

        assert_eq!(
            reads
                .reads
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn reading_renders_each_post_in_full_with_its_time_and_clamps_the_limit() {
        let board = Arc::new(FakeBoard::active());
        let post_tool = tool("board_post", Arc::clone(&board));
        let call = ToolCall::new(
            "call-1",
            "board_post",
            json!({ "text": "@all first line\nsecond line" }),
        );

        post_tool
            .execute(&call, &context("root"))
            .await
            .expect("posted");

        let read = tool("board_read", Arc::clone(&board));
        let output = read
            .execute(
                &ToolCall::new("call-2", "board_read", json!({ "limit": 500 })),
                &context("a1"),
            )
            .await
            .expect("read");

        assert_eq!(
            output.content,
            "#1 @coordinator (00:00:01 UTC): @all first line\nsecond line"
        );
        assert_eq!(clock(3_661_000), "01:01:01 UTC");
    }
}
