//! Opt-in tests against the real provider endpoints.
//!
//! Nothing here runs by default: a live request spends real money, so CI never
//! sets `DX_LIVE_TESTS`, and without it every test returns after printing why it
//! made no request. Set `DX_LIVE_TESTS=1` to run the routes whose credentials
//! are in the environment, or `DX_LIVE_TESTS=required` to fail instead of
//! skipping a route that has no key. Credentials come from the environment only
//! (`OPENCODE_GO_API_KEY`, `OPENROUTER_API_KEY`, `GOOGLE_API_KEY`, or its
//! `GEMINI_API_KEY` fallback) and are never written to a file or printed.
//!
//! Requests are deliberately tiny (short prompts, small output caps), so a full
//! run costs a few cents. `DX_LIVE_OPENCODE_MODEL`, `DX_LIVE_OPENROUTER_MODEL`,
//! and `DX_LIVE_GOOGLE_MODEL` override a route's model; the defaults are the
//! cheapest models these tests were written against.
//!
//! Two tests ask a real model to do something it may decline — call a tool,
//! delegate to a child. Those return with a note when the model answered
//! differently, because the model, not dx, decides, and a live suite must not
//! report a provider's choice as a dx failure.

use std::sync::Arc;

use dx_core::content::Content;
use dx_core::continuation::Continuation;
use dx_core::message::{Conversation, Message};
use dx_core::provider::{Provider, ProviderEvent, ProviderRequest, ReasoningEffort};
use dx_core::tool::{ToolCall, ToolResult, ToolSpec, ToolStatus};
use dx_core::usage::{Decimal, Usage};
use dx_google::GoogleClient;
use dx_opencode::OpenCodeGoClient;
use dx_openrouter::OpenRouterClient;
use futures_util::StreamExt;
use serde_json::Value;
use tempfile::TempDir;

/// Whether the live suite may spend money.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LiveMode {
    /// No live request at all, which is the case in CI.
    Off,
    /// Run the routes that have a credential and skip the rest.
    On,
    /// Run every route and fail when a credential is missing.
    Required,
}

fn live_mode() -> LiveMode {
    match std::env::var("DX_LIVE_TESTS").ok().as_deref() {
        Some("1" | "true" | "on") => LiveMode::On,
        Some("required") => LiveMode::Required,
        _ => LiveMode::Off,
    }
}

/// The provider routes whose live transport is exercised here.
///
/// ChatGPT is absent on purpose: its credential is a stored OAuth grant, not an
/// environment key, so an opt-in test cannot supply it from outside.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Route {
    OpenCodeGo,
    OpenRouter,
    Google,
}

impl Route {
    const ALL: [Self; 3] = [Self::OpenCodeGo, Self::OpenRouter, Self::Google];

    fn label(self) -> &'static str {
        match self {
            Self::OpenCodeGo => "opencode-go",
            Self::OpenRouter => "openrouter",
            Self::Google => "google",
        }
    }

    /// The environment variables that may hold this route's key, in the order
    /// the application itself prefers them.
    fn key_variables(self) -> &'static [&'static str] {
        match self {
            Self::OpenCodeGo => &["OPENCODE_GO_API_KEY"],
            Self::OpenRouter => &["OPENROUTER_API_KEY"],
            Self::Google => &["GOOGLE_API_KEY", "GEMINI_API_KEY"],
        }
    }

    fn model_variable(self) -> &'static str {
        match self {
            Self::OpenCodeGo => "DX_LIVE_OPENCODE_MODEL",
            Self::OpenRouter => "DX_LIVE_OPENROUTER_MODEL",
            Self::Google => "DX_LIVE_GOOGLE_MODEL",
        }
    }

    /// A cheap model per route, used when no override is set.
    fn default_model(self) -> &'static str {
        match self {
            Self::OpenCodeGo => "deepseek-v4.1-flash",
            Self::OpenRouter => "google/gemini-2.5-flash-lite",
            Self::Google => "gemini-2.5-flash-lite",
        }
    }

    fn model(self) -> String {
        std::env::var(self.model_variable())
            .ok()
            .map(|model| model.trim().to_owned())
            .filter(|model| !model.is_empty())
            .unwrap_or_else(|| self.default_model().to_owned())
    }

    /// The pinned `route:model` spelling a headless run selects.
    fn pin(self) -> String {
        format!("{}:{}", self.label(), self.model())
    }

    /// The credential from the environment, which is the only place a live test
    /// may read one from.
    fn credential(self) -> Option<String> {
        self.key_variables().iter().find_map(|name| {
            std::env::var(name)
                .ok()
                .map(|key| key.trim().to_owned())
                .filter(|key| !key.is_empty())
        })
    }

    fn provider(self, key: &str) -> Box<dyn Provider> {
        match self {
            Self::OpenCodeGo => {
                Box::new(OpenCodeGoClient::new(key).expect("a Go client with the environment key"))
            }
            Self::OpenRouter => Box::new(
                OpenRouterClient::new(key).expect("an OpenRouter client with the environment key"),
            ),
            Self::Google => {
                Box::new(GoogleClient::new(key).expect("a Google client with the environment key"))
            }
        }
    }

    /// Whether the route reports the money a request spent. Google imputes no
    /// API cost, and dx never invents one.
    fn reports_a_charge(self) -> bool {
        self != Self::Google
    }
}

impl std::fmt::Display for Route {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.label())
    }
}

/// The routes this run should exercise, with their keys.
///
/// Empty means the test must make no request; the note printed here says whether
/// the suite is off or nothing is configured.
fn live_routes() -> Vec<(Route, String)> {
    if live_mode() == LiveMode::Off {
        eprintln!(
            "no live request: set DX_LIVE_TESTS=1 to spend a few cents against the real providers"
        );

        return Vec::new();
    }

    let mut ready = Vec::new();

    for route in Route::ALL {
        match route.credential() {
            Some(key) => ready.push((route, key)),
            None => {
                let names = route.key_variables().join(" or ");

                if live_mode() == LiveMode::Required {
                    panic!("DX_LIVE_TESTS=required, and neither {names} is set for {route}");
                }

                eprintln!("skipping {route}: set {names} to run its live test");
            }
        }
    }

    ready
}

/// The routes a test may run when it needs a real charge: everything but Google.
fn charging_routes() -> Vec<(Route, String)> {
    live_routes()
        .into_iter()
        .filter(|(route, _)| route.reports_a_charge())
        .collect()
}

/// What one streamed response produced.
#[derive(Debug, Default)]
struct Collected {
    text: String,
    calls: Vec<ToolCall>,
    continuations: Vec<Continuation>,
    usage: Option<Usage>,
}

impl Collected {
    /// This response as the assistant turn that continues the conversation.
    fn assistant_message(&self) -> Message {
        let mut content = Vec::new();

        if !self.text.is_empty() {
            content.push(Content::text(self.text.clone()));
        }

        content.extend(self.calls.iter().cloned().map(Content::ToolCall));
        content.extend(
            self.continuations
                .iter()
                .cloned()
                .map(Content::Continuation),
        );

        Message::assistant(content)
    }

    fn usage(&self) -> &Usage {
        self.usage.as_ref().expect("the provider reported usage")
    }
}

async fn collect(provider: &dyn Provider, request: ProviderRequest) -> Collected {
    let mut collected = Collected::default();
    let mut stream = provider.stream(request);

    while let Some(event) = stream.next().await {
        match event.expect("the provider stream without an error") {
            ProviderEvent::TextDelta(text) => collected.text.push_str(&text),
            ProviderEvent::ToolCallComplete(call) => collected.calls.push(call),
            ProviderEvent::Continuation(continuation) => collected.continuations.push(continuation),
            ProviderEvent::Usage(usage) => collected.usage = Some(usage),
            ProviderEvent::Warning(warning) => eprintln!("provider warning: {warning}"),
            ProviderEvent::ReasoningDelta(_) | ProviderEvent::Finished(_) => {}
        }
    }

    collected
}

fn request(
    route: Route,
    conversation: &Conversation,
    tools: Vec<ToolSpec>,
    max_output_tokens: u32,
) -> ProviderRequest {
    ProviderRequest {
        model: route.model(),
        system: "You are a terse test assistant. Answer in as few words as possible.".to_owned(),
        messages: Arc::new(conversation.messages().to_vec()),
        tools,
        max_output_tokens: Some(max_output_tokens),
        reasoning: ReasoningEffort::Default,
        reasoning_value: None,
        session_id: Some("ses_dx-live-test".to_owned()),
        cache_policy: dx_core::CachePolicy::Default,
    }
}

fn chat_request(route: Route, prompt: &str) -> ProviderRequest {
    let mut conversation = Conversation::new();

    conversation.push_user_text(prompt);

    request(route, &conversation, Vec::new(), 64)
}

fn echo_tool() -> ToolSpec {
    ToolSpec {
        name: "echo".to_owned(),
        description: "Return the text it is given, unchanged.".to_owned(),
        parameters: serde_json::json!({
            "type": "object",
            "properties": {
                "text": { "type": "string", "description": "The text to echo." }
            },
            "required": ["text"]
        }),
    }
}

/// The money a usage record reports, or `None` when the provider named none.
fn spend(usage: &Usage) -> Option<Decimal> {
    usage.cost_usd.as_deref().and_then(Decimal::parse)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_stream_reports_text_tokens_and_spend() {
    for (route, key) in live_routes() {
        let provider = route.provider(&key);
        let collected = collect(
            provider.as_ref(),
            chat_request(route, "Reply with the single word: pong"),
        )
        .await;

        assert!(
            collected.text.to_lowercase().contains("pong"),
            "{route}: the model's answer arrived as text: {collected:?}"
        );

        let usage = collected.usage();

        assert!(
            usage.input_tokens.is_some_and(|tokens| tokens > 0),
            "{route}: a request reports its prompt tokens: {usage:?}"
        );
        assert!(
            usage.output_tokens.is_some_and(|tokens| tokens > 0),
            "{route}: a request reports its completion tokens: {usage:?}"
        );

        if route.reports_a_charge() {
            let charged = spend(usage);

            assert!(
                charged.is_some_and(|cost| !cost.is_zero()),
                "{route}: a paid request reports a non-zero spend, not $0: {usage:?}"
            );

            eprintln!(
                "{route}: one turn cost ${}",
                charged.expect("a spend").render()
            );
        } else {
            assert_eq!(
                usage.cost_usd, None,
                "{route}: no API cost is imputed where the provider reports none"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_tool_round_trip_completes() {
    for (route, key) in live_routes() {
        let provider = route.provider(&key);
        let mut conversation = Conversation::new();

        conversation.push_user_text("Call the echo tool once with text \"ping\".");
        let first = collect(
            provider.as_ref(),
            request(route, &conversation, vec![echo_tool()], 128),
        )
        .await;

        let Some(call) = first.calls.iter().find(|call| call.name == "echo") else {
            eprintln!(
                "{route}: the model answered without calling echo, so the round trip was not \
                 exercised: {:?}",
                first.text
            );

            continue;
        };

        assert!(
            call.arguments.get("text").is_some(),
            "{route}: the tool call carries its arguments: {call:?}"
        );

        conversation.push(first.assistant_message());
        conversation.push(Message::tool_results([ToolResult::new(
            call,
            ToolStatus::Ok,
            "ping",
            false,
        )]));

        let second = collect(
            provider.as_ref(),
            request(route, &conversation, vec![echo_tool()], 32),
        )
        .await;

        assert!(
            !second.text.trim().is_empty(),
            "{route}: the follow-up request with the tool result succeeds and answers: {second:?}"
        );
        assert!(
            second.usage().input_tokens.is_some_and(|tokens| tokens > 0),
            "{route}: the follow-up request is billed: {:?}",
            second.usage
        );
    }
}

/// A throwaway checkout with its own XDG state, config, and cache.
///
/// Live runs talk to the real endpoints, so the developer's own config and state
/// must stay out of the way and nothing may be left behind afterwards.
struct LiveProject {
    dir: TempDir,
    home: TempDir,
}

impl LiveProject {
    fn new() -> Self {
        let dir = TempDir::new().expect("project dir");
        let home = TempDir::new().expect("home dir");

        // The output cap lives in the user layer: a project layer is untrusted
        // here, and an untrusted project's output budget is dropped with a
        // warning, which would leave the live runs uncapped.
        let user_config = home.path().join("config/dx");

        std::fs::create_dir_all(&user_config).expect("config dir");
        std::fs::write(
            user_config.join("config.toml"),
            "[agent]\nmax_output_tokens = 512\n",
        )
        .expect("write config");
        std::fs::write(dir.path().join("README.md"), "live test\n").expect("write readme");

        let project = Self { dir, home };

        project.git(&["init", "--quiet"]);
        project.git(&["config", "user.email", "live@example.invalid"]);
        project.git(&["config", "user.name", "dx live test"]);
        project.git(&["config", "commit.gpgsign", "false"]);
        project.git(&["add", "-A"]);
        project.git(&["commit", "--quiet", "-m", "initial"]);

        project
    }

    fn git(&self, args: &[&str]) {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(self.dir.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .expect("git runs");

        assert!(status.success(), "git {args:?} failed");
    }

    fn path(&self, relative: &str) -> std::path::PathBuf {
        self.dir.path().join(relative)
    }

    /// A `dx` process with this project's own XDG directories.
    ///
    /// The proxy environment is inherited: a live request needs whatever route
    /// to the internet the developer's shell provides.
    fn command(&self) -> std::process::Command {
        let mut command = std::process::Command::new(assert_cmd::cargo::cargo_bin("dx"));

        command
            .current_dir(self.dir.path())
            .env("HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path().join("config"))
            .env("XDG_STATE_HOME", self.home.path().join("state"))
            .env("XDG_CACHE_HOME", self.home.path().join("cache"))
            .env("XDG_CONFIG_DIRS", self.home.path().join("xdg"))
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("DX_LOG", "off")
            .env_remove("DX_MODEL")
            .env_remove("DX_MODE")
            .env_remove("DX_BASE_URL");

        command
    }
}

fn json_lines(stdout: &[u8]) -> Vec<Value> {
    String::from_utf8_lossy(stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str::<Value>(line)
                .unwrap_or_else(|error| panic!("stdout line is not JSON ({error}): {line}"))
        })
        .collect()
}

/// Every usage record in the run, including a child's, which arrives wrapped in
/// the parent's event stream.
fn usage_records(events: &[Value]) -> Vec<&Value> {
    fn walk<'a>(event: &'a Value, records: &mut Vec<&'a Value>) {
        if event["type"] == "usage_recorded" {
            records.push(event);

            return;
        }

        if let Some(inner) = event.get("event") {
            walk(inner, records);
        }
    }

    let mut records = Vec::new();

    for line in events {
        if let Some(event) = line.get("event") {
            walk(event, &mut records);
        }
    }

    records
}

fn recorded_spend(record: &Value) -> Option<Decimal> {
    record["cost_usd"].as_str().and_then(Decimal::parse)
}

fn total_spend<'a>(records: impl IntoIterator<Item = &'a Value>) -> Decimal {
    records
        .into_iter()
        .filter_map(recorded_spend)
        .fold(Decimal::zero(), Decimal::plus)
}

#[test]
fn a_live_headless_run_creates_a_file_and_records_its_spend() {
    for (route, _key) in live_routes() {
        let project = LiveProject::new();
        let output = project
            .command()
            .args([
                "run",
                "Create a file named hello.txt in the current directory whose exact contents are \
                 \"hello live test\". Use write_file, then reply done.",
                "--format",
                "json",
                "--model",
                &route.pin(),
                "--max-steps",
                "6",
            ])
            .output()
            .expect("run dx");

        assert!(
            output.status.success(),
            "{route}: dx run failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );

        let written = std::fs::read_to_string(project.path("hello.txt"))
            .unwrap_or_else(|error| panic!("{route}: hello.txt was not created: {error}"));

        assert!(
            written.contains("hello live test"),
            "{route}: the file holds the requested contents: {written:?}"
        );

        let events = json_lines(&output.stdout);
        let records = usage_records(&events);

        assert!(
            !records.is_empty(),
            "{route}: the JSONL stream carries a usage record: {:?}",
            events
                .iter()
                .filter_map(|line| line["event"]["type"].as_str())
                .collect::<Vec<_>>()
        );

        let charged = total_spend(records.iter().copied());

        if route.reports_a_charge() {
            assert!(
                !charged.is_zero(),
                "{route}: the run records a non-zero spend: {records:?}"
            );
        } else {
            assert!(
                records.iter().all(|record| record["cost_usd"].is_null()),
                "{route}: no API cost is imputed where the provider reports none: {records:?}"
            );
        }

        // The ledger the footer and `dx usage` read keeps the same charge.
        let usage = project
            .command()
            .args(["usage", "--json"])
            .output()
            .expect("run dx usage");

        assert!(
            usage.status.success(),
            "{route}: dx usage failed: {}",
            String::from_utf8_lossy(&usage.stderr)
        );

        let summary: Value = serde_json::from_slice(&usage.stdout).expect("usage JSON");
        let ledger_spend = summary["cost_usd"].as_str().and_then(Decimal::parse);

        assert_eq!(
            ledger_spend,
            if route.reports_a_charge() {
                Some(charged)
            } else {
                None
            },
            "{route}: the usage ledger holds the run's spend: {summary}"
        );

        eprintln!(
            "{route}: the end-to-end run spent ${}",
            ledger_spend.map_or_else(|| "unknown".to_owned(), |cost| cost.render())
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_spawned_child_records_the_spend_its_turn_made() {
    // Only the first route that has a key and reports a charge: a child inherits
    // the parent's route, so one run proves the path.
    let Some((route, _key)) = charging_routes().into_iter().next() else {
        eprintln!(
            "no route to bill: a live child run needs OPENCODE_GO_API_KEY or OPENROUTER_API_KEY"
        );

        return;
    };

    let project = LiveProject::new();
    let output = project
        .command()
        .args([
            "run",
            "Call spawn_agents exactly once with one agent whose prompt is \"reply with the single \
             word: ok\". Then call agent_wait and report what the child said.",
            "--format",
            "json",
            "--model",
            &route.pin(),
            "--max-steps",
            "6",
        ])
        .output()
        .expect("run dx");

    assert!(
        output.status.success(),
        "{route}: the delegating run failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let events = json_lines(&output.stdout);

    if !events
        .iter()
        .any(|line| line["event"]["type"] == "agent_spawned")
    {
        eprintln!(
            "{route}: the model answered without delegating, so the child's spend was not \
             exercised: {:?}",
            usage_records(&events)
        );

        return;
    }

    let child_records = usage_records(&events)
        .into_iter()
        .filter(|record| record["agent"].as_str() != Some("root"))
        .collect::<Vec<_>>();

    assert!(
        !child_records.is_empty(),
        "{route}: a spawned child's turn is billed in the parent's stream: {events:?}"
    );
    assert!(
        !total_spend(child_records.iter().copied()).is_zero(),
        "{route}: the child's spend is a real charge, not $0: {child_records:?}"
    );
}
