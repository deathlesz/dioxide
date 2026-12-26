use dx_core::event::{AgentEvent, InputKind, UsageKind};
use dx_core::ids::GenerationId;
use dx_core::journal::UsageRecord;
use dx_core::tool::{FileFacts, LineRange, ToolDisplayFacts, ToolStatus};
use dx_core::usage::Usage;
use serde_json::json;

/// The event schema is public: every frontend reads these tags and field names,
/// so they stay stable.
#[test]
fn event_schema_is_stable() {
    let events = vec![
        (
            AgentEvent::TurnStarted { turn: 1 },
            json!({ "type": "turn_started", "turn": 1 }),
        ),
        (
            AgentEvent::ModelStarted {
                model: "openrouter/test".to_owned(),
                step: 2,
            },
            json!({ "type": "model_started", "model": "openrouter/test", "step": 2 }),
        ),
        (
            AgentEvent::TextDelta {
                text: "hi".to_owned(),
            },
            json!({ "type": "text_delta", "text": "hi" }),
        ),
        (
            AgentEvent::ToolCallStarted {
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: "read_file".to_owned(),
                arguments: json!({ "path": "a.txt" }),
            },
            json!({
                "type": "tool_call_started",
                "call_id": "call-1",
                "tool": "read_file",
                "arguments": { "path": "a.txt" }
            }),
        ),
        (
            AgentEvent::ToolResult {
                nested_arguments: None,
                parent_call_id: None,
                call_id: "call-1".to_owned(),
                tool: "read_file".to_owned(),
                status: ToolStatus::Denied,
                content: "no".to_owned(),
                truncated: false,
                process_id: None,
                images: Vec::new(),
                facts: None,
            },
            json!({
                "type": "tool_result",
                "call_id": "call-1",
                "tool": "read_file",
                "status": "denied",
                "content": "no",
                "truncated": false
            }),
        ),
        (
            AgentEvent::UsageRecorded {
                request_id: "request-1".to_owned(),
                model: "openrouter/test".to_owned(),
                agent: "root".to_owned(),
                kind: UsageKind::Turn,
                input_tokens: Some(10),
                output_tokens: None,
                cost_usd: None,
                generation_id: None,
                cache_read_tokens: None,
                cache_write_tokens: None,
                reasoning_tokens: None,
            },
            json!({
                "type": "usage_recorded",
                "request_id": "request-1",
                "model": "openrouter/test",
                "agent": "root",
                "kind": "turn",
                "input_tokens": 10,
                "output_tokens": null,
                "cost_usd": null,
                "generation_id": null
            }),
        ),
        (
            AgentEvent::InputRequired {
                kind: InputKind::Question,
                detail: "no tty".to_owned(),
            },
            json!({ "type": "input_required", "kind": "question", "detail": "no tty" }),
        ),
    ];

    for (event, expected) in events {
        let encoded = serde_json::to_value(&event).expect("event serializes");

        assert_eq!(encoded, expected);

        let decoded: AgentEvent = serde_json::from_value(expected).expect("event deserializes");

        assert_eq!(decoded, event);
    }
}

#[test]
fn tool_result_facts_are_optional_display_metadata() {
    let facts = ToolDisplayFacts {
        workdir: Some("wd-a".to_owned()),
        files: vec![FileFacts {
            path: "src/lib.rs".to_owned(),
            identity: "wd-a:src/lib.rs".to_owned(),
            read_range: Some(LineRange {
                first_line: 120,
                last_line: 184,
            }),
            written_lines: None,
            additions: None,
            deletions: None,
        }],
        agents: None,
        agent_names: vec!["worker-1".to_owned()].into_boxed_slice(),
        shell: Some(Box::new(dx_core::tool::ShellFacts {
            exit_code: Some(0),
            signal: None,
            timed_out: false,
            cancelled: false,
        })),
    };
    let event = AgentEvent::ToolResult {
        nested_arguments: None,
        parent_call_id: None,
        call_id: "call-1".to_owned(),
        tool: "read_file".to_owned(),
        status: ToolStatus::Ok,
        content: "body".to_owned(),
        truncated: false,
        process_id: None,
        images: Vec::new(),
        facts: Some(facts),
    };
    let encoded = serde_json::to_value(&event).expect("event serializes");

    assert_eq!(encoded["facts"]["workdir"], "wd-a");
    assert_eq!(encoded["facts"]["files"][0]["path"], "src/lib.rs");
    assert_eq!(
        encoded["facts"]["files"][0]["read_range"]["first_line"],
        120
    );
    assert_eq!(encoded["facts"]["files"][0]["read_range"]["last_line"], 184);
    assert_eq!(encoded["facts"]["agent_names"][0], "worker-1");
    assert_eq!(encoded["facts"]["shell"]["exit_code"], 0);

    let decoded: AgentEvent = serde_json::from_value(encoded).expect("event deserializes");
    assert_eq!(decoded, event);
}

#[test]
fn usage_recorded_serializes_known_cache_and_reasoning_counts() {
    let event = AgentEvent::from(&UsageRecord {
        request_id: "request-1".to_owned(),
        model: "openrouter/test".to_owned(),
        agent: "root".to_owned(),
        kind: "compaction".to_owned(),
        usage: Usage {
            input_tokens: Some(10),
            output_tokens: Some(4),
            cost_usd: Some("0.01".to_owned()),
            generation_id: Some(GenerationId::new("gen-1")),
            cache_read_tokens: Some(6),
            cache_write_tokens: Some(2),
            reasoning_tokens: Some(3),
            ..Usage::default()
        },
    });
    let encoded = serde_json::to_value(&event).expect("event serializes");

    assert_eq!(encoded["kind"], json!("compaction"));
    assert_eq!(encoded["cost_usd"], json!("0.01"));
    assert_eq!(encoded["generation_id"], json!("gen-1"));
    assert_eq!(encoded["cache_read_tokens"], json!(6));
    assert_eq!(encoded["cache_write_tokens"], json!(2));
    assert_eq!(encoded["reasoning_tokens"], json!(3));

    let old = json!({
        "type": "usage_recorded",
        "request_id": "request-1",
        "model": "openrouter/test",
        "input_tokens": 10,
        "output_tokens": 4,
        "cost_usd": null,
        "generation_id": null
    });
    let decoded: AgentEvent = serde_json::from_value(old).expect("old event deserializes");

    assert!(matches!(
        decoded,
        AgentEvent::UsageRecorded {
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            ..
        }
    ));
}

#[test]
fn usage_keeps_unknown_values_unknown() {
    let mut usage = Usage {
        input_tokens: Some(5),
        ..Usage::default()
    };

    assert_eq!(usage.total_tokens(), Some(5));
    assert!(Usage::default().total_tokens().is_none());

    usage.fill_from(&Usage {
        input_tokens: Some(99),
        output_tokens: Some(7),
        ..Usage::default()
    });

    assert_eq!(usage.input_tokens, Some(5));
    assert_eq!(usage.output_tokens, Some(7));
    assert!(usage.cost_usd.is_none());
}

#[test]
fn tool_call_ids_round_trip_as_strings() {
    let call = dx_core::tool::ToolCall::new("abc", "read_file", json!({}));
    let encoded = serde_json::to_value(&call).expect("call serializes");

    assert_eq!(encoded["id"], json!("abc"));

    let decoded: dx_core::tool::ToolCall =
        serde_json::from_value(encoded).expect("call deserializes");

    assert_eq!(decoded.id.as_str(), "abc");
}

/// The status fields used to be free strings. Typing them must not change one
/// byte of the published JSONL, and every variant must still round-trip.
#[test]
fn typed_status_fields_keep_the_published_jsonl_schema() {
    use dx_core::event::ProcessState;
    use dx_core::{ChildStatus, TaskState, TurnFinishReason};

    let cases = [
        (
            AgentEvent::TurnFinished {
                turn: 7,
                reason: TurnFinishReason::Stop,
            },
            r#"{"type":"turn_finished","turn":7,"reason":"stop"}"#,
        ),
        (
            AgentEvent::TurnFinished {
                turn: 7,
                reason: TurnFinishReason::Length,
            },
            r#"{"type":"turn_finished","turn":7,"reason":"length"}"#,
        ),
        (
            AgentEvent::TurnFinished {
                turn: 7,
                reason: TurnFinishReason::MaxSteps,
            },
            r#"{"type":"turn_finished","turn":7,"reason":"max_steps"}"#,
        ),
        (
            AgentEvent::TurnFinished {
                turn: 7,
                reason: TurnFinishReason::InputRequired,
            },
            r#"{"type":"turn_finished","turn":7,"reason":"input_required"}"#,
        ),
        (
            AgentEvent::TurnFinished {
                turn: 7,
                reason: TurnFinishReason::PlanPresented,
            },
            r#"{"type":"turn_finished","turn":7,"reason":"plan_presented"}"#,
        ),
        (
            AgentEvent::TurnFinished {
                turn: 7,
                reason: TurnFinishReason::ModeChanged,
            },
            r#"{"type":"turn_finished","turn":7,"reason":"mode_changed"}"#,
        ),
        (
            AgentEvent::TurnFinished {
                turn: 7,
                reason: TurnFinishReason::Cancelled,
            },
            r#"{"type":"turn_finished","turn":7,"reason":"cancelled"}"#,
        ),
        (
            AgentEvent::TurnFinished {
                turn: 7,
                reason: TurnFinishReason::Stopped,
            },
            r#"{"type":"turn_finished","turn":7,"reason":"stopped"}"#,
        ),
        (
            AgentEvent::TurnFinished {
                turn: 7,
                reason: TurnFinishReason::Error,
            },
            r#"{"type":"turn_finished","turn":7,"reason":"error"}"#,
        ),
        (
            AgentEvent::AgentFinished {
                agent: "a1".to_owned(),
                role: "worker".to_owned(),
                status: ChildStatus::Working,
                summary: "done".to_owned(),
                steps: 2,
                worktree: None,
                branch: None,
                elapsed_ms: 9,
            },
            r#"{"type":"agent_finished","agent":"a1","role":"worker","status":"working","summary":"done","steps":2,"elapsed_ms":9}"#,
        ),
        (
            AgentEvent::AgentFinished {
                agent: "a1".to_owned(),
                role: "worker".to_owned(),
                status: ChildStatus::Sleeping,
                summary: "done".to_owned(),
                steps: 2,
                worktree: None,
                branch: None,
                elapsed_ms: 9,
            },
            r#"{"type":"agent_finished","agent":"a1","role":"worker","status":"sleeping","summary":"done","steps":2,"elapsed_ms":9}"#,
        ),
        (
            AgentEvent::AgentFinished {
                agent: "a1".to_owned(),
                role: "worker".to_owned(),
                status: ChildStatus::Failed,
                summary: "done".to_owned(),
                steps: 2,
                worktree: None,
                branch: None,
                elapsed_ms: 9,
            },
            r#"{"type":"agent_finished","agent":"a1","role":"worker","status":"failed","summary":"done","steps":2,"elapsed_ms":9}"#,
        ),
        (
            AgentEvent::AgentFinished {
                agent: "a1".to_owned(),
                role: "worker".to_owned(),
                status: ChildStatus::Paused,
                summary: "done".to_owned(),
                steps: 2,
                worktree: None,
                branch: None,
                elapsed_ms: 9,
            },
            r#"{"type":"agent_finished","agent":"a1","role":"worker","status":"paused","summary":"done","steps":2,"elapsed_ms":9}"#,
        ),
        (
            AgentEvent::AgentFinished {
                agent: "a1".to_owned(),
                role: "worker".to_owned(),
                status: ChildStatus::Removed,
                summary: "done".to_owned(),
                steps: 2,
                worktree: None,
                branch: None,
                elapsed_ms: 9,
            },
            r#"{"type":"agent_finished","agent":"a1","role":"worker","status":"removed","summary":"done","steps":2,"elapsed_ms":9}"#,
        ),
        (
            AgentEvent::TaskChanged {
                id: "task-1".to_owned(),
                title: "work".to_owned(),
                state: TaskState::Pending,
                blocked: false,
            },
            r#"{"type":"task_changed","id":"task-1","title":"work","state":"pending","blocked":false}"#,
        ),
        (
            AgentEvent::TaskChanged {
                id: "task-1".to_owned(),
                title: "work".to_owned(),
                state: TaskState::InProgress,
                blocked: false,
            },
            r#"{"type":"task_changed","id":"task-1","title":"work","state":"in_progress","blocked":false}"#,
        ),
        (
            AgentEvent::TaskChanged {
                id: "task-1".to_owned(),
                title: "work".to_owned(),
                state: TaskState::Completed,
                blocked: false,
            },
            r#"{"type":"task_changed","id":"task-1","title":"work","state":"completed","blocked":false}"#,
        ),
        (
            AgentEvent::TaskChanged {
                id: "task-1".to_owned(),
                title: "work".to_owned(),
                state: TaskState::Cancelled,
                blocked: false,
            },
            r#"{"type":"task_changed","id":"task-1","title":"work","state":"cancelled","blocked":false}"#,
        ),
        (
            AgentEvent::ProcessStatus {
                process_id: "process-1".to_owned(),
                state: ProcessState::Running,
                exit_code: None,
            },
            r#"{"type":"process_status","process_id":"process-1","state":"running","exit_code":null}"#,
        ),
        (
            AgentEvent::ProcessStatus {
                process_id: "process-1".to_owned(),
                state: ProcessState::Exited,
                exit_code: None,
            },
            r#"{"type":"process_status","process_id":"process-1","state":"exited","exit_code":null}"#,
        ),
        (
            AgentEvent::ProcessStatus {
                process_id: "process-1".to_owned(),
                state: ProcessState::Signalled,
                exit_code: None,
            },
            r#"{"type":"process_status","process_id":"process-1","state":"signalled","exit_code":null}"#,
        ),
        (
            AgentEvent::ProcessStatus {
                process_id: "process-1".to_owned(),
                state: ProcessState::Failed,
                exit_code: None,
            },
            r#"{"type":"process_status","process_id":"process-1","state":"failed","exit_code":null}"#,
        ),
        (
            AgentEvent::BoardPosted {
                swarm: "auth-fix".to_owned(),
                id: 3,
                at_ms: 1_000,
                from: "coordinator".to_owned(),
                to: vec!["verifier".to_owned(), "all".to_owned()],
                text: "the brief".to_owned(),
                done: false,
            },
            r#"{"type":"board_posted","swarm":"auth-fix","id":3,"at_ms":1000,"from":"coordinator","to":["verifier","all"],"text":"the brief","done":false}"#,
        ),
        (
            AgentEvent::SwarmStarted {
                name: "auth-fix".to_owned(),
                budget_usd: "5".to_owned(),
            },
            r#"{"type":"swarm_started","name":"auth-fix","budget_usd":"5"}"#,
        ),
        (
            AgentEvent::SwarmDone {
                name: "auth-fix".to_owned(),
            },
            r#"{"type":"swarm_done","name":"auth-fix"}"#,
        ),
        (
            AgentEvent::SwarmFinished {
                name: "auth-fix".to_owned(),
                spent_usd: "1.20".to_owned(),
                integration_branch: Some("dx/s1/swarm-auth-fix".to_owned()),
            },
            r#"{"type":"swarm_finished","name":"auth-fix","spent_usd":"1.20","integration_branch":"dx/s1/swarm-auth-fix"}"#,
        ),
        (
            // No integration branch means no key at all, not a null one.
            AgentEvent::SwarmFinished {
                name: "auth-fix".to_owned(),
                spent_usd: "1.20".to_owned(),
                integration_branch: None,
            },
            r#"{"type":"swarm_finished","name":"auth-fix","spent_usd":"1.20"}"#,
        ),
        (
            AgentEvent::SwarmBudget {
                name: "auth-fix".to_owned(),
                budget_usd: "5".to_owned(),
                spent_usd: "5.10".to_owned(),
                exhausted: true,
            },
            r#"{"type":"swarm_budget","name":"auth-fix","budget_usd":"5","spent_usd":"5.10","exhausted":true}"#,
        ),
        (
            // The last line a swarm run writes: the reason, and the swarm it
            // stopped in.
            AgentEvent::RunFinished {
                stop_reason: "budget_exhausted".to_owned(),
                swarm: dx_core::event::SwarmSummary {
                    name: "audit".to_owned(),
                    phase: dx_core::swarm::SwarmPhase::Live,
                    budget_usd: "0.01".to_owned(),
                    spent_usd: "0.02".to_owned(),
                },
            },
            r#"{"type":"run_finished","stop_reason":"budget_exhausted","swarm":{"name":"audit","phase":"live","budget_usd":"0.01","spent_usd":"0.02"}}"#,
        ),
        (
            // A done swarm keeps its phase until the user finishes it.
            AgentEvent::RunFinished {
                stop_reason: "done".to_owned(),
                swarm: dx_core::event::SwarmSummary {
                    name: "audit".to_owned(),
                    phase: dx_core::swarm::SwarmPhase::Done,
                    budget_usd: "5".to_owned(),
                    spent_usd: "1.20".to_owned(),
                },
            },
            r#"{"type":"run_finished","stop_reason":"done","swarm":{"name":"audit","phase":"done","budget_usd":"5","spent_usd":"1.20"}}"#,
        ),
    ];

    for (event, expected) in cases {
        assert_eq!(
            serde_json::to_string(&event).expect("event serializes"),
            expected
        );

        let decoded: AgentEvent = serde_json::from_str(expected).expect("event deserializes");

        assert_eq!(decoded, event);
    }
}

/// Every `TurnFinish::label()` must equal the serialized `TurnFinished.reason`
/// spelling of the same outcome, so a renamed or added variant cannot drift.
#[test]
fn turn_finish_labels_match_the_serialized_turn_finished_reason() {
    use dx_core::{TurnFinish, TurnFinishReason};

    for finish in [
        TurnFinish::Stop,
        TurnFinish::Length,
        TurnFinish::MaxSteps,
        TurnFinish::InputRequired,
        TurnFinish::PlanPresented,
        TurnFinish::ModeChanged,
    ] {
        let reason = TurnFinishReason::from(finish);

        // The serialized spelling is the published schema; comparing it to the
        // label is the real drift check (label() delegates to as_str()).
        assert_eq!(
            serde_json::to_value(reason).expect("reason serializes"),
            json!(finish.label())
        );
    }
}

/// Every `SwarmPhase::as_str()` must equal its serialized spelling, so a renamed
/// or added phase cannot reach the text renderer without the schema noticing.
#[test]
fn swarm_phase_labels_match_the_serialized_phase() {
    use dx_core::swarm::SwarmPhase;

    for phase in [SwarmPhase::Live, SwarmPhase::Done, SwarmPhase::Finished] {
        assert_eq!(
            serde_json::to_value(phase).expect("phase serializes"),
            json!(phase.as_str())
        );
    }
}

/// The two kind fields used to be free strings. Typing them must not change one
/// byte of the published JSONL, and a word from another build must survive a
/// round trip instead of being relabelled.
#[test]
fn typed_kind_fields_keep_the_published_jsonl_schema() {
    let usage = [
        (UsageKind::Turn, "turn"),
        (UsageKind::Btw, "btw"),
        (UsageKind::Compaction, "compaction"),
        (UsageKind::Warming, "warming"),
        (UsageKind::parse("unheard_of"), "unheard_of"),
        (UsageKind::parse(""), ""),
    ];

    for (kind, word) in usage {
        let event = AgentEvent::UsageRecorded {
            request_id: "request-1".to_owned(),
            model: "openrouter/test".to_owned(),
            agent: "root".to_owned(),
            kind,
            input_tokens: None,
            output_tokens: None,
            cost_usd: None,
            generation_id: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
        };

        assert_eq!(
            serde_json::to_value(&event).expect("event serializes")["kind"],
            json!(word)
        );
        assert_eq!(
            serde_json::from_value::<AgentEvent>(serde_json::to_value(&event).unwrap())
                .expect("event deserializes"),
            event
        );
    }

    let input = [
        (InputKind::Question, "question"),
        (InputKind::parse("unheard_of"), "unheard_of"),
    ];

    for (kind, word) in input {
        let event = AgentEvent::InputRequired {
            kind,
            detail: "no tty".to_owned(),
        };

        assert_eq!(
            serde_json::to_value(&event).expect("event serializes"),
            json!({ "type": "input_required", "kind": word, "detail": "no tty" })
        );
        assert_eq!(
            serde_json::from_value::<AgentEvent>(serde_json::to_value(&event).unwrap())
                .expect("event deserializes"),
            event
        );
    }
}

/// Every kind decodes back to the value it was encoded from.
///
/// An unnamed kind can only come from `parse`, which never wraps a word this
/// build names, so the enum and its word stay one-to-one.
#[test]
fn every_kind_round_trips_through_its_word() {
    let usage = [
        UsageKind::Turn,
        UsageKind::Btw,
        UsageKind::Compaction,
        UsageKind::Warming,
        UsageKind::parse("unheard_of"),
        UsageKind::default(),
    ];

    for kind in usage {
        let word = serde_json::to_value(&kind).expect("kind serializes");

        assert_eq!(word, json!(kind.as_str()));
        assert_eq!(
            serde_json::from_value::<UsageKind>(word.clone()).expect("kind deserializes"),
            kind,
            "a round trip must not rename {word}"
        );
    }

    let input = [
        InputKind::Question,
        InputKind::parse("unheard_of"),
        InputKind::parse(""),
    ];

    for kind in input {
        let word = serde_json::to_value(&kind).expect("kind serializes");

        assert_eq!(word, json!(kind.as_str()));
        assert_eq!(
            serde_json::from_value::<InputKind>(word.clone()).expect("kind deserializes"),
            kind,
            "a round trip must not rename {word}"
        );
    }
}

/// The frontend's own messages are not part of this schema, so a frontend
/// feature can never add a published tag by accident.
#[test]
fn the_public_schema_carries_no_frontend_control_tags() {
    for frontend_only in [
        "queue_updated",
        "pending_input_retracted",
        "attachment_added",
        "session_changed",
        "history_restored",
        "process_snapshot",
        "process_progress",
        "model_changed",
        "reasoning_effort_changed",
        "mode_changed",
        "skill_loaded",
        "process_output",
    ] {
        let decoded = serde_json::from_value::<AgentEvent>(json!({ "type": frontend_only }));

        assert!(
            decoded.is_err(),
            "{frontend_only} belongs on the frontend bus, not in AgentEvent"
        );
    }
}

/// Failure metadata belongs beside the event, never inside the public schema.
#[test]
fn typed_failure_metadata_stays_beside_its_event_outside_the_schema() {
    use dx_core::error::ProviderFailure;
    use dx_core::event::BoundedEvent;

    let event = AgentEvent::Error {
        message: "quota exhausted".to_owned(),
    };
    let record = BoundedEvent {
        seq: 7,
        event: event.clone(),
        failure: Some(("openrouter", ProviderFailure::QuotaExhausted)),
    };

    let encoded = serde_json::to_value(&record.event).expect("event serializes");

    assert_eq!(
        encoded,
        json!({ "type": "error", "message": "quota exhausted" })
    );
    assert_eq!(
        serde_json::from_value::<AgentEvent>(encoded).expect("event deserializes"),
        event
    );
    assert_eq!(record.seq, 7);
    assert_eq!(
        record.failure,
        Some(("openrouter", ProviderFailure::QuotaExhausted))
    );
}
