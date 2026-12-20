use std::collections::VecDeque;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::json;

use super::*;
use crate::codemode::{self, Reply, Request, Runner, Worker, WorkerEvent};
use crate::event::{BoundedEvent, BoundedEventSink};
use crate::tool::{Tool, ToolEffect, ToolOutput};

fn bounded_channel() -> (EventEmitter, tokio::sync::mpsc::Receiver<BoundedEvent>) {
    let (sink, receiver) = BoundedEventSink::new(64);

    (sink.emitter(CancellationToken::new()), receiver)
}

struct NoProvider;

#[async_trait]
impl Provider for NoProvider {
    async fn list_models(&self) -> Result<Vec<crate::provider::ModelInfo>, ProviderError> {
        unreachable!()
    }

    fn stream(&self, _: ProviderRequest) -> crate::provider::ProviderStream {
        unreachable!()
    }
}

struct Script {
    requests: Mutex<Option<VecDeque<WorkerEvent>>>,
    n_replies: usize,
    replies: Arc<Mutex<Vec<Reply>>>,
    close_delay: Duration,
}

struct ScriptInstance {
    requests: VecDeque<WorkerEvent>,
    n_replies: usize,
    replies: Arc<Mutex<Vec<Reply>>>,
    close_delay: Duration,
}

#[async_trait]
impl Runner for Script {
    async fn start(&self, _: tokio::time::Instant) -> Result<Box<dyn Worker>, String> {
        Ok(Box::new(ScriptInstance {
            requests: self.requests.lock().unwrap().take().unwrap(),
            n_replies: self.n_replies,
            replies: Arc::clone(&self.replies),
            close_delay: self.close_delay,
        }))
    }
}

#[async_trait]
impl Worker for ScriptInstance {
    async fn handshake(&mut self, _: String) -> Result<(), String> {
        Ok(())
    }

    async fn receive(&mut self) -> Result<WorkerEvent, String> {
        if let Some(event) = self.requests.pop_front() {
            return Ok(event);
        }
        if self.replies.lock().unwrap().len() == self.n_replies {
            return Ok(WorkerEvent::Finished(Ok("outer only".into())));
        }
        std::future::pending().await
    }

    fn reply(&mut self, _: u32, reply: Reply) -> Result<(), String> {
        self.replies.lock().unwrap().push(reply);
        Ok(())
    }

    async fn close(self: Box<Self>) {
        if !self.close_delay.is_zero() {
            tokio::time::sleep(self.close_delay).await;
        }
    }
}

struct FileTool {
    name: &'static str,
    effect: ToolEffect,
    log: Arc<Mutex<Vec<String>>>,
    controls: Arc<Controls>,
}

#[derive(Default)]
struct Controls {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

#[async_trait]
impl Tool for FileTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "inspect the file".into(),
            parameters: json!({"type":"object"}),
        }
    }

    fn effect(&self) -> ToolEffect {
        self.effect
    }

    async fn execute(
        &self,
        call: &ToolCall,
        context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        let token = call.arguments["token"].as_str().unwrap_or("unknown");
        self.log.lock().unwrap().push(format!("start {token}"));
        match token {
            "hold" => {
                self.controls.entered.notify_one();
                self.controls.release.notified().await;
            }
            "progress" => {
                context.report_progress(b"working").await;
                tokio::task::yield_now().await;
            }
            _ => tokio::task::yield_now().await,
        }
        self.log.lock().unwrap().push(format!("end {token}"));
        let content = if token == "canary" {
            "CANARY_RESULT".to_owned()
        } else {
            "α".repeat(32768)
        };
        let mut output = ToolOutput::text(content).with_images(vec![crate::ImageInput::new(
            "image/png",
            "/secret/path".into(),
            1,
            1,
            3,
        )]);
        if token == "process" {
            output.metadata = Some(json!({"process_id": "proc-1", "background": true}));
        }
        Ok(output)
    }
}

struct Fixture {
    agent: Agent,
    replies: Arc<Mutex<Vec<Reply>>>,
    log: Arc<Mutex<Vec<String>>>,
    controls: Arc<Controls>,
}

struct McpTool {
    name: &'static str,
    denial: Option<&'static str>,
    effect: ToolEffect,
    log: Arc<Mutex<Vec<String>>>,
    controls: Arc<Controls>,
}

#[async_trait]
impl Tool for McpTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.into(),
            description: "remote echo".into(),
            parameters: json!({"type":"object"}),
        }
    }

    fn effect(&self) -> ToolEffect {
        self.effect
    }

    fn codemode_can_overlap(&self) -> bool {
        self.effect == ToolEffect::ReadOnly && self.name != "mcp__fake__exclusive"
    }

    fn schema_deferred(&self) -> bool {
        true
    }

    fn plan_tool_denial(&self) -> Option<String> {
        self.denial.map(str::to_owned)
    }

    async fn execute(&self, call: &ToolCall, _: &ToolContext) -> Result<ToolOutput, ToolError> {
        let token = call.arguments["token"].as_str().unwrap_or("unknown");
        self.log.lock().unwrap().push(format!("start {token}"));
        if token == "hold" {
            self.controls.entered.notify_one();
            self.controls.release.notified().await;
        } else {
            tokio::task::yield_now().await;
        }
        self.log.lock().unwrap().push(format!("end {token}"));
        if self.name == "mcp__fake__fail" {
            return Err(ToolError::Failed("CANARY_MCP_RESULT".to_owned()));
        }
        Ok(ToolOutput::text("echo"))
    }
}

fn fixture(mode: Mode, requests: Vec<Request>) -> Fixture {
    fixture_with(mode, requests, &[])
}

fn fixture_with(
    mode: Mode,
    requests: Vec<Request>,
    mcp: &[(&'static str, Option<&'static str>)],
) -> Fixture {
    let mut descriptors = Vec::new();

    for (name, denial) in mcp {
        descriptors.push((*name, *denial, ToolEffect::ReadOnly));
    }

    fixture_mcp(mode, requests, &descriptors)
}

fn fixture_mcp(
    mode: Mode,
    requests: Vec<Request>,
    mcp: &[(&'static str, Option<&'static str>, ToolEffect)],
) -> Fixture {
    fixture_extra(mode, requests, mcp, &[])
}

/// Optional construction inputs for [`build_fixture`].
struct FixtureOptions {
    search: bool,
    lazy_mcp: bool,
    timeout: Duration,
    runner: Option<Arc<dyn Runner>>,
}

impl Default for FixtureOptions {
    fn default() -> Self {
        Self {
            search: false,
            lazy_mcp: true,
            timeout: codemode::DEFAULT_TIMEOUT,
            runner: None,
        }
    }
}

fn fixture_extra(
    mode: Mode,
    requests: Vec<Request>,
    mcp: &[(&'static str, Option<&'static str>, ToolEffect)],
    extra: &[(&'static str, ToolEffect)],
) -> Fixture {
    build_fixture(mode, requests, mcp, extra, FixtureOptions::default())
}

fn build_fixture(
    mode: Mode,
    requests: Vec<Request>,
    mcp: &[(&'static str, Option<&'static str>, ToolEffect)],
    extra: &[(&'static str, ToolEffect)],
    options: FixtureOptions,
) -> Fixture {
    let mut tools = ToolRegistry::new().with_lazy_mcp(options.lazy_mcp);
    tools.register(codemode::Codemode);

    if options.search {
        tools.register(crate::tool_search::ToolSearch);
    }
    let log = Arc::new(Mutex::new(Vec::new()));
    let controls = Arc::new(Controls::default());

    for (name, denial, effect) in mcp {
        tools.register(McpTool {
            name,
            denial: *denial,
            effect: *effect,
            log: Arc::clone(&log),
            controls: Arc::clone(&controls),
        });
    }

    // One tool per effect the scheduler distinguishes, plus the names a script
    // may never dispatch even though the registry holds them.
    for (name, effect) in [
        ("read_file", ToolEffect::ReadOnly),
        ("recall", ToolEffect::ReadOnly),
        ("edit_file", ToolEffect::Mutating),
        ("bash", ToolEffect::Process),
        ("spawn_agents", ToolEffect::Control),
        ("ask_user_question", ToolEffect::Control),
        ("present_plan", ToolEffect::Control),
        ("agent_wait", ToolEffect::ReadOnly),
        ("process_wait", ToolEffect::ReadOnly),
    ]
    .into_iter()
    .chain(extra.iter().copied())
    {
        tools.register(FileTool {
            name,
            effect,
            log: Arc::clone(&log),
            controls: Arc::clone(&controls),
        });
    }

    let replies = Arc::new(Mutex::new(Vec::new()));
    let runner = options.runner.unwrap_or_else(|| {
        Arc::new(Script {
            n_replies: requests.len(),
            requests: Mutex::new(Some(
                requests
                    .into_iter()
                    .zip(1..)
                    .map(|(request, id)| WorkerEvent::Request { id, request })
                    .collect(),
            )),
            replies: replies.clone(),
            close_delay: Duration::ZERO,
        })
    });
    let agent = Agent::builder(
        Arc::new(NoProvider),
        Arc::new(tools),
        Policy::new(mode),
        AgentConfig::new("test/model", "system"),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    )
    .codemode(runner, options.timeout)
    .build();

    Fixture {
        agent,
        replies,
        log,
        controls,
    }
}

#[tokio::test]
async fn plan_admits_shell_and_denies_mutating_targets() {
    let Fixture {
        agent,
        replies,
        log,
        ..
    } = fixture(
        Mode::Plan,
        vec![
            Request::Search {
                query: "file".into(),
            },
            Request::Schema {
                name: "edit_file".into(),
            },
            call("edit_file", "write"),
            call("bash", "shell"),
            call("read_file", "read"),
        ],
    );
    let (events, _) = bounded_channel();
    let parent = ToolCall::new("outer", codemode::NAME, json!({"code":"return 1"}));
    let result = agent
        .run_codemode(&parent, &events, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        (result.status, result.content.as_str()),
        (ToolStatus::Ok, "outer only")
    );
    assert_eq!(
        log.lock().unwrap().as_slice(),
        ["start shell", "end shell", "start read", "end read"]
    );
    let replies = replies.lock().unwrap();
    let names: Vec<_> = match &replies[0] {
        Reply::Json(rows) => rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["name"].as_str().unwrap().to_owned())
            .collect(),
        other => panic!("expected a search reply, got {other:?}"),
    };
    let mut names = names;
    names.sort();
    assert_eq!(names, ["bash", "read_file", "recall"]);
    assert!(matches!(&replies[1], Reply::Json(v) if v.is_null()));
    assert!(matches!(
        &replies[2],
        Reply::Tool {
            status: ToolStatus::Denied,
            ..
        }
    ));
    assert!(
        matches!(
            &replies[3],
            Reply::Tool {
                status: ToolStatus::Ok,
                ..
            }
        ),
        "a plan-mode shell is admitted: {:?}",
        replies[3]
    );
    assert!(
        matches!(&replies[4], Reply::Tool { status: ToolStatus::Ok, content, truncated: true, images, metadata: None } if content.len() <= 32768 && images.len() == 1 && images[0].mime_type == "image/png")
    );
}

#[tokio::test]
async fn excluded_tools_are_invisible_to_search_schema_and_call() {
    let Fixture { agent, replies, .. } = fixture(
        Mode::Coding,
        vec![
            Request::Search {
                query: "tool".into(),
            },
            Request::Schema {
                name: "present_plan".into(),
            },
            call("present_plan", "plan"),
            call("agent_wait", "wait"),
            call("codemode", "recurse"),
        ],
    );
    let (events, _) = bounded_channel();
    let result = agent
        .run_codemode(&parent(), &events, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.status, ToolStatus::Ok);
    let replies = replies.lock().unwrap();
    let names: Vec<_> = match &replies[0] {
        Reply::Json(rows) => rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["name"].as_str().unwrap().to_owned())
            .collect(),
        other => panic!("expected a search reply, got {other:?}"),
    };
    for excluded in codemode::NEST_EXCLUDED {
        assert!(
            !names.iter().any(|name| name == excluded),
            "{excluded} must not be discoverable: {names:?}"
        );
    }
    assert!(matches!(&replies[1], Reply::Json(v) if v.is_null()));
    for reply in &replies[2..] {
        assert!(
            matches!(
                reply,
                Reply::Tool {
                    status: ToolStatus::Denied,
                    content,
                    ..
                } if content.contains("not an eligible codemode target")
            ),
            "excluded targets are denied without dispatch: {reply:?}"
        );
    }
}

#[tokio::test]
async fn read_only_native_and_mcp_calls_overlap_while_barriers_wait() {
    let Fixture { agent, log, .. } = fixture_mcp(
        Mode::Coding,
        vec![
            call("read_file", "a"),
            call("recall", "b"),
            call("mcp__fake__read", "c"),
            call("edit_file", "write"),
            call("bash", "shell"),
            call("spawn_agents", "spawn"),
        ],
        &[("mcp__fake__read", None, ToolEffect::ReadOnly)],
    );
    let (events, _) = bounded_channel();
    assert_eq!(
        agent
            .run_codemode(&parent(), &events, &CancellationToken::new())
            .await
            .unwrap()
            .status,
        ToolStatus::Ok
    );
    let log = log.lock().unwrap();
    assert!(
        log[..3].iter().all(|line| line.starts_with("start")),
        "every read-only call starts before any finishes: {log:?}"
    );
    assert!(
        log[3..6].iter().all(|line| line.starts_with("end")),
        "every read-only call finishes before the barrier starts: {log:?}"
    );
    assert_eq!(
        &log[6..],
        [
            "start write",
            "end write",
            "start shell",
            "end shell",
            "start spawn",
            "end spawn",
        ]
    );
}

#[tokio::test]
async fn read_only_tools_can_require_exclusive_dispatch() {
    let Fixture { agent, log, .. } = fixture_mcp(
        Mode::Plan,
        vec![call("mcp__fake__exclusive", "a"), call("read_file", "b")],
        &[("mcp__fake__exclusive", None, ToolEffect::ReadOnly)],
    );
    let (events, _) = bounded_channel();
    let result = agent
        .run_codemode(&parent(), &events, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(result.status, ToolStatus::Ok);
    assert_eq!(
        log.lock().unwrap().as_slice(),
        ["start a", "end a", "start b", "end b"]
    );
}

#[tokio::test]
async fn nested_metadata_and_the_process_card_reach_the_outer_audit() {
    let Fixture { agent, replies, .. } = fixture(Mode::Coding, vec![call("bash", "process")]);
    let (events, mut seen) = bounded_channel();
    let parent = parent();
    let result = agent
        .run_codemode(&parent, &events, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.status, ToolStatus::Ok);
    let replies = replies.lock().unwrap();
    assert!(
        matches!(
            &replies[0],
            Reply::Tool {
                metadata: Some(metadata),
                ..
            } if metadata["process_id"] == "proc-1" && metadata["background"] == true
        ),
        "the script sees structured metadata: {:?}",
        replies[0]
    );
    let mut process = None;
    while let Ok(event) = seen.try_recv() {
        if let AgentEvent::ToolResult {
            tool, process_id, ..
        } = event.event
            && tool == "bash"
        {
            process = process_id;
        }
    }
    assert_eq!(process.as_deref(), Some("proc-1"));
}

#[tokio::test]
async fn nested_progress_streams_under_the_nested_call() {
    let Fixture { agent, .. } = fixture(Mode::Coding, vec![call("bash", "progress")]);
    let (events, mut seen) = bounded_channel();
    let result = agent
        .run_codemode(&parent(), &events, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.status, ToolStatus::Ok);
    let mut nested = None;
    while let Ok(event) = seen.try_recv() {
        match event.event {
            AgentEvent::ToolCallStarted { call_id, tool, .. } if tool == "bash" => {
                nested = Some(call_id)
            }
            AgentEvent::ToolProgress { call_id, chunk, .. } => {
                assert_eq!(chunk, "working");
                assert_eq!(Some(call_id), nested, "progress names the nested call");
            }
            _ => {}
        }
    }
    assert!(nested.is_some(), "the nested call was announced");
}

#[tokio::test]
async fn a_nested_search_activates_deferred_schemas() {
    let Fixture { agent, replies, .. } = build_fixture(
        Mode::Coding,
        vec![Request::Call {
            name: tool_search::NAME.into(),
            args: json!({"query": "mcp__fake__read"}),
        }],
        &[("mcp__fake__read", None, ToolEffect::ReadOnly)],
        &[],
        FixtureOptions {
            search: true,
            ..FixtureOptions::default()
        },
    );
    let (events, _) = bounded_channel();
    let result = agent
        .run_codemode(&parent(), &events, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.status, ToolStatus::Ok);
    let replies = replies.lock().unwrap();
    assert!(
        matches!(&replies[0], Reply::Tool { status: ToolStatus::Ok, metadata: Some(metadata), .. } if metadata["selected"] == json!(["mcp__fake__read"])),
        "the search reports what it activated: {:?}",
        replies[0]
    );
    let activation = agent
        .activation
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    assert!(
        activation.contains("mcp__fake__read"),
        "a nested search activates deferred schemas for the next request"
    );
}

#[tokio::test]
async fn nested_search_without_a_scope_is_hidden_and_denied() {
    for (lazy, deferred) in [
        (true, &[][..]),
        (
            false,
            &[("mcp__fake__read", None, ToolEffect::ReadOnly)][..],
        ),
    ] {
        let Fixture { agent, replies, .. } = build_fixture(
            Mode::Coding,
            vec![
                Request::Search {
                    query: tool_search::NAME.into(),
                },
                Request::Schema {
                    name: tool_search::NAME.into(),
                },
                Request::Call {
                    name: tool_search::NAME.into(),
                    args: json!({"query": "mcp__fake__read"}),
                },
            ],
            deferred,
            &[],
            FixtureOptions {
                search: true,
                lazy_mcp: lazy,
                ..FixtureOptions::default()
            },
        );
        let (events, _) = bounded_channel();
        let result = agent
            .run_codemode(&parent(), &events, &CancellationToken::new())
            .await
            .unwrap();

        assert_eq!(result.status, ToolStatus::Ok);
        let replies = replies.lock().unwrap();
        assert!(
            matches!(&replies[0], Reply::Json(hits) if hits.as_array().is_some_and(|hits| !hits.iter().any(|hit| hit["name"] == tool_search::NAME))),
            "{replies:?}"
        );
        assert!(
            matches!(&replies[1], Reply::Json(Value::Null)),
            "{replies:?}"
        );
        assert!(
            matches!(
                &replies[2],
                Reply::Tool {
                    status: ToolStatus::Denied,
                    ..
                }
            ),
            "{replies:?}"
        );
    }
}

#[test]
fn nested_search_without_a_scope_does_not_make_codemode_available() {
    let Fixture { mut agent, .. } = fixture(Mode::Coding, Vec::new());
    let mut tools = ToolRegistry::new();
    tools.register(codemode::Codemode);
    tools.register(tool_search::ToolSearch);
    agent.tools = Arc::new(tools);

    let (specs, _) = agent.offered_tools(&AgentId::root());
    assert!(!specs.iter().any(|spec| spec.name == codemode::NAME));
}

#[tokio::test]
async fn the_configured_timeout_replaces_the_default_wall() {
    let Fixture { agent, log, .. } = build_fixture(
        Mode::Coding,
        vec![call("bash", "hold")],
        &[],
        &[],
        FixtureOptions {
            timeout: Duration::from_millis(20),
            ..FixtureOptions::default()
        },
    );
    let (events, _) = bounded_channel();
    let result = agent
        .run_codemode(&parent(), &events, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.status, ToolStatus::Error);
    assert!(
        result.content.contains("exceeded its wall deadline"),
        "the configured wall is what stopped it: {}",
        result.content
    );
    assert_eq!(log.lock().unwrap().as_slice(), ["start hold"]);
}

fn call(name: &str, token: &str) -> Request {
    Request::Call {
        name: name.into(),
        args: json!({"token":token}),
    }
}

#[tokio::test]
async fn read_concurrency_stops_at_exclusive_barriers() {
    let Fixture { agent, log, .. } = fixture(
        Mode::Coding,
        vec![
            call("read_file", "a"),
            call("read_file", "b"),
            call("edit_file", "edit"),
            call("read_file", "c"),
        ],
    );
    let (events, _) = bounded_channel();
    let parent = ToolCall::new("outer", codemode::NAME, json!({"code":"return 1"}));
    assert_eq!(
        agent
            .run_codemode(&parent, &events, &CancellationToken::new())
            .await
            .unwrap()
            .status,
        ToolStatus::Ok
    );
    let log = log.lock().unwrap();
    assert_eq!(&log[..2], ["start a", "start b"]);
    assert!(log[2..4].contains(&"end a".to_owned()) && log[2..4].contains(&"end b".to_owned()));
    assert_eq!(&log[4..], ["start edit", "end edit", "start c", "end c"]);
}

#[tokio::test]
async fn nested_attempts_and_concurrent_reads_are_bounded() {
    for (count, status) in [(9, ToolStatus::Ok), (33, ToolStatus::Error)] {
        let Fixture { agent, log, .. } = fixture(
            Mode::Coding,
            (0..count)
                .map(|id| call("read_file", &id.to_string()))
                .collect(),
        );
        let (events, _) = bounded_channel();
        let result = agent
            .run_codemode(&parent(), &events, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.status, status);
        let log = log.lock().unwrap();
        if count == 9 {
            assert_eq!(log.len(), 18);
            assert_eq!(
                log.iter()
                    .take_while(|line| line.starts_with("start"))
                    .count(),
                8
            );
        } else {
            assert!(
                log.is_empty(),
                "the burst exceeded the budget before dispatch"
            );
            assert!(result.content.contains("32 nested call attempts"));
        }
    }
}

fn parent() -> ToolCall {
    ToolCall::new("outer", codemode::NAME, json!({"code":"return 1"}))
}

#[derive(Default)]
struct AuditJournal {
    intents: Mutex<Vec<ToolCall>>,
    results: Mutex<Vec<AuditCall>>,
    fail_sync: bool,
    fail_intent_at: Option<usize>,
    fail_result: bool,
    fail_result_at: Option<usize>,
    gate: Option<SyncGate>,
}

struct SyncGate {
    at: usize,
    fail: bool,
    calls: std::sync::atomic::AtomicUsize,
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

impl SyncGate {
    fn new(at: usize) -> Self {
        Self {
            at,
            fail: false,
            calls: Default::default(),
            entered: Default::default(),
            release: Default::default(),
        }
    }
}

#[async_trait]
impl AgentJournal for AuditJournal {
    async fn record_message(&self, _: &Message) -> Result<(), crate::journal::JournalError> {
        Ok(())
    }
    async fn record_model_attempt(
        &self,
        _: &crate::journal::ModelAttempt,
    ) -> Result<(), crate::journal::JournalError> {
        Ok(())
    }
    async fn record_dispatch(&self, _: &ToolCall) -> Result<(), crate::journal::JournalError> {
        Ok(())
    }
    async fn record_tool_result(&self, _: &ToolResult) -> Result<(), crate::journal::JournalError> {
        Ok(())
    }
    async fn record_usage(
        &self,
        _: &crate::journal::UsageRecord,
    ) -> Result<Vec<crate::event::AgentEvent>, crate::journal::JournalError> {
        Ok(Vec::new())
    }
    async fn record_compaction(
        &self,
        _: &crate::journal::CompactionRecord,
    ) -> Result<(), crate::journal::JournalError> {
        Ok(())
    }
    async fn record_nested_dispatch(
        &self,
        parent: &CallId,
        call: &ToolCall,
    ) -> Result<(), crate::journal::JournalError> {
        assert_eq!(parent.as_str(), "outer");
        let mut intents = self.intents.lock().unwrap();
        if self.fail_intent_at == Some(intents.len() + 1) {
            return Err(crate::journal::JournalError::new(
                "injected intent append failure",
            ));
        }
        intents.push(call.clone());
        Ok(())
    }
    async fn record_nested_result(
        &self,
        audit: &AuditCall,
    ) -> Result<(), crate::journal::JournalError> {
        let mut results = self.results.lock().unwrap();
        if audit.result.status == ToolStatus::Ok
            && (self.fail_result || self.fail_result_at == Some(results.len() + 1))
        {
            return Err(crate::journal::JournalError::new(
                "injected result append failure",
            ));
        }
        results.push(audit.clone());
        Ok(())
    }
    async fn sync(&self) -> Result<(), crate::journal::JournalError> {
        if let Some(gate) = &self.gate
            && gate.calls.fetch_add(1, Ordering::Relaxed) + 1 == gate.at
        {
            gate.entered.notify_one();
            gate.release.notified().await;
            if gate.fail {
                return Err(crate::journal::JournalError::new(
                    "injected group sync failure",
                ));
            }
        }

        if self.fail_sync {
            Err(crate::journal::JournalError::new("injected sync failure"))
        } else {
            Ok(())
        }
    }
}

struct AwaitingReady {
    ready: Arc<tokio::sync::Notify>,
    closed: Arc<AtomicBool>,
}

#[async_trait]
impl Runner for AwaitingReady {
    async fn start(&self, _: Instant) -> Result<Box<dyn Worker>, String> {
        Ok(Box::new(Self {
            ready: self.ready.clone(),
            closed: self.closed.clone(),
        }))
    }
}

#[async_trait]
impl Worker for AwaitingReady {
    async fn handshake(&mut self, _: String) -> Result<(), String> {
        self.ready.notify_one();
        std::future::pending().await
    }
    async fn receive(&mut self) -> Result<WorkerEvent, String> {
        unreachable!()
    }
    fn reply(&mut self, _: u32, _: Reply) -> Result<(), String> {
        unreachable!()
    }
    async fn close(self: Box<Self>) {
        tokio::task::yield_now().await;
        self.closed.store(true, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn cancellation_during_worker_handshake_waits_for_cleanup() {
    let ready = Arc::new(tokio::sync::Notify::new());
    let closed = Arc::new(AtomicBool::new(false));
    let runner = Arc::new(AwaitingReady {
        ready: ready.clone(),
        closed: closed.clone(),
    });
    let Fixture { agent, log, .. } = build_fixture(
        Mode::Coding,
        Vec::new(),
        &[],
        &[],
        FixtureOptions {
            runner: Some(runner),
            ..FixtureOptions::default()
        },
    );
    let (events, _) = bounded_channel();
    let cancel = CancellationToken::new();
    let outer = parent();
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(agent.run_codemode(&outer, &events, &cancel), async {
            ready.notified().await;
            cancel.cancel();
        })
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().status, ToolStatus::Indeterminate);
    assert!(closed.load(Ordering::SeqCst));
    assert!(log.lock().unwrap().is_empty());
}

#[tokio::test]
async fn returning_with_pending_calls_closes_without_dispatching_the_queue() {
    let runner = Arc::new(Script {
        requests: Mutex::new(Some(VecDeque::from([
            WorkerEvent::Request {
                id: 1,
                request: call("edit_file", "queued"),
            },
            WorkerEvent::Finished(Ok("too early".to_owned())),
        ]))),
        n_replies: 0,
        replies: Arc::new(Mutex::new(Vec::new())),
        close_delay: Duration::ZERO,
    });
    let Fixture { mut agent, log, .. } = build_fixture(
        Mode::Coding,
        Vec::new(),
        &[],
        &[],
        FixtureOptions {
            runner: Some(runner),
            ..FixtureOptions::default()
        },
    );
    let journal = Arc::new(AuditJournal::default());

    agent.set_journal(journal.clone());

    let (events, _) = bounded_channel();
    let result = agent
        .run_codemode(&parent(), &events, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.status, ToolStatus::Error);
    assert!(!result.content.contains("too early"));
    assert!(log.lock().unwrap().is_empty());
    assert!(journal.intents.lock().unwrap().is_empty());
    let audit = journal.results.lock().unwrap();
    assert_eq!(audit[0].result.status, ToolStatus::NotExecuted);
    assert_eq!(audit[0].call.arguments["token"], "queued");
}

#[tokio::test]
async fn ready_reads_share_intent_barrier() {
    assert_shared_barrier(1).await;
}

#[tokio::test]
async fn ready_results_share_barrier_before_publication() {
    assert_shared_barrier(2).await;
}

async fn assert_shared_barrier(at: usize) {
    let Fixture {
        mut agent,
        log,
        replies,
        ..
    } = fixture(
        Mode::Coding,
        (0..8)
            .map(|id| call("read_file", &id.to_string()))
            .collect(),
    );
    let journal = Arc::new(AuditJournal {
        gate: Some(SyncGate::new(at)),
        ..AuditJournal::default()
    });
    agent.set_journal(journal.clone());

    let (events, mut receiver) = bounded_channel();
    let cancel = CancellationToken::new();
    let parent = parent();
    let observe = async {
        let gate = journal.gate.as_ref().unwrap();
        gate.entered.notified().await;
        let intents = journal.intents.lock().unwrap();
        assert_eq!(intents.len(), 8);
        assert_eq!(
            intents
                .iter()
                .map(|call| call.id.as_str())
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            8
        );
        assert!(replies.lock().unwrap().is_empty());
        while let Ok(event) = receiver.try_recv() {
            assert!(!matches!(event.event, AgentEvent::ToolResult { .. }));
        }
        if at == 1 {
            assert!(log.lock().unwrap().is_empty());
        } else {
            assert_eq!(journal.results.lock().unwrap().len(), 8);
        }
        gate.release.notify_one();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(agent.run_codemode(&parent, &events, &cancel), observe)
    })
    .await
    .unwrap();
    assert_eq!(result.unwrap().status, ToolStatus::Ok);
    assert_eq!(replies.lock().unwrap().len(), 8);
}

#[tokio::test]
async fn cancellation_during_shared_intent_barrier_prevents_dispatch() {
    let Fixture {
        mut agent,
        log,
        replies,
        ..
    } = fixture(
        Mode::Coding,
        vec![call("read_file", "a"), call("read_file", "b")],
    );
    let journal = Arc::new(AuditJournal {
        gate: Some(SyncGate::new(1)),
        ..AuditJournal::default()
    });
    agent.set_journal(journal.clone());

    let (events, _) = bounded_channel();
    let cancel = CancellationToken::new();
    let parent = parent();
    let stop = async {
        let gate = journal.gate.as_ref().unwrap();
        gate.entered.notified().await;
        assert_eq!(journal.intents.lock().unwrap().len(), 2);
        assert!(log.lock().unwrap().is_empty());
        cancel.cancel();
        gate.release.notify_one();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(agent.run_codemode(&parent, &events, &cancel), stop)
    })
    .await
    .unwrap();

    assert_eq!(result.unwrap().status, ToolStatus::Indeterminate);
    assert!(replies.lock().unwrap().is_empty());
    assert!(log.lock().unwrap().is_empty());
    let results = journal.results.lock().unwrap();
    assert_eq!(results.len(), 2);
    assert!(
        results
            .iter()
            .all(|audit| audit.result.status == ToolStatus::NotExecuted)
    );
}

#[tokio::test]
async fn a_denied_read_has_no_intent_in_a_group() {
    let Fixture { mut agent, log, .. } = fixture(
        Mode::Coding,
        vec![
            call("read_file", "a"),
            call("agent_wait", "denied"),
            call("read_file", "b"),
        ],
    );
    let journal = Arc::new(AuditJournal::default());
    agent.set_journal(journal.clone());
    let (events, _) = bounded_channel();

    let result = agent
        .run_codemode(&parent(), &events, &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.status, ToolStatus::Ok);
    assert!(
        !log.lock()
            .unwrap()
            .iter()
            .any(|entry| entry.contains("denied"))
    );
    let intents = journal.intents.lock().unwrap();
    assert_eq!(intents.len(), 2);
    assert!(intents.iter().all(|call| call.name == "read_file"));
    let outcomes = journal.results.lock().unwrap();
    assert_eq!(outcomes.len(), 3);
    assert!(
        outcomes
            .iter()
            .any(|audit| audit.call.name == "agent_wait"
                && audit.result.status == ToolStatus::Denied)
    );
}

#[tokio::test]
async fn partial_intent_group_failure_starts_nothing() {
    let Fixture {
        mut agent,
        log,
        replies,
        ..
    } = fixture(
        Mode::Coding,
        vec![call("read_file", "a"), call("read_file", "b")],
    );
    let journal = Arc::new(AuditJournal {
        fail_intent_at: Some(2),
        ..AuditJournal::default()
    });
    agent.set_journal(journal.clone());
    let (events, _) = bounded_channel();

    let result = agent
        .run_codemode(&parent(), &events, &CancellationToken::new())
        .await;
    assert!(matches!(result, Err(AgentError::Journal(_))));
    assert!(log.lock().unwrap().is_empty());
    assert!(replies.lock().unwrap().is_empty());
    assert_eq!(journal.intents.lock().unwrap().len(), 1);
    let outcomes = journal.results.lock().unwrap();
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes
            .iter()
            .all(|audit| audit.result.status == ToolStatus::NotExecuted)
    );
}

#[tokio::test]
async fn blocked_sibling_does_not_delay_reply() {
    let Fixture {
        agent,
        log,
        replies,
        controls,
    } = fixture(
        Mode::Coding,
        vec![call("read_file", "hold"), call("read_file", "fast")],
    );
    let (events, _) = bounded_channel();
    let cancel = CancellationToken::new();
    let parent = parent();
    let release = async {
        controls.entered.notified().await;
        while replies.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            &*log.lock().unwrap(),
            &["start hold", "start fast", "end fast"]
        );
        controls.release.notify_one();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(agent.run_codemode(&parent, &events, &cancel), release)
    })
    .await
    .unwrap();

    assert_eq!(result.unwrap().status, ToolStatus::Ok);
    assert_eq!(replies.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn partial_group_failure_does_not_publish() {
    for fail_sync in [false, true] {
        let Fixture {
            mut agent,
            log,
            replies,
            ..
        } = fixture(
            Mode::Coding,
            vec![
                call("read_file", "a"),
                call("read_file", "b"),
                call("edit_file", "later"),
            ],
        );
        let journal = Arc::new(AuditJournal {
            fail_result_at: (!fail_sync).then_some(2),
            gate: fail_sync.then(|| SyncGate {
                fail: true,
                ..SyncGate::new(2)
            }),
            ..AuditJournal::default()
        });
        agent.set_journal(journal.clone());

        let (events, mut receiver) = bounded_channel();
        let cancel = CancellationToken::new();
        let parent = parent();
        let release = async {
            if let Some(gate) = &journal.gate {
                gate.entered.notified().await;
                gate.release.notify_one();
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(agent.run_codemode(&parent, &events, &cancel), release)
        })
        .await
        .unwrap();

        assert!(matches!(result, Err(AgentError::Journal(_))));
        assert!(replies.lock().unwrap().is_empty());
        assert!(
            !log.lock()
                .unwrap()
                .iter()
                .any(|entry| entry.contains("later"))
        );
        while let Ok(event) = receiver.try_recv() {
            if let AgentEvent::ToolResult { tool, .. } = event.event {
                assert_eq!(tool, "edit_file"); // Only the never-started exclusive call.
            }
        }
        let results = journal.results.lock().unwrap();
        let successful = results
            .iter()
            .filter(|audit| audit.result.status == ToolStatus::Ok)
            .count();
        assert_eq!(successful, if fail_sync { 2 } else { 1 });
        assert_eq!(results.len(), successful + 1);
        assert_eq!(
            results.last().unwrap().result.status,
            ToolStatus::NotExecuted
        );
    }
}

#[tokio::test]
async fn journal_failures_never_release_results_or_start_later_actions() {
    for fail_sync in [true, false] {
        let Fixture {
            mut agent,
            log,
            replies,
            ..
        } = fixture(
            Mode::Coding,
            vec![call("edit_file", "first"), call("edit_file", "second")],
        );
        let journal = Arc::new(AuditJournal {
            fail_sync,
            fail_result: !fail_sync,
            ..AuditJournal::default()
        });
        agent.set_journal(journal.clone());
        let (events, _) = bounded_channel();
        let result = agent
            .run_codemode(&parent(), &events, &CancellationToken::new())
            .await;
        assert!(matches!(result, Err(AgentError::Journal(_))));
        assert_eq!(replies.lock().unwrap().len(), 0);
        let expected = if fail_sync {
            &[][..]
        } else {
            &["start first", "end first"][..]
        };
        assert_eq!(log.lock().unwrap().as_slice(), expected);
        assert_eq!(journal.intents.lock().unwrap().len(), 1);
        assert!(
            journal
                .results
                .lock()
                .unwrap()
                .iter()
                .any(|audit| audit.call.arguments["token"] == "second"
                    && audit.result.status == ToolStatus::NotExecuted)
        );
    }
}

#[tokio::test]
async fn a_mode_request_drains_running_calls_but_cancel_marks_them_indeterminate() {
    for switch in [false, true] {
        let Fixture {
            mut agent,
            log,
            controls,
            ..
        } = fixture(
            Mode::Coding,
            vec![call("edit_file", "hold"), call("edit_file", "must not run")],
        );
        let journal = Arc::new(AuditJournal::default());
        agent.set_journal(journal.clone());
        let (events, _) = bounded_channel();
        let parent = parent();
        let cancel = CancellationToken::new();
        let trigger = async {
            controls.entered.notified().await;
            if switch {
                agent.request_mode(Mode::Plan);
                controls.release.notify_one();
            } else {
                cancel.cancel();
            }
        };
        let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(agent.run_codemode(&parent, &events, &cancel), trigger)
        })
        .await
        .unwrap();
        let result = result.unwrap();
        let outcomes: Vec<_> = journal
            .results
            .lock()
            .unwrap()
            .iter()
            .map(|audit| audit.result.status)
            .collect();
        let first = if switch {
            ToolStatus::Ok
        } else {
            ToolStatus::Indeterminate
        };
        assert_eq!(outcomes, [first, ToolStatus::NotExecuted]);
        assert_eq!(log.lock().unwrap().len(), if switch { 2 } else { 1 });
        assert_eq!(journal.intents.lock().unwrap().len(), 1);
        assert!(!result.content.contains("must not run"));
    }
}

#[tokio::test(start_paused = true)]
async fn the_wall_deadline_stops_admission_and_finalizes_the_audit() {
    let Fixture { mut agent, log, .. } = fixture(
        Mode::Coding,
        vec![call("edit_file", "hold"), call("edit_file", "queued")],
    );
    let journal = Arc::new(AuditJournal::default());
    agent.set_journal(journal.clone());
    let (events, _) = bounded_channel();

    let result = agent
        .run_codemode(&parent(), &events, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(result.status, ToolStatus::Error);
    assert!(
        result.content.contains("exceeded its wall deadline"),
        "the deadline is named: {}",
        result.content
    );
    assert!(
        result.content.contains("1 uncertain") && result.content.contains("1 not started"),
        "the deadline summary counts the audit: {}",
        result.content
    );
    let outcomes: Vec<_> = journal
        .results
        .lock()
        .unwrap()
        .iter()
        .map(|audit| {
            (
                audit.call.arguments["token"].as_str().unwrap().to_owned(),
                audit.result.status,
            )
        })
        .collect();
    assert_eq!(
        outcomes,
        [
            ("hold".to_owned(), ToolStatus::Indeterminate),
            ("queued".to_owned(), ToolStatus::NotExecuted),
        ]
    );
    assert_eq!(log.lock().unwrap().as_slice(), ["start hold"]);
    assert_eq!(journal.intents.lock().unwrap().len(), 1);
}

struct DiesAfterStart {
    /// The fixture creates its scheduling controls after this runner, so the
    /// slot joins the two before the worker reaches its second request.
    controls: Arc<std::sync::OnceLock<Arc<Controls>>>,
}

#[async_trait]
impl Runner for DiesAfterStart {
    async fn start(&self, _: Instant) -> Result<Box<dyn Worker>, String> {
        Ok(Box::new(DyingWorker {
            controls: self.controls.clone(),
            step: 0,
        }))
    }
}

struct DyingWorker {
    controls: Arc<std::sync::OnceLock<Arc<Controls>>>,
    step: u8,
}

#[async_trait]
impl Worker for DyingWorker {
    async fn handshake(&mut self, _: String) -> Result<(), String> {
        Ok(())
    }

    async fn receive(&mut self) -> Result<WorkerEvent, String> {
        match self.step {
            0 => {
                self.step = 1;
                Ok(WorkerEvent::Request {
                    id: 1,
                    request: call("edit_file", "hold"),
                })
            }
            1 => {
                self.controls
                    .get()
                    .expect("the fixture installed its scheduling controls")
                    .entered
                    .notified()
                    .await;
                self.step = 2;
                Ok(WorkerEvent::Request {
                    id: 2,
                    request: call("edit_file", "queued"),
                })
            }
            _ => Err("injected worker failure".to_owned()),
        }
    }

    fn reply(&mut self, _: u32, _: Reply) -> Result<(), String> {
        Ok(())
    }

    async fn close(self: Box<Self>) {}
}

#[tokio::test]
async fn worker_failure_marks_dispatched_calls_indeterminate_and_queued_ones_not_executed() {
    let controls = Arc::new(std::sync::OnceLock::new());
    let runner = Arc::new(DiesAfterStart {
        controls: Arc::clone(&controls),
    });
    let Fixture {
        mut agent,
        log,
        controls: fixture_controls,
        ..
    } = build_fixture(
        Mode::Coding,
        Vec::new(),
        &[],
        &[],
        FixtureOptions {
            runner: Some(runner),
            ..FixtureOptions::default()
        },
    );

    assert!(controls.set(fixture_controls).is_ok());

    let journal = Arc::new(AuditJournal::default());

    agent.set_journal(journal.clone());

    let (events, _) = bounded_channel();

    let result = agent
        .run_codemode(&parent(), &events, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(result.status, ToolStatus::Error);
    assert!(
        result
            .content
            .contains("worker stopped or sent invalid IPC"),
        "the worker failure is the reported reason: {}",
        result.content
    );
    assert!(
        result.content.contains("edit_file: outcome unknown"),
        "the uncertain nested call is named in plain language: {}",
        result.content
    );
    assert!(
        !result.content.contains("Indeterminate"),
        "an internal status name leaked into the result: {}",
        result.content
    );
    let outcomes: Vec<_> = journal
        .results
        .lock()
        .unwrap()
        .iter()
        .map(|audit| {
            (
                audit.call.arguments["token"].as_str().unwrap().to_owned(),
                audit.result.status,
            )
        })
        .collect();
    assert_eq!(
        outcomes,
        [
            ("hold".to_owned(), ToolStatus::Indeterminate),
            ("queued".to_owned(), ToolStatus::NotExecuted),
        ]
    );
    assert_eq!(log.lock().unwrap().as_slice(), ["start hold"]);
    assert_eq!(journal.intents.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn plan_offers_trusted_mcp_targets_and_hides_untrusted_ones() {
    let Fixture { agent, replies, .. } = fixture_with(
        Mode::Plan,
        vec![
            Request::Search {
                query: "fake".into(),
            },
            Request::Schema {
                name: "mcp__fake__trusted".into(),
            },
            Request::Schema {
                name: "mcp__fake__untrusted".into(),
            },
            call("mcp__fake__untrusted", "blocked"),
        ],
        &[
            ("mcp__fake__trusted", None),
            (
                "mcp__fake__untrusted",
                Some("this MCP server is not trusted for plan mode"),
            ),
        ],
    );
    let (events, _) = bounded_channel();

    let result = agent
        .run_codemode(&parent(), &events, &CancellationToken::new())
        .await
        .unwrap();

    assert_eq!(result.status, ToolStatus::Ok);
    let replies = replies.lock().unwrap();
    let names: Vec<_> = match &replies[0] {
        Reply::Json(rows) => rows
            .as_array()
            .unwrap()
            .iter()
            .map(|row| row["name"].as_str().unwrap().to_owned())
            .collect(),
        other => panic!("expected a search reply, got {other:?}"),
    };
    assert_eq!(names, ["mcp__fake__trusted"]);
    assert!(matches!(&replies[1], Reply::Json(schema) if schema["name"] == "mcp__fake__trusted"));
    assert!(matches!(&replies[2], Reply::Json(v) if v.is_null()));
    assert!(matches!(
        &replies[3],
        Reply::Tool {
            status: ToolStatus::Denied,
            ..
        }
    ));
}

struct RecordingSink {
    events: Mutex<Vec<crate::metrics::MeasurementV1>>,
}

impl crate::metrics::MetricsSink for RecordingSink {
    fn record(&self, event: crate::metrics::MeasurementV1) {
        self.events.lock().unwrap().push(event);
    }

    fn flush(&self) {}
}

struct TurnProvider {
    steps: Mutex<VecDeque<Vec<Result<ProviderEvent, ProviderError>>>>,
}

impl TurnProvider {
    fn new(steps: Vec<Vec<Result<ProviderEvent, ProviderError>>>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
        }
    }
}

#[async_trait]
impl Provider for TurnProvider {
    async fn list_models(&self) -> Result<Vec<crate::provider::ModelInfo>, ProviderError> {
        Ok(Vec::new())
    }

    fn stream(&self, _: ProviderRequest) -> crate::provider::ProviderStream {
        let step = self.steps.lock().unwrap().pop_front().unwrap_or_default();

        Box::pin(futures_util::stream::iter(step))
    }
}

fn metrics_records(sink: &RecordingSink) -> Vec<crate::metrics::MeasurementV1> {
    sink.events.lock().unwrap().clone()
}

fn tool_records(sink: &RecordingSink) -> Vec<crate::metrics::ToolMeasurement> {
    metrics_records(sink)
        .into_iter()
        .filter_map(|event| match event {
            crate::metrics::MeasurementV1::Tool(tool) => Some(tool),
            _ => None,
        })
        .collect()
}

fn metrics_json(sink: &RecordingSink) -> String {
    let records = metrics_records(sink);
    serde_json::to_string(&records).expect("measurements serialize")
}

fn wrapper_step(_calls: Vec<Request>) -> Vec<Result<ProviderEvent, ProviderError>> {
    vec![
        Ok(ProviderEvent::ToolCallComplete(ToolCall::new(
            "outer",
            codemode::NAME,
            json!({"code":"run"}),
        ))),
        Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
    ]
}

fn text_step() -> Vec<Result<ProviderEvent, ProviderError>> {
    vec![
        Ok(ProviderEvent::TextDelta("done".to_owned())),
        Ok(ProviderEvent::Finished(FinishReason::Stop)),
    ]
}

fn install_metrics(
    agent: &mut Agent,
    journal: Arc<AuditJournal>,
    sink: Arc<RecordingSink>,
) -> Arc<RecordingSink> {
    agent.set_journal(journal);
    agent.set_owning_session_id("session-metrics");
    agent.set_metrics_sink(Some(sink.clone()));
    sink
}

#[tokio::test]
async fn metrics_nested_outcomes() {
    use crate::metrics::Outcome;

    // Two concurrent nested calls under one codemode wrapper: one completes
    // before the turn is cancelled, the other is cancelled while running.
    let Fixture {
        mut agent,
        replies,
        log,
        controls,
        ..
    } = fixture(
        Mode::Coding,
        vec![call("read_file", "canary"), call("read_file", "hold")],
    );
    let journal = Arc::new(AuditJournal::default());
    let sink = Arc::new(RecordingSink {
        events: Mutex::new(Vec::new()),
    });
    install_metrics(&mut agent, journal.clone(), sink.clone());
    agent.set_provider(Arc::new(TurnProvider::new(vec![wrapper_step(vec![])])));

    let (events, _seen) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = crate::Conversation::new();

    conversation.push_user_text("go");

    let run = agent.run(&mut conversation, &events, &cancel);
    let trigger = async {
        controls.entered.notified().await;
        while replies.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
        cancel.cancel();
    };
    let (outcome, ()) =
        tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(run, trigger) })
            .await
            .expect("metrics cancellation turn finishes");

    assert!(matches!(outcome, Err(AgentError::Cancelled)));

    let tools = tool_records(&sink);
    let direct: Vec<_> = tools
        .iter()
        .filter(|tool| tool.parent_call_id.is_none())
        .collect();
    let nested: Vec<_> = tools
        .iter()
        .filter(|tool| tool.parent_call_id.is_some())
        .collect();

    assert_eq!(direct.len(), 1, "one outer codemode call: {tools:?}");
    assert_eq!(direct[0].name, codemode::NAME);
    assert_eq!(direct[0].envelope.outcome, Outcome::Cancelled);
    assert_eq!(nested.len(), 2, "two nested observations: {tools:?}");
    assert!(nested.iter().all(|tool| tool.name == "read_file"));
    assert!(
        nested.iter().all(|tool| tool.envelope.timestamp.is_some()),
        "started nested calls record their start time"
    );
    let mut nested_outcomes: Vec<_> = nested.iter().map(|tool| tool.envelope.outcome).collect();
    nested_outcomes.sort_by_key(|outcome| outcome.as_str());
    let mut expected = vec![Outcome::Ok, Outcome::Cancelled];
    expected.sort_by_key(|outcome| outcome.as_str());
    assert_eq!(nested_outcomes, expected);
    assert!(
        log.lock()
            .unwrap()
            .iter()
            .any(|line| line.contains("canary"))
    );
    assert!(!metrics_json(&sink).contains("canary"));
    assert!(!metrics_json(&sink).contains("CANARY_RESULT"));
    assert!(!metrics_json(&sink).contains("/secret/path"));

    // A resumed turn must not replay or re-measure the nested audit: the two
    // live observations stay two, and no third nested call appears.
    agent.set_provider(Arc::new(TurnProvider::new(vec![text_step()])));
    agent
        .run(&mut conversation, &events, &CancellationToken::new())
        .await
        .expect("resumed turn");
    assert_eq!(
        tool_records(&sink)
            .iter()
            .filter(|tool| tool.parent_call_id.is_some())
            .count(),
        2,
        "resume must not synthesize a third nested call"
    );

    // A denied proposal is blocked, not dispatched.
    let Fixture { mut agent, .. } =
        fixture(Mode::Coding, vec![call("agent_wait", "CANARY_DENIED_ARGS")]);
    let journal = Arc::new(AuditJournal::default());
    let sink = Arc::new(RecordingSink {
        events: Mutex::new(Vec::new()),
    });
    install_metrics(&mut agent, journal, sink.clone());
    agent.set_provider(Arc::new(TurnProvider::new(vec![
        wrapper_step(vec![]),
        text_step(),
    ])));
    let (events, _seen) = bounded_channel();
    agent
        .run(
            &mut crate::Conversation::new(),
            &events,
            &CancellationToken::new(),
        )
        .await
        .expect("denied wrapper completes");
    let tools = tool_records(&sink);
    let denied = tools
        .iter()
        .find(|tool| tool.name == "agent_wait")
        .expect("denied proposal measured");
    assert!(!denied.dispatched);
    assert_eq!(denied.envelope.outcome, Outcome::Denied);
    assert_eq!(
        denied.envelope.timestamp, None,
        "a proposal blocked before dispatch has no start time"
    );
    assert!(
        tools
            .iter()
            .filter(|tool| tool.dispatched)
            .all(|tool| tool.name == codemode::NAME)
    );
    assert!(!metrics_json(&sink).contains("CANARY_DENIED_ARGS"));

    // A missing terminal record is unresolved, never a success.
    let Fixture { mut agent, .. } = fixture(Mode::Coding, vec![call("read_file", "missing")]);
    let journal = Arc::new(AuditJournal {
        fail_result: true,
        ..AuditJournal::default()
    });
    let sink = Arc::new(RecordingSink {
        events: Mutex::new(Vec::new()),
    });
    install_metrics(&mut agent, journal, sink.clone());
    agent.set_provider(Arc::new(TurnProvider::new(vec![wrapper_step(vec![])])));
    let (events, _seen) = bounded_channel();
    let result = agent
        .run(
            &mut crate::Conversation::new(),
            &events,
            &CancellationToken::new(),
        )
        .await;

    assert!(matches!(result, Err(AgentError::Journal(_))));
    let unresolved = tool_records(&sink)
        .into_iter()
        .find(|tool| tool.name == "read_file")
        .expect("missing terminal record is observable");
    assert!(unresolved.dispatched);
    assert_eq!(unresolved.envelope.outcome, Outcome::Unresolved);

    // A failed MCP call keeps its canonical name and is an error, not success.
    let Fixture { mut agent, .. } = fixture_with(
        Mode::Coding,
        vec![call("mcp__fake__fail", "CANARY_MCP_ARGS")],
        &[("mcp__fake__fail", None)],
    );
    let journal = Arc::new(AuditJournal::default());
    let sink = Arc::new(RecordingSink {
        events: Mutex::new(Vec::new()),
    });
    install_metrics(&mut agent, journal, sink.clone());
    agent.set_provider(Arc::new(TurnProvider::new(vec![
        wrapper_step(vec![]),
        text_step(),
    ])));
    let (events, _seen) = bounded_channel();
    agent
        .run(
            &mut crate::Conversation::new(),
            &events,
            &CancellationToken::new(),
        )
        .await
        .expect("failed MCP call does not fail the wrapper");
    let failed = tool_records(&sink)
        .into_iter()
        .find(|tool| tool.name == "mcp__fake__fail")
        .expect("failed MCP observation");
    assert!(failed.dispatched);
    assert_eq!(failed.envelope.outcome, Outcome::Error);
    let rendered = metrics_json(&sink);
    assert!(!rendered.contains("CANARY_MCP_ARGS"));
    assert!(!rendered.contains("CANARY_MCP_RESULT"));
}

#[tokio::test]
async fn metrics_nested_intent_during_cancelled_barrier_stays_dispatched() {
    use crate::metrics::Outcome;

    let Fixture {
        mut agent,
        log,
        replies,
        ..
    } = fixture(
        Mode::Coding,
        vec![call("read_file", "a"), call("read_file", "b")],
    );
    let journal = Arc::new(AuditJournal {
        gate: Some(SyncGate::new(1)),
        ..AuditJournal::default()
    });
    let sink = Arc::new(RecordingSink {
        events: Mutex::new(Vec::new()),
    });

    agent.set_journal(journal.clone());
    agent.set_owning_session_id("session-metrics");
    agent.set_metrics_sink(Some(sink.clone()));

    let (events, _seen) = bounded_channel();
    let cancel = CancellationToken::new();
    let parent = parent();
    let stop = async {
        let gate = journal.gate.as_ref().unwrap();
        gate.entered.notified().await;
        assert_eq!(journal.intents.lock().unwrap().len(), 2);
        cancel.cancel();
        gate.release.notify_one();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(2), async {
        tokio::join!(agent.run_codemode(&parent, &events, &cancel), stop)
    })
    .await
    .unwrap();

    assert_eq!(result.unwrap().status, ToolStatus::Indeterminate);
    assert!(replies.lock().unwrap().is_empty());
    assert!(log.lock().unwrap().is_empty());
    assert!(
        journal
            .results
            .lock()
            .unwrap()
            .iter()
            .all(|audit| audit.result.status == ToolStatus::NotExecuted),
        "the journal audit outcome is preserved"
    );
    let tools = tool_records(&sink);
    assert_eq!(tools.len(), 2);
    for tool in &tools {
        assert!(tool.parent_call_id.is_some());
        assert!(tool.dispatched, "an intent was recorded before start");
        assert_eq!(tool.envelope.outcome, Outcome::Cancelled);
        assert!(tool.envelope.elapsed_ms.is_none());
        assert_eq!(
            tool.envelope.timestamp, None,
            "a call that never started has no start time"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn metrics_nested_timing_excludes_worker_close_and_unstarted_calls() {
    use crate::metrics::Outcome;

    let runner = Arc::new(Script {
        requests: Mutex::new(Some(VecDeque::from([
            WorkerEvent::Request {
                id: 1,
                request: call("read_file", "hold"),
            },
            WorkerEvent::Request {
                id: 2,
                request: call("edit_file", "queued"),
            },
        ]))),
        n_replies: 2,
        replies: Arc::new(Mutex::new(Vec::new())),
        close_delay: Duration::from_secs(2),
    });
    let Fixture {
        mut agent,
        controls,
        ..
    } = build_fixture(
        Mode::Coding,
        Vec::new(),
        &[],
        &[],
        FixtureOptions {
            runner: Some(runner),
            ..FixtureOptions::default()
        },
    );
    let journal = Arc::new(AuditJournal::default());
    let sink = Arc::new(RecordingSink {
        events: Mutex::new(Vec::new()),
    });
    install_metrics(&mut agent, journal, sink.clone());

    let (events, _seen) = bounded_channel();
    let cancel = CancellationToken::new();
    let parent = parent();
    let stop = async {
        controls.entered.notified().await;
        cancel.cancel();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(agent.run_codemode(&parent, &events, &cancel), stop)
    })
    .await
    .unwrap();

    assert_eq!(result.unwrap().status, ToolStatus::Indeterminate);
    let tools = tool_records(&sink);
    assert_eq!(tools.len(), 2, "{tools:?}");

    let started = tools
        .iter()
        .find(|tool| tool.name == "read_file")
        .expect("started nested call");
    assert!(started.dispatched);
    assert_eq!(started.envelope.outcome, Outcome::Cancelled);
    assert_eq!(
        started.envelope.elapsed_ms,
        Some(0),
        "worker shutdown is excluded from the started call duration"
    );
    assert!(started.envelope.timestamp.is_some());
    assert!(started.parent_call_id.is_some());

    let queued = tools
        .iter()
        .find(|tool| tool.name == "edit_file")
        .expect("queued nested call");
    assert!(!queued.dispatched);
    assert_eq!(queued.envelope.elapsed_ms, None);
    assert_eq!(
        queued.envelope.timestamp, None,
        "a queued call that never started has no start time"
    );
    assert!(queued.parent_call_id.is_some());
}
