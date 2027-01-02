use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use dx_core::content::Content;
use dx_core::error::{AgentError, ProviderError};
use dx_core::event::{AgentEvent, BoundedEvent, BoundedEventSink, EventEmitter};
use dx_core::message::Conversation;
use dx_core::notice::{Notice, ProcessNotice};
use dx_core::policy::{Mode, Policy};
use dx_core::provider::{
    FinishReason, ModelInfo, Provider, ProviderEvent, ProviderRequest, ProviderStream,
    ReasoningEffort,
};
use dx_core::subagent::AgentId;
use dx_core::tool::{
    Availability, Tool, ToolCall, ToolContext, ToolEffect, ToolError, ToolOutput, ToolRegistry,
    ToolSpec, ToolStatus,
};
use dx_core::{
    Agent, AgentConfig, AgentModelProfile, COMPACTION_RESERVE_TOKENS, Continuation,
    TurnFinishReason, estimate_projected, estimate_tokens,
};
use serde_json::json;
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

// ---------------------------------------------------------------------------
// Scripted provider
// ---------------------------------------------------------------------------

type Step = Vec<Result<ProviderEvent, ProviderError>>;

#[path = "support/tool_search.rs"]
mod tool_search;

#[derive(Default)]
struct ScriptedProvider {
    steps: std::sync::Mutex<VecDeque<Step>>,
    requests: Arc<std::sync::Mutex<Vec<ProviderRequest>>>,
}

impl ScriptedProvider {
    fn new(steps: Vec<Step>) -> Self {
        Self {
            steps: std::sync::Mutex::new(steps.into()),
            requests: Arc::new(std::sync::Mutex::new(Vec::new())),
        }
    }

    fn requests(&self) -> Arc<std::sync::Mutex<Vec<ProviderRequest>>> {
        Arc::clone(&self.requests)
    }

    fn text_step(text: &str) -> Step {
        vec![
            Ok(ProviderEvent::TextDelta(text.to_owned())),
            Ok(ProviderEvent::Finished(FinishReason::Stop)),
        ]
    }

    fn tool_step(calls: Vec<ToolCall>) -> Step {
        let mut step = calls
            .into_iter()
            .map(|call| Ok(ProviderEvent::ToolCallComplete(call)))
            .collect::<Vec<_>>();

        step.push(Ok(ProviderEvent::Finished(FinishReason::ToolCalls)));
        step
    }
}

#[async_trait]
impl Provider for ScriptedProvider {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(Vec::new())
    }

    fn stream(&self, request: ProviderRequest) -> ProviderStream {
        self.requests.lock().expect("request log").push(request);

        let step = self
            .steps
            .lock()
            .expect("script lock")
            .pop_front()
            .unwrap_or_default();

        Box::pin(futures_util::stream::iter(step))
    }
}

// ---------------------------------------------------------------------------
// Counting tool
// ---------------------------------------------------------------------------

struct CountingTool {
    name: &'static str,
    effect: ToolEffect,
    calls: Arc<AtomicUsize>,
    delay: Duration,
    fail: bool,
}

impl CountingTool {
    fn new(name: &'static str, effect: ToolEffect, calls: Arc<AtomicUsize>) -> Self {
        Self {
            name,
            effect,
            calls,
            delay: Duration::ZERO,
            fail: false,
        }
    }

    fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }

    fn failing(mut self) -> Self {
        self.fail = true;
        self
    }
}

#[async_trait]
impl Tool for CountingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.to_owned(),
            description: "counts invocations".to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        self.effect
    }

    async fn execute(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        if self.name == "present_plan" && !call.arguments["plan"].is_string() {
            return Err(ToolError::InvalidArguments("missing plan".into()));
        }
        self.calls.fetch_add(1, Ordering::SeqCst);

        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }

        if self.fail {
            return Err(ToolError::Failed("tool exploded".to_owned()));
        }

        Ok(ToolOutput::text("tool ran"))
    }
}

/// A tool whose generic plan-mode message would mislead, so it explains itself.
struct ExplainingTool {
    effect: ToolEffect,
    reason: Option<&'static str>,
}

#[async_trait]
impl Tool for ExplainingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "explaining".to_owned(),
            description: "explains its denial".to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        self.effect
    }

    fn denial_reason(&self) -> Option<String> {
        self.reason.map(str::to_owned)
    }

    async fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("ran"))
    }
}

/// A process tool whose arguments plan mode refuses, and which counts runs.
struct ArgumentGatedTool {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for ArgumentGatedTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "gated".to_owned(),
            description: "refuses a background call while planning".to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::Process
    }

    fn plan_mode_denial(&self, call: &ToolCall) -> Option<String> {
        call.arguments["background"]
            .as_bool()
            .filter(|background| *background)
            .map(|_| "background managed processes are not available in plan mode".to_owned())
    }

    async fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);

        Ok(ToolOutput::text("ran"))
    }
}

/// A tool the registry offers only while a shared switch is on.
struct ToggledTool {
    available: Arc<AtomicBool>,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for ToggledTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "toggle".to_owned(),
            description: "Toggle the shared switch. The second sentence is never guidance."
                .to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        if self.available.load(Ordering::SeqCst) {
            Availability::Offered
        } else {
            Availability::Unavailable("the switch is off".to_owned())
        }
    }

    async fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);

        Ok(ToolOutput::text("toggled"))
    }
}

/// Returns more output than the context allows, so the agent boundary must
/// bound it.
struct HugeOutputTool;

#[async_trait]
impl Tool for HugeOutputTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "huge".to_owned(),
            description: "returns a huge result".to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text("é".repeat(1_000_000)))
    }
}

/// Fails with a huge error message, which must also be bounded.
struct HugeErrorTool;

#[async_trait]
impl Tool for HugeErrorTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "huge-error".to_owned(),
            description: "fails with a huge message".to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        Err(ToolError::Failed("x".repeat(2_000_000)))
    }
}

/// Turns the switch `ToggledTool` reads, so one step can change the next
/// request's tool list.
struct FlipTool {
    available: Arc<AtomicBool>,
}

#[async_trait]
impl Tool for FlipTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "flip".to_owned(),
            description: "turn the switch on".to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.available.store(true, Ordering::SeqCst);

        Ok(ToolOutput::text("flipped"))
    }
}

/// Reports two display-only chunks before returning its real output.
struct ProgressTool(&'static str, &'static str);

#[async_trait]
impl Tool for ProgressTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "noisy".to_owned(),
            description: "streams progress".to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, _call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        ctx.report_progress(self.0.as_bytes()).await;
        ctx.report_progress(self.1.as_bytes()).await;

        Ok(ToolOutput::text("final output"))
    }
}

/// Records the spawn settings each dispatch carried, so a switch is observable
/// to the tool that would start a child agent.
struct SpawnRecordingTool {
    snapshots: Arc<Mutex<Vec<SpawnSnapshot>>>,
}

/// What `ToolContext::spawn` held on one dispatch.
type SpawnSnapshot = (
    String,
    Option<u64>,
    Option<u32>,
    ReasoningEffort,
    Option<bool>,
    Option<bool>,
);

#[async_trait]
impl Tool for SpawnRecordingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "record-spawn".to_owned(),
            description: "records the spawn context".to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, _call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.snapshots.lock().expect("spawn log").push((
            ctx.spawn.model.clone(),
            ctx.spawn.context_limit,
            ctx.spawn.max_output_tokens,
            ctx.spawn.reasoning_effort,
            ctx.spawn.supports_images,
            ctx.spawn.supports_reasoning,
        ));

        Ok(ToolOutput::text("recorded"))
    }
}

#[tokio::test]
async fn a_model_specific_reasoning_profile_drives_the_request() {
    use dx_core::provider::ReasoningProfile;

    let provider = Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_step(
        "done",
    )]));
    let requests = provider.requests();
    let (emitter, _events) = bounded_channel();
    let mut agent = Agent::new(
        provider,
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        AgentConfig::new("test/model", "system"),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );
    // Only low and high exist here, and high maps to a provider-specific value.
    let profile = ReasoningProfile::from_support(Some(true))
        .with_mapped(ReasoningEffort::Minimal, None)
        .with_mapped(ReasoningEffort::Medium, None)
        .with_mapped(
            ReasoningEffort::High,
            Some("high-provider-value".to_owned()),
        );

    agent.set_reasoning_profile(profile);
    agent.set_reasoning_effort(ReasoningEffort::Medium);

    let mut conversation = Conversation::new();
    conversation.push_user_text("go");

    agent
        .run(&mut conversation, &emitter, &CancellationToken::new())
        .await
        .expect("turn");

    let requests = requests.lock().expect("requests");
    let request = requests.first().expect("request");

    // Medium is unsupported, so it clamps up to high and sends the mapped value.
    assert_eq!(request.reasoning, ReasoningEffort::High);
    assert_eq!(
        request.reasoning_value.as_deref(),
        Some("high-provider-value")
    );
}

#[tokio::test]
async fn builder_applies_initial_wiring_to_the_first_turn() {
    use dx_core::provider::ReasoningProfile;

    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("answer")]);
    let requests = provider.requests();
    let journal = Arc::new(FailingJournal::default());
    // Only low and high exist here, and high maps to a provider-specific value.
    let profile = ReasoningProfile::from_support(Some(true))
        .with_mapped(ReasoningEffort::Minimal, None)
        .with_mapped(ReasoningEffort::Medium, None)
        .with_mapped(
            ReasoningEffort::High,
            Some("high-provider-value".to_owned()),
        );

    let agent = Agent::builder(
        Arc::new(provider),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        AgentConfig::new("test/model", "system"),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    )
    .journal(Some(Arc::clone(&journal) as Arc<dyn dx_core::AgentJournal>))
    .projection(Some(dx_core::Projection {
        checkpoint: None,
        summary: "earlier turns".to_owned(),
        covered_messages: 1,
    }))
    .reasoning(ReasoningEffort::Medium, profile)
    .build();

    // The startup clamp reaches the live agent, not only the request path.
    assert_eq!(agent.reasoning_effort(), ReasoningEffort::High);

    let mut conversation = Conversation::new();

    conversation.push_user_text("covered prompt");
    conversation.push_user_text("kept prompt");

    let (emitter, _events) = bounded_channel();

    agent
        .run(&mut conversation, &emitter, &CancellationToken::new())
        .await
        .expect("turn runs");

    {
        let attempts = journal.attempts.lock().expect("attempt log");

        assert_eq!(attempts.len(), 1, "{attempts:?}");
        assert_eq!(attempts[0].model, "test/model");

        let sent = requests.lock().expect("request log");
        let sent_texts: Vec<_> = sent[0]
            .messages
            .iter()
            .map(dx_core::Message::text)
            .collect();

        assert_eq!(sent[0].reasoning, ReasoningEffort::High);
        assert_eq!(
            sent[0].reasoning_value.as_deref(),
            Some("high-provider-value")
        );
        assert!(
            sent[0]
                .system
                .ends_with("[earlier conversation summary]\nearlier turns")
        );
        assert_eq!(sent_texts, ["kept prompt"]);
    }

    let default_provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("answer")]);
    let default_requests = default_provider.requests();
    let agent = Agent::builder(
        Arc::new(default_provider),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        AgentConfig::new("test/model", "system"),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    )
    .build();
    let mut conversation = Conversation::new();

    conversation.push_user_text("covered prompt");
    conversation.push_user_text("kept prompt");

    let (emitter, _events) = bounded_channel();

    agent
        .run(&mut conversation, &emitter, &CancellationToken::new())
        .await
        .expect("turn runs");

    let sent = default_requests.lock().expect("request log");
    let sent_texts: Vec<_> = sent[0]
        .messages
        .iter()
        .map(dx_core::Message::text)
        .collect();

    assert_eq!(sent[0].reasoning, ReasoningEffort::Default);
    assert_eq!(sent[0].reasoning_value, None);
    assert_eq!(sent_texts, ["covered prompt", "kept prompt"]);
    assert!(!sent[0].system.contains("[earlier conversation summary]"));
}

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Harness {
    agent: Agent,
    conversation: Conversation,
    events: mpsc::Receiver<BoundedEvent>,
    emitter: EventEmitter,
    cancel: CancellationToken,
}

fn bounded_channel() -> (EventEmitter, mpsc::Receiver<BoundedEvent>) {
    let (sink, receiver) = BoundedEventSink::new(256);

    (sink.emitter(CancellationToken::new()), receiver)
}

fn harness(provider: ScriptedProvider, tools: Vec<Box<dyn Tool>>) -> Harness {
    let (emitter, events) = bounded_channel();

    let mut registry = ToolRegistry::new();

    for tool in tools {
        registry.register_arc(Arc::from(tool));
    }

    let context = ToolContext::new("/tmp/project".into(), "/tmp/project".into());
    let config = AgentConfig::new("test/model", "you are a test agent");

    let agent = Agent::new(
        Arc::new(provider),
        Arc::new(registry),
        Policy::new(Mode::Coding),
        config,
        context,
    );

    Harness {
        agent,
        conversation: Conversation::new(),
        events,
        emitter,
        cancel: CancellationToken::new(),
    }
}

impl Harness {
    async fn run(&mut self) -> Result<dx_core::TurnOutcome, AgentError> {
        self.agent
            .run(&mut self.conversation, &self.emitter, &self.cancel)
            .await
    }

    fn drain(&mut self) -> Vec<AgentEvent> {
        let mut collected = Vec::new();

        while let Ok(event) = self.events.try_recv() {
            collected.push(event.event);
        }

        collected
    }

    fn tool_results(&self) -> Vec<(String, ToolStatus, String)> {
        self.conversation
            .messages()
            .iter()
            .flat_map(|message| message.results())
            .map(|result| {
                (
                    result.call_id.as_str().to_owned(),
                    result.status,
                    result.content.clone(),
                )
            })
            .collect()
    }
}

fn call(id: &str, name: &str) -> ToolCall {
    ToolCall::new(id, name, json!({ "path": "src/main.rs" }))
}

fn bash_call(id: &str, command: &str) -> ToolCall {
    ToolCall::new(id, "bash", json!({ "command": command }))
}

fn request_tool_names(request: &ProviderRequest) -> Vec<&str> {
    request
        .tools
        .iter()
        .map(|spec| spec.name.as_str())
        .collect()
}

/// A config whose conditional-tool guidance names `toggle`.
fn config_with_toggle_guidance() -> AgentConfig {
    let mut config = AgentConfig::new("test/model", "you are a test agent");

    config.conditional_guidance = Arc::new(BTreeMap::from([(
        "toggle".to_owned(),
        "Toggle the switch, then report it".to_owned(),
    )]));

    config
}

// ---------------------------------------------------------------------------
// Agent loop behavior
// ---------------------------------------------------------------------------

#[tokio::test]
async fn a_stream_ending_without_a_finish_reason_is_an_error() {
    let mut harness = harness(
        ScriptedProvider::new(vec![vec![Ok(ProviderEvent::TextDelta(
            "partial answer".to_owned(),
        ))]]),
        Vec::new(),
    );

    let error = harness
        .run()
        .await
        .expect_err("an incomplete stream must not look successful");

    assert!(
        matches!(
            error,
            AgentError::Provider(ProviderError::IncompleteStream(_))
        ),
        "{error}"
    );

    let events = harness.drain();

    assert!(
        !events.contains(&AgentEvent::TurnFinished {
            turn: 1,
            reason: TurnFinishReason::Stop
        }),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_conditional_tool_joins_the_next_request_after_it_became_available() {
    let available = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::tool_step(vec![call("c1", "flip")]),
        ScriptedProvider::text_step("done"),
    ]);
    let requests = provider.requests();
    let (emitter, _events) = bounded_channel();
    let mut registry = ToolRegistry::new();

    registry.register(FlipTool {
        available: Arc::clone(&available),
    });
    registry.register(ToggledTool {
        available: Arc::clone(&available),
        calls: Arc::clone(&calls),
    });

    let agent = Agent::new(
        Arc::new(provider),
        Arc::new(registry),
        Policy::new(Mode::Coding),
        config_with_toggle_guidance(),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );
    let mut conversation = Conversation::new();

    conversation.push_user_text("go");
    agent
        .run(&mut conversation, &emitter, &CancellationToken::new())
        .await
        .expect("turn");

    let requests = requests.lock().expect("requests");

    assert_eq!(requests.len(), 2, "one request per step");

    let first = request_tool_names(&requests[0]);

    assert!(!first.contains(&"toggle"), "{first:?}");
    assert_eq!(requests[0].system, "you are a test agent");

    let second = request_tool_names(&requests[1]);

    assert!(second.contains(&"toggle"), "{second:?}");
    assert_eq!(
        requests[1].system,
        "you are a test agent\n\n<conditional_tools>\nThese tools are available right now:\n\
         - `toggle`: Toggle the switch, then report it\n</conditional_tools>"
    );
}

#[tokio::test]
async fn a_conditional_tool_without_configured_guidance_uses_its_description() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("done")]);
    let requests = provider.requests();
    let (emitter, _events) = bounded_channel();
    let mut registry = ToolRegistry::new();

    registry.register(ToggledTool {
        available: Arc::new(AtomicBool::new(true)),
        calls: Arc::new(AtomicUsize::new(0)),
    });

    let agent = Agent::new(
        Arc::new(provider),
        Arc::new(registry),
        Policy::new(Mode::Coding),
        AgentConfig::new("test/model", "you are a test agent"),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );
    let mut conversation = Conversation::new();

    conversation.push_user_text("go");
    agent
        .run(&mut conversation, &emitter, &CancellationToken::new())
        .await
        .expect("turn");

    let requests = requests.lock().expect("requests");

    assert_eq!(
        requests[0].system,
        "you are a test agent\n\n<conditional_tools>\nThese tools are available right now:\n\
         - `toggle`: Toggle the shared switch.\n</conditional_tools>"
    );
}

#[tokio::test]
async fn a_call_to_an_unavailable_conditional_tool_is_denied_without_running_it() {
    let available = Arc::new(AtomicBool::new(false));
    let calls = Arc::new(AtomicUsize::new(0));
    let mut harness = harness(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("c1", "toggle")]),
            ScriptedProvider::text_step("done"),
        ]),
        vec![Box::new(ToggledTool {
            available: Arc::clone(&available),
            calls: Arc::clone(&calls),
        })],
    );

    harness.conversation.push_user_text("go");
    harness.run().await.expect("turn");

    let results = harness.tool_results();

    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].0, "c1");
    assert_eq!(results[0].1, ToolStatus::Denied);
    assert_eq!(
        results[0].2,
        "`toggle` is not available now (the switch is off)"
    );
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "a tool that is not offered must never execute"
    );
}

#[tokio::test]
async fn a_static_tool_request_carries_no_conditional_section() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("done")]);
    let requests = provider.requests();
    let (emitter, _events) = bounded_channel();
    let mut registry = ToolRegistry::new();

    registry.register(CountingTool::new(
        "static",
        ToolEffect::ReadOnly,
        Arc::new(AtomicUsize::new(0)),
    ));

    let agent = Agent::new(
        Arc::new(provider),
        Arc::new(registry),
        Policy::new(Mode::Coding),
        AgentConfig::new("test/model", "you are a test agent"),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );
    let mut conversation = Conversation::new();

    conversation.push_user_text("go");
    agent
        .run(&mut conversation, &emitter, &CancellationToken::new())
        .await
        .expect("turn");

    let requests = requests.lock().expect("requests");
    let request = requests.first().expect("request");

    assert_eq!(request_tool_names(request), vec!["static"]);
    assert_eq!(request.system, "you are a test agent");
}

#[tokio::test]
async fn reasoning_is_forwarded_before_text_and_never_enters_the_conversation() {
    let mut harness = harness(
        ScriptedProvider::new(vec![vec![
            Ok(ProviderEvent::ReasoningDelta("private thoughts".to_owned())),
            Ok(ProviderEvent::TextDelta("public answer".to_owned())),
            Ok(ProviderEvent::Finished(FinishReason::Stop)),
        ]]),
        Vec::new(),
    );

    harness.run().await.expect("turn");

    let events = harness.drain();
    let reasoning = events
        .iter()
        .position(|event| matches!(event, AgentEvent::ReasoningDelta { .. }))
        .expect("reasoning event");
    let text = events
        .iter()
        .position(|event| matches!(event, AgentEvent::TextDelta { .. }))
        .expect("text event");

    assert!(reasoning < text, "{events:?}");
    assert!(
        harness
            .conversation
            .messages()
            .iter()
            .all(|message| !message.text().contains("private thoughts")),
        "{:?}",
        harness.conversation.messages()
    );
    assert!(
        harness
            .conversation
            .messages()
            .iter()
            .any(|message| message.text().contains("public answer"))
    );
}

#[tokio::test]
async fn reasoning_is_journaled_display_only_and_never_enters_the_conversation() {
    let mut harness = harness(
        ScriptedProvider::new(vec![vec![
            Ok(ProviderEvent::ReasoningDelta("first ".to_owned())),
            Ok(ProviderEvent::ReasoningDelta("second".to_owned())),
            Ok(ProviderEvent::TextDelta("public answer".to_owned())),
            Ok(ProviderEvent::Finished(FinishReason::Stop)),
        ]]),
        Vec::new(),
    );
    let journal = Arc::new(FailingJournal::default());

    harness
        .agent
        .set_journal(Arc::clone(&journal) as Arc<dyn dx_core::AgentJournal>);
    harness.run().await.expect("turn");

    assert_eq!(
        journal.reasoning.lock().unwrap().as_slice(),
        ["first second"],
        "every reasoning chunk must be journaled verbatim"
    );
    assert!(!journal.messages.lock().unwrap().is_empty());
    assert!(
        harness
            .conversation
            .messages()
            .iter()
            .all(|message| !message.text().contains("first") && !message.text().contains("second")),
        "reasoning entered the conversation: {:?}",
        harness.conversation.messages()
    );
    assert!(
        harness
            .conversation
            .messages()
            .iter()
            .any(|message| message.text() == "public answer")
    );
}

#[tokio::test]
async fn reasoning_effort_is_stamped_on_every_request() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("answer")]);
    let requests = provider.requests();
    let mut harness = harness(provider, Vec::new());

    harness
        .agent
        .set_reasoning_effort(dx_core::provider::ReasoningEffort::High);
    harness.run().await.expect("turn");

    let requests = requests.lock().expect("request log");

    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0].reasoning,
        dx_core::provider::ReasoningEffort::High
    );
}

#[tokio::test]
async fn parallel_tool_call_support_is_stamped_on_every_request() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("answer")]);
    let requests = provider.requests();
    let mut harness = harness(provider, Vec::new());

    harness.agent.set_model_profile(AgentModelProfile {
        model: "vendor/model".to_owned(),
        context_limit: Some(128_000),
        max_output_tokens: Some(4_096),
        compaction_threshold_percent: None,
        supports_images: None,
        supports_reasoning: None,
        supports_parallel_tool_calls: Some(true),
    });
    harness.run().await.expect("turn");

    let requests = requests.lock().expect("request log");

    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].supports_parallel_tool_calls, Some(true));
}

#[test]
fn an_unsupported_model_resets_reasoning_with_a_warning() {
    let provider = ScriptedProvider::new(Vec::new());
    let mut harness = harness(provider, Vec::new());

    harness
        .agent
        .set_reasoning_effort(dx_core::provider::ReasoningEffort::Medium);

    let warning = harness
        .agent
        .set_model_profile(AgentModelProfile {
            model: "test/model".to_owned(),
            context_limit: Some(8_000),
            max_output_tokens: Some(1_000),
            compaction_threshold_percent: None,
            supports_images: Some(true),
            supports_reasoning: Some(false),
            supports_parallel_tool_calls: None,
        })
        .expect("warning");

    assert!(
        warning.contains("does not advertise reasoning"),
        "{warning}"
    );
    assert_eq!(
        harness.agent.reasoning_effort(),
        dx_core::provider::ReasoningEffort::Default
    );

    harness
        .agent
        .set_reasoning_effort(dx_core::provider::ReasoningEffort::Low);

    assert!(
        harness
            .agent
            .set_model_profile(AgentModelProfile {
                model: "test/model".to_owned(),
                context_limit: Some(8_000),
                max_output_tokens: Some(1_000),
                compaction_threshold_percent: None,
                supports_images: Some(true),
                supports_reasoning: Some(true),
                supports_parallel_tool_calls: None,
            })
            .is_none()
    );
    assert_eq!(
        harness.agent.reasoning_effort(),
        dx_core::provider::ReasoningEffort::Low
    );
}

#[tokio::test]
async fn text_only_turn_finishes_without_tools() {
    let mut harness = harness(
        ScriptedProvider::new(vec![
            ScriptedProvider::text_step("hello "),
            ScriptedProvider::text_step("world"),
        ]),
        Vec::new(),
    );

    let outcome = harness.run().await.expect("turn succeeds");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(outcome.steps, 1);
    assert_eq!(harness.conversation.messages().len(), 1);
    assert_eq!(harness.conversation.messages()[0].text(), "hello ");

    let events = harness.drain();

    assert!(events.contains(&AgentEvent::TextCompleted {
        text: "hello ".to_owned()
    }));
    assert!(events.contains(&AgentEvent::TurnFinished {
        turn: 1,
        reason: TurnFinishReason::Stop
    }));
}

#[tokio::test]
async fn fabricated_tool_markup_in_a_text_only_reply_is_reported_as_a_warning() {
    let reply = "<tool_result name=\"ask_user_question\">\n</tool_result>";
    let mut harness = harness(
        ScriptedProvider::new(vec![ScriptedProvider::text_step(reply)]),
        Vec::new(),
    );

    let outcome = harness.run().await.expect("turn succeeds");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);

    let events = harness.drain();

    assert!(
        events.contains(&AgentEvent::Warning {
            message: "the model wrote a `<tool_result>` block as text instead of calling a tool; \
                      nothing was dispatched"
                .to_owned(),
        }),
        "{events:?}"
    );
    assert_eq!(harness.conversation.messages().len(), 1);
    assert_eq!(harness.conversation.messages()[0].text(), reply);
    assert!(harness.tool_results().is_empty());
    assert!(events.contains(&AgentEvent::TurnFinished {
        turn: 1,
        reason: TurnFinishReason::Stop,
    }));
}

#[tokio::test]
async fn a_tool_result_mentioned_inside_an_answer_is_not_a_fabrication() {
    let mut harness = harness(
        ScriptedProvider::new(vec![ScriptedProvider::text_step(
            "The model may write <tool_result> markup by mistake.",
        )]),
        Vec::new(),
    );

    harness.run().await.expect("turn succeeds");

    let events = harness.drain();

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Warning { .. })),
        "{events:?}"
    );
}

#[tokio::test]
async fn mutating_tool_inside_the_project_runs_without_prompting() {
    let calls = Arc::new(AtomicUsize::new(0));

    let mut harness = harness(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("call-1", "edit")]),
            ScriptedProvider::text_step("done"),
        ]),
        vec![Box::new(CountingTool::new(
            "edit",
            ToolEffect::Mutating,
            Arc::clone(&calls),
        ))],
    );

    let outcome = harness.run().await.expect("turn succeeds");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(outcome.steps, 2);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    assert_eq!(harness.tool_results()[0].1, ToolStatus::Ok);
}

#[tokio::test]
async fn coding_mode_runs_a_dangerous_shell_command_without_prompting() {
    let calls = Arc::new(AtomicUsize::new(0));

    let mut harness = harness(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![bash_call("call-1", "rm -rf /tmp/outside")]),
            ScriptedProvider::text_step("done"),
        ]),
        vec![Box::new(CountingTool::new(
            "bash",
            ToolEffect::Process,
            Arc::clone(&calls),
        ))],
    );

    harness.run().await.expect("turn succeeds");

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(harness.tool_results()[0].1, ToolStatus::Ok);
}

#[tokio::test]
async fn plan_mode_denies_mutation_without_dispatch_and_continues() {
    let calls = Arc::new(AtomicUsize::new(0));
    let agent = agent_with(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("call-1", "edit")]),
            ScriptedProvider::text_step("the plan is ready"),
        ]),
        vec![Box::new(CountingTool::new(
            "edit",
            ToolEffect::Mutating,
            Arc::clone(&calls),
        ))],
        Mode::Plan,
    );
    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("turn succeeds");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    let results = conversation
        .messages()
        .iter()
        .flat_map(dx_core::Message::results)
        .collect::<Vec<_>>();

    assert_eq!(results[0].status, ToolStatus::Denied);
    assert!(
        results[0].content.contains("plan mode"),
        "{}",
        results[0].content
    );
}

#[tokio::test]
async fn read_only_tools_run_without_prompting() {
    let calls = Arc::new(AtomicUsize::new(0));

    let mut harness = harness(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("call-1", "read_file")]),
            ScriptedProvider::text_step("done"),
        ]),
        vec![Box::new(CountingTool::new(
            "read_file",
            ToolEffect::ReadOnly,
            Arc::clone(&calls),
        ))],
    );

    harness.run().await.expect("turn succeeds");

    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn unknown_tool_is_denied_without_dispatch() {
    let mut harness = harness(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("call-1", "does_not_exist")]),
            ScriptedProvider::text_step("ok"),
        ]),
        Vec::new(),
    );

    harness.run().await.expect("turn succeeds");

    let results = harness.tool_results();

    assert_eq!(results[0].1, ToolStatus::Denied);
    assert!(results[0].2.contains("unknown tool"));
}

#[tokio::test]
async fn failing_tool_reports_an_error_result_and_keeps_the_turn_alive() {
    let calls = Arc::new(AtomicUsize::new(0));

    let mut harness = harness(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("call-1", "shell")]),
            ScriptedProvider::text_step("recovered"),
        ]),
        vec![Box::new(
            CountingTool::new("shell", ToolEffect::Process, Arc::clone(&calls)).failing(),
        )],
    );

    let outcome = harness.run().await.expect("turn succeeds");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(harness.tool_results()[0].1, ToolStatus::Error);
    assert_eq!(
        harness.conversation.messages().last().unwrap().text(),
        "recovered"
    );
}

/// Run one tool call in plan mode and return the recorded denial.
async fn plan_mode_denial(tool: Box<dyn Tool>) -> (ToolStatus, String) {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::tool_step(vec![call("call-1", "explaining")]),
        ScriptedProvider::text_step("understood"),
    ]);
    let agent = agent_with(provider, vec![tool], Mode::Plan);
    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("the turn succeeds");

    let result = conversation
        .messages()
        .iter()
        .flat_map(dx_core::Message::results)
        .next()
        .expect("one result");

    (result.status, result.content.clone())
}

#[tokio::test]
async fn a_tool_specific_denial_reason_replaces_the_generic_one() {
    let (status, content) = plan_mode_denial(Box::new(ExplainingTool {
        effect: ToolEffect::Mutating,
        reason: Some("server `github` is not trusted for plan mode"),
    }))
    .await;

    assert_eq!(status, ToolStatus::Denied);
    assert!(content.contains("not trusted for plan mode"), "{content}");
    assert!(
        !content.contains("present a plan and leave plan mode"),
        "the generic message must be replaced: {content}"
    );
}

#[tokio::test]
async fn a_tool_without_a_reason_keeps_the_generic_denial() {
    let (status, content) = plan_mode_denial(Box::new(ExplainingTool {
        effect: ToolEffect::Mutating,
        reason: None,
    }))
    .await;

    assert_eq!(status, ToolStatus::Denied);
    assert!(
        content.contains("present a plan and leave plan mode"),
        "{content}"
    );
}

#[tokio::test]
async fn plan_mode_denies_an_argument_the_tool_refuses_without_running_or_recording_a_dispatch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let journal = Arc::new(FailingJournal::default());
    let mut agent = agent_with(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![ToolCall::new(
                "call-1",
                "gated",
                json!({ "background": true }),
            )]),
            ScriptedProvider::text_step("no background work while planning"),
        ]),
        vec![Box::new(ArgumentGatedTool {
            calls: Arc::clone(&calls),
        })],
        Mode::Plan,
    );
    agent.set_journal(journal.clone());

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("a denial answers the call, it does not end the turn");

    let results = conversation
        .messages()
        .iter()
        .flat_map(dx_core::Message::results)
        .collect::<Vec<_>>();

    assert_eq!(results[0].status, ToolStatus::Denied);
    assert!(
        results[0]
            .content
            .contains("background managed processes are not available in plan mode"),
        "{}",
        results[0].content
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0, "the tool never ran");
    assert_eq!(
        journal.dispatches.load(Ordering::SeqCst),
        0,
        "a denied call records no dispatch intent"
    );
    assert_eq!(
        journal.results.load(Ordering::SeqCst),
        1,
        "the denial is journaled as the call's result"
    );
}

#[tokio::test]
async fn cancelled_tool_is_indeterminate_and_never_replayed() {
    let calls = Arc::new(AtomicUsize::new(0));

    let mut harness = harness(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("call-1", "shell")]),
            // The second run of the same conversation receives the same call.
            ScriptedProvider::tool_step(vec![call("fresh", "shell"), call("call-1", "shell")]),
        ]),
        vec![Box::new(
            CountingTool::new("shell", ToolEffect::Process, Arc::clone(&calls))
                .with_delay(Duration::from_secs(30)),
        )],
    );

    let canceller = harness.cancel.clone();

    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        canceller.cancel();
    });

    let error = harness.run().await.expect_err("turn is cancelled");

    assert!(matches!(error, AgentError::Cancelled));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(harness.tool_results()[0].1, ToolStatus::Indeterminate);

    // A fresh turn over the same conversation must not repeat the action.
    harness.cancel = CancellationToken::new();

    let history = harness.conversation.clone();
    harness.agent.set_projection(Some(dx_core::Projection {
        checkpoint: None,
        summary: "already attempted the tool".to_owned(),
        covered_messages: history.messages().len(),
    }));
    let journal = Arc::new(FailingJournal::default());
    harness.agent.set_journal(journal.clone());
    let error = harness
        .run()
        .await
        .expect_err("the whole reused-ID batch is rejected");

    assert!(error.to_string().contains("call-1"), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(harness.conversation, history);
    assert_rejected_batch_journal(&journal);
}

#[tokio::test]
async fn tool_batch_presents_the_successful_plan_after_an_invalid_one() {
    let mut harness = harness(
        ScriptedProvider::new(vec![ScriptedProvider::tool_step(vec![
            call("invalid", "present_plan"),
            plan_call("valid"),
        ])]),
        vec![Box::new(CountingTool::new(
            "present_plan",
            ToolEffect::Control,
            Arc::default(),
        ))],
    );
    harness.run().await.expect("valid plan");
    let events = harness.drain();
    assert!(events.iter().any(|event| matches!(event, AgentEvent::ToolResult{ call_id, status: ToolStatus::Error, .. } if call_id.as_str() == "invalid")));
    assert!(events.iter().any(|event| matches!(event, AgentEvent::PlanPresented { plan } if plan == "step one, then step two")), "{events:?}");
}

#[tokio::test]
async fn tool_batch_duplicate_ids_are_rejected_before_dispatch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let step = vec![
        Ok(ProviderEvent::ToolCallComplete(call("fresh", "edit"))),
        Ok(ProviderEvent::ToolCallComplete(call("call-1", "edit"))),
        Ok(ProviderEvent::ToolCallComplete(call("call-1", "edit"))),
        Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
    ];
    let mut harness = harness(
        ScriptedProvider::new(vec![step]),
        vec![Box::new(CountingTool::new(
            "edit",
            ToolEffect::Mutating,
            Arc::clone(&calls),
        ))],
    );

    let journal = Arc::new(FailingJournal::default());
    harness.agent.set_journal(journal.clone());
    let error = harness
        .run()
        .await
        .expect_err("duplicate batch is rejected");
    assert_rejected_batch_journal(&journal);

    assert!(matches!(error, AgentError::Provider(_)), "{error:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(harness.conversation.messages().is_empty());
    assert!(harness.conversation.unanswered_tool_calls().is_empty());

    let events = harness.drain();

    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::Error { .. })),
        "events: {events:?}"
    );
    assert!(events.contains(&AgentEvent::TurnFinished {
        turn: 1,
        reason: TurnFinishReason::Error
    }));
}

#[tokio::test]
async fn tool_batch_without_a_finish_reason_is_rejected_before_dispatch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let step = vec![Ok(ProviderEvent::ToolCallComplete(call("call-1", "edit")))];
    let mut harness = harness(
        ScriptedProvider::new(vec![step]),
        vec![Box::new(CountingTool::new(
            "edit",
            ToolEffect::Mutating,
            Arc::clone(&calls),
        ))],
    );

    let error = harness
        .run()
        .await
        .expect_err("unfinished batch is rejected");

    assert!(matches!(error, AgentError::Provider(_)), "{error:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(harness.conversation.messages().is_empty());
    assert!(harness.conversation.unanswered_tool_calls().is_empty());
}

#[tokio::test]
async fn tool_batch_with_a_non_tool_finish_is_rejected_before_dispatch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let step = vec![
        Ok(ProviderEvent::ToolCallComplete(call("call-1", "edit"))),
        Ok(ProviderEvent::Finished(FinishReason::Length)),
    ];
    let mut harness = harness(
        ScriptedProvider::new(vec![step]),
        vec![Box::new(CountingTool::new(
            "edit",
            ToolEffect::Mutating,
            Arc::clone(&calls),
        ))],
    );

    let error = harness.run().await.expect_err("length batch is rejected");

    assert!(matches!(error, AgentError::Provider(_)), "{error:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(harness.conversation.messages().is_empty());
    assert!(harness.conversation.unanswered_tool_calls().is_empty());
}

#[tokio::test]
async fn tool_batch_finish_without_calls_is_malformed() {
    let mut harness = harness(
        ScriptedProvider::new(vec![ScriptedProvider::tool_step(vec![])]),
        vec![],
    );

    let error = harness.run().await.expect_err("missing calls");
    assert!(matches!(
        error,
        AgentError::Provider(ProviderError::MalformedStream(_))
    ));
    assert!(harness.conversation.messages().is_empty());
}

#[tokio::test]
async fn tool_batch_with_unique_ids_dispatches_each_call_once() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut harness = harness(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![
                call("call-1", "read_file"),
                call("call-2", "read_file"),
            ]),
            ScriptedProvider::text_step("done"),
        ]),
        vec![Box::new(CountingTool::new(
            "read_file",
            ToolEffect::ReadOnly,
            Arc::clone(&calls),
        ))],
    );

    harness.run().await.expect("valid batch runs");

    assert_eq!(calls.load(Ordering::SeqCst), 2);
    assert_eq!(harness.tool_results().len(), 2);
    assert!(harness.conversation.unanswered_tool_calls().is_empty());
}

#[tokio::test]
async fn max_steps_stops_a_runaway_loop() {
    let calls = Arc::new(AtomicUsize::new(0));

    let steps = (0..3)
        .map(|index| ScriptedProvider::tool_step(vec![call(&format!("call-{index}"), "read_file")]))
        .collect::<Vec<_>>();

    let (emitter, mut events) = bounded_channel();
    let mut registry = ToolRegistry::new();

    registry.register(CountingTool::new(
        "read_file",
        ToolEffect::ReadOnly,
        Arc::clone(&calls),
    ));

    let mut config = AgentConfig::new("test/model", "you are a test agent");

    config.max_steps = Some(3);

    let agent = Agent::new(
        Arc::new(ScriptedProvider::new(steps)),
        Arc::new(registry),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    let mut conversation = Conversation::new();
    let cancel = CancellationToken::new();
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("turn stops at the step limit");

    assert_eq!(outcome.finish, dx_core::TurnFinish::MaxSteps);
    assert_eq!(outcome.steps, 3);
    assert_eq!(calls.load(Ordering::SeqCst), 3);

    let mut seen = Vec::new();

    while let Ok(event) = events.try_recv() {
        seen.push(event.event);
    }

    assert!(seen.contains(&AgentEvent::TurnFinished {
        turn: 1,
        reason: TurnFinishReason::MaxSteps
    }));
}

#[tokio::test]
async fn an_unbounded_turn_runs_past_the_old_default_step_limit() {
    let calls = Arc::new(AtomicUsize::new(0));
    let mut steps = (0..40)
        .map(|index| ScriptedProvider::tool_step(vec![call(&format!("call-{index}"), "read_file")]))
        .collect::<Vec<_>>();

    steps.push(ScriptedProvider::text_step("done"));

    let (emitter, _events) = bounded_channel();
    let mut registry = ToolRegistry::new();

    registry.register(CountingTool::new(
        "read_file",
        ToolEffect::ReadOnly,
        Arc::clone(&calls),
    ));

    let config = AgentConfig::new("test/model", "you are a test agent");

    assert_eq!(config.max_steps, None);

    let agent = Agent::new(
        Arc::new(ScriptedProvider::new(steps)),
        Arc::new(registry),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    let mut conversation = Conversation::new();
    let cancel = CancellationToken::new();
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("unbounded turn finishes with the model's stop reason");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(outcome.steps, 41);
    assert_eq!(calls.load(Ordering::SeqCst), 40);
}

#[tokio::test]
async fn usage_carries_cache_and_reasoning_counts() {
    let step = vec![
        Ok(ProviderEvent::Usage(dx_core::Usage {
            input_tokens: Some(120),
            output_tokens: Some(40),
            cache_read_tokens: Some(60),
            cache_write_tokens: Some(20),
            reasoning_tokens: Some(15),
            ..dx_core::Usage::default()
        })),
        Ok(ProviderEvent::TextDelta("hi".to_owned())),
        Ok(ProviderEvent::Finished(FinishReason::Stop)),
    ];

    let mut harness = harness(ScriptedProvider::new(vec![step]), Vec::new());

    harness.run().await.expect("turn succeeds");

    let events = harness.drain();
    let usage = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::UsageRecorded {
                cache_read_tokens,
                cache_write_tokens,
                reasoning_tokens,
                ..
            } => Some((*cache_read_tokens, *cache_write_tokens, *reasoning_tokens)),
            _ => None,
        })
        .expect("usage event");

    assert_eq!(usage, (Some(60), Some(20), Some(15)));
}

#[tokio::test]
async fn a_process_notice_is_committed_once_to_the_conversation() {
    let mut harness = harness(ScriptedProvider::new(Vec::new()), Vec::new());
    let notice = Notice::Process(ProcessNotice {
        process_id: "process-1".to_owned(),
        command: "cargo watch".to_owned(),
        state: "exited".to_owned(),
        exit_code: Some(0),
        signal: None,
        elapsed_ms: 1200,
        total_bytes: 12,
        truncated: false,
        output_tail: "done".to_owned(),
    });

    harness
        .agent
        .record_notice(&notice, &mut harness.conversation)
        .await
        .expect("delivered");

    let text = harness
        .conversation
        .messages()
        .last()
        .expect("notice message")
        .text();

    assert!(text.contains("process-1"), "{text}");
    assert!(text.contains("cargo watch"), "{text}");

    assert_eq!(harness.conversation.messages().len(), 1);
}

#[tokio::test]
async fn usage_is_forwarded_without_inventing_missing_values() {
    let step = vec![
        Ok(ProviderEvent::Usage(dx_core::Usage {
            input_tokens: Some(12),
            output_tokens: None,
            cost_usd: Some("0.00042".to_owned()),
            generation_id: None,
            ..dx_core::Usage::default()
        })),
        Ok(ProviderEvent::TextDelta("hi".to_owned())),
        Ok(ProviderEvent::Finished(FinishReason::Stop)),
    ];

    let mut harness = harness(ScriptedProvider::new(vec![step]), Vec::new());

    harness.run().await.expect("turn succeeds");

    let events = harness.drain();
    let usage = events
        .iter()
        .find_map(|event| match event {
            AgentEvent::UsageRecorded {
                input_tokens,
                output_tokens,
                cost_usd,
                ..
            } => Some((*input_tokens, *output_tokens, cost_usd.clone())),
            _ => None,
        })
        .expect("usage event");

    assert_eq!(usage, (Some(12), None, Some("0.00042".to_owned())));
}

#[tokio::test]
async fn conversation_tracks_unanswered_calls() {
    let mut conversation = Conversation::new();

    conversation.push(dx_core::Message::assistant(vec![Content::ToolCall(call(
        "call-1",
        "read_file",
    ))]));

    assert_eq!(conversation.unanswered_tool_calls().len(), 1);
    assert!(!conversation.has_result_for("call-1"));

    conversation.push(dx_core::Message::tool_results([dx_core::ToolResult::new(
        &call("call-1", "read_file"),
        ToolStatus::Ok,
        "contents",
        false,
    )]));

    assert!(conversation.unanswered_tool_calls().is_empty());
    assert!(conversation.has_result_for("call-1"));
}

// ---------------------------------------------------------------------------
// Steering, mode changes, and compaction
// ---------------------------------------------------------------------------

struct FixedCompactor {
    outcome: Result<dx_core::CompactionOutput, dx_core::CompactionError>,
    called: Arc<AtomicUsize>,
    prefix_len: Arc<AtomicUsize>,
}

#[async_trait]
impl dx_core::ContextCompactor for FixedCompactor {
    async fn summarize(
        &self,
        prefix: &[dx_core::Message],
        _model: &str,
        _agent: &str,
        _request_prefix: &str,
        _limits: dx_core::compaction::CompactionLimits<'_>,
        _accounting: &dyn dx_core::compaction::CompactionAccounting,
        _cancel: &CancellationToken,
    ) -> Result<dx_core::CompactionOutput, dx_core::CompactionError> {
        self.called.fetch_add(1, Ordering::SeqCst);
        self.prefix_len.store(prefix.len(), Ordering::SeqCst);

        self.outcome.clone()
    }
}

const TEST_CONTEXT_LIMIT: u64 = 40_000;

fn push_large_turn(conversation: &mut Conversation, index: usize) {
    conversation.push_user_text(format!("turn {index}\n{}", "x".repeat(5_000)));
    conversation.push(dx_core::Message::assistant(vec![Content::text(
        "y".repeat(5_000),
    )]));
}

fn compactable_conversation(turns: usize) -> Conversation {
    let mut conversation = Conversation::new();

    for index in 0..turns {
        push_large_turn(&mut conversation, index);
    }

    conversation
}

fn split_turn_conversation() -> Conversation {
    let mut conversation = compactable_conversation(5);

    conversation.push_user_text(format!("final request\n{}", "u".repeat(10_000)));
    conversation.push(dx_core::Message::assistant(vec![Content::text(
        "z".repeat(76_000),
    )]));

    conversation
}

fn agent_with(provider: ScriptedProvider, tools: Vec<Box<dyn Tool>>, mode: Mode) -> Agent {
    let mut registry = ToolRegistry::new();

    for tool in tools {
        registry.register_arc(Arc::from(tool));
    }

    Agent::new(
        Arc::new(provider),
        Arc::new(registry),
        Policy::new(mode),
        AgentConfig::new("test/model", "you are a test agent"),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    )
}

#[tokio::test]
async fn steering_never_cancels_calls_and_is_delivered_before_the_next_model_step() {
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::tool_step(vec![call("call-1", "slow"), call("call-2", "slow")]),
        ScriptedProvider::text_step("after steering"),
    ]);
    let requests = provider.requests();
    let agent = agent_with(
        provider,
        vec![Box::new(
            CountingTool::new("slow", ToolEffect::ReadOnly, Arc::clone(&calls))
                .with_delay(Duration::from_millis(30)),
        )],
        dx_core::Mode::Coding,
    );
    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();
    let run = agent.run(&mut conversation, &emitter, &cancel);
    let steer = async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        agent.steer("please change direction");
    };

    let (outcome, ()) = tokio::join!(run, steer);
    let outcome = outcome.expect("turn succeeds");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        2,
        "a steer must not cancel the current step's calls"
    );

    let results = conversation
        .messages()
        .iter()
        .flat_map(dx_core::Message::results)
        .collect::<Vec<_>>();

    assert_eq!(results.len(), 2);
    assert_eq!(results[0].status, ToolStatus::Ok);
    assert_eq!(results[1].status, ToolStatus::Ok);

    let requests = requests.lock().expect("request log");

    assert_eq!(
        requests.len(),
        2,
        "the steer should start one more model step"
    );

    let messages = &requests[1].messages;
    let steer_index = messages
        .iter()
        .position(|message| {
            message.role == dx_core::Role::User && message.text().contains("change direction")
        })
        .expect("the steer is in the next request");
    let results_index = messages
        .iter()
        .rposition(|message| message.results().next().is_some())
        .expect("the tool results are in the next request");

    assert!(
        results_index < steer_index,
        "the steer must be delivered after the tool batch: {messages:#?}"
    );

    let events = std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| event.event)
        .collect::<Vec<_>>();

    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::TurnFinished { reason, .. } if *reason == TurnFinishReason::Stop
    )));
}

#[tokio::test]
async fn delivered_steering_emits_one_user_message_and_skips_empty_wake_ups() {
    let calls = Arc::new(AtomicUsize::new(0));
    let agent = agent_with(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("call-1", "slow"), call("call-2", "slow")]),
            ScriptedProvider::text_step("after steering"),
        ]),
        vec![Box::new(
            CountingTool::new("slow", ToolEffect::ReadOnly, Arc::clone(&calls))
                .with_delay(Duration::from_millis(40)),
        )],
        dx_core::Mode::Coding,
    );
    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();
    let run = agent.run(&mut conversation, &emitter, &cancel);
    let steer = async {
        tokio::time::sleep(Duration::from_millis(5)).await;
        agent.steer("first steer");
        agent.steer("");
        agent.steer("second steer");
    };

    let (outcome, ()) = tokio::join!(run, steer);

    outcome.expect("turn succeeds");

    let delivered = std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| event.event)
        .filter_map(|event| match event {
            AgentEvent::UserMessage { text, source, .. } => Some((text, source)),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(
        delivered,
        vec![
            (
                "first steer".to_owned(),
                dx_core::event::UserMessageSource::Steered
            ),
            (
                "second steer".to_owned(),
                dx_core::event::UserMessageSource::Steered
            ),
        ]
    );

    let user_messages = conversation
        .messages()
        .iter()
        .filter(|message| message.role == dx_core::Role::User)
        .count();

    assert_eq!(user_messages, 2, "the empty wake-up steer is not a message");
}

#[tokio::test]
async fn drained_steering_is_never_delivered() {
    let agent = agent_with(
        ScriptedProvider::new(vec![ScriptedProvider::text_step("done")]),
        vec![],
        dx_core::Mode::Coding,
    );

    agent.steer("recalled by the user");

    assert_eq!(
        agent.take_pending_steering(),
        vec!["recalled by the user".to_owned()]
    );

    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("turn succeeds");

    let delivered = std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| event.event)
        .filter(|event| {
            matches!(
                event,
                AgentEvent::UserMessage {
                    source: dx_core::event::UserMessageSource::Steered,
                    ..
                }
            )
        })
        .count();

    assert_eq!(delivered, 0);
    assert!(
        conversation
            .messages()
            .iter()
            .all(|message| !message.text().contains("recalled by the user"))
    );
}

#[tokio::test]
async fn tool_progress_is_forwarded_with_the_call_id_and_never_replaces_the_result() {
    let agent = agent_with(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("call-1", "noisy")]),
            ScriptedProvider::text_step("done"),
        ]),
        vec![Box::new(ProgressTool("first chunk", "second chunk"))],
        dx_core::Mode::Coding,
    );
    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("turn succeeds");

    let events = std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| event.event)
        .collect::<Vec<_>>();
    let progress = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolProgress {
                call_id,
                chunk,
                truncated,
            } => Some((call_id.as_str(), chunk.as_str(), *truncated)),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(
        progress,
        vec![
            ("call-1", "first chunk", false),
            ("call-1", "second chunk", false)
        ]
    );
    assert!(events.iter().any(|event| matches!(
        event,
        AgentEvent::ToolResult { content, .. } if content == "final output"
    )));
    assert_eq!(
        conversation
            .messages()
            .iter()
            .flat_map(dx_core::Message::results)
            .count(),
        1
    );
}

#[tokio::test]
async fn progress_stops_at_the_output_budget_and_announces_truncation() {
    for (first, second, limit, expected) in [
        ("first chunk", "second chunk", 4, "firs"),
        ("abcé", "Z", 4, "abc"),
        ("é", "Z", 1, ""),
    ] {
        let mut context = ToolContext::new("/tmp/project".into(), "/tmp/project".into());

        context.max_output_bytes = limit;

        let (emitter, mut events) = bounded_channel();
        let mut conversation = Conversation::new();
        let mut registry = ToolRegistry::new();

        registry.register(ProgressTool(first, second));

        let agent = Agent::new(
            Arc::new(ScriptedProvider::new(vec![
                ScriptedProvider::tool_step(vec![call("call-1", "noisy")]),
                ScriptedProvider::text_step("done"),
            ])),
            Arc::new(registry),
            Policy::new(dx_core::Mode::Coding),
            AgentConfig::new("test/model", "you are a test agent"),
            context,
        );
        let cancel = CancellationToken::new();

        agent
            .run(&mut conversation, &emitter, &cancel)
            .await
            .expect("turn succeeds");

        let progress = std::iter::from_fn(|| events.try_recv().ok())
            .map(|event| event.event)
            .filter_map(|event| match event {
                AgentEvent::ToolProgress {
                    chunk, truncated, ..
                } => Some((chunk, truncated)),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            progress,
            vec![(expected.to_owned(), true)],
            "the cap keeps the first bytes and reports the cut once"
        );
    }
}

#[tokio::test]
async fn a_switched_model_reaches_the_tool_context_at_the_next_dispatch() {
    let snapshots = Arc::new(Mutex::new(Vec::new()));
    let mut harness = harness(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("call-1", "record-spawn")]),
            ScriptedProvider::text_step("done"),
            ScriptedProvider::tool_step(vec![call("call-2", "record-spawn")]),
            ScriptedProvider::text_step("done"),
        ]),
        vec![Box::new(SpawnRecordingTool {
            snapshots: Arc::clone(&snapshots),
        })],
    );

    harness.agent.set_model_profile(AgentModelProfile {
        model: "test/model".to_owned(),
        context_limit: Some(8_000),
        max_output_tokens: Some(1_000),
        compaction_threshold_percent: None,
        supports_images: Some(false),
        supports_reasoning: Some(true),
        supports_parallel_tool_calls: None,
    });

    let first = harness.run().await.expect("first turn");

    assert_eq!(first.finish, dx_core::TurnFinish::Stop);

    harness.agent.set_model_profile(AgentModelProfile {
        model: "vendor/switched".to_owned(),
        context_limit: Some(200_000),
        max_output_tokens: Some(16_384),
        compaction_threshold_percent: None,
        supports_images: Some(true),
        supports_reasoning: None,
        supports_parallel_tool_calls: None,
    });
    harness.agent.set_reasoning_effort(ReasoningEffort::High);

    harness.run().await.expect("second turn");

    let snapshots = snapshots.lock().expect("spawn log");

    assert_eq!(
        snapshots[0],
        (
            "test/model".into(),
            Some(8_000),
            Some(1_000),
            ReasoningEffort::Default,
            Some(false),
            Some(true)
        )
    );
    assert_eq!(
        snapshots[1],
        (
            "vendor/switched".into(),
            Some(200_000),
            Some(16_384),
            ReasoningEffort::High,
            Some(true),
            None
        ),
        "each dispatch carries the model, window, output budget, reasoning level, and \
         capabilities the agent has at that moment"
    );
}

#[tokio::test]
async fn mode_change_stops_before_dispatching_unstarted_calls() {
    let calls = Arc::new(AtomicUsize::new(0));
    let agent = agent_with(
        ScriptedProvider::new(vec![ScriptedProvider::tool_step(vec![
            call("call-1", "slow"),
            call("call-2", "slow"),
        ])]),
        vec![Box::new(
            CountingTool::new("slow", ToolEffect::ReadOnly, Arc::clone(&calls))
                .with_delay(Duration::from_millis(30)),
        )],
        dx_core::Mode::Coding,
    );
    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();
    let run = agent.run(&mut conversation, &emitter, &cancel);
    let change = async {
        tokio::time::sleep(Duration::from_millis(10)).await;
        agent.request_mode(dx_core::Mode::Plan);
    };

    let (outcome, ()) = tokio::join!(run, change);

    assert_eq!(
        outcome.expect("turn succeeds").finish,
        dx_core::TurnFinish::ModeChanged
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        conversation
            .messages()
            .iter()
            .flat_map(dx_core::Message::results)
            .nth(1)
            .expect("second result")
            .status,
        ToolStatus::NotExecuted
    );
}

#[tokio::test]
async fn a_switch_is_announced_once_in_the_next_request_only() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::text_step("first"),
        ScriptedProvider::text_step("second"),
    ]);
    let requests = provider.requests();
    let mut agent = agent_with(provider, Vec::new(), dx_core::Mode::Coding);

    agent.switch_mode(dx_core::Mode::Plan);

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("first turn");
    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("second turn");

    let requests = requests.lock().expect("request log");
    let first = &requests[0].system;
    let second = &requests[1].system;

    assert!(first.contains("<mode_change>"), "{first}");
    assert!(first.contains("from coding mode to plan mode"), "{first}");
    assert!(first.contains("do not modify project files now"), "{first}");
    assert!(!first.contains("from plan mode to coding mode"), "{first}");
    assert!(!second.contains("<mode_change>"), "{second}");
    assert!(second.contains("you are a test agent"), "{second}");
}

#[tokio::test]
async fn startup_resume_and_the_opposite_switch_carry_the_right_notices() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::text_step("startup"),
        ScriptedProvider::text_step("resume"),
        ScriptedProvider::text_step("switch"),
    ]);
    let requests = provider.requests();
    let mut agent = agent_with(provider, Vec::new(), dx_core::Mode::Coding);
    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();

    // Startup: the agent is built in a mode, so nothing is announced.
    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("startup turn");

    // Resume: syncing to the journal's mode is not a user switch.
    agent.set_mode(dx_core::Mode::Plan);
    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("resumed turn");

    // A real switch back to coding names both modes and its consequence.
    agent.switch_mode(dx_core::Mode::Coding);
    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("switch turn");

    let requests = requests.lock().expect("request log");

    assert!(!requests[0].system.contains("<mode_change>"));
    assert!(!requests[1].system.contains("<mode_change>"));

    let switched = &requests[2].system;

    assert!(
        switched.contains("from plan mode to coding mode"),
        "{switched}"
    );
    assert!(
        switched.contains("restrictions no longer apply"),
        "{switched}"
    );
    assert!(
        switched.contains("user's message is the instruction"),
        "{switched}"
    );
}

#[tokio::test]
async fn switching_to_the_current_mode_stores_no_notice() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("answer")]);
    let requests = provider.requests();
    let mut agent = agent_with(provider, Vec::new(), dx_core::Mode::Plan);

    agent.switch_mode(dx_core::Mode::Plan);

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("turn");

    let requests = requests.lock().expect("request log");

    assert!(!requests[0].system.contains("<mode_change>"));
}

#[tokio::test]
async fn separate_compactions_use_distinct_request_prefixes() {
    let prefixes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::text_step("first"),
        ScriptedProvider::text_step("second"),
    ]);
    let mut config = AgentConfig::new("test/model", "you are a test agent");

    config.model.context_limit = Some(TEST_CONTEXT_LIMIT);
    config.model.max_output_tokens = Some(20);
    config.request_namespace = "session-1".to_owned();

    let mut agent = Agent::new(
        Arc::new(provider),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    agent.set_compactor(Arc::new(RecordingCompactor {
        prefixes: Arc::clone(&prefixes),
    }));

    let mut conversation = compactable_conversation(10);

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("first turn");

    for index in 10..13 {
        push_large_turn(&mut conversation, index);
    }

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("second turn");

    let prefixes = prefixes.lock().expect("prefix log");

    assert_eq!(prefixes.len(), 2, "{prefixes:?}");
    assert_ne!(prefixes[0], prefixes[1], "{prefixes:?}");
}

#[tokio::test]
async fn compaction_commits_a_projection_only_after_success() {
    let called = Arc::new(AtomicUsize::new(0));
    let prefix_len = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("finish")]);
    let mut agent = agent_with(provider, Vec::new(), dx_core::Mode::Coding);
    let mut config = agent.config().clone();

    config.model.context_limit = Some(TEST_CONTEXT_LIMIT);
    config.model.max_output_tokens = Some(20);
    agent = Agent::builder(
        Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_step(
            "finish",
        )])),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    )
    .compactor(Arc::new(FixedCompactor {
        outcome: Ok(dx_core::CompactionOutput {
            summary: "summary of the first turn".to_owned(),
            chunks: 1,
            truncated: false,
        }),
        called: Arc::clone(&called),
        prefix_len: Arc::clone(&prefix_len),
    }))
    .build();

    let mut conversation = compactable_conversation(10);

    let (emitter, mut _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("turn succeeds");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert!(prefix_len.load(Ordering::SeqCst) >= 2);
    assert!(agent.projection().is_some());

    let mut seen = Vec::new();

    while let Ok(event) = _events.try_recv() {
        seen.push(event.event);
    }

    assert!(seen.iter().any(|event| matches!(
        event,
        AgentEvent::CompactionStarted {
            estimated_tokens,
            context_limit,
        } if *context_limit == TEST_CONTEXT_LIMIT && *estimated_tokens > 0
            && *estimated_tokens < TEST_CONTEXT_LIMIT
    )));
}

struct PausedPreparation {
    calls: Arc<AtomicUsize>,
    first: AtomicBool,
}

impl PausedPreparation {
    fn new(calls: Arc<AtomicUsize>) -> Self {
        Self {
            calls,
            first: AtomicBool::new(true),
        }
    }
}

#[async_trait::async_trait]
impl dx_core::ContextCompactor for PausedPreparation {
    async fn summarize(
        &self,
        prefix: &[dx_core::Message],
        _: &str,
        _: &str,
        _: &str,
        limits: dx_core::compaction::CompactionLimits<'_>,
        _: &dyn dx_core::compaction::CompactionAccounting,
        cancel: &CancellationToken,
    ) -> Result<dx_core::CompactionOutput, dx_core::CompactionError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.first.swap(false, Ordering::SeqCst) {
            cancel.cancelled().await;
            return Err(dx_core::CompactionError::Cancelled);
        }
        if limits.instructions.contains("overlap") {
            assert_eq!(prefix.len(), 21);
            Err(dx_core::CompactionError::Overflow)
        } else {
            assert!(prefix.len() < 21);
            assert!(limits.instructions.contains("Not current status"));
            Ok(dx_core::CompactionOutput {
                summary: "fallback".into(),
                chunks: 1,
                truncated: false,
            })
        }
    }
}

#[tokio::test]
async fn background_compaction_only_commits_on_an_append_only_trigger() {
    for (enabled, stale, paused) in [
        (false, false, false),
        (true, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        let provider = ScriptedProvider::new(vec![
            ScriptedProvider::text_step("ready"),
            ScriptedProvider::text_step("done"),
        ]);
        let requests = provider.requests();
        let mut config = AgentConfig::new("test/model", "system");
        config.model.context_limit = Some(TEST_CONTEXT_LIMIT);
        config.background_compaction = enabled;
        let mut agent = Agent::new(
            Arc::new(provider),
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            config,
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );
        let called = Arc::new(AtomicUsize::new(0));
        agent.set_compactor(Arc::new(FixedCompactor {
            called: called.clone(),
            prefix_len: Arc::default(),
            outcome: Ok(dx_core::CompactionOutput {
                summary: "checkpoint".into(),
                chunks: 1,
                truncated: false,
            }),
        }));
        if paused {
            agent.set_compactor(Arc::new(PausedPreparation::new(called.clone())));
        }
        let (events, _rx) = bounded_channel();
        let cancel = CancellationToken::new();
        let mut history = compactable_conversation(9);
        history.push_user_text("check");
        agent.run(&mut history, &events, &cancel).await.unwrap();
        tokio::task::yield_now().await;
        assert_eq!(called.load(Ordering::SeqCst), usize::from(enabled));
        assert!(agent.projection().is_none());
        assert!(!agent.is_compacting());
        if stale {
            agent.set_session_id("new-session");
        }
        history.push_user_text("extra".repeat(1100));
        agent.run(&mut history, &events, &cancel).await.unwrap();
        let projection = agent.projection().unwrap();
        if paused {
            assert_eq!(called.load(Ordering::SeqCst), 3);
            assert_eq!(projection.summary, "fallback");
            assert_eq!(projection.read_through(), projection.covered_messages);
        } else {
            assert_eq!(called.load(Ordering::SeqCst), 1 + usize::from(stale));
        }
        if enabled && !stale && !paused {
            assert_eq!(projection.read_through(), 20);
        }
        let requests = requests.lock().unwrap();
        assert_eq!(
            requests[1].messages.last().unwrap().text(),
            "extra".repeat(1100)
        );
    }
}

#[tokio::test]
async fn nonshrinking_compaction_is_not_repeated_for_the_same_history() {
    let called = Arc::new(AtomicUsize::new(0));
    let agent = compaction_agent(
        ScriptedProvider::new(vec![]),
        vec![],
        Some(1024),
        Arc::new(FixedCompactor {
            called: called.clone(),
            prefix_len: Arc::default(),
            outcome: Ok(dx_core::CompactionOutput {
                summary: "too large".repeat(100),
                chunks: 1,
                truncated: false,
            }),
        }),
    );
    let (events, _rx) = bounded_channel();
    let mut history = Conversation::new();
    history.push_user_text("hi");
    history.push(dx_core::Message::assistant(vec![Content::text("hello")]));
    for _ in 0..2 {
        assert_eq!(
            agent
                .compact_now(&history, &events, &CancellationToken::new())
                .await
                .unwrap(),
            dx_core::CompactionOutcome::NoSavings
        );
    }
    assert!(agent.projection().is_none());
    assert_eq!(called.load(Ordering::SeqCst), 1);
}

struct AuditCompactor;

#[async_trait]
impl dx_core::ContextCompactor for AuditCompactor {
    async fn summarize(
        &self,
        prefix: &[dx_core::Message],
        _: &str,
        _: &str,
        _: &str,
        _: dx_core::compaction::CompactionLimits<'_>,
        _: &dyn dx_core::compaction::CompactionAccounting,
        _: &CancellationToken,
    ) -> Result<dx_core::CompactionOutput, dx_core::CompactionError> {
        assert_eq!(prefix.len(), 40);
        assert!(format!("{:?}", prefix[20]).contains("middle evidence"));
        Ok(dx_core::CompactionOutput {
            summary: prefix[39].text(),
            chunks: 1,
            truncated: false,
        })
    }
}

#[tokio::test]
async fn manual_compaction_preserves_the_audit_verdict() {
    let mut history = Conversation::new();
    history.push_user_text("Audit DNS");
    for i in 0..19 {
        let tool = call(&i.to_string(), if i == 0 { "skill" } else { "bash" });
        history.push(dx_core::Message::assistant(vec![Content::ToolCall(
            tool.clone(),
        )]));
        let mut output = "noise".repeat(900);
        if i == 9 {
            output.push_str("middle evidence");
        }
        history.push(dx_core::Message::tool_results([dx_core::ToolResult::new(
            &tool,
            ToolStatus::Ok,
            output,
            false,
        )]));
    }
    history.push(dx_core::Message::assistant(vec![Content::text(
        "Verdict: dangling CNAME",
    )]));
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("dangling CNAME")]);
    let requests = provider.requests();
    let agent = compaction_agent(provider, vec![], Some(1024), Arc::new(AuditCompactor));
    let (events, _rx) = bounded_channel();
    let cancel = CancellationToken::new();
    agent.compact_now(&history, &events, &cancel).await.unwrap();
    assert_eq!(history.messages().len(), 40);
    history.push_user_text("Which issues did you find?");
    agent.run(&mut history, &events, &cancel).await.unwrap();
    let requests = requests.lock().unwrap();
    let next = &requests[0];
    assert!(next.system.contains("dangling CNAME"));
    assert!(next.messages.iter().any(|m| m.text() == "Audit DNS"));
    assert!(!format!("{:?}", next.messages).contains("noise"));
    assert!(dx_core::context::estimate_messages(&next.messages) < 100);
}

#[tokio::test]
async fn manual_compaction_compacts_below_the_automatic_threshold() {
    let called = Arc::new(AtomicUsize::new(0));
    let prefix_len = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(vec![]);
    let requests = provider.requests();
    let agent = compaction_agent(
        provider,
        Vec::new(),
        Some(20),
        Arc::new(FixedCompactor {
            outcome: Ok(dx_core::CompactionOutput {
                summary: "manual summary".to_owned(),
                chunks: 1,
                truncated: false,
            }),
            called: Arc::clone(&called),
            prefix_len: Arc::clone(&prefix_len),
        }),
    );
    let conversation = compactable_conversation(9);
    let before = conversation.clone();
    let (emitter, mut events) = bounded_channel();
    let outcome = agent
        .compact_now(&conversation, &emitter, &CancellationToken::new())
        .await
        .expect("manual compaction succeeds");

    assert_eq!(outcome, dx_core::CompactionOutcome::Compacted);
    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert!(prefix_len.load(Ordering::SeqCst) >= 2);
    assert_eq!(conversation, before);
    assert!(requests.lock().expect("request log").is_empty());

    let projection = agent.projection().expect("projection");

    assert_eq!(projection.summary, "manual summary");
    assert!(projection.covered_messages > 0);

    let observed: Vec<_> =
        std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();

    assert_eq!(
        observed
            .iter()
            .filter(|event| matches!(event, AgentEvent::CompactionStarted { .. }))
            .count(),
        1,
        "{observed:?}"
    );
    let previous_tokens = observed
        .iter()
        .find_map(|event| match event {
            AgentEvent::CompactionStarted {
                estimated_tokens,
                context_limit: TEST_CONTEXT_LIMIT,
            } => Some(*estimated_tokens),
            _ => None,
        })
        .expect("initial estimate for the configured limit");

    assert!(observed.iter().any(|event| matches!(
        event,
        AgentEvent::CompactionFinished {
            covered_messages,
            summary_chars,
            summary,
            estimated_tokens, ..
        } if summary == &projection.summary
            && (1..previous_tokens).contains(estimated_tokens)
            && *covered_messages == projection.covered_messages
            && *summary_chars == "manual summary".chars().count()
    )));
    assert!(!observed.iter().any(|event| matches!(
        event,
        AgentEvent::TurnStarted { .. } | AgentEvent::TurnFinished { .. }
    )));
}

#[tokio::test]
async fn manual_compaction_with_nothing_to_compact_changes_nothing() {
    for previous in [
        None,
        Some(dx_core::Projection {
            checkpoint: None,
            summary: "existing summary".to_owned(),
            covered_messages: 2,
        }),
    ] {
        let called = Arc::new(AtomicUsize::new(0));
        let agent = compaction_agent(
            ScriptedProvider::new(vec![]),
            Vec::new(),
            Some(20),
            Arc::new(FixedCompactor {
                outcome: Ok(dx_core::CompactionOutput {
                    summary: "unused".to_owned(),
                    chunks: 1,
                    truncated: false,
                }),
                called: Arc::clone(&called),
                prefix_len: Arc::new(AtomicUsize::new(0)),
            }),
        );

        agent.set_projection(previous.clone());

        let mut conversation = compactable_conversation(usize::from(previous.is_some()));
        conversation.push_user_text("still pending");
        let before = conversation.clone();
        let (emitter, mut events) = bounded_channel();
        let outcome = agent
            .compact_now(&conversation, &emitter, &CancellationToken::new())
            .await
            .expect("nothing to compact is not an error in core");

        assert_eq!(outcome, dx_core::CompactionOutcome::NothingToCompact);
        assert_eq!(called.load(Ordering::SeqCst), 0);
        assert_eq!(agent.projection(), previous);
        assert_eq!(conversation, before);
        assert!(events.try_recv().is_err(), "no events on a no-op");
    }
}

#[tokio::test]
async fn manual_compaction_failure_is_not_swallowed_with_an_existing_projection() {
    for previous in [
        None,
        Some(dx_core::Projection {
            checkpoint: None,
            summary: "existing summary".to_owned(),
            covered_messages: 2,
        }),
    ] {
        let called = Arc::new(AtomicUsize::new(0));
        let agent = compaction_agent(
            ScriptedProvider::new(vec![]),
            Vec::new(),
            Some(20),
            Arc::new(FixedCompactor {
                outcome: Err(dx_core::CompactionError::Failed(
                    "summary provider failed".to_owned(),
                )),
                called: Arc::clone(&called),
                prefix_len: Arc::new(AtomicUsize::new(0)),
            }),
        );

        agent.set_projection(previous.clone());

        let conversation = compactable_conversation(10);
        let before = conversation.clone();
        let (emitter, mut events) = bounded_channel();
        let error = agent
            .compact_now(&conversation, &emitter, &CancellationToken::new())
            .await
            .expect_err("manual compaction failure must surface");

        assert!(matches!(error, AgentError::Compaction(_)), "{error}");
        assert!(
            error.to_string().contains("summary provider failed"),
            "{error}"
        );
        assert_eq!(called.load(Ordering::SeqCst), 1);
        assert_eq!(agent.projection(), previous);
        assert_eq!(conversation, before);

        let observed: Vec<_> =
            std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();

        assert!(
            observed
                .iter()
                .any(|event| matches!(event, AgentEvent::CompactionStarted { .. })),
            "{observed:?}"
        );
        assert!(
            !observed
                .iter()
                .any(|event| matches!(event, AgentEvent::CompactionFinished { .. })),
            "{observed:?}"
        );
    }
}

#[tokio::test]
async fn manual_compaction_requires_a_context_window_and_a_compactor() {
    let called = Arc::new(AtomicUsize::new(0));
    let mut config = AgentConfig::new("test/model", "you are a test agent");

    config.model.max_output_tokens = Some(20);

    let mut agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![])),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    agent.set_compactor(Arc::new(FixedCompactor {
        outcome: Ok(dx_core::CompactionOutput {
            summary: "unused".to_owned(),
            chunks: 1,
            truncated: false,
        }),
        called: Arc::clone(&called),
        prefix_len: Arc::new(AtomicUsize::new(0)),
    }));

    let conversation = compactable_conversation(9);
    let (emitter, mut events) = bounded_channel();
    let error = agent
        .compact_now(&conversation, &emitter, &CancellationToken::new())
        .await
        .expect_err("no context window must refuse");

    assert!(matches!(error, AgentError::Compaction(_)), "{error}");
    assert!(
        error.to_string().contains("no known context window"),
        "{error}"
    );
    assert_eq!(called.load(Ordering::SeqCst), 0);
    assert!(agent.projection().is_none());
    assert!(events.try_recv().is_err());

    let mut config = AgentConfig::new("test/model", "you are a test agent");

    config.model.context_limit = Some(TEST_CONTEXT_LIMIT);

    let agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![])),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );
    let (emitter, mut events) = bounded_channel();
    let error = agent
        .compact_now(&conversation, &emitter, &CancellationToken::new())
        .await
        .expect_err("missing compactor must refuse");

    assert!(matches!(error, AgentError::Compaction(_)), "{error}");
    assert!(error.to_string().contains("not configured"), "{error}");
    assert!(agent.projection().is_none());
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn manual_compaction_syncs_the_journal_before_reporting_success() {
    for fail_sync in [false, true] {
        let journal = Arc::new(FailingJournal {
            fail_sync,
            ..Default::default()
        });
        let mut agent = compaction_agent(
            ScriptedProvider::new(vec![]),
            Vec::new(),
            Some(20),
            Arc::new(FixedCompactor {
                outcome: Ok(dx_core::CompactionOutput {
                    summary: "manual summary".to_owned(),
                    chunks: 1,
                    truncated: false,
                }),
                called: Arc::default(),
                prefix_len: Arc::default(),
            }),
        );

        agent.set_journal(Arc::clone(&journal) as Arc<dyn dx_core::AgentJournal>);

        let conversation = compactable_conversation(10);
        let (emitter, mut events) = bounded_channel();
        let result = agent
            .compact_now(&conversation, &emitter, &CancellationToken::new())
            .await;

        assert_eq!(
            journal.syncs.load(Ordering::SeqCst),
            1,
            "fail_sync={fail_sync}"
        );
        assert_eq!(journal.compactions.lock().unwrap().len(), 1);

        let observed: Vec<_> =
            std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();

        if fail_sync {
            assert!(matches!(result, Err(AgentError::Journal(_))), "{result:?}");
            assert!(agent.projection().is_none());
            assert!(
                !observed
                    .iter()
                    .any(|event| matches!(event, AgentEvent::CompactionFinished { .. })),
                "{observed:?}"
            );
        } else {
            assert_eq!(
                result.expect("sync succeeds"),
                dx_core::CompactionOutcome::Compacted
            );
            assert!(agent.projection().is_some());
            assert!(
                observed
                    .iter()
                    .any(|event| matches!(event, AgentEvent::CompactionFinished { .. })),
                "{observed:?}"
            );
        }
    }
}

#[tokio::test]
async fn compaction_failure_retains_the_original_context_and_stops() {
    let called = Arc::new(AtomicUsize::new(0));
    let agent = agent_with(
        ScriptedProvider::new(vec![]),
        Vec::new(),
        dx_core::Mode::Coding,
    );
    let mut config = agent.config().clone();

    config.model.context_limit = Some(TEST_CONTEXT_LIMIT);
    config.model.max_output_tokens = Some(20);
    let agent = {
        let mut rebuilt = Agent::new(
            Arc::new(ScriptedProvider::new(vec![])),
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            config,
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );
        rebuilt.set_compactor(Arc::new(FixedCompactor {
            outcome: Err(dx_core::CompactionError::Failed(
                "summary provider failed".to_owned(),
            )),
            called: Arc::clone(&called),
            prefix_len: Arc::new(AtomicUsize::new(0)),
        }));
        rebuilt
    };
    let mut conversation = compactable_conversation(10);

    let before = conversation.clone();
    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let error = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect_err("compaction failure");

    assert!(matches!(error, AgentError::Compaction(_)), "{error}");
    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert_eq!(conversation, before);
    assert!(agent.projection().is_none());

    let mut seen = Vec::new();

    while let Ok(event) = events.try_recv() {
        seen.push(event.event);
    }

    assert!(
        seen.iter().any(|event| matches!(
            event,
            AgentEvent::Error { message } if message.contains("summary provider failed")
        )),
        "{seen:?}"
    );
    assert!(
        seen.contains(&AgentEvent::TurnFinished {
            turn: 1,
            reason: TurnFinishReason::Error
        }),
        "{seen:?}"
    );
}

/// Reports one billable attempt and its usage, then fails the compaction: the
/// accounting has to reach the journal although no projection commits.
struct AccountingThenFailingCompactor;

#[async_trait]
impl dx_core::ContextCompactor for AccountingThenFailingCompactor {
    async fn summarize(
        &self,
        _prefix: &[dx_core::Message],
        model: &str,
        agent: &str,
        request_prefix: &str,
        _limits: dx_core::compaction::CompactionLimits<'_>,
        accounting: &dyn dx_core::compaction::CompactionAccounting,
        _cancel: &CancellationToken,
    ) -> Result<dx_core::CompactionOutput, dx_core::CompactionError> {
        let request_id = format!("{request_prefix}-chunk-0");

        accounting
            .record_attempt(&dx_core::ModelAttempt {
                request_id: request_id.clone(),
                model: model.to_owned(),
                agent: agent.to_owned(),
                step: 0,
                max_output_tokens: Some(64),
                message_count: 1,
            })
            .await
            .map_err(dx_core::CompactionError::Journal)?;

        accounting
            .record_usage(&dx_core::UsageRecord {
                request_id,
                model: model.to_owned(),
                agent: agent.to_owned(),
                kind: "compaction".to_owned(),
                usage: dx_core::usage::Usage {
                    input_tokens: Some(11),
                    output_tokens: Some(2),
                    ..dx_core::usage::Usage::default()
                },
            })
            .await
            .map_err(dx_core::CompactionError::Journal)?;

        Err(dx_core::CompactionError::Failed(
            "summary provider failed".to_owned(),
        ))
    }
}

/// Reports one billable attempt and its usage, then returns a summary.
struct AccountingCompactor;

#[async_trait]
impl dx_core::ContextCompactor for AccountingCompactor {
    async fn summarize(
        &self,
        _prefix: &[dx_core::Message],
        model: &str,
        agent: &str,
        request_prefix: &str,
        _limits: dx_core::compaction::CompactionLimits<'_>,
        accounting: &dyn dx_core::compaction::CompactionAccounting,
        _cancel: &CancellationToken,
    ) -> Result<dx_core::CompactionOutput, dx_core::CompactionError> {
        let request_id = format!("{request_prefix}-chunk-0");

        accounting
            .record_attempt(&dx_core::ModelAttempt {
                request_id: request_id.clone(),
                model: model.to_owned(),
                agent: agent.to_owned(),
                step: 0,
                max_output_tokens: Some(64),
                message_count: 1,
            })
            .await
            .map_err(dx_core::CompactionError::Journal)?;

        accounting
            .record_usage(&dx_core::UsageRecord {
                request_id,
                model: model.to_owned(),
                agent: agent.to_owned(),
                kind: "compaction".to_owned(),
                usage: dx_core::usage::Usage {
                    input_tokens: Some(11),
                    output_tokens: Some(2),
                    ..dx_core::usage::Usage::default()
                },
            })
            .await
            .map_err(dx_core::CompactionError::Journal)?;

        Ok(dx_core::CompactionOutput {
            summary: "fresh summary".to_owned(),
            chunks: 1,
            truncated: false,
        })
    }
}

#[tokio::test]
async fn a_failed_compaction_still_journals_its_attempts_and_usage() {
    let agent = agent_with(
        ScriptedProvider::new(vec![]),
        Vec::new(),
        dx_core::Mode::Coding,
    );
    let mut config = agent.config().clone();

    config.model.context_limit = Some(TEST_CONTEXT_LIMIT);
    config.model.max_output_tokens = Some(20);

    let journal = Arc::new(FailingJournal::default());
    let mut agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![])),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );
    agent.set_compactor(Arc::new(AccountingThenFailingCompactor));
    agent.set_journal(Arc::clone(&journal) as Arc<dyn dx_core::AgentJournal>);

    let mut conversation = compactable_conversation(10);
    let (emitter, _events) = bounded_channel();
    let error = agent
        .run(&mut conversation, &emitter, &CancellationToken::new())
        .await
        .expect_err("compaction failure");

    assert!(matches!(error, AgentError::Compaction(_)), "{error}");
    assert!(agent.projection().is_none());

    let attempts = journal.attempts.lock().unwrap();

    assert!(
        attempts
            .iter()
            .any(|attempt| attempt.request_id.contains("compaction-0")
                && attempt.request_id.ends_with("-chunk-0")),
        "the billable attempt must survive the failed compaction: {attempts:?}"
    );

    let usages = journal.usage.lock().unwrap();

    assert_eq!(usages.len(), 1, "{usages:?}");
    assert_eq!(usages[0].kind, "compaction");
    assert_eq!(usages[0].usage.input_tokens, Some(11));
}

#[tokio::test]
async fn provider_usage_is_the_compaction_baseline() {
    let called = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(vec![
        vec![
            Ok(ProviderEvent::Usage(dx_core::Usage {
                input_tokens: Some(30_000),
                output_tokens: Some(1_000),
                ..dx_core::Usage::default()
            })),
            Ok(ProviderEvent::TextDelta("first".to_owned())),
            Ok(ProviderEvent::Finished(FinishReason::Stop)),
        ],
        ScriptedProvider::text_step("second"),
    ]);
    let mut config = AgentConfig::new("test/model", "you are a test agent");

    config.model.context_limit = Some(TEST_CONTEXT_LIMIT);

    let mut agent = Agent::new(
        Arc::new(provider),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );
    agent.set_compactor(Arc::new(FixedCompactor {
        outcome: Ok(dx_core::CompactionOutput {
            summary: "usage summary".to_owned(),
            chunks: 1,
            truncated: false,
        }),
        called: Arc::clone(&called),
        prefix_len: Arc::new(AtomicUsize::new(0)),
    }));

    let mut conversation = compactable_conversation(9);
    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("first turn");

    assert_eq!(called.load(Ordering::SeqCst), 0);

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("second turn");

    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert!(agent.projection().is_some());
}

#[tokio::test]
async fn a_rewind_retires_the_provider_usage_baseline() {
    for (initial_tokens, replacement_user, replacement_assistant, expect_compaction) in [
        (100_u64, "x".repeat(100_000), "y".repeat(100_000), true),
        (30_000_u64, "x".repeat(16_000), "y".repeat(68_000), false),
    ] {
        let called = Arc::new(AtomicUsize::new(0));
        let provider = ScriptedProvider::new(vec![
            vec![
                Ok(ProviderEvent::Usage(dx_core::Usage {
                    input_tokens: Some(initial_tokens),
                    ..dx_core::Usage::default()
                })),
                Ok(ProviderEvent::TextDelta("first".to_owned())),
                Ok(ProviderEvent::Finished(FinishReason::Stop)),
            ],
            ScriptedProvider::text_step("second"),
        ]);
        let mut config = AgentConfig::new("test/model", "you are a test agent");

        config.model.context_limit = Some(TEST_CONTEXT_LIMIT);

        let mut agent = Agent::new(
            Arc::new(provider),
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            config,
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );

        agent.set_compactor(Arc::new(FixedCompactor {
            outcome: Ok(dx_core::CompactionOutput {
                summary: "rewound summary".to_owned(),
                chunks: 1,
                truncated: false,
            }),
            called: Arc::clone(&called),
            prefix_len: Arc::default(),
        }));

        let mut conversation = Conversation::new();

        conversation.push_user_text("start");

        let (emitter, _events) = bounded_channel();
        let cancel = CancellationToken::new();

        agent
            .run(&mut conversation, &emitter, &cancel)
            .await
            .expect("first turn");
        assert_eq!(called.load(Ordering::SeqCst), 0);

        // Rewind to before the first prompt, then replace it with a history of
        // two messages: the old baseline index now accepts the stale count.
        conversation.truncate(0);
        agent.set_projection(None);
        conversation.push_user_text(replacement_user);
        conversation.push(dx_core::Message::assistant(vec![Content::text(
            replacement_assistant,
        )]));

        let (emitter, mut events) = bounded_channel();

        agent
            .run(&mut conversation, &emitter, &cancel)
            .await
            .expect("rewound turn");

        assert_eq!(
            called.load(Ordering::SeqCst),
            usize::from(expect_compaction),
            "initial usage {initial_tokens}"
        );

        let observed: Vec<_> =
            std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();

        assert!(
            !observed.iter().any(|event| matches!(
                event,
                AgentEvent::Warning { message }
                    if message.contains("no safe compactable prefix")
            )),
            "initial usage {initial_tokens}: {observed:?}"
        );
    }
}

#[tokio::test]
async fn a_split_turn_uses_one_full_checkpoint_when_it_fits() {
    let prefixes = Arc::new(std::sync::Mutex::new(Vec::new()));
    let agent = {
        let mut agent = agent_with(
            ScriptedProvider::new(vec![ScriptedProvider::text_step("finish")]),
            Vec::new(),
            dx_core::Mode::Coding,
        );
        let mut config = agent.config().clone();

        config.model.context_limit = Some(TEST_CONTEXT_LIMIT);
        agent = Agent::new(
            Arc::new(ScriptedProvider::new(vec![
                ScriptedProvider::text_step("finish"),
                ScriptedProvider::text_step("again"),
            ])),
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            config,
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );
        agent.set_compactor(Arc::new(RecordingCompactor {
            prefixes: Arc::clone(&prefixes),
        }));
        agent
    };
    let mut conversation = split_turn_conversation();
    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("turn succeeds");

    let projection = agent.projection().expect("projection");
    let seen = prefixes.lock().expect("prefix log").clone();

    assert_eq!(seen.len(), 1, "{seen:?}");
    assert!(seen[0].ends_with("-full"), "{seen:?}");
    assert_eq!(projection.summary, "summary");
    assert!(projection.covered_messages > 0);

    let calls = seen.len();

    assert_eq!(projection.covered_messages, 11);
    assert_eq!(projection.read_through(), 12);
    assert!(projection.prompt().contains("overlap"));
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("the compacted request fits");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(prefixes.lock().expect("prefix log").len(), calls);
}

#[tokio::test]
async fn compaction_failure_keeps_an_existing_projection_and_continues() {
    let called = Arc::new(AtomicUsize::new(0));
    let mut agent = {
        let mut agent = agent_with(
            ScriptedProvider::new(vec![
                ScriptedProvider::text_step("first"),
                ScriptedProvider::text_step("second"),
            ]),
            Vec::new(),
            dx_core::Mode::Coding,
        );
        let mut config = agent.config().clone();

        config.model.context_limit = Some(TEST_CONTEXT_LIMIT);
        agent = Agent::new(
            Arc::new(ScriptedProvider::new(vec![
                ScriptedProvider::text_step("first"),
                ScriptedProvider::text_step("second"),
            ])),
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            config,
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );
        agent.set_compactor(Arc::new(FixedCompactor {
            outcome: Ok(dx_core::CompactionOutput {
                summary: "existing summary".to_owned(),
                chunks: 1,
                truncated: false,
            }),
            called: Arc::clone(&called),
            prefix_len: Arc::new(AtomicUsize::new(0)),
        }));
        agent
    };
    let mut conversation = compactable_conversation(10);
    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("first turn");

    let covered = agent.projection().expect("projection").covered_messages;

    for index in 10..13 {
        push_large_turn(&mut conversation, index);
    }

    agent.set_compactor(Arc::new(FixedCompactor {
        outcome: Err(dx_core::CompactionError::Failed(
            "summary provider failed".to_owned(),
        )),
        called: Arc::clone(&called),
        prefix_len: Arc::new(AtomicUsize::new(0)),
    }));

    let (emitter, mut events) = bounded_channel();
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("turn continues with the existing projection");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(
        agent.projection().expect("projection").covered_messages,
        covered
    );
    assert!(
        std::iter::from_fn(|| events.try_recv().ok()).any(|event| matches!(
            event.event,
            AgentEvent::CompactionFailed { message }
                if message.contains("summary provider failed")
        ))
    );
}

#[derive(Clone, Copy, Debug)]
enum CompactionJournalFault {
    Attempt,
    Usage,
    Projection,
}

#[tokio::test]
async fn compaction_journal_failures_are_fatal_and_keep_the_projection() {
    for fault in [
        CompactionJournalFault::Attempt,
        CompactionJournalFault::Usage,
        CompactionJournalFault::Projection,
    ] {
        for previous in [
            None,
            Some(dx_core::Projection {
                checkpoint: None,
                summary: "existing summary".to_owned(),
                covered_messages: 2,
            }),
        ] {
            let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step(
                "provider must not be called",
            )]);
            let requests = provider.requests();
            let journal = Arc::new(FailingJournal {
                fail_attempt: matches!(fault, CompactionJournalFault::Attempt),
                fail_usage: matches!(fault, CompactionJournalFault::Usage),
                fail_compaction: matches!(fault, CompactionJournalFault::Projection),
                ..Default::default()
            });
            let mut agent = compaction_agent(
                provider,
                Vec::new(),
                Some(20),
                Arc::new(FixedCompactor {
                    outcome: Ok(dx_core::CompactionOutput {
                        summary: "unused".to_owned(),
                        chunks: 1,
                        truncated: false,
                    }),
                    called: Arc::default(),
                    prefix_len: Arc::default(),
                }),
            );

            agent.set_compactor(Arc::new(AccountingCompactor));
            agent.set_journal(Arc::clone(&journal) as Arc<dyn dx_core::AgentJournal>);
            agent.set_projection(previous.clone());

            let mut conversation = compactable_conversation(12);
            let before = conversation.clone();
            let (emitter, _events) = bounded_channel();
            let error = agent
                .run(&mut conversation, &emitter, &CancellationToken::new())
                .await
                .expect_err("journal failure must end the turn");

            let expected = match fault {
                CompactionJournalFault::Attempt => "model attempt write failed",
                CompactionJournalFault::Usage => "usage write failed",
                CompactionJournalFault::Projection => "compaction write failed",
            };

            assert!(
                matches!(error, AgentError::Journal(_)),
                "{fault:?}: {error}"
            );
            assert!(error.to_string().contains(expected), "{fault:?}: {error}");
            assert_eq!(agent.projection(), previous, "{fault:?}");
            assert_eq!(conversation, before, "{fault:?}");
            assert!(
                requests.lock().expect("request log").is_empty(),
                "{fault:?}: no provider request may follow a journal failure"
            );
        }
    }
}

struct RecordingCompactor {
    prefixes: Arc<std::sync::Mutex<Vec<String>>>,
}

#[async_trait]
impl dx_core::ContextCompactor for RecordingCompactor {
    async fn summarize(
        &self,
        _prefix: &[dx_core::Message],
        _model: &str,
        _agent: &str,
        request_prefix: &str,
        _limits: dx_core::compaction::CompactionLimits<'_>,
        _accounting: &dyn dx_core::compaction::CompactionAccounting,
        _cancel: &CancellationToken,
    ) -> Result<dx_core::CompactionOutput, dx_core::CompactionError> {
        self.prefixes
            .lock()
            .expect("prefix log")
            .push(request_prefix.to_owned());

        Ok(dx_core::CompactionOutput {
            summary: "summary".to_owned(),
            chunks: 1,
            truncated: false,
        })
    }
}

#[derive(Default)]
struct FailingJournal {
    fail_attempt: bool,
    fail_attempt_at: Option<usize>,
    fail_message_at: Option<usize>,
    fail_final_sync: bool,
    fail_sync: bool,
    syncs: AtomicUsize,
    fail_usage: bool,
    fail_compaction: bool,
    messages: Mutex<Vec<dx_core::Message>>,
    reasoning: Mutex<Vec<String>>,
    attempts: Mutex<Vec<dx_core::ModelAttempt>>,
    usage: Mutex<Vec<dx_core::UsageRecord>>,
    compactions: Mutex<Vec<dx_core::CompactionRecord>>,
    fail_dispatch: bool,
    fail_result: bool,
    dispatches: Arc<AtomicUsize>,
    results: Arc<AtomicUsize>,
}

#[async_trait]
impl dx_core::AgentJournal for FailingJournal {
    async fn record_message(
        &self,
        message: &dx_core::Message,
    ) -> Result<(), dx_core::JournalError> {
        if self.fail_message_at == Some(self.messages.lock().unwrap().len()) {
            return Err(dx_core::JournalError::new("assistant write failed"));
        }

        self.messages.lock().unwrap().push(message.clone());
        Ok(())
    }

    async fn record_reasoning(
        &self,
        reasoning: &dx_core::ReasoningRecord,
    ) -> Result<(), dx_core::JournalError> {
        self.reasoning.lock().unwrap().push(reasoning.text.clone());
        Ok(())
    }

    async fn record_model_attempt(
        &self,
        attempt: &dx_core::ModelAttempt,
    ) -> Result<(), dx_core::JournalError> {
        let failed =
            self.fail_attempt || self.fail_attempt_at == Some(self.attempts.lock().unwrap().len());

        if failed {
            return Err(dx_core::JournalError::new("model attempt write failed"));
        }

        self.attempts.lock().unwrap().push(attempt.clone());
        Ok(())
    }

    async fn record_dispatch(&self, _call: &ToolCall) -> Result<(), dx_core::JournalError> {
        self.dispatch_calls();

        if self.fail_dispatch {
            return Err(dx_core::JournalError::new("disk full before dispatch"));
        }

        Ok(())
    }

    async fn record_tool_result(
        &self,
        _result: &dx_core::ToolResult,
    ) -> Result<(), dx_core::JournalError> {
        self.result_calls();

        if self.fail_result {
            return Err(dx_core::JournalError::new("disk full after execution"));
        }

        Ok(())
    }

    async fn record_usage(
        &self,
        usage: &dx_core::UsageRecord,
    ) -> Result<Vec<dx_core::event::AgentEvent>, dx_core::JournalError> {
        if self.fail_usage {
            return Err(dx_core::JournalError::new("usage write failed"));
        }

        self.usage.lock().unwrap().push(usage.clone());
        Ok(Vec::new())
    }

    async fn record_compaction(
        &self,
        projection: &dx_core::CompactionRecord,
    ) -> Result<(), dx_core::JournalError> {
        if self.fail_compaction {
            return Err(dx_core::JournalError::new("compaction write failed"));
        }

        self.compactions.lock().unwrap().push(projection.clone());
        Ok(())
    }

    async fn sync(&self) -> Result<(), dx_core::JournalError> {
        let syncs = self.syncs.fetch_add(1, Ordering::SeqCst);

        if self.fail_sync {
            return Err(dx_core::JournalError::new("sync failed"));
        }

        if self.fail_final_sync && syncs == 1 {
            return Err(dx_core::JournalError::new("final sync failed"));
        }

        Ok(())
    }
}

fn assert_rejected_batch_journal(journal: &FailingJournal) {
    assert!(journal.messages.lock().unwrap().is_empty());
    assert_eq!(journal.usage.lock().unwrap().len(), 1);
    assert_eq!(journal.dispatches.load(Ordering::SeqCst), 0);
    assert_eq!(journal.results.load(Ordering::SeqCst), 0);
}

impl FailingJournal {
    fn dispatch_calls(&self) {
        self.dispatches.fetch_add(1, Ordering::SeqCst);
    }

    fn result_calls(&self) {
        self.results.fetch_add(1, Ordering::SeqCst);
    }
}

fn journalled_agent(journal: Arc<FailingJournal>, calls: Arc<AtomicUsize>) -> Agent {
    let mut registry = ToolRegistry::new();

    registry.register(CountingTool::new(
        "write",
        ToolEffect::Mutating,
        Arc::clone(&calls),
    ));

    let mut agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("call-1", "write")]),
            ScriptedProvider::text_step("done"),
        ])),
        Arc::new(registry),
        Policy::new(Mode::Coding),
        AgentConfig::new("test/model", "test"),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    agent.set_journal(journal);

    agent
}

#[tokio::test]
async fn journal_failure_preserves_undelivered_steering_in_order() {
    let activation = dx_core::event::SkillActivation::new(
        dx_core::event::SkillInvocation::new("review", Some("src/lib.rs".to_owned())),
        false,
        None,
        None,
        None,
    );

    for written in [0, 1] {
        let journal = Arc::new(FailingJournal {
            fail_message_at: Some(written),
            ..Default::default()
        });
        let agent = journalled_agent(journal.clone(), Arc::default());

        agent.steer_skill("first", activation.clone());
        agent.steer("second");

        let mut conversation = Conversation::new();
        let (emitter, _events) = bounded_channel();
        let error = agent
            .run(&mut conversation, &emitter, &CancellationToken::new())
            .await
            .expect_err("message write fails");

        assert!(matches!(error, AgentError::Journal(_)), "{error}");
        assert_eq!(
            conversation.messages(),
            journal.messages.lock().unwrap().as_slice()
        );
        assert_eq!(conversation.len(), written);

        let recorded: Vec<_> = conversation
            .messages()
            .iter()
            .map(|message| message.text())
            .collect();
        let pending = agent.take_pending_steering_entries();
        let all: Vec<_> = recorded
            .iter()
            .cloned()
            .chain(pending.iter().map(|entry| entry.text.clone()))
            .collect();

        assert_eq!(all, ["first", "second"]);
        assert_eq!(pending.len(), 2 - written);

        match written {
            0 => {
                assert_eq!(pending[0].skill.as_ref(), Some(&activation));
                assert_eq!(pending[1].skill, None);
            }
            _ => {
                assert_eq!(
                    conversation.messages()[0].skill_invocation(),
                    Some(&activation.invocation)
                );
                assert_eq!(pending[0].skill, None);
            }
        }
    }
}

#[tokio::test]
async fn journal_failure_at_final_sync_overrides_cancellation_and_provider_errors() {
    let cancel = CancellationToken::new();
    let providers: [(&str, Arc<dyn Provider>); 2] = [
        (
            "provider",
            Arc::new(ScriptedProvider::new(vec![vec![Err(
                ProviderError::Other("upstream failed".into()),
            )]])),
        ),
        (
            "cancelled",
            Arc::new(StallingProvider {
                cancel: cancel.clone(),
            }),
        ),
    ];

    for (cause, provider) in providers {
        let mut agent = Agent::new(
            provider,
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            AgentConfig::new("test/model", "test agent"),
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );

        agent.set_journal(Arc::new(FailingJournal {
            fail_final_sync: true,
            ..Default::default()
        }));

        let (emitter, mut events) = bounded_channel();
        let error = agent
            .run(&mut Conversation::new(), &emitter, &cancel)
            .await
            .unwrap_err();

        assert!(matches!(error, AgentError::Journal(_)), "{error}");
        assert!(error.to_string().contains("final sync failed"), "{error}");
        assert!(error.to_string().contains(cause), "{error}");
        assert_journal_turn_failure(&mut events, "final sync failed");
    }
}

#[tokio::test]
async fn journal_failure_before_attempt_or_assistant_persistence_closes_the_turn() {
    for fail_attempt in [true, false] {
        let calls = Arc::new(AtomicUsize::new(0));
        let agent = journalled_agent(
            Arc::new(FailingJournal {
                fail_attempt,
                fail_message_at: (!fail_attempt).then_some(0),
                ..FailingJournal::default()
            }),
            Arc::clone(&calls),
        );
        let (emitter, mut events) = bounded_channel();
        let mut conversation = Conversation::new();
        let error = agent
            .run(&mut conversation, &emitter, &CancellationToken::new())
            .await
            .unwrap_err();

        assert!(matches!(error, AgentError::Journal(_)), "{error}");
        assert!(conversation.messages().is_empty());
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        let observed = assert_journal_turn_failure(
            &mut events,
            if fail_attempt {
                "model attempt write failed"
            } else {
                "assistant write failed"
            },
        );
        assert_eq!(
            observed
                .iter()
                .filter(|event| matches!(event, AgentEvent::ModelStarted { .. }))
                .count(),
            usize::from(!fail_attempt)
        );
    }
}

#[tokio::test]
async fn a_journal_failure_before_dispatch_never_executes_the_tool() {
    let calls = Arc::new(AtomicUsize::new(0));
    let journal = Arc::new(FailingJournal {
        fail_dispatch: true,
        fail_result: false,
        ..FailingJournal::default()
    });
    let agent = journalled_agent(journal, Arc::clone(&calls));
    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();
    let error = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect_err("journal failure");

    assert!(matches!(error, AgentError::Journal(_)), "{error}");
    assert_journal_turn_failure(&mut events, "disk full before dispatch");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(
        conversation.unanswered_tool_calls().is_empty(),
        "a dispatch-journal failure left a call unanswered: {:?}",
        conversation.unanswered_tool_calls()
    );
}

#[tokio::test]
async fn a_result_journal_failure_keeps_the_dispatch_intent_for_resume() {
    let calls = Arc::new(AtomicUsize::new(0));
    let journal = Arc::new(FailingJournal {
        fail_dispatch: false,
        fail_result: true,
        ..FailingJournal::default()
    });
    let agent = journalled_agent(Arc::clone(&journal), Arc::clone(&calls));
    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();
    let error = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect_err("journal failure");

    assert!(matches!(error, AgentError::Journal(_)), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(journal.dispatches.load(Ordering::SeqCst), 1);
    assert_journal_turn_failure(&mut events, "disk full after execution");

    // The assistant message carrying the call is already in the conversation, so
    // the turn must still leave a result for it: a provider rejects the next
    // request when a tool call has no result.
    assert!(
        conversation.unanswered_tool_calls().is_empty(),
        "a result-journal failure left a call unanswered: {:?}",
        conversation.unanswered_tool_calls()
    );
}

fn assert_journal_turn_failure(
    events: &mut mpsc::Receiver<BoundedEvent>,
    cause: &str,
) -> Vec<AgentEvent> {
    let observed: Vec<_> =
        std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();
    let terminal: Vec<_> = observed
        .iter()
        .filter(|event| {
            matches!(
                event,
                AgentEvent::TurnStarted { .. }
                    | AgentEvent::Error { .. }
                    | AgentEvent::TurnFinished { .. }
            )
        })
        .collect();
    assert!(
        matches!(terminal.as_slice(), [AgentEvent::TurnStarted { .. }, AgentEvent::Error { message }, AgentEvent::TurnFinished { reason, .. }]
        if message.contains(cause) && *reason == TurnFinishReason::Error),
        "{terminal:?}"
    );
    observed
}

/// A journal failure on the first result must not strand the rest of the batch.
#[tokio::test]
async fn a_result_journal_failure_answers_every_call_it_never_reached() {
    let calls = Arc::new(AtomicUsize::new(0));
    let journal = Arc::new(FailingJournal {
        fail_dispatch: false,
        fail_result: true,
        ..FailingJournal::default()
    });

    let mut registry = ToolRegistry::new();

    registry.register(CountingTool::new(
        "write",
        ToolEffect::Mutating,
        Arc::clone(&calls),
    ));

    let mut agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("call-1", "write"), call("call-2", "write")]),
            ScriptedProvider::text_step("done"),
        ])),
        Arc::new(registry),
        Policy::new(Mode::Coding),
        AgentConfig::new("test/model", "test"),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    agent.set_journal(journal);

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();
    let error = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect_err("journal failure");

    assert!(matches!(error, AgentError::Journal(_)), "{error}");
    // Only the first call ran; the journal refused to record its result, so the
    // second call must never start and must still be answered.
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(
        conversation.unanswered_tool_calls().is_empty(),
        "the batch left calls unanswered: {:?}",
        conversation.unanswered_tool_calls()
    );
}

/// A user cancel during compaction ends the turn as cancelled, never as a
/// failed turn, whether or not an earlier projection could carry it forward.
#[tokio::test]
async fn cancelled_compaction_ends_the_turn_as_cancelled_and_retains_the_context() {
    let earlier = dx_core::Projection {
        checkpoint: None,
        summary: "earlier summary".to_owned(),
        covered_messages: 2,
    };

    for previous in [None, Some(earlier)] {
        let called = Arc::new(AtomicUsize::new(0));
        let mut config = AgentConfig::new("test/model", "you are a test agent");

        config.model.context_limit = Some(TEST_CONTEXT_LIMIT);
        config.model.max_output_tokens = Some(20);

        // No scripted steps: a turn that continued past the cancel would fail
        // on its model request instead of reporting the cancel.
        let mut agent = Agent::new(
            Arc::new(ScriptedProvider::new(vec![])),
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            config,
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );

        agent.set_compactor(Arc::new(FixedCompactor {
            outcome: Err(dx_core::CompactionError::Cancelled),
            called: Arc::clone(&called),
            prefix_len: Arc::new(AtomicUsize::new(0)),
        }));
        agent.set_projection(previous.clone());

        let mut conversation = compactable_conversation(12);
        let before = conversation.clone();
        let (emitter, mut events) = bounded_channel();
        let cancel = CancellationToken::new();
        let error = agent
            .run(&mut conversation, &emitter, &cancel)
            .await
            .expect_err("cancelled compaction");

        assert!(
            matches!(error, AgentError::Cancelled),
            "{previous:?}: {error}"
        );
        assert_eq!(called.load(Ordering::SeqCst), 1, "{previous:?}");
        assert_eq!(conversation, before, "{previous:?}");
        assert_eq!(agent.projection(), previous);

        let observed: Vec<_> =
            std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();

        assert!(
            !observed
                .iter()
                .any(|event| matches!(event, AgentEvent::Error { .. })),
            "{previous:?}: {observed:?}"
        );
        assert!(
            matches!(observed.last(), Some(AgentEvent::TurnFinished { reason, .. }) if *reason == TurnFinishReason::Cancelled),
            "{previous:?}: {observed:?}"
        );
    }
}

/// A window with nothing safe to compact must still run its turn.
///
/// "No safe compactable prefix" is not a compaction failure: with a small
/// window the static system and tool estimate alone can reach the trigger before
/// the first request, and ending the turn there would make the fallback window
/// unusable rather than merely uncompacted.
#[tokio::test]
async fn a_window_with_nothing_to_compact_still_runs_the_turn() {
    let mut config = AgentConfig::new("test/model", "you are a test agent");

    config.model.context_limit = Some(500);
    config.model.max_output_tokens = Some(50);

    let mut agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_step(
            "answer",
        )])),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    agent.set_compactor(Arc::new(FixedCompactor {
        outcome: Ok(dx_core::CompactionOutput {
            summary: "unused".to_owned(),
            chunks: 1,
            truncated: false,
        }),
        called: Arc::new(AtomicUsize::new(0)),
        prefix_len: Arc::new(AtomicUsize::new(0)),
    }));

    let mut conversation = Conversation::new();

    // One message: it fills the trigger, and a single message can never be cut
    // into a summarized prefix plus a retained suffix.
    conversation.push_user_text("hello ".repeat(400));

    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("a window with nothing to compact must not fail the turn");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);

    let mut message = None;

    while let Ok(event) = events.try_recv() {
        if let AgentEvent::Warning { message: warning } = event.event
            && warning.contains("no safe compactable prefix")
        {
            message = Some(warning);
        }
    }

    let message = message.expect("the turn continued silently instead of reporting it");

    // The diagnostic is shown as one sentence, so the line continuation in the
    // source must not join the words it wraps.
    assert!(
        message.contains("already fills the retention budget"),
        "unexpected warning text: {message}"
    );
}

/// A configured threshold starts compaction before the reserve crossing; with
/// nothing configured the same conversation stays uncompacted.
#[tokio::test]
async fn a_configured_compaction_threshold_starts_compaction_earlier() {
    let called = Arc::new(AtomicUsize::new(0));
    let mut config = AgentConfig::new("test/model", "you are a test agent");

    config.model.context_limit = Some(TEST_CONTEXT_LIMIT);

    let mut agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![
            ScriptedProvider::text_step("first"),
            ScriptedProvider::text_step("second"),
        ])),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    agent.set_compactor(Arc::new(FixedCompactor {
        outcome: Ok(dx_core::CompactionOutput {
            summary: "early summary".to_owned(),
            chunks: 1,
            truncated: false,
        }),
        called: Arc::clone(&called),
        prefix_len: Arc::new(AtomicUsize::new(0)),
    }));

    // Nine large turns exceed the 20,000 token retention budget, so a safe cut
    // exists, but they stay under the reserve crossing at 40,000 - 16,384, so
    // only the configured percentage can start compaction here.
    let mut conversation = compactable_conversation(9);
    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut uncompacted = conversation.clone();

    agent
        .run(&mut uncompacted, &emitter, &cancel)
        .await
        .expect("turn without a configured threshold");

    assert_eq!(called.load(Ordering::SeqCst), 0);
    assert!(agent.projection().is_none());

    agent.set_model_profile(AgentModelProfile {
        model: "test/model".to_owned(),
        context_limit: Some(TEST_CONTEXT_LIMIT),
        max_output_tokens: None,
        compaction_threshold_percent: Some(30),
        supports_images: None,
        supports_reasoning: None,
        supports_parallel_tool_calls: None,
    });

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("turn with a configured threshold");

    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert!(agent.projection().is_some());
}

/// An early-only crossing with nothing safe to summarize must neither add a
/// warning nor force a summary: the request goes out normally.
#[tokio::test]
async fn an_early_compaction_threshold_with_nothing_to_compact_stays_silent() {
    let called = Arc::new(AtomicUsize::new(0));
    let mut config = AgentConfig::new("test/model", "you are a test agent");

    config.model.context_limit = Some(TEST_CONTEXT_LIMIT);
    config.model.compaction_threshold_percent = Some(10);

    let mut agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_step(
            "answer",
        )])),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    agent.set_compactor(Arc::new(FixedCompactor {
        outcome: Ok(dx_core::CompactionOutput {
            summary: "unused".to_owned(),
            chunks: 1,
            truncated: false,
        }),
        called: Arc::clone(&called),
        prefix_len: Arc::new(AtomicUsize::new(0)),
    }));

    let mut conversation = Conversation::new();

    // About 6,000 estimated tokens: past the 10% crossing at 4,000, far below
    // the reserve crossing at 23,616, and one message can never be split into a
    // summarized prefix and a kept suffix.
    conversation.push_user_text("x".repeat(24_000));

    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("an early threshold with nothing to compact must not fail the turn");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(called.load(Ordering::SeqCst), 0);

    let observed: Vec<_> =
        std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();

    assert!(
        observed
            .iter()
            .any(|event| matches!(event, AgentEvent::TextDelta { text } if text == "answer")),
        "the turn must still answer: {observed:?}"
    );
    assert!(
        !observed
            .iter()
            .any(|event| matches!(event, AgentEvent::CompactionStarted { .. })),
        "nothing safe can be summarized: {observed:?}"
    );
    assert!(
        !observed
            .iter()
            .any(|event| matches!(event, AgentEvent::Warning { .. })),
        "an early-only crossing must not warn about a missing cut: {observed:?}"
    );
}

/// A backend that enforces `estimated input + max_tokens <= window`, the rule
/// Chat Completions endpoints apply, so an unaffordable request fails the turn
/// instead of being sent.
struct WindowEnforcingProvider {
    window: u64,
    steps: Mutex<VecDeque<Step>>,
    requests: Arc<Mutex<Vec<ProviderRequest>>>,
    rejected: Arc<AtomicUsize>,
}

impl WindowEnforcingProvider {
    fn new(window: u64, steps: Vec<Step>) -> Self {
        Self {
            window,
            steps: Mutex::new(steps.into()),
            requests: Arc::new(Mutex::new(Vec::new())),
            rejected: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn estimate(request: &ProviderRequest) -> u64 {
        estimate_projected(
            &request.messages,
            None,
            &request.tools,
            estimate_tokens(&request.system),
        )
    }
}

#[async_trait]
impl Provider for WindowEnforcingProvider {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(Vec::new())
    }

    fn stream(&self, request: ProviderRequest) -> ProviderStream {
        let estimated = Self::estimate(&request);
        let requested = request.max_output_tokens.map(u64::from).unwrap_or(0);

        self.requests
            .lock()
            .expect("request log")
            .push(request.clone());

        if estimated.saturating_add(requested) > self.window {
            self.rejected.fetch_add(1, Ordering::SeqCst);

            return Box::pin(futures_util::stream::iter(vec![Err(
                ProviderError::Upstream {
                    status: 400,
                    message: format!(
                        "context length exceeded: {estimated} input tokens + {requested} \
                         max_tokens exceed the {} token window",
                        self.window
                    ),
                    retry_after_ms: None,
                },
            )]));
        }

        let step = self
            .steps
            .lock()
            .expect("script lock")
            .pop_front()
            .unwrap_or_default();

        Box::pin(futures_util::stream::iter(step))
    }
}

fn push_window_sized_turn(conversation: &mut Conversation, index: usize) {
    conversation.push_user_text(format!("turn {index}\n{}", "x".repeat(34_000)));
    conversation.push(dx_core::Message::assistant(vec![Content::text(
        "y".repeat(34_000),
    )]));
}

/// The trigger has to account for the output budget the request sends.
///
/// The conversation fills the window minus a 40,000 token output budget but not
/// the window minus the fixed 16,384 reserve, so only the budget the request
/// asks for makes the next request unaffordable.
#[tokio::test]
async fn the_compaction_trigger_accounts_for_the_output_budget_it_sends() {
    const WINDOW: u64 = 200_000;
    const OUTPUT_BUDGET: u32 = 40_000;

    let compactions = Arc::new(AtomicUsize::new(0));
    let provider =
        WindowEnforcingProvider::new(WINDOW, vec![ScriptedProvider::text_step("answer")]);
    let requests = Arc::clone(&provider.requests);
    let rejected = Arc::clone(&provider.rejected);
    let mut config = AgentConfig::new("test/model", "you are a test agent");

    config.model.context_limit = Some(WINDOW);
    config.model.max_output_tokens = Some(OUTPUT_BUDGET);

    let mut agent = Agent::new(
        Arc::new(provider),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        config.clone(),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    agent.set_compactor(Arc::new(FixedCompactor {
        outcome: Ok(dx_core::CompactionOutput {
            summary: "summary of the earlier turns".to_owned(),
            chunks: 1,
            truncated: false,
        }),
        called: Arc::clone(&compactions),
        prefix_len: Arc::new(AtomicUsize::new(0)),
    }));

    let mut conversation = Conversation::new();

    for index in 0..10 {
        push_window_sized_turn(&mut conversation, index);
    }

    let estimated = estimate_projected(
        conversation.messages(),
        None,
        &[],
        estimate_tokens(agent.system_prompt()),
    );

    assert!(
        estimated + COMPACTION_RESERVE_TOKENS < WINDOW,
        "the fixed reserve alone must not trigger: {estimated}"
    );
    assert!(
        estimated + u64::from(OUTPUT_BUDGET) >= WINDOW,
        "the output budget must trigger: {estimated}"
    );

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("the compacted request must fit the window");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    // A split turn summarizes its history and its current prefix separately, so
    // the compactor runs more than once for one compaction.
    assert!(
        compactions.load(Ordering::SeqCst) > 0,
        "the context is compacted before the request"
    );
    assert_eq!(
        rejected.load(Ordering::SeqCst),
        0,
        "no request was rejected"
    );
    assert!(agent.projection().is_some());

    let requests = requests.lock().expect("request log");

    assert_eq!(requests.len(), 1, "only the compacted request is sent");

    let sent = &requests[0];
    let sent_estimate = WindowEnforcingProvider::estimate(sent);
    let sent_budget = u64::from(sent.max_output_tokens.expect("output budget"));

    assert!(
        sent_estimate + sent_budget <= WINDOW,
        "the sent request must fit the window: {sent_estimate} + {sent_budget}"
    );
}

/// A provider rejection for exceeding the model context window, in the shape
/// OpenAI-compatible routes use.
fn context_overflow_error() -> ProviderError {
    ProviderError::Upstream {
        status: 400,
        message: "This model's maximum context length is 32000 tokens. However, you \
                  requested 40000 tokens (38000 in the messages, 2000 in the completion). \
                  Please reduce the length of the messages."
            .to_owned(),
        retry_after_ms: None,
    }
}

fn compaction_agent(
    provider: ScriptedProvider,
    tools: Vec<Box<dyn Tool>>,
    max_output_tokens: Option<u32>,
    compactor: Arc<dyn dx_core::ContextCompactor>,
) -> Agent {
    let mut registry = ToolRegistry::new();

    for tool in tools {
        registry.register_arc(Arc::from(tool));
    }

    let mut config = AgentConfig::new("test/model", "you are a test agent");

    config.model.context_limit = Some(TEST_CONTEXT_LIMIT);
    config.model.max_output_tokens = max_output_tokens;

    let mut agent = Agent::new(
        Arc::new(provider),
        Arc::new(registry),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    agent.set_compactor(compactor);

    agent
}

#[tokio::test]
async fn a_provider_context_overflow_forces_compaction_and_retries_to_success() {
    let called = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(vec![
        vec![Err(context_overflow_error())],
        ScriptedProvider::text_step("recovered"),
    ]);
    let requests = provider.requests();
    let agent = compaction_agent(
        provider,
        Vec::new(),
        Some(20),
        Arc::new(FixedCompactor {
            outcome: Ok(dx_core::CompactionOutput {
                summary: "a compact summary".to_owned(),
                chunks: 1,
                truncated: false,
            }),
            called: Arc::clone(&called),
            prefix_len: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let mut conversation = compactable_conversation(9);
    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("the bounded retry must fit the window");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(called.load(Ordering::SeqCst), 1);
    assert!(agent.projection().is_some());

    let requests = requests.lock().expect("request log");

    assert_eq!(requests.len(), 2, "one rejected request and one retry");
    assert!(
        requests[1].messages.len() < requests[0].messages.len(),
        "the retry must carry the compacted history"
    );
    assert!(
        requests[1]
            .system
            .contains("[earlier conversation summary]")
    );

    let observed: Vec<_> =
        std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();

    assert!(
        observed.iter().any(|event| matches!(
            event,
            AgentEvent::Warning { message } if message.contains("context length")
        )),
        "{observed:?}"
    );
    assert!(
        observed
            .iter()
            .any(|event| matches!(event, AgentEvent::CompactionFinished { .. })),
        "{observed:?}"
    );
}

#[tokio::test]
async fn a_context_overflow_after_a_tool_step_retries_without_replaying_the_tool() {
    let tool_calls = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::tool_step(vec![call("call-1", "count")]),
        vec![Err(context_overflow_error())],
        ScriptedProvider::text_step("done"),
    ]);
    let requests = provider.requests();
    let agent = compaction_agent(
        provider,
        vec![Box::new(CountingTool::new(
            "count",
            ToolEffect::ReadOnly,
            Arc::clone(&tool_calls),
        ))],
        Some(20),
        Arc::new(FixedCompactor {
            outcome: Ok(dx_core::CompactionOutput {
                summary: "tool turn summary".to_owned(),
                chunks: 1,
                truncated: false,
            }),
            called: Arc::new(AtomicUsize::new(0)),
            prefix_len: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let mut conversation = compactable_conversation(9);
    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("the turn recovers after one tool step");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(
        tool_calls.load(Ordering::SeqCst),
        1,
        "a rejected next request must not replay the completed tool call"
    );

    let results: Vec<_> = conversation
        .messages()
        .iter()
        .flat_map(dx_core::Message::results)
        .collect();

    assert_eq!(results.len(), 1, "{results:?}");
    assert_eq!(results[0].call_id.as_str(), "call-1");

    let requests = requests.lock().expect("request log");

    assert_eq!(requests.len(), 3, "tool call, rejected request, retry");
    assert_eq!(
        requests[2]
            .messages
            .iter()
            .flat_map(dx_core::Message::results)
            .filter(|result| result.call_id.as_str() == "call-1")
            .count(),
        1,
        "the retry must carry the tool result exactly once"
    );
}

#[tokio::test]
async fn repeated_context_overflow_is_bounded_and_fails_clearly() {
    let provider = ScriptedProvider::new(vec![
        vec![Err(context_overflow_error())],
        vec![Err(context_overflow_error())],
        vec![Err(context_overflow_error())],
        vec![Err(context_overflow_error())],
    ]);
    let requests = provider.requests();
    let agent = compaction_agent(
        provider,
        Vec::new(),
        Some(20),
        Arc::new(FixedCompactor {
            outcome: Ok(dx_core::CompactionOutput {
                summary: "summary".to_owned(),
                chunks: 1,
                truncated: false,
            }),
            called: Arc::new(AtomicUsize::new(0)),
            prefix_len: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let mut conversation = compactable_conversation(9);
    let before = conversation.clone();
    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let error = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect_err("recovery must give up after its bound");

    assert!(
        matches!(error, AgentError::ContextOverflow(_)),
        "unexpected error: {error}"
    );
    assert!(error.to_string().contains("context window"), "{error}");
    assert_eq!(
        requests.lock().expect("request log").len(),
        3,
        "one initial request plus two bounded recoveries"
    );
    assert_eq!(conversation, before, "history must not be rewritten");
}

#[tokio::test]
async fn overflow_with_a_failing_compaction_retries_with_a_reduced_output_budget() {
    let provider = ScriptedProvider::new(vec![
        vec![Err(context_overflow_error())],
        ScriptedProvider::text_step("recovered"),
    ]);
    let requests = provider.requests();
    let agent = compaction_agent(
        provider,
        Vec::new(),
        Some(64),
        Arc::new(FixedCompactor {
            outcome: Err(dx_core::CompactionError::Failed(
                "summary provider failed".to_owned(),
            )),
            called: Arc::new(AtomicUsize::new(0)),
            prefix_len: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let mut conversation = compactable_conversation(9);
    let original = conversation.clone();
    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("the reduced output budget fits the window");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert!(
        agent.projection().is_none(),
        "a failed summary must not commit a projection"
    );

    let requests = requests.lock().expect("request log");

    assert_eq!(requests.len(), 2, "rejected request then reduced retry");
    assert_eq!(requests[0].max_output_tokens, Some(64));
    assert_eq!(requests[1].max_output_tokens, Some(32));
    assert!(
        conversation.messages().starts_with(original.messages()),
        "the original conversation must be retained"
    );

    let observed: Vec<_> =
        std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();

    assert!(
        observed.iter().any(|event| matches!(
            event,
            AgentEvent::Warning { message }
                if message.contains("compaction could not preserve room")
                    && message.contains("32 tokens")
        )),
        "{observed:?}"
    );
}

#[tokio::test]
async fn overflow_with_a_journal_failing_compaction_never_retries() {
    for fault in [
        CompactionJournalFault::Attempt,
        CompactionJournalFault::Usage,
        CompactionJournalFault::Projection,
    ] {
        let provider = ScriptedProvider::new(vec![vec![Err(context_overflow_error())]]);
        let requests = provider.requests();
        let journal = Arc::new(FailingJournal {
            fail_attempt_at: matches!(fault, CompactionJournalFault::Attempt).then_some(1),
            fail_usage: matches!(fault, CompactionJournalFault::Usage),
            fail_compaction: matches!(fault, CompactionJournalFault::Projection),
            ..Default::default()
        });
        let mut agent = compaction_agent(
            provider,
            Vec::new(),
            Some(64),
            Arc::new(FixedCompactor {
                outcome: Ok(dx_core::CompactionOutput {
                    summary: "unused".to_owned(),
                    chunks: 1,
                    truncated: false,
                }),
                called: Arc::default(),
                prefix_len: Arc::default(),
            }),
        );

        agent.set_compactor(Arc::new(AccountingCompactor));
        agent.set_journal(Arc::clone(&journal) as Arc<dyn dx_core::AgentJournal>);

        let mut conversation = compactable_conversation(9);
        let before = conversation.clone();
        let (emitter, mut events) = bounded_channel();
        let error = agent
            .run(&mut conversation, &emitter, &CancellationToken::new())
            .await
            .expect_err("journal failure must stop overflow recovery");

        assert!(
            matches!(error, AgentError::Journal(_)),
            "{fault:?}: {error}"
        );
        assert_eq!(
            requests.lock().expect("request log").len(),
            1,
            "{fault:?}: a journal failure must not become a retry"
        );
        assert!(agent.projection().is_none(), "{fault:?}");
        assert_eq!(conversation, before, "{fault:?}");

        let observed: Vec<_> =
            std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();

        assert!(
            !observed.iter().any(|event| matches!(
                event,
                AgentEvent::Warning { message } if message.contains("reduced output budget")
            )),
            "{fault:?}: {observed:?}"
        );
    }
}

#[tokio::test]
async fn overflow_with_a_failing_compaction_and_no_output_room_fails_clearly() {
    let provider = ScriptedProvider::new(vec![vec![Err(context_overflow_error())]]);
    let requests = provider.requests();
    let agent = compaction_agent(
        provider,
        Vec::new(),
        Some(1),
        Arc::new(FixedCompactor {
            outcome: Err(dx_core::CompactionError::Failed(
                "summary provider failed".to_owned(),
            )),
            called: Arc::new(AtomicUsize::new(0)),
            prefix_len: Arc::new(AtomicUsize::new(0)),
        }),
    );
    let mut conversation = compactable_conversation(9);
    let before = conversation.clone();
    let (emitter, _events) = bounded_channel();
    let error = agent
        .run(&mut conversation, &emitter, &CancellationToken::new())
        .await
        .expect_err("no recovery remains");

    assert!(
        matches!(error, AgentError::ContextOverflow(_)),
        "unexpected error: {error}"
    );
    let message = error.to_string();

    assert!(message.contains("compaction also failed"), "{message}");
    assert!(message.contains("summary provider failed"), "{message}");
    assert_eq!(requests.lock().expect("request log").len(), 1);
    assert!(agent.projection().is_none());
    assert_eq!(conversation, before);
}

#[tokio::test]
async fn an_oversized_summary_is_capped_before_projection_and_journal() {
    const OUTPUT_BUDGET: u32 = 4_000;
    let journal = Arc::new(FailingJournal::default());
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("done")]);
    let called = Arc::new(AtomicUsize::new(0));
    let mut agent = compaction_agent(
        provider,
        Vec::new(),
        Some(OUTPUT_BUDGET),
        Arc::new(FixedCompactor {
            outcome: Ok(dx_core::CompactionOutput {
                summary: "é".repeat(500_000),
                chunks: 1,
                truncated: false,
            }),
            called: Arc::clone(&called),
            prefix_len: Arc::new(AtomicUsize::new(0)),
        }),
    );

    agent.set_journal(Arc::clone(&journal) as Arc<dyn dx_core::AgentJournal>);

    let limits = dx_core::compaction::CompactionLimits {
        instructions: "",
        context_limit: TEST_CONTEXT_LIMIT,
        max_output_tokens: Some(OUTPUT_BUDGET),
    };
    let limit = dx_core::compaction::summary_byte_limit(limits);
    let mut conversation = compactable_conversation(10);
    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let outcome = agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("an oversized summary must not prevent the turn");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);
    assert_eq!(called.load(Ordering::SeqCst), 1);

    let projection = agent.projection().expect("projection");

    assert!(
        projection.summary.len() <= limit,
        "summary {} bytes exceeds {limit}",
        projection.summary.len()
    );
    assert!(projection.summary.contains("summary truncated"));

    let compactions = journal.compactions.lock().unwrap();

    assert_eq!(compactions.len(), 1);
    assert_eq!(compactions[0].summary, projection.summary);

    let observed: Vec<_> =
        std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();

    assert!(
        observed.iter().any(|event| matches!(
            event,
            AgentEvent::Warning { message } if message.contains("summary was truncated")
        )),
        "{observed:?}"
    );
    assert!(
        observed.iter().any(|event| matches!(
            event,
            AgentEvent::CompactionFinished { summary_chars, .. }
                if *summary_chars <= projection.summary.chars().count()
        )),
        "{observed:?}"
    );
}

#[tokio::test]
async fn tool_results_and_errors_are_bounded_by_the_agent_output_limit() {
    const LIMIT: usize = 4_096;
    let mut registry = ToolRegistry::new();

    registry.register(HugeOutputTool);
    registry.register(HugeErrorTool);

    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::tool_step(vec![
            ToolCall::new("call-ok", "huge", json!({})),
            ToolCall::new("call-err", "huge-error", json!({})),
        ]),
        ScriptedProvider::text_step("done"),
    ]);
    let mut context = ToolContext::new("/tmp/project".into(), "/tmp/project".into());

    context.max_output_bytes = LIMIT;

    let agent = Agent::new(
        Arc::new(provider),
        Arc::new(registry),
        Policy::new(Mode::Coding),
        AgentConfig::new("test/model", "you are a test agent"),
        context,
    );
    let mut conversation = Conversation::new();
    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("the turn succeeds with bounded results");

    let results: Vec<_> = conversation
        .messages()
        .iter()
        .flat_map(dx_core::Message::results)
        .collect();

    assert_eq!(results.len(), 2);

    for result in &results {
        assert!(
            result.content.len() <= LIMIT,
            "{} result is {} bytes",
            result.call_id,
            result.content.len()
        );
        assert!(
            result.truncated,
            "{} was not marked truncated",
            result.call_id
        );
        assert!(
            result.content.is_char_boundary(result.content.len()),
            "{} split a character",
            result.call_id
        );
        assert!(result.content.contains("truncated"));
    }
    assert!(results[0].content.starts_with('é'));
    assert!(results[0].status == ToolStatus::Ok);
    assert!(results[1].content.starts_with('x'));
    assert!(results[1].status == ToolStatus::Error);

    let observed: Vec<_> =
        std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();
    let event_results: Vec<_> = observed
        .iter()
        .filter_map(|event| match event {
            AgentEvent::ToolResult { content, .. } => Some(content),
            _ => None,
        })
        .collect();

    assert_eq!(event_results.len(), 2);

    for content in event_results {
        assert!(
            content.len() <= LIMIT,
            "event content is {} bytes",
            content.len()
        );
    }
}

// ---------------------------------------------------------------------------
// Side requests (`/btw`)
// ---------------------------------------------------------------------------

#[test]
fn a_side_request_carries_the_conversation_without_tools() {
    let provider = ScriptedProvider::new(Vec::new());
    let agent = agent_with(provider, Vec::new(), Mode::Coding);
    let mut conversation = Conversation::new();
    conversation.push_user_text("why is the build slow?");

    let request = agent.side_request(&conversation, "what does the sandbox deny?");

    assert!(request.tools.is_empty(), "{:?}", request.tools);
    assert_eq!(request.messages.len(), 2, "{:?}", request.messages);

    let last = request.messages.last().expect("the side question").text();

    assert!(last.contains("what does the sandbox deny?"), "{last}");
    assert_eq!(request.system, agent.system_prompt());
}

/// Both `/btw` paths frame the question identically: a tool-less prose answer.
///
/// The side request reuses the main system prompt, which tells the model to
/// inspect files, while carrying no tools. Without the framing a model writes
/// its tool-call markup out as text instead of answering.
#[test]
fn a_side_request_tells_the_model_its_reply_carries_no_tools() {
    let provider = ScriptedProvider::new(Vec::new());
    let mut agent = agent_with(provider, Vec::new(), Mode::Coding);
    let question = "what does the sandbox deny?";
    let mut conversation = Conversation::new();

    conversation.push_user_text("why is the build slow?");

    let snapshot = dx_core::agent::ConversationSnapshot::default();

    snapshot.publish(
        std::sync::Arc::new(vec![dx_core::Message::user_text("first")]),
        None,
    );
    agent.set_snapshot(snapshot);

    let requests = [
        ("side_request", agent.side_request(&conversation, question)),
        (
            "side_request_snapshot",
            agent
                .side_request_snapshot(question)
                .expect("the snapshot was published"),
        ),
    ];

    for (path, request) in requests {
        assert!(request.tools.is_empty(), "{path}: {:?}", request.tools);
        assert_eq!(request.system, agent.system_prompt(), "{path}");

        let framed = request.messages.last().expect("the side question").text();

        assert!(framed.ends_with(question), "{path}: {framed}");
        assert!(
            framed.contains("No tools are available"),
            "{path} never said the reply is tool-less: {framed}"
        );
        assert!(
            framed.contains("prose"),
            "{path} never asked for a prose answer: {framed}"
        );

        // The framing belongs to the appended question alone: the conversation
        // it is answered from is sent unchanged.
        assert!(
            request
                .messages
                .iter()
                .rev()
                .skip(1)
                .all(|message| !message.text().contains("No tools are available")),
            "{path} framed a conversation message: {:?}",
            request.messages
        );
    }
}

#[test]
fn a_side_request_snapshot_needs_a_published_conversation() {
    let provider = ScriptedProvider::new(Vec::new());
    let mut agent = agent_with(provider, Vec::new(), Mode::Coding);
    let snapshot = dx_core::agent::ConversationSnapshot::default();

    assert!(agent.side_request_snapshot("q").is_none());

    snapshot.publish(
        std::sync::Arc::new(vec![
            dx_core::Message::user_text("first"),
            dx_core::Message::assistant(vec![Content::text("reply")]),
        ]),
        None,
    );
    agent.set_snapshot(snapshot);

    let request = agent
        .side_request_snapshot("q")
        .expect("snapshot published");

    assert!(request.tools.is_empty());
    assert_eq!(request.messages.len(), 3);
}

#[tokio::test]
async fn a_running_turn_publishes_what_it_sent() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("answer")]);
    let requests = provider.requests();
    let mut agent = agent_with(provider, Vec::new(), Mode::Coding);
    let snapshot = dx_core::agent::ConversationSnapshot::default();

    agent.set_snapshot(snapshot.clone());

    let mut conversation = Conversation::new();
    conversation.push_user_text("first prompt");

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("the turn runs");

    let published = snapshot.read().expect("the turn published its messages");
    let sent = requests.lock().expect("request log");

    assert_eq!(published.len(), sent[0].messages.len());
    assert_eq!(published[0].text(), "first prompt");
}

#[tokio::test]
async fn a_step_builds_one_projection_for_the_request_and_the_snapshot() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("answer")]);
    let requests = provider.requests();
    let mut agent = agent_with(provider, Vec::new(), Mode::Coding);
    let snapshot = dx_core::agent::ConversationSnapshot::default();

    agent.set_snapshot(snapshot.clone());

    let mut conversation = Conversation::new();
    conversation.push_user_text("first prompt");

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("the turn runs");

    let published = snapshot.read().expect("the turn published its messages");
    let sent = requests.lock().expect("request log");

    // One projection per step: the side-question snapshot and the request hold
    // the same allocation, so a long conversation is never copied twice.
    assert!(
        std::sync::Arc::ptr_eq(&published, &sent[0].messages),
        "the snapshot and the request copied the conversation separately"
    );
    assert_eq!(*published, *sent[0].messages);

    // The snapshot is a frozen view of what the step sent: a conversation that
    // grows afterwards never reaches it or a side question built from it.
    conversation.push_user_text("later prompt");

    assert!(
        !published
            .iter()
            .any(|message| message.text() == "later prompt"),
        "the snapshot followed the conversation: {published:?}"
    );

    let side = agent
        .side_request_snapshot("q")
        .expect("the turn published its messages");

    assert!(
        !side
            .messages
            .iter()
            .any(|message| message.text() == "later prompt"),
        "the side request followed the conversation: {:?}",
        side.messages
    );
}

#[tokio::test]
async fn a_projection_summary_rides_the_system_prompt_not_the_messages() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("answer")]);
    let requests = provider.requests();
    let mut agent = agent_with(provider, Vec::new(), Mode::Coding);
    let snapshot = dx_core::agent::ConversationSnapshot::default();

    agent.set_snapshot(snapshot.clone());
    agent.set_projection(Some(dx_core::Projection {
        checkpoint: None,
        summary: "earlier turns".to_owned(),
        covered_messages: 1,
    }));

    let mut conversation = Conversation::new();
    conversation.push_user_text("covered prompt");
    conversation.push_user_text("kept prompt");

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("the turn runs");

    let published = snapshot.read().expect("the turn published its messages");
    let sent = requests.lock().expect("request log");

    assert!(
        sent[0]
            .system
            .ends_with("[earlier conversation summary]\nearlier turns"),
        "{}",
        sent[0].system
    );

    let texts: Vec<_> = sent[0]
        .messages
        .iter()
        .map(dx_core::Message::text)
        .collect();

    assert_eq!(texts, vec!["kept prompt".to_owned()], "{texts:?}");
    assert!(std::sync::Arc::ptr_eq(&published, &sent[0].messages));

    // A side question replays the summary its published messages were built
    // with, so the summary is carried exactly once, in the system prompt.
    let side = agent
        .side_request_snapshot("is that all?")
        .expect("the turn published its messages");

    assert!(side.system.ends_with("earlier turns"), "{}", side.system);

    let side_texts: Vec<_> = side.messages.iter().map(dx_core::Message::text).collect();

    assert_eq!(side_texts.len(), 2, "{side_texts:?}");
    assert_eq!(side_texts[0], "kept prompt");
    assert!(side_texts[1].ends_with("is that all?"), "{}", side_texts[1]);
}

#[tokio::test]
async fn a_side_request_does_not_consume_a_pending_mode_change() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("answer")]);
    let requests = provider.requests();
    let mut agent = agent_with(provider, Vec::new(), Mode::Coding);

    agent.switch_mode(Mode::Plan);

    let mut conversation = Conversation::new();
    conversation.push_user_text("what now?");

    // A side question asked right after a switch must not swallow the notice the
    // next real turn is owed.
    let side = agent.side_request(&conversation, "what does plan mode deny?");
    assert!(!side.system.contains("mode"), "{}", side.system);

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("the turn runs");

    let sent = requests.lock().expect("request log");

    assert!(
        sent[0].system.contains("plan"),
        "the mode change was consumed by the side request: {}",
        sent[0].system
    );
}

#[tokio::test]
async fn mode_prompts_follow_committed_policy_and_live_replacement() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("answer")]);
    let requests = provider.requests();
    let mut config = AgentConfig::new("test/model", "coding base");

    config.system_prompts = dx_core::SystemPrompts::ByMode {
        coding: "coding base\nThe coding rules.".to_owned(),
        plan: "plan base\nThe plan rules.".to_owned(),
    };

    let mut agent = Agent::new(
        Arc::new(provider),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );
    let mut conversation = Conversation::new();

    // A pending request selects nothing: only the committed policy does.
    agent.request_mode(Mode::Plan);

    let side_before_switch = agent.side_request(&conversation, "what next?");

    assert!(side_before_switch.system.starts_with("coding base"));
    assert!(!side_before_switch.system.contains("plan base"));

    agent.switch_mode(Mode::Plan);

    let side_after_switch = agent.side_request(&conversation, "what next?");

    assert!(side_after_switch.system.starts_with("plan base"));

    // Replacing the pair while plan mode is active takes effect without a
    // separate prompt-cache update, and the switch notice survives the side
    // request made after the switch.
    agent.set_system_prompts(
        "new coding base\nThe new coding rules.".to_owned(),
        "new plan base\nThe new plan rules.".to_owned(),
    );

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("turn runs");

    let sent = requests.lock().expect("request log");

    assert!(sent[0].system.starts_with("new plan base"));
    assert!(!sent[0].system.contains("coding base"));

    let notice = dx_core::policy::mode_change_section(Mode::Coding, Mode::Plan).unwrap();

    assert!(sent[0].system.contains(notice.as_str()));
}

// ---------------------------------------------------------------------------
// Continuation state
// ---------------------------------------------------------------------------

const CONTINUATION_SENTINEL: &str = "CONTINUATION-SENTINEL";

fn continuation() -> Continuation {
    Continuation::new(
        "signed-provider",
        "signed-model",
        json!({ "opaque": CONTINUATION_SENTINEL }),
    )
}

#[tokio::test]
async fn a_completed_response_keeps_its_continuation_beside_the_assistant_text() {
    let mut harness = harness(
        ScriptedProvider::new(vec![vec![
            Ok(ProviderEvent::TextDelta("public answer".to_owned())),
            Ok(ProviderEvent::Continuation(continuation())),
            Ok(ProviderEvent::Finished(FinishReason::Stop)),
        ]]),
        Vec::new(),
    );

    harness.conversation.push_user_text("go");
    harness.run().await.expect("turn");

    let assistant = harness
        .conversation
        .messages()
        .last()
        .expect("assistant message");

    assert_eq!(assistant.text(), "public answer");
    assert_eq!(assistant.continuation(), Some(&continuation()));
    assert_eq!(assistant.tool_calls().count(), 0);

    // A frontend sees events, not conversation state, so nothing it streams may
    // carry the payload.
    let events = harness.drain();

    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentEvent::TextCompleted { .. })),
        "{events:?}"
    );

    for event in &events {
        let encoded = serde_json::to_string(event).expect("events encode");

        assert!(!encoded.contains(CONTINUATION_SENTINEL), "{encoded}");
    }
}

#[tokio::test]
async fn a_tool_call_turn_keeps_its_continuation_without_changing_dispatch() {
    let calls = Arc::new(AtomicUsize::new(0));
    let provider = ScriptedProvider::new(vec![
        vec![
            Ok(ProviderEvent::ToolCallComplete(call("call-1", "probe"))),
            Ok(ProviderEvent::Continuation(continuation())),
            Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
        ],
        ScriptedProvider::text_step("done"),
    ]);
    let requests = provider.requests();
    let mut harness = harness(
        provider,
        vec![Box::new(CountingTool::new(
            "probe",
            ToolEffect::ReadOnly,
            Arc::clone(&calls),
        ))],
    );

    harness.conversation.push_user_text("go");
    harness.run().await.expect("turn");

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(harness.tool_results().len(), 1);
    assert_eq!(harness.tool_results()[0].1, ToolStatus::Ok);

    let messages = harness.conversation.messages();
    let batch = &messages[1];

    assert_eq!(batch.text(), "", "the provider sent no text for this turn");
    assert_eq!(batch.tool_calls().count(), 1);
    assert_eq!(batch.continuation(), Some(&continuation()));
    assert_eq!(batch.content.len(), 2, "{:?}", batch.content);
    assert!(
        matches!(batch.content[1], Content::Continuation(_)),
        "the opaque state is stored after the normalized text and calls: {:?}",
        batch.content
    );

    // The originating route's own follow-up request still carries the state, so
    // the adapter can replay it; only derived requests strip it.
    let requests = requests.lock().expect("request log");

    assert_eq!(requests.len(), 2, "one request per model step");

    let replay = requests[1]
        .messages
        .iter()
        .find(|message| {
            message
                .tool_calls()
                .any(|call| call.id.as_str() == "call-1")
        })
        .expect("the second request carries the tool batch");

    assert_eq!(replay.continuation(), Some(&continuation()));
}

#[tokio::test]
async fn a_response_that_is_only_continuation_state_is_still_journaled() {
    // A signature can ride an empty text part, so the assistant turn exists even
    // though there is nothing to display.
    let mut harness = harness(
        ScriptedProvider::new(vec![vec![
            Ok(ProviderEvent::Continuation(continuation())),
            Ok(ProviderEvent::Finished(FinishReason::Stop)),
        ]]),
        Vec::new(),
    );

    harness.conversation.push_user_text("go");

    let outcome = harness.run().await.expect("turn");

    assert_eq!(outcome.finish, dx_core::TurnFinish::Stop);

    let assistant = harness
        .conversation
        .messages()
        .last()
        .expect("assistant message");

    assert_eq!(assistant.role, dx_core::Role::Assistant);
    assert_eq!(assistant.text(), "");
    assert_eq!(
        assistant.content,
        vec![Content::Continuation(continuation())]
    );
}

#[tokio::test]
async fn a_second_continuation_in_one_response_is_rejected() {
    let mut harness = harness(
        ScriptedProvider::new(vec![vec![
            Ok(ProviderEvent::TextDelta("public answer".to_owned())),
            Ok(ProviderEvent::Continuation(continuation())),
            Ok(ProviderEvent::Continuation(Continuation::new(
                "signed-provider",
                "signed-model",
                json!({ "opaque": "SECOND-STATE" }),
            ))),
            Ok(ProviderEvent::Finished(FinishReason::Stop)),
        ]]),
        Vec::new(),
    );

    harness.conversation.push_user_text("go");

    let error = harness
        .run()
        .await
        .expect_err("a response carries at most one continuation");

    assert!(
        matches!(
            error,
            AgentError::Provider(ProviderError::MalformedStream(_))
        ),
        "{error}"
    );
    assert!(error.to_string().contains("continuation"), "{error}");
    assert_eq!(
        harness.conversation.messages().len(),
        1,
        "nothing was committed: {:?}",
        harness.conversation.messages()
    );
}

#[tokio::test]
async fn a_failed_stream_never_commits_its_continuation() {
    let mut harness = harness(
        ScriptedProvider::new(vec![vec![
            Ok(ProviderEvent::TextDelta("partial".to_owned())),
            Ok(ProviderEvent::Continuation(continuation())),
            Err(ProviderError::Other("the connection dropped".to_owned())),
        ]]),
        Vec::new(),
    );

    harness.conversation.push_user_text("go");
    harness
        .run()
        .await
        .expect_err("a broken stream is not a response");

    assert_eq!(
        harness.conversation.messages().len(),
        1,
        "nothing was committed: {:?}",
        harness.conversation.messages()
    );
}

/// Sends part of a response and then stalls. The cancel fires from inside the
/// stream once it is polled again, which only happens after the agent consumed
/// the continuation, so the order of the two is fixed rather than timed.
struct StallingProvider {
    cancel: CancellationToken,
}

#[async_trait]
impl Provider for StallingProvider {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(Vec::new())
    }

    fn stream(&self, _request: ProviderRequest) -> ProviderStream {
        let cancel = self.cancel.clone();

        Box::pin(futures_util::stream::unfold(0_u8, move |step| {
            let cancel = cancel.clone();

            async move {
                match step {
                    0 => Some((Ok(ProviderEvent::TextDelta("partial".to_owned())), 1)),
                    1 => Some((Ok(ProviderEvent::Continuation(continuation())), 2)),
                    _ => {
                        cancel.cancel();

                        futures_util::future::pending::<()>().await;

                        None
                    }
                }
            }
        }))
    }
}

#[tokio::test]
async fn a_cancelled_response_never_commits_its_continuation() {
    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let agent = Agent::new(
        Arc::new(StallingProvider {
            cancel: cancel.clone(),
        }),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        AgentConfig::new("test/model", "system"),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );
    let mut conversation = Conversation::new();

    conversation.push_user_text("go");

    let error = tokio::time::timeout(
        Duration::from_secs(10),
        agent.run(&mut conversation, &emitter, &cancel),
    )
    .await
    .expect("the cancel is synchronized with the stream, not timed")
    .expect_err("the turn is cancelled");

    assert!(matches!(error, AgentError::Cancelled), "{error}");
    assert_eq!(
        conversation.messages().len(),
        1,
        "nothing was committed: {:?}",
        conversation.messages()
    );
}

#[test]
fn a_side_request_never_carries_continuation_state() {
    let provider = ScriptedProvider::new(Vec::new());
    let agent = agent_with(provider, Vec::new(), Mode::Coding);
    let mut conversation = Conversation::new();

    conversation.push_user_text("why is the build slow?");
    conversation.push(dx_core::Message::assistant(vec![
        Content::text("because the linker"),
        Content::continuation(continuation()),
    ]));

    let request = agent.side_request(&conversation, "and the sandbox?");

    assert_eq!(request.messages.len(), 3, "{:?}", request.messages);
    assert_eq!(request.messages[1].text(), "because the linker");
    assert!(
        request
            .messages
            .iter()
            .all(|message| message.continuation().is_none()),
        "{:?}",
        request.messages
    );
    assert!(
        !format!("{:?}", request.messages).contains(CONTINUATION_SENTINEL),
        "{:?}",
        request.messages
    );
}

#[test]
fn a_side_request_snapshot_drops_a_message_that_only_carried_state() {
    let provider = ScriptedProvider::new(Vec::new());
    let mut agent = agent_with(provider, Vec::new(), Mode::Coding);
    let snapshot = dx_core::agent::ConversationSnapshot::default();

    snapshot.publish(
        std::sync::Arc::new(vec![
            dx_core::Message::user_text("first"),
            dx_core::Message::assistant(vec![
                Content::text("reply"),
                Content::continuation(continuation()),
            ]),
            dx_core::Message::assistant(vec![Content::continuation(continuation())]),
        ]),
        None,
    );
    agent.set_snapshot(snapshot);

    let request = agent
        .side_request_snapshot("q")
        .expect("snapshot published");

    assert_eq!(request.messages.len(), 3, "{:?}", request.messages);
    assert_eq!(request.messages[1].text(), "reply");
    assert!(
        request
            .messages
            .iter()
            .all(|message| message.continuation().is_none()),
        "{:?}",
        request.messages
    );
}

/// Watches what a summary request actually receives.
struct StateWatchingCompactor {
    calls: Arc<AtomicUsize>,
    leaked: Arc<AtomicUsize>,
    visible: Arc<AtomicUsize>,
}

#[async_trait]
impl dx_core::ContextCompactor for StateWatchingCompactor {
    async fn summarize(
        &self,
        prefix: &[dx_core::Message],
        _model: &str,
        _agent: &str,
        _request_prefix: &str,
        _limits: dx_core::compaction::CompactionLimits<'_>,
        _accounting: &dyn dx_core::compaction::CompactionAccounting,
        _cancel: &CancellationToken,
    ) -> Result<dx_core::CompactionOutput, dx_core::CompactionError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.visible.fetch_add(
            prefix
                .iter()
                .filter(|message| !message.text().is_empty())
                .count(),
            Ordering::SeqCst,
        );

        if prefix
            .iter()
            .any(|message| message.continuation().is_some())
        {
            self.leaked.fetch_add(1, Ordering::SeqCst);
        }

        Ok(dx_core::CompactionOutput {
            summary: "summary".to_owned(),
            chunks: 1,
            truncated: false,
        })
    }
}

#[tokio::test]
async fn a_summary_never_receives_continuation_state() {
    let calls = Arc::new(AtomicUsize::new(0));
    let leaked = Arc::new(AtomicUsize::new(0));
    let visible = Arc::new(AtomicUsize::new(0));
    let mut config = AgentConfig::new("test/model", "you are a test agent");

    config.model.context_limit = Some(TEST_CONTEXT_LIMIT);
    config.model.max_output_tokens = Some(20);

    let mut agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![ScriptedProvider::text_step(
            "finish",
        )])),
        Arc::new(ToolRegistry::new()),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    agent.set_compactor(Arc::new(StateWatchingCompactor {
        calls: Arc::clone(&calls),
        leaked: Arc::clone(&leaked),
        visible: Arc::clone(&visible),
    }));

    let mut conversation = Conversation::new();

    for index in 0..10 {
        conversation.push_user_text(format!("turn {index}\n{}", "x".repeat(5_000)));
        conversation.push(dx_core::Message::assistant(vec![
            Content::text("y".repeat(5_000)),
            Content::continuation(continuation()),
        ]));
    }

    // A response that only carried state has nothing to summarize and must not
    // become an item of its own either.
    conversation.push(dx_core::Message::assistant(vec![Content::continuation(
        continuation(),
    )]));

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("turn succeeds");

    assert!(calls.load(Ordering::SeqCst) > 0, "compaction ran");
    assert_eq!(
        leaked.load(Ordering::SeqCst),
        0,
        "a summary is a derived request, so opaque state never reaches the compactor"
    );
    assert!(
        visible.load(Ordering::SeqCst) > 0,
        "the visible text still reaches the compactor"
    );
}

/// A journal that blocks the second model attempt, so a test can observe the
/// moment between a turn starting and its first request being dispatched.
#[derive(Default)]
struct GatedJournal {
    attempts: AtomicUsize,
    entered: tokio::sync::Notify,
    gate: tokio::sync::Notify,
}

#[async_trait]
impl dx_core::journal::AgentJournal for GatedJournal {
    async fn record_message(
        &self,
        _message: &dx_core::Message,
    ) -> Result<(), dx_core::JournalError> {
        Ok(())
    }

    async fn record_model_attempt(
        &self,
        _attempt: &dx_core::ModelAttempt,
    ) -> Result<(), dx_core::JournalError> {
        let attempt = self.attempts.fetch_add(1, Ordering::SeqCst) + 1;

        if attempt == 2 {
            self.entered.notify_one();
            self.gate.notified().await;
        }

        Ok(())
    }

    async fn record_dispatch(
        &self,
        _call: &dx_core::tool::ToolCall,
    ) -> Result<(), dx_core::JournalError> {
        Ok(())
    }

    async fn record_tool_result(
        &self,
        _result: &dx_core::tool::ToolResult,
    ) -> Result<(), dx_core::JournalError> {
        Ok(())
    }

    async fn record_usage(
        &self,
        _usage: &dx_core::journal::UsageRecord,
    ) -> Result<Vec<dx_core::event::AgentEvent>, dx_core::JournalError> {
        Ok(Vec::new())
    }

    async fn record_compaction(
        &self,
        _projection: &dx_core::journal::CompactionRecord,
    ) -> Result<(), dx_core::JournalError> {
        Ok(())
    }

    async fn sync(&self) -> Result<(), dx_core::JournalError> {
        Ok(())
    }
}

#[tokio::test]
async fn a_turn_start_hides_the_previous_turns_snapshot_until_it_dispatches() {
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::text_step("first answer"),
        ScriptedProvider::text_step("second answer"),
    ]);
    let mut agent = agent_with(provider, Vec::new(), dx_core::Mode::Coding);

    agent.set_snapshot(dx_core::ConversationSnapshot::default());

    let journal = Arc::new(GatedJournal::default());
    agent.set_journal(Arc::clone(&journal) as Arc<dyn dx_core::AgentJournal>);

    let (emitter, _events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();
    conversation.push_user_text("first prompt");

    agent
        .run(&mut conversation, &emitter, &cancel)
        .await
        .expect("the first turn runs");

    assert!(agent.side_request_snapshot("side question").is_some());

    // A new conversation on the same agent: the published snapshot must not
    // survive into the next turn, and the next turn must not publish until its
    // first request is actually dispatched.
    let mut conversation = Conversation::new();
    conversation.push_user_text("second prompt");

    let (turn, ()) = tokio::join!(agent.run(&mut conversation, &emitter, &cancel), async {
        journal.entered.notified().await;
        assert!(agent.side_request_snapshot("side question").is_none());
        journal.gate.notify_one();
    });
    turn.expect("the second turn runs");

    let request = agent
        .side_request_snapshot("side question")
        .expect("the second turn published its request");
    let texts = request
        .messages
        .iter()
        .map(dx_core::Message::text)
        .collect::<Vec<_>>();

    assert!(texts.iter().any(|text| text.contains("second prompt")));
    assert!(
        !texts.iter().any(|text| text.contains("first prompt")),
        "the new conversation carried the previous one: {texts:?}"
    );
}

// ---------------------------------------------------------------------------
// Batch termination rules
// ---------------------------------------------------------------------------

/// A journal hook that a scenario makes fail.
#[derive(Clone, Copy, PartialEq, Eq)]
enum JournalFault {
    Dispatch,
    Result,
}

/// A journal that records every hook in call order.
///
/// The order is what the no-replay contract rests on: a dispatch intent is
/// recorded before its call runs, and a result only once it finished.
#[derive(Default)]
struct OrderJournal {
    ops: Mutex<Vec<String>>,
    fault: Option<JournalFault>,
    /// Holds the assistant message open until the scenario is ready.
    hold_assistant: Option<Arc<Hold>>,
}

/// A rendezvous between a journal hook and the scenario driving the turn.
#[derive(Default)]
struct Hold {
    entered: Notify,
    release: Notify,
}

impl OrderJournal {
    fn push(&self, op: String) -> Result<(), dx_core::JournalError> {
        self.ops.lock().expect("journal log").push(op);

        Ok(())
    }

    fn fail_if(&self, fault: JournalFault, message: &str) -> Result<(), dx_core::JournalError> {
        if self.fault == Some(fault) {
            return Err(dx_core::JournalError::new(message));
        }

        Ok(())
    }

    fn ops(&self) -> Vec<String> {
        self.ops.lock().expect("journal log").clone()
    }
}

#[async_trait]
impl dx_core::AgentJournal for OrderJournal {
    async fn record_message(
        &self,
        message: &dx_core::Message,
    ) -> Result<(), dx_core::JournalError> {
        self.push(format!("message:{:?}", message.role))?;

        if message.role == dx_core::Role::Assistant
            && let Some(hold) = &self.hold_assistant
        {
            hold.entered.notify_one();
            hold.release.notified().await;
        }

        Ok(())
    }

    async fn record_model_attempt(
        &self,
        attempt: &dx_core::ModelAttempt,
    ) -> Result<(), dx_core::JournalError> {
        self.push(format!("attempt:{}", attempt.step))
    }

    async fn record_dispatch(&self, call: &ToolCall) -> Result<(), dx_core::JournalError> {
        self.push(format!("dispatch:{}", call.id.as_str()))?;

        self.fail_if(
            JournalFault::Dispatch,
            "the dispatch intent was not recorded",
        )
    }

    async fn record_tool_result(
        &self,
        result: &dx_core::tool::ToolResult,
    ) -> Result<(), dx_core::JournalError> {
        self.push(format!(
            "result:{}:{}",
            result.call_id.as_str(),
            status_label(result.status)
        ))?;

        self.fail_if(JournalFault::Result, "the result was not recorded")
    }

    async fn record_usage(
        &self,
        usage: &dx_core::journal::UsageRecord,
    ) -> Result<Vec<dx_core::event::AgentEvent>, dx_core::JournalError> {
        self.push(format!("usage:{}", usage.request_id))?;
        Ok(Vec::new())
    }

    async fn record_compaction(
        &self,
        _record: &dx_core::journal::CompactionRecord,
    ) -> Result<(), dx_core::JournalError> {
        Ok(())
    }

    async fn sync(&self) -> Result<(), dx_core::JournalError> {
        Ok(())
    }
}

fn status_label(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Ok => "ok",
        ToolStatus::Error => "error",
        ToolStatus::Denied => "denied",
        ToolStatus::Indeterminate => "indeterminate",
        ToolStatus::NotExecuted => "not_executed",
        ToolStatus::InputRequired => "input_required",
    }
}

/// A tool that needs a user answer this run cannot give.
struct InputAskingTool;

#[async_trait]
impl Tool for InputAskingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ask".to_owned(),
            description: "asks the user".to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        Err(ToolError::InputRequired("which file?".to_owned()))
    }
}

/// A tool that announces its start and then waits, so a scenario can interrupt
/// the batch at a fixed point in a running call instead of after a delay.
struct GateTool {
    started: Arc<Notify>,
    release: Arc<Notify>,
}

#[async_trait]
impl Tool for GateTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "gated".to_owned(),
            description: "waits to be released".to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.started.notify_one();
        self.release.notified().await;

        Ok(ToolOutput::text("gated"))
    }
}

/// How a scenario interrupts the batch.
#[derive(Clone, Copy)]
enum Interrupt {
    /// Cancels the turn while a call is running.
    Cancel,
    /// Switches the mode while a call is running.
    ModeSwitch,
    /// Switches the mode while the assistant message is being journaled, which
    /// is before the first call can start.
    ModeBeforeDispatch,
}

struct BatchScenario {
    name: &'static str,
    /// The calls of the one assistant message this scenario streams.
    calls: Vec<ToolCall>,
    interrupt: Option<Interrupt>,
    journal_fault: Option<JournalFault>,
    expected_finish: &'static str,
    expected_events: &'static [&'static str],
    expected_journal: &'static [&'static str],
    expected_results: &'static [&'static str],
}

fn plan_call(id: &str) -> ToolCall {
    ToolCall::new(
        id,
        "present_plan",
        json!({ "plan": "step one, then step two" }),
    )
}

fn batch_scenarios() -> Vec<BatchScenario> {
    vec![
        BatchScenario {
            name: "a cancel mid-batch is indeterminate and answers the rest",
            calls: vec![call("call-1", "gated"), call("call-2", "quick")],
            interrupt: Some(Interrupt::Cancel),
            journal_fault: None,
            expected_finish: "cancelled",
            expected_events: &[
                "call_started:call-1",
                "result:call-1:indeterminate",
                "result:call-2:not_executed",
                "turn_finished:cancelled",
            ],
            expected_journal: &[
                "attempt:1",
                "usage:run-1-1",
                "message:Assistant",
                "dispatch:call-1",
                "result:call-1:indeterminate",
                "result:call-2:not_executed",
            ],
            expected_results: &["call-1:indeterminate", "call-2:not_executed"],
        },
        BatchScenario {
            name: "a presented plan ends the turn after its result",
            calls: vec![plan_call("plan-1")],
            interrupt: None,
            journal_fault: None,
            expected_finish: "plan_presented",
            expected_events: &[
                "call_started:plan-1",
                "result:plan-1:ok",
                "plan_presented",
                "turn_finished:plan_presented",
            ],
            expected_journal: &[
                "attempt:1",
                "usage:run-1-1",
                "message:Assistant",
                "dispatch:plan-1",
                "result:plan-1:ok",
            ],
            expected_results: &["plan-1:ok"],
        },
        BatchScenario {
            name: "an answered input request ends the turn",
            calls: vec![call("ask-1", "ask")],
            interrupt: None,
            journal_fault: None,
            expected_finish: "input_required",
            expected_events: &[
                "call_started:ask-1",
                "result:ask-1:input_required",
                "turn_finished:input_required",
            ],
            expected_journal: &[
                "attempt:1",
                "usage:run-1-1",
                "message:Assistant",
                "dispatch:ask-1",
                "result:ask-1:input_required",
            ],
            expected_results: &["ask-1:input_required"],
        },
        BatchScenario {
            name: "a presented plan outranks an input request in the same batch",
            calls: vec![call("ask-1", "ask"), plan_call("plan-2")],
            interrupt: None,
            journal_fault: None,
            expected_finish: "plan_presented",
            expected_events: &[
                "call_started:ask-1",
                "result:ask-1:input_required",
                "call_started:plan-2",
                "result:plan-2:ok",
                "plan_presented",
                "turn_finished:plan_presented",
            ],
            expected_journal: &[
                "attempt:1",
                "usage:run-1-1",
                "message:Assistant",
                "dispatch:ask-1",
                "result:ask-1:input_required",
                "dispatch:plan-2",
                "result:plan-2:ok",
            ],
            expected_results: &["ask-1:input_required", "plan-2:ok"],
        },
        BatchScenario {
            name: "a mode change before the first call leaves the whole batch unanswered",
            calls: vec![call("call-1", "quick"), call("call-2", "quick")],
            interrupt: Some(Interrupt::ModeBeforeDispatch),
            journal_fault: None,
            expected_finish: "mode_changed",
            expected_events: &[
                "result:call-1:not_executed",
                "result:call-2:not_executed",
                "turn_finished:mode_changed",
            ],
            expected_journal: &[
                "attempt:1",
                "usage:run-1-1",
                "message:Assistant",
                "result:call-1:not_executed",
                "result:call-2:not_executed",
            ],
            expected_results: &["call-1:not_executed", "call-2:not_executed"],
        },
        BatchScenario {
            name: "a mode change after a finished call stops the batch",
            calls: vec![call("call-1", "gated"), call("call-2", "quick")],
            interrupt: Some(Interrupt::ModeSwitch),
            journal_fault: None,
            expected_finish: "mode_changed",
            expected_events: &[
                "call_started:call-1",
                "result:call-1:ok",
                "result:call-2:not_executed",
                "turn_finished:mode_changed",
            ],
            expected_journal: &[
                "attempt:1",
                "usage:run-1-1",
                "message:Assistant",
                "dispatch:call-1",
                "result:call-1:ok",
                "result:call-2:not_executed",
            ],
            expected_results: &["call-1:ok", "call-2:not_executed"],
        },
        BatchScenario {
            name: "a cancel outranks a plan presented earlier in the batch",
            calls: vec![plan_call("plan-1"), call("call-2", "gated")],
            interrupt: Some(Interrupt::Cancel),
            journal_fault: None,
            expected_finish: "cancelled",
            expected_events: &[
                "call_started:plan-1",
                "result:plan-1:ok",
                "call_started:call-2",
                "result:call-2:indeterminate",
                "turn_finished:cancelled",
            ],
            expected_journal: &[
                "attempt:1",
                "usage:run-1-1",
                "message:Assistant",
                "dispatch:plan-1",
                "result:plan-1:ok",
                "dispatch:call-2",
                "result:call-2:indeterminate",
            ],
            expected_results: &["plan-1:ok", "call-2:indeterminate"],
        },
        BatchScenario {
            name: "a journal failure before dispatch never runs the batch",
            calls: vec![call("call-1", "quick"), call("call-2", "quick")],
            interrupt: None,
            journal_fault: Some(JournalFault::Dispatch),
            expected_finish: "journal_error",
            expected_events: &["call_started:call-1", "error", "turn_finished:error"],
            expected_journal: &[
                "attempt:1",
                "usage:run-1-1",
                "message:Assistant",
                "dispatch:call-1",
            ],
            expected_results: &["call-1:not_executed", "call-2:not_executed"],
        },
        BatchScenario {
            name: "a journal failure after a result answers the calls it never reached",
            calls: vec![call("call-1", "quick"), call("call-2", "quick")],
            interrupt: None,
            journal_fault: Some(JournalFault::Result),
            expected_finish: "journal_error",
            expected_events: &["call_started:call-1", "error", "turn_finished:error"],
            expected_journal: &[
                "attempt:1",
                "usage:run-1-1",
                "message:Assistant",
                "dispatch:call-1",
                "result:call-1:ok",
            ],
            expected_results: &["call-1:ok", "call-2:not_executed"],
        },
    ]
}

struct BatchObservation {
    finish: String,
    events: Vec<String>,
    journal: Vec<String>,
    results: Vec<String>,
}

/// The batch-relevant part of an emitted event stream, in order.
fn batch_event(event: &AgentEvent) -> Option<String> {
    match event {
        AgentEvent::ToolCallStarted { call_id, .. } => Some(format!("call_started:{call_id}")),
        AgentEvent::ToolResult {
            call_id, status, ..
        } => Some(format!("result:{call_id}:{}", status_label(*status))),
        AgentEvent::PlanPresented { .. } => Some("plan_presented".to_owned()),
        AgentEvent::Error { .. } => Some("error".to_owned()),
        AgentEvent::TurnFinished { reason, .. } => {
            Some(format!("turn_finished:{}", reason.as_str()))
        }
        _ => None,
    }
}

fn finish_label(result: &Result<dx_core::TurnOutcome, AgentError>) -> String {
    match result {
        Ok(outcome) => outcome.finish.label().to_owned(),
        Err(AgentError::Cancelled) => "cancelled".to_owned(),
        Err(AgentError::Journal(_)) => "journal_error".to_owned(),
        Err(error) => format!("error:{error}"),
    }
}

async fn observe_batch(scenario: &BatchScenario) -> BatchObservation {
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let ran = Arc::new(AtomicUsize::new(0));
    let mut registry = ToolRegistry::new();

    registry.register(CountingTool::new(
        "present_plan",
        ToolEffect::ReadOnly,
        Arc::clone(&ran),
    ));
    registry.register(CountingTool::new(
        "quick",
        ToolEffect::ReadOnly,
        Arc::clone(&ran),
    ));
    registry.register(InputAskingTool);
    registry.register(GateTool {
        started: Arc::clone(&started),
        release: Arc::clone(&release),
    });

    let hold = Arc::new(Hold::default());
    let holds_assistant = matches!(scenario.interrupt, Some(Interrupt::ModeBeforeDispatch));
    let journal = Arc::new(OrderJournal {
        fault: scenario.journal_fault,
        hold_assistant: holds_assistant.then(|| Arc::clone(&hold)),
        ..OrderJournal::default()
    });
    let mut agent = Agent::new(
        Arc::new(ScriptedProvider::new(vec![ScriptedProvider::tool_step(
            scenario.calls.clone(),
        )])),
        Arc::new(registry),
        Policy::new(Mode::Coding),
        AgentConfig::new("test/model", "test"),
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );

    agent.set_journal(Arc::clone(&journal) as Arc<dyn dx_core::AgentJournal>);

    let (emitter, mut events) = bounded_channel();
    let cancel = CancellationToken::new();
    let mut conversation = Conversation::new();

    conversation.push_user_text("go");

    let interrupt = async {
        let Some(interrupt) = scenario.interrupt else {
            return;
        };

        match interrupt {
            Interrupt::Cancel => {
                started.notified().await;
                cancel.cancel();
            }
            Interrupt::ModeSwitch => {
                started.notified().await;
                agent.request_mode(Mode::Plan);
                release.notify_one();
            }
            Interrupt::ModeBeforeDispatch => {
                hold.entered.notified().await;
                agent.request_mode(Mode::Plan);
                hold.release.notify_one();
            }
        }
    };

    let run = tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(agent.run(&mut conversation, &emitter, &cancel), interrupt)
    })
    .await
    .unwrap_or_else(|_| panic!("scenario `{}` hung", scenario.name));
    let result = run.0;
    let observed: Vec<AgentEvent> =
        std::iter::from_fn(|| events.try_recv().ok().map(|event| event.event)).collect();

    BatchObservation {
        finish: finish_label(&result),
        events: observed.iter().filter_map(batch_event).collect(),
        journal: journal.ops(),
        results: conversation
            .messages()
            .iter()
            .flat_map(dx_core::Message::results)
            .map(|result| {
                format!(
                    "{}:{}",
                    result.call_id.as_str(),
                    status_label(result.status)
                )
            })
            .collect(),
    }
}

/// The five rules the batch loop enforces — cancel, plan, input, mode change,
/// and journal failure — plus their precedence when one batch triggers several.
#[tokio::test]
async fn a_batch_boundary_ends_the_turn_by_its_termination_rules() {
    for scenario in batch_scenarios() {
        let observed = observe_batch(&scenario).await;
        let events: Vec<&str> = observed.events.iter().map(String::as_str).collect();
        let journal: Vec<&str> = observed.journal.iter().map(String::as_str).collect();
        let results: Vec<&str> = observed.results.iter().map(String::as_str).collect();

        assert_eq!(
            observed.finish, scenario.expected_finish,
            "finish: {}",
            scenario.name
        );
        assert_eq!(
            events, scenario.expected_events,
            "events: {}",
            scenario.name
        );
        assert_eq!(
            journal, scenario.expected_journal,
            "journal order: {}",
            scenario.name
        );
        assert_eq!(
            results, scenario.expected_results,
            "results: {}",
            scenario.name
        );
    }
}

/// A tool that asks the runtime to soft-stop the turn while it runs.
struct SoftStoppingTool {
    stop: CancellationToken,
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl Tool for SoftStoppingTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "stop-after".to_owned(),
            description: "asks for a step-boundary stop".to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, _call: &ToolCall, _ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.stop.cancel();

        Ok(ToolOutput::text("the tool finished its work"))
    }
}

#[tokio::test]
async fn a_soft_stop_ends_the_turn_after_the_running_tool_and_before_the_next_request() {
    let calls = Arc::new(AtomicUsize::new(0));
    let stop = CancellationToken::new();
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::tool_step(vec![call("call-1", "stop-after")]),
        ScriptedProvider::text_step("this request must never be made"),
    ]);
    let requests = provider.requests();
    let mut harness = harness(
        provider,
        vec![Box::new(SoftStoppingTool {
            stop: stop.clone(),
            calls: Arc::clone(&calls),
        })],
    );

    harness.agent.set_soft_stop(Some(stop));

    let error = harness.run().await.expect_err("the turn is stopped");

    assert!(matches!(error, AgentError::Stopped), "{error}");
    assert_eq!(calls.load(Ordering::SeqCst), 1, "the running tool finished");
    assert_eq!(
        requests.lock().expect("requests").len(),
        1,
        "no model request is made after the stop"
    );

    let results = harness.tool_results();

    assert_eq!(results.len(), 1, "the tool's result was recorded");
    assert_eq!(results[0].1, ToolStatus::Ok);
    assert_eq!(results[0].2, "the tool finished its work");

    // A budget pause is not a failure: it is announced by its own finish
    // reason, so the frontends do not draw an error line for it.
    let events = harness.drain();

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentEvent::Error { .. })),
        "a soft stop must not be reported as an error: {events:?}"
    );
    assert!(
        events.iter().any(|event| matches!(
            event,
            AgentEvent::TurnFinished {
                reason: TurnFinishReason::Stopped,
                ..
            }
        )),
        "the turn ends with the stopped reason: {events:?}"
    );
}

#[tokio::test]
async fn warming_request_preserves_prefix_and_does_not_consume_mode_change() {
    let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("done")]);
    let requests = provider.requests();
    let mut harness = harness(
        provider,
        vec![Box::new(ProgressTool("first chunk", "second chunk"))],
    );

    harness.conversation.push_user_text("hello");
    harness.conversation.push(dx_core::Message::assistant(vec![
        Content::text("hi"),
        Content::Continuation(dx_core::Continuation::new(
            "signed-provider",
            "signed-model",
            serde_json::json!({"sig": "abc"}),
        )),
    ]));
    harness.agent.switch_mode(Mode::Plan);

    let before_len = harness.conversation.len();
    let warming = harness
        .agent
        .warming_request(&harness.conversation, "Reply OK");

    assert_eq!(
        harness.conversation.len(),
        before_len,
        "warming must not mutate conversation history"
    );
    assert_eq!(warming.cache_policy, dx_core::CachePolicy::Default);
    assert_eq!(warming.tools.len(), 1, "warming preserves offered tools");
    assert_eq!(warming.messages.len(), before_len + 1);
    assert_eq!(warming.messages.last().unwrap().text(), "Reply OK");
    assert!(
        warming.messages[1].continuation().is_some(),
        "warming preserves assistant continuation state"
    );
    assert!(
        warming.system.contains("<mode_change>"),
        "warming peeks pending mode-change notice"
    );

    // Running a real turn afterward must still receive the unconsumed mode-change notice.
    harness.run().await.expect("real turn succeeds");

    let sent = requests.lock().expect("requests");

    assert!(
        sent[0].system.contains("<mode_change>"),
        "warming must not consume the pending mode-change notice"
    );
}

struct RecordingMetricsSink {
    events: Mutex<Vec<dx_core::metrics::MeasurementV1>>,
}

impl dx_core::metrics::MetricsSink for RecordingMetricsSink {
    fn record(&self, event: dx_core::metrics::MeasurementV1) {
        self.events.lock().unwrap().push(event);
    }

    fn flush(&self) {}
}

fn measured_tools(sink: &RecordingMetricsSink) -> Vec<dx_core::metrics::ToolMeasurement> {
    sink.events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|event| match event {
            dx_core::metrics::MeasurementV1::Tool(tool) => Some(tool.clone()),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn metrics_direct_tool_bounds_once_and_blocked_proposals() {
    use dx_core::metrics::Outcome;

    let calls = Arc::new(AtomicUsize::new(0));
    let arguments = json!({ "command": "CANARY_ARG ".repeat(10_000) });
    let mut first_harness = harness(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![ToolCall::new(
                "call-large",
                "bash",
                arguments.clone(),
            )]),
            ScriptedProvider::text_step("done"),
        ]),
        vec![Box::new(CountingTool::new(
            "bash",
            ToolEffect::Process,
            Arc::clone(&calls),
        ))],
    );
    let sink = Arc::new(RecordingMetricsSink {
        events: Mutex::new(Vec::new()),
    });

    first_harness.agent.set_metrics_sink(Some(sink.clone()));
    first_harness.agent.set_owning_session_id("session-metrics");
    first_harness.run().await.expect("turn");

    assert_eq!(calls.load(Ordering::SeqCst), 1, "bash ran once");
    let tools = measured_tools(&sink);
    assert_eq!(tools.len(), 1, "one bash invocation, not its subprocesses");
    assert_eq!(tools[0].name, "bash");
    assert_eq!(tools[0].parent_call_id, None);
    assert!(tools[0].dispatched);
    assert_eq!(tools[0].envelope.outcome, Outcome::Ok);
    assert_eq!(
        tools[0].arguments_bytes,
        Some(serde_json::to_vec(&arguments).unwrap().len() as u64)
    );
    assert!(
        tools[0].arguments_bytes.unwrap() > 64 * 1024,
        "direct arguments are not 64 KiB bounded"
    );
    assert_eq!(tools[0].result_bytes, Some("tool ran".len() as u64));
    assert_eq!(tools[0].truncated, Some(false));
    assert!(tools[0].envelope.elapsed_ms.is_some());
    assert!(tools[0].envelope.timestamp.is_some());
    let rendered = serde_json::to_string(&*sink.events.lock().unwrap()).unwrap();
    assert!(!rendered.contains("CANARY_ARG"));

    let denied_calls = Arc::new(AtomicUsize::new(0));
    let mut plan_harness = harness(
        ScriptedProvider::new(vec![
            ScriptedProvider::tool_step(vec![call("denied", "write_file")]),
            ScriptedProvider::text_step("done"),
        ]),
        vec![Box::new(CountingTool::new(
            "write_file",
            ToolEffect::Mutating,
            Arc::clone(&denied_calls),
        ))],
    );
    let sink = Arc::new(RecordingMetricsSink {
        events: Mutex::new(Vec::new()),
    });

    plan_harness.agent.set_mode(Mode::Plan);
    plan_harness.agent.set_metrics_sink(Some(sink.clone()));
    plan_harness.agent.set_owning_session_id("session-metrics");
    plan_harness.run().await.expect("plan turn");
    assert_eq!(denied_calls.load(Ordering::SeqCst), 0);
    let tools = measured_tools(&sink);
    assert_eq!(tools.len(), 1);
    assert!(!tools[0].dispatched, "a blocked proposal is not dispatched");
    assert_eq!(tools[0].envelope.outcome, Outcome::Denied);
    assert_eq!(tools[0].result_bytes, None);
    assert_eq!(
        tools[0].envelope.timestamp, None,
        "a blocked proposal has no start timestamp"
    );

    // A call cancelled while running leaves the unreached batch call unstarted,
    // so only the started call carries a start timestamp.
    let started = Arc::new(Notify::new());
    let release = Arc::new(Notify::new());
    let quick_calls = Arc::new(AtomicUsize::new(0));
    let mut batch_harness = harness(
        ScriptedProvider::new(vec![ScriptedProvider::tool_step(vec![
            call("gated-call", "gated"),
            call("unreached-call", "quick"),
        ])]),
        vec![
            Box::new(GateTool {
                started: Arc::clone(&started),
                release,
            }),
            Box::new(CountingTool::new(
                "quick",
                ToolEffect::ReadOnly,
                Arc::clone(&quick_calls),
            )),
        ],
    );
    let sink = Arc::new(RecordingMetricsSink {
        events: Mutex::new(Vec::new()),
    });
    batch_harness.agent.set_metrics_sink(Some(sink.clone()));
    batch_harness.agent.set_owning_session_id("session-metrics");
    let canceller = batch_harness.cancel.clone();
    let cancel = async {
        started.notified().await;
        canceller.cancel();
    };
    let (result, ()) = tokio::join!(batch_harness.run(), cancel);
    assert!(matches!(result, Err(AgentError::Cancelled)));
    assert_eq!(quick_calls.load(Ordering::SeqCst), 0);
    let tools = measured_tools(&sink);
    assert_eq!(tools.len(), 2, "{tools:?}");
    let cancelled = tools
        .iter()
        .find(|tool| tool.name == "gated")
        .expect("started call");
    assert!(cancelled.dispatched);
    assert_eq!(cancelled.envelope.outcome, Outcome::Cancelled);
    assert!(cancelled.envelope.elapsed_ms.is_some());
    assert!(cancelled.envelope.timestamp.is_some());
    let unreached = tools
        .iter()
        .find(|tool| tool.name == "quick")
        .expect("unreached call");
    assert!(!unreached.dispatched);
    assert_eq!(unreached.envelope.outcome, Outcome::NotExecuted);
    assert_eq!(unreached.envelope.elapsed_ms, None);
    assert_eq!(unreached.envelope.timestamp, None);
}

/// A model stream that stays blocked until the test cancels the turn.
struct BlockedModelProvider {
    started: Arc<Notify>,
}

#[async_trait]
impl Provider for BlockedModelProvider {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        Ok(Vec::new())
    }

    fn stream(&self, _request: ProviderRequest) -> ProviderStream {
        let started = Arc::clone(&self.started);

        Box::pin(futures_util::stream::poll_fn(move |_cx| {
            started.notify_one();
            let pending: std::task::Poll<Option<Result<ProviderEvent, ProviderError>>> =
                std::task::Poll::Pending;
            pending
        }))
    }
}

/// Reports progress and then stays in flight until its caller cancels.
struct ReportingHoldTool {
    started: Arc<Notify>,
}

#[async_trait]
impl Tool for ReportingHoldTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "hold_progress".to_owned(),
            description: "reports progress and waits".to_owned(),
            parameters: json!({ "type": "object" }),
        }
    }

    fn effect(&self) -> ToolEffect {
        ToolEffect::ReadOnly
    }

    async fn execute(&self, _call: &ToolCall, ctx: &ToolContext) -> Result<ToolOutput, ToolError> {
        ctx.report_progress(b"partial progress").await;
        self.started.notify_one();
        futures_util::future::pending::<()>().await;

        Ok(ToolOutput::text("unreachable"))
    }
}

#[tokio::test]
async fn agent_cancel_wait_keeps_partial_progress_and_cancelled_reason() {
    // 1. Cancelling a blocked model request ends as Cancelled with no
    // synthetic error event and no cancellation text.
    {
        let started = Arc::new(Notify::new());
        let agent = Agent::new(
            Arc::new(BlockedModelProvider {
                started: Arc::clone(&started),
            }),
            Arc::new(ToolRegistry::new()),
            Policy::new(Mode::Coding),
            AgentConfig::new("test/model", "system"),
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );
        let (emitter, mut events) = bounded_channel();
        let cancel = CancellationToken::new();
        let mut conversation = Conversation::new();
        conversation.push_user_text("go");
        let run = agent.run(&mut conversation, &emitter, &cancel);
        let interrupt = async {
            started.notified().await;
            cancel.cancel();
        };
        let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(run, interrupt)
        })
        .await
        .expect("the blocked model cancel settles");

        assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");
        let observed: Vec<AgentEvent> =
            std::iter::from_fn(|| events.try_recv().ok().map(|record| record.event)).collect();
        assert!(
            !observed
                .iter()
                .any(|event| matches!(event, AgentEvent::Error { .. })),
            "waiting-model cancellation emitted a synthetic error: {observed:?}"
        );
        assert!(
            !format!("{observed:?}").contains("turn cancelled while waiting for the model"),
            "waiting-model cancellation leaked synthetic text: {observed:?}"
        );
        assert!(
            matches!(
                observed.last(),
                Some(AgentEvent::TurnFinished {
                    reason: TurnFinishReason::Cancelled,
                    ..
                })
            ),
            "the turn did not finish Cancelled: {observed:?}"
        );
        assert_eq!(conversation.messages().len(), 1);
    }

    // 2. Interrupting a running tool keeps its partial progress and typed
    // Indeterminate result with no synthetic error event.
    {
        let started = Arc::new(Notify::new());
        let mut registry = ToolRegistry::new();
        registry.register(ReportingHoldTool {
            started: Arc::clone(&started),
        });
        let provider = ScriptedProvider::new(vec![ScriptedProvider::tool_step(vec![call(
            "call-1",
            "hold_progress",
        )])]);
        let agent = Agent::new(
            Arc::new(provider),
            Arc::new(registry),
            Policy::new(Mode::Coding),
            AgentConfig::new("test/model", "system"),
            ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );
        let (emitter, mut events) = bounded_channel();
        let cancel = CancellationToken::new();
        let mut conversation = Conversation::new();
        conversation.push_user_text("go");
        let run = agent.run(&mut conversation, &emitter, &cancel);
        let interrupt = async {
            started.notified().await;
            cancel.cancel();
        };
        let (outcome, ()) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(run, interrupt)
        })
        .await
        .expect("the interrupted tool settles");
        assert!(matches!(outcome, Err(AgentError::Cancelled)), "{outcome:?}");

        let observed: Vec<AgentEvent> =
            std::iter::from_fn(|| events.try_recv().ok().map(|record| record.event)).collect();
        assert!(
            observed.iter().any(|event| matches!(
                event,
                AgentEvent::ToolProgress { call_id, chunk, .. }
                    if call_id == "call-1" && chunk.contains("partial progress")
            )),
            "the partial tool progress was lost: {observed:?}"
        );
        let result = observed
            .iter()
            .find_map(|event| match event {
                AgentEvent::ToolResult {
                    call_id, status, ..
                } if call_id == "call-1" => Some(*status),
                _ => None,
            })
            .expect("the interrupted call has a result");
        assert_eq!(result, ToolStatus::Indeterminate);
        assert!(
            !observed
                .iter()
                .any(|event| matches!(event, AgentEvent::Error { .. })),
            "tool interruption emitted a synthetic error: {observed:?}"
        );
        assert!(matches!(
            observed.last(),
            Some(AgentEvent::TurnFinished {
                reason: TurnFinishReason::Cancelled,
                ..
            })
        ));
        let stored = conversation
            .messages()
            .iter()
            .flat_map(dx_core::Message::results)
            .collect::<Vec<_>>();
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].status, ToolStatus::Indeterminate);
    }

    // 3. A genuine provider error whose message mentions cancellation still
    // reaches the event stream and the returned error.
    {
        let provider = ScriptedProvider::new(vec![vec![Err(ProviderError::Other(
            "request cancelled upstream".to_owned(),
        ))]]);
        let mut harness = harness(provider, Vec::new());
        harness.conversation.push_user_text("go");
        let error = harness
            .run()
            .await
            .expect_err("a genuine error stays an error");
        assert!(matches!(error, AgentError::Provider(_)), "{error:?}");
        assert!(!matches!(error, AgentError::Cancelled), "{error:?}");
        let events = harness.drain();
        assert!(
            events.iter().any(|event| matches!(
                event,
                AgentEvent::Error { message } if message.contains("request cancelled upstream")
            )),
            "a real error mentioning cancellation was hidden: {events:?}"
        );
        assert!(matches!(
            events.last(),
            Some(AgentEvent::TurnFinished {
                reason: TurnFinishReason::Error,
                ..
            })
        ));
    }
}
