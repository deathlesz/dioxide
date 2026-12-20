use super::*;
use dx_core::tool_search::{NAME, ToolSearch};

#[derive(Clone, Copy)]
struct Deferred {
    name: &'static str,
    description: &'static str,
    padding: usize,
    unavailable: bool,
    mutating: bool,
    host_generation: bool,
}

impl Deferred {
    fn new(name: &'static str, description: &'static str) -> Self {
        Self {
            name,
            description,
            padding: 0,
            unavailable: false,
            mutating: false,
            host_generation: false,
        }
    }
}

#[async_trait]
impl Tool for Deferred {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.to_owned(),
            description: self.description.to_owned(),
            parameters: json!({"type": "object", "description": "x".repeat(self.padding)}),
        }
    }

    fn schema_deferred(&self) -> bool {
        true
    }

    fn availability(&self, _caller: &AgentId) -> Availability {
        if self.unavailable {
            Availability::Unavailable("offline".to_owned())
        } else {
            Availability::Always
        }
    }

    fn effect(&self) -> ToolEffect {
        if self.mutating {
            ToolEffect::Mutating
        } else {
            ToolEffect::ReadOnly
        }
    }

    fn plan_tool_denial(&self) -> Option<String> {
        self.host_generation
            .then(|| "server outside the plan sandbox".to_owned())
    }

    async fn execute(
        &self,
        _call: &ToolCall,
        _context: &ToolContext,
    ) -> Result<ToolOutput, ToolError> {
        Ok(ToolOutput::text(format!("ran {}", self.name)))
    }
}

fn search(id: &str, query: &str) -> ToolCall {
    ToolCall::new(id, NAME, json!({"query": query}))
}

fn registry(candidates: impl IntoIterator<Item = Deferred>) -> ToolRegistry {
    let mut registry = ToolRegistry::new();
    registry.register(ToolSearch);
    for candidate in candidates {
        registry.register(candidate);
    }

    registry
}

fn scripted(provider: ScriptedProvider, tools: ToolRegistry, mode: Mode) -> Harness {
    let mut harness = harness(provider, Vec::new());
    harness.agent.set_tools(Arc::new(tools));
    harness.agent.set_mode(mode);
    harness.conversation.push_user_text("go");

    harness
}

fn deferred(request: &ProviderRequest) -> Vec<&str> {
    request
        .tools
        .iter()
        .filter_map(|tool| tool.name.starts_with("mcp__").then_some(tool.name.as_str()))
        .collect()
}

#[tokio::test]
async fn eager_registry_offers_deferred_schemas_without_search() {
    for lazy in [false, true] {
        let tools =
            registry([Deferred::new("mcp__fake__read", "Read through MCP")]).with_lazy_mcp(lazy);
        let provider = ScriptedProvider::new(vec![ScriptedProvider::text_step("done")]);
        let requests = provider.requests();
        let mut harness = scripted(provider, tools, Mode::Coding);
        harness.run().await.unwrap();

        let seen = requests.lock().unwrap();
        let expected = if lazy {
            Vec::new()
        } else {
            vec!["mcp__fake__read"]
        };
        assert_eq!(
            deferred(&seen[0]),
            expected,
            "an eager registry lists the MCP schema on the first request"
        );
        assert_eq!(
            seen[0].tools.iter().any(|tool| tool.name == NAME),
            lazy,
            "tool_search is offered only while discovery is lazy"
        );
    }
}

#[tokio::test]
async fn search_ranks_matches_and_offers_them_at_the_next_boundary() {
    let tools = registry([
        Deferred::new("mcp__zz__read_issue", "Show details.\nPrivate second line."),
        Deferred::new("mcp__aa__read", "Issue details"),
        Deferred::new("mcp__bb__browse", "Read issue details"),
        Deferred::new("mcp__cc__browse", "Read issue details"),
        Deferred::new("mcp__dd__other", "Unrelated"),
    ]);
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::tool_step(vec![
            search("s1", " ReAd, ISS "),
            ToolCall::new("direct", "mcp__dd__other", json!({})),
        ]),
        ScriptedProvider::tool_step(vec![search("s2", "MCP__DD__OTHER")]),
        ScriptedProvider::tool_step(vec![search("s3", "mcp__dd__oth")]),
        ScriptedProvider::text_step("done"),
        ScriptedProvider::text_step("next turn"),
    ]);
    let requests = provider.requests();
    let mut harness = scripted(provider, tools.clone(), Mode::Coding);
    harness.run().await.unwrap();

    let results = harness.tool_results();
    assert_eq!(
        results[0].2,
        "mcp__zz__read_issue: Show details.\nmcp__aa__read: Issue details\nmcp__bb__browse: Read issue details"
    );
    assert_eq!(results[1].1, ToolStatus::Ok);
    assert_eq!(results[1].2, "ran mcp__dd__other");
    assert_eq!(results[2].2, "mcp__dd__other: Unrelated");
    assert!(results[3].2.contains("No matching tools"));

    harness.agent.set_mode(Mode::Coding); // not an actual switch
    harness.conversation.push_user_text("keep the tools");
    harness.run().await.unwrap();

    let seen = requests.lock().unwrap();
    assert!(deferred(&seen[0]).is_empty());
    assert!(
        seen[0].system.contains("tool_search") && !seen[0].system.contains("mcp__zz__read_issue")
    );
    assert_eq!(
        deferred(&seen[1]),
        ["mcp__aa__read", "mcp__bb__browse", "mcp__zz__read_issue"]
    );
    for request in &seen[2..5] {
        assert_eq!(
            deferred(request),
            [
                "mcp__aa__read",
                "mcp__bb__browse",
                "mcp__dd__other",
                "mcp__zz__read_issue"
            ]
        );
    }
    drop(seen);

    // A resumed process has the same history but a fresh registry snapshot.
    let fresh = scripted(ScriptedProvider::default(), tools.clone(), Mode::Coding);
    assert!(deferred(&fresh.agent.warming_request(&harness.conversation, "resume")).is_empty());
    harness.agent.set_mode(Mode::Plan);
    assert!(
        deferred(
            &harness
                .agent
                .warming_request(&harness.conversation, "switch")
        )
        .is_empty()
    );
}

#[tokio::test]
async fn search_and_known_name_dispatch_respect_the_effective_registry_and_plan_gate() {
    let allow = Deferred::new("mcp__sub__ok", "Keyword");
    let disabled = Deferred::new("mcp__sub__disabled", "Keyword");
    let tools = [
        allow,
        disabled,
        Deferred {
            unavailable: true,
            ..Deferred::new("mcp__sub__offline", "Keyword")
        },
        Deferred {
            mutating: true,
            ..Deferred::new("mcp__sub__write", "Keyword")
        },
        Deferred {
            host_generation: true,
            ..Deferred::new("mcp__sub__host", "Keyword")
        },
    ];
    let mut registry = registry(tools);
    registry.without(&[disabled.name.to_owned()].into());

    let mut calls = vec![
        search("valid", "key"),
        search("blank", " \t "),
        search("bytes", &"é".repeat(129)),
        ToolCall::new("missing", NAME, json!({})),
    ];
    calls.extend(tools.map(|tool| ToolCall::new(tool.name, tool.name, json!({}))));
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::tool_step(calls),
        ScriptedProvider::text_step("done"),
    ]);
    let requests = provider.requests();
    let mut parent = scripted(provider, registry.clone(), Mode::Plan);
    parent.run().await.unwrap();
    let results = parent.tool_results();
    assert_eq!(results[0].2, "mcp__sub__ok: Keyword");
    assert!(
        results[1..4]
            .iter()
            .all(|result| result.1 == ToolStatus::Error)
    );
    assert_eq!(results[4].1, ToolStatus::Ok);
    assert!(
        results[5..]
            .iter()
            .all(|result| result.1 == ToolStatus::Denied)
    );
    assert_eq!(deferred(&requests.lock().unwrap()[1]), [allow.name]);

    // A child sharing the same Tool objects starts with no activation. If the
    // role excludes the only eligible MCP tool, search itself is not offered.
    let child = scripted(ScriptedProvider::default(), registry.clone(), Mode::Plan);
    assert!(deferred(&child.agent.warming_request(&parent.conversation, "child")).is_empty());
    registry.without(&[allow.name.to_owned()].into());
    let child = scripted(ScriptedProvider::default(), registry.clone(), Mode::Plan);
    let request = child
        .agent
        .warming_request(&parent.conversation, "role excluded");
    assert!(request.tools.is_empty() && !request.system.contains(NAME));

    registry.without(&[NAME.to_owned()].into());
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::tool_step(vec![search("off", "key")]),
        ScriptedProvider::text_step("done"),
    ]);
    let mut disabled_search = scripted(provider, registry, Mode::Coding);
    disabled_search.run().await.unwrap();
    assert_eq!(disabled_search.tool_results()[0].1, ToolStatus::Denied);
    assert!(
        !disabled_search
            .agent
            .warming_request(&disabled_search.conversation, "search disabled")
            .system
            .contains(NAME)
    );
}

#[tokio::test]
async fn search_evicts_oldest_by_count_and_bytes_and_allows_oversized_exact_lookup() {
    let names = [
        "mcp__s__a",
        "mcp__s__b",
        "mcp__s__c",
        "mcp__s__d",
        "mcp__s__e",
        "mcp__s__f",
        "mcp__s__g",
        "mcp__s__h",
        "mcp__s__i",
    ];
    let budget_tools = [
        Deferred {
            padding: 17_000,
            ..Deferred::new("mcp__s__first", "large")
        },
        Deferred {
            padding: 17_000,
            ..Deferred::new("mcp__s__second", "large")
        },
        Deferred {
            padding: 33_000,
            ..Deferred::new("mcp__s__oversized", "oversized")
        },
    ];
    let tools = registry(
        names
            .map(|name| Deferred::new(name, "small"))
            .into_iter()
            .chain(budget_tools),
    );
    let queries = names.into_iter().chain([
        "mcp__s__first",
        "mcp__s__second",
        "oversized",
        "mcp__s__oversized",
    ]);
    let steps = queries
        .enumerate()
        .map(|(index, query)| {
            ScriptedProvider::tool_step(vec![search(&format!("s{index}"), query)])
        })
        .chain([ScriptedProvider::text_step("done")])
        .collect();
    let provider = ScriptedProvider::new(steps);
    let requests = provider.requests();
    let mut harness = scripted(provider, tools.clone(), Mode::Coding);
    harness.run().await.unwrap();

    let seen = requests.lock().unwrap();
    assert_eq!(deferred(&seen[9]), names[1..]);
    assert!(!deferred(&seen[11]).contains(&"mcp__s__first"));
    assert_eq!(deferred(&seen[11]), deferred(&seen[12]));
    assert_eq!(deferred(&seen[13]), ["mcp__s__oversized"]);
    drop(seen);
    let results = harness.tool_results();
    assert!(
        results[11].2.contains("exact qualified name")
            && !results[11].2.contains("mcp__s__oversized")
    );
    assert_eq!(results[12].2, "mcp__s__oversized: oversized");

    harness.agent.set_session_id("other");
    assert!(
        deferred(
            &harness
                .agent
                .warming_request(&harness.conversation, "new session")
        )
        .is_empty()
    );
}

#[tokio::test]
async fn exact_spelling_wins_over_a_case_folded_name_collision() {
    let tools = registry([
        Deferred::new("mcp__s__Echo", "Upper"),
        Deferred::new("mcp__s__echo", "Lower"),
    ]);
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::tool_step(vec![search("s", "mcp__s__echo")]),
        ScriptedProvider::text_step("done"),
    ]);
    let requests = provider.requests();
    let mut harness = scripted(provider, tools, Mode::Coding);
    harness.run().await.unwrap();
    assert_eq!(deferred(&requests.lock().unwrap()[1]), ["mcp__s__echo"]);
}

#[tokio::test]
async fn replacing_the_registry_clears_activation_even_if_a_name_survives() {
    let tools = registry([Deferred::new("mcp__s__lookup", "Original")]);
    let provider = ScriptedProvider::new(vec![
        ScriptedProvider::tool_step(vec![search("s", "lookup")]),
        ScriptedProvider::text_step("done"),
    ]);
    let mut harness = scripted(provider, tools, Mode::Coding);
    harness.run().await.unwrap();
    assert_eq!(
        deferred(
            &harness
                .agent
                .warming_request(&harness.conversation, "before")
        ),
        ["mcp__s__lookup"]
    );
    harness.agent.set_tools(Arc::new(registry([Deferred::new(
        "mcp__s__lookup",
        "Replacement",
    )])));
    let request = harness
        .agent
        .warming_request(&harness.conversation, "after");
    assert!(deferred(&request).is_empty());
    assert!(request.tools.iter().any(|tool| tool.name == "tool_search"));
}

#[tokio::test]
async fn an_activated_schema_updates_the_measured_context_estimate() {
    let mut step = ScriptedProvider::tool_step(vec![search("s", "mcp__s__large")]);
    step.insert(
        0,
        Ok(ProviderEvent::Usage(dx_core::Usage {
            input_tokens: Some(20),
            output_tokens: Some(8),
            ..dx_core::Usage::default()
        })),
    );
    let provider = ScriptedProvider::new(vec![
        step,
        ScriptedProvider::text_step("unexpected request"),
    ]);
    let requests = provider.requests();
    let mut config = AgentConfig::new("test/model", "system");
    config.model.context_limit = Some(8_000);
    let tools = registry([Deferred {
        padding: 33_000,
        ..Deferred::new("mcp__s__large", "Large schema")
    }]);
    let agent = Agent::new(
        Arc::new(provider),
        Arc::new(tools),
        Policy::new(Mode::Coding),
        config,
        ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
    );
    let mut conversation = Conversation::new();
    conversation.push_user_text("go");
    let (sink, _events) = dx_core::event::BoundedEventSink::new(64);
    let events = sink.emitter(tokio_util::sync::CancellationToken::new());

    // The oversized exact match is queued, but the normal context check still
    // applies even though the previous provider measurement was small.
    let result = agent
        .run(&mut conversation, &events, &CancellationToken::new())
        .await;
    assert!(
        matches!(result, Err(AgentError::Compaction(_))),
        "{result:?}"
    );
    assert_eq!(requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn unrecorded_search_results_do_not_activate_schemas() {
    let tools = registry([Deferred::new("mcp__s__echo", "Echo")]);
    let provider =
        ScriptedProvider::new(vec![ScriptedProvider::tool_step(vec![search("s", "echo")])]);
    let mut harness = scripted(provider, tools, Mode::Coding);
    harness.agent.set_journal(Arc::new(FailingJournal {
        fail_result: true,
        ..FailingJournal::default()
    }));
    assert!(matches!(harness.run().await, Err(AgentError::Journal(_))));
    assert!(
        deferred(
            &harness
                .agent
                .warming_request(&harness.conversation, "retry")
        )
        .is_empty()
    );
}
