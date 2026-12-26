use std::time::Duration;

use dx_core::error::ProviderError;
use dx_core::message::Conversation;
use dx_core::provider::{FinishReason, Provider, ProviderEvent, ProviderRequest, ReasoningEffort};
use dx_openai::retry::RetryPolicy;
use dx_openai::test_support::{FakeServer, Reply, chunked, sse_frame};
use dx_openrouter::OpenRouterClient;
use futures_util::StreamExt;
use serde_json::{Value, json};

fn request(prompt: &str) -> ProviderRequest {
    let mut conversation = Conversation::new();

    conversation.push_user_text(prompt);

    ProviderRequest {
        model: "openrouter/test-model".to_owned(),
        system: "be helpful".to_owned(),
        messages: conversation.messages().to_vec().into(),
        tools: Vec::new(),
        supports_parallel_tool_calls: None,
        max_output_tokens: None,
        reasoning: ReasoningEffort::Default,
        reasoning_value: None,
        session_id: Some("ses_test".to_owned()),
        cache_policy: dx_core::CachePolicy::Default,
        measurement: None,
        automatic_retries: true,
    }
}

fn text_chunk(text: &str) -> Vec<u8> {
    let value = json!({
        "id": "gen-1",
        "choices": [{ "index": 0, "delta": { "content": text } }]
    });

    sse_frame(&value.to_string()).into_bytes()
}

fn reasoning_chunk(text: &str) -> Vec<u8> {
    let value = json!({
        "id": "gen-1",
        "choices": [{ "index": 0, "delta": { "reasoning": text } }]
    });

    sse_frame(&value.to_string()).into_bytes()
}

fn reasoning_content_chunk(text: &str) -> Vec<u8> {
    let value = json!({
        "id": "gen-1",
        "choices": [{ "index": 0, "delta": { "reasoning_content": text } }]
    });

    sse_frame(&value.to_string()).into_bytes()
}

fn finish_chunk(reason: &str) -> Vec<u8> {
    let value = json!({
        "id": "gen-1",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": reason }]
    });

    sse_frame(&value.to_string()).into_bytes()
}

fn done_chunk() -> Vec<u8> {
    sse_frame("[DONE]").into_bytes()
}

async fn collect(
    client: &OpenRouterClient,
    request: ProviderRequest,
) -> Vec<Result<ProviderEvent, ProviderError>> {
    client.stream(request).collect().await
}

/// A client whose fallback backoff is zero, so retry tests finish instantly.
fn retrying_client(server: &FakeServer) -> OpenRouterClient {
    OpenRouterClient::with_base_url(server.base_url(), "key")
        .expect("client")
        .with_retry_policy(instant_retry())
}

fn instant_retry() -> RetryPolicy {
    RetryPolicy {
        base_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        ..RetryPolicy::default()
    }
}

fn streamed_text(events: &[Result<ProviderEvent, ProviderError>]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::TextDelta(text)) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn warnings(events: &[Result<ProviderEvent, ProviderError>]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::Warning(message)) => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

fn success_chunks(text: &str) -> Vec<Vec<u8>> {
    vec![text_chunk(text), finish_chunk("stop"), done_chunk()]
}

fn read_tool() -> dx_core::tool::ToolSpec {
    dx_core::tool::ToolSpec {
        name: "read_file".to_owned(),
        description: "reads".to_owned(),
        parameters: json!({ "type": "object" }),
    }
}

#[tokio::test]
async fn streams_text_and_reports_completion() {
    let server = FakeServer::start(vec![Reply::sse(vec![
        text_chunk("Hel"),
        text_chunk("lo"),
        finish_chunk("stop"),
        done_chunk(),
    ])])
    .await;

    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let events = collect(&client, request("hi")).await;

    let text = events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::TextDelta(text)) => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();

    assert_eq!(text, "Hello");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::Finished(FinishReason::Stop))))
    );

    let recorded = server.requests();

    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].path, "/chat/completions");
    assert_eq!(
        recorded[0].authorization.as_deref(),
        Some("Bearer test-key")
    );
    assert_eq!(recorded[0].body["stream"], json!(true));
    assert_eq!(recorded[0].body["usage"]["include"], json!(true));
}

#[tokio::test]
async fn reasoning_precedes_content_and_is_never_text() {
    let server = FakeServer::start(vec![Reply::sse(vec![
        reasoning_chunk("thinking"),
        text_chunk("answer"),
        finish_chunk("stop"),
        done_chunk(),
    ])])
    .await;

    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let events = collect(&client, request("hi")).await;
    let reasoning_index = events
        .iter()
        .position(
            |event| matches!(event, Ok(ProviderEvent::ReasoningDelta(text)) if text == "thinking"),
        )
        .expect("reasoning delta");
    let text_index = events
        .iter()
        .position(|event| matches!(event, Ok(ProviderEvent::TextDelta(text)) if text == "answer"))
        .expect("text delta");

    assert!(reasoning_index < text_index);

    let text = events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::TextDelta(text)) => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();

    assert_eq!(text, "answer");
}

#[tokio::test]
async fn both_reasoning_field_spellings_are_accepted() {
    let server = FakeServer::start(vec![Reply::sse(vec![
        reasoning_chunk("first"),
        reasoning_content_chunk("second"),
        finish_chunk("stop"),
        done_chunk(),
    ])])
    .await;

    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let events = collect(&client, request("hi")).await;
    let reasoning = events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::ReasoningDelta(text)) => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();

    assert_eq!(reasoning, "firstsecond");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::TextDelta(_))))
    );
}

#[tokio::test]
async fn reasoning_survives_arbitrary_sse_split_points() {
    let payload = [
        reasoning_chunk("why "),
        reasoning_chunk("and how"),
        text_chunk(" answer"),
        finish_chunk("stop"),
        done_chunk(),
    ]
    .concat();
    let server = FakeServer::start(vec![Reply::sse(chunked(payload, 3))]).await;

    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let events = collect(&client, request("hi")).await;
    let reasoning = events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::ReasoningDelta(text)) => Some(text.as_str()),
            _ => None,
        })
        .collect::<String>();

    assert_eq!(reasoning, "why and how");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::TextDelta(text)) if text == " answer"))
    );
}

#[tokio::test]
async fn a_reasoning_only_frame_does_not_produce_text() {
    let server = FakeServer::start(vec![Reply::sse(vec![
        reasoning_chunk("only"),
        finish_chunk("stop"),
        done_chunk(),
    ])])
    .await;

    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let events = collect(&client, request("hi")).await;

    assert!(
        events.iter().any(
            |event| matches!(event, Ok(ProviderEvent::ReasoningDelta(text)) if text == "only")
        )
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::TextDelta(_))))
    );
}

#[tokio::test]
async fn reconstructs_tool_calls_split_at_arbitrary_offsets() {
    let fragments = [
        json!({
            "choices": [{ "index": 0, "delta": { "tool_calls": [
                { "index": 0, "id": "call_", "function": { "name": "read_", "arguments": "{\"pa" } }
            ] } }]
        }),
        json!({
            "choices": [{ "index": 0, "delta": { "tool_calls": [
                { "index": 0, "id": "abc", "function": { "name": "file", "arguments": "th\": \"src/main.rs\"}" } }
            ] } }]
        }),
        json!({
            "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }]
        }),
    ];

    let payload = fragments
        .iter()
        .map(|fragment| sse_frame(&fragment.to_string()))
        .chain(std::iter::once(sse_frame("[DONE]")))
        .collect::<String>()
        .into_bytes();

    // Three-byte chunks cross frame, line, and JSON boundaries repeatedly.
    let chunks = payload.chunks(3).map(<[u8]>::to_vec).collect::<Vec<_>>();
    let server = FakeServer::start(vec![Reply::sse(chunks)]).await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let events = collect(&client, request("read a file")).await;

    let calls = events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::ToolCallComplete(call)) => Some(call.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id.as_str(), "call_abc");
    assert_eq!(calls[0].name, "read_file");
    assert_eq!(calls[0].arguments, json!({ "path": "src/main.rs" }));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::Finished(FinishReason::ToolCalls)))),
        "events: {events:?}"
    );
}

#[tokio::test]
async fn rejects_tool_calls_with_invalid_arguments() {
    let fragment = json!({
        "choices": [{ "index": 0, "delta": { "tool_calls": [
            { "index": 0, "id": "call-1", "function": { "name": "read_file", "arguments": "{not json" } }
        ] } }]
    });

    let server = FakeServer::start(vec![
        Reply::sse(vec![
            sse_frame(&fragment.to_string()).into_bytes(),
            finish_chunk("tool_calls"),
            done_chunk(),
        ]),
        Reply::sse(success_chunks("sentinel")),
    ])
    .await;

    let client = retrying_client(&server);
    let events = collect(&client, request("go")).await;

    assert!(
        events.iter().any(|event| matches!(
            event,
            Err(ProviderError::MalformedToolCall { index, .. }) if *index == 0
        )),
        "events: {events:?}"
    );
    assert!(warnings(&events).is_empty(), "{events:?}");
    assert_eq!(
        server.requests().len(),
        1,
        "a malformed call is not retried"
    );
}

#[tokio::test]
async fn repeated_incomplete_streams_exhaust_the_budget_without_duplicating_output() {
    let mut replies = vec![Reply::sse(vec![text_chunk("partial")]); 5];
    replies.push(Reply::sse(success_chunks("sentinel")));
    let server = FakeServer::start(replies).await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;

    assert_eq!(warnings(&events).len(), 4, "{events:?}");
    assert_eq!(
        streamed_text(&events),
        "partial",
        "each retry suppresses the already-delivered prefix: {events:?}"
    );
    assert!(
        matches!(events.last(), Some(Err(ProviderError::IncompleteStream(_)))),
        "{events:?}"
    );
    assert_eq!(server.requests().len(), 5, "no sixth attempt");
}

#[tokio::test]
async fn missing_usage_is_not_reported_as_zero() {
    let usage = json!({
        "choices": [],
        "usage": { "prompt_tokens": 11, "completion_tokens": null }
    });

    let server = FakeServer::start(vec![Reply::sse(vec![
        text_chunk("ok"),
        sse_frame(&usage.to_string()).into_bytes(),
        finish_chunk("stop"),
        done_chunk(),
    ])])
    .await;

    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let events = collect(&client, request("hi")).await;

    let usage = events
        .iter()
        .find_map(|event| match event {
            Ok(ProviderEvent::Usage(usage)) => Some(usage.clone()),
            _ => None,
        })
        .expect("usage event");

    assert_eq!(usage.input_tokens, Some(11));
    assert_eq!(usage.output_tokens, None);
}

#[tokio::test]
async fn cached_prompt_tokens_are_recorded_for_context_accounting() {
    let usage = json!({
        "choices": [],
        "usage": {
            "prompt_tokens": 100,
            "completion_tokens": 10,
            "prompt_tokens_details": { "cached_tokens": 60 }
        }
    });

    let server = FakeServer::start(vec![Reply::sse(vec![
        text_chunk("ok"),
        sse_frame(&usage.to_string()).into_bytes(),
        finish_chunk("stop"),
        done_chunk(),
    ])])
    .await;

    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let events = collect(&client, request("hi")).await;
    let usage = events
        .iter()
        .find_map(|event| match event {
            Ok(ProviderEvent::Usage(usage)) => Some(usage.clone()),
            _ => None,
        })
        .expect("usage event");

    assert_eq!(usage.cache_read_tokens, Some(60));
    // The prompt count already includes the cached tokens.
    assert_eq!(usage.context_tokens(), Some(110));
}

#[tokio::test]
async fn reasoning_tokens_are_parsed_but_stay_outside_the_context_count() {
    let usage = json!({
        "choices": [],
        "usage": {
            "prompt_tokens": 100,
            "completion_tokens": 40,
            "completion_tokens_details": { "reasoning_tokens": 25 }
        }
    });

    let server = FakeServer::start(vec![Reply::sse(vec![
        text_chunk("ok"),
        sse_frame(&usage.to_string()).into_bytes(),
        finish_chunk("stop"),
        done_chunk(),
    ])])
    .await;

    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let events = collect(&client, request("hi")).await;
    let usage = events
        .iter()
        .find_map(|event| match event {
            Ok(ProviderEvent::Usage(usage)) => Some(usage.clone()),
            _ => None,
        })
        .expect("usage event");

    assert_eq!(usage.reasoning_tokens, Some(25));
    assert_eq!(usage.context_tokens(), Some(140));
}

#[tokio::test]
async fn absent_reasoning_tokens_stay_unknown() {
    let usage = json!({
        "choices": [],
        "usage": { "prompt_tokens": 5, "completion_tokens": 6 }
    });

    let server = FakeServer::start(vec![Reply::sse(vec![
        text_chunk("ok"),
        sse_frame(&usage.to_string()).into_bytes(),
        finish_chunk("stop"),
        done_chunk(),
    ])])
    .await;

    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let events = collect(&client, request("hi")).await;
    let usage = events
        .iter()
        .find_map(|event| match event {
            Ok(ProviderEvent::Usage(usage)) => Some(usage.clone()),
            _ => None,
        })
        .expect("usage event");

    assert_eq!(usage.reasoning_tokens, None);
}

#[tokio::test]
async fn provider_reported_cost_is_kept_as_a_decimal_string() {
    let usage = json!({
        "choices": [],
        "usage": { "prompt_tokens": 5, "completion_tokens": 6, "cost": 0.000123 }
    });

    let server = FakeServer::start(vec![Reply::sse(vec![
        text_chunk("ok"),
        sse_frame(&usage.to_string()).into_bytes(),
        finish_chunk("stop"),
        done_chunk(),
    ])])
    .await;

    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let events = collect(&client, request("hi")).await;

    let usage = events
        .iter()
        .find_map(|event| match event {
            Ok(ProviderEvent::Usage(usage)) => Some(usage.clone()),
            _ => None,
        })
        .expect("usage event");

    assert_eq!(usage.cost_usd.as_deref(), Some("0.000123"));
}

#[tokio::test]
async fn authentication_failure_is_actionable() {
    let server = FakeServer::start(vec![
        Reply::status(401, "{\"error\":\"bad key\"}"),
        Reply::sse(success_chunks("sentinel")),
    ])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;

    assert!(
        events
            .iter()
            .any(|event| matches!(event, Err(ProviderError::Auth(message)) if message.contains("bad key"))),
        "events: {events:?}"
    );
    assert!(warnings(&events).is_empty(), "{events:?}");
    assert_eq!(server.requests().len(), 1, "a rejected key is not retried");
}

#[tokio::test]
async fn a_rate_limit_without_a_header_backs_off_and_retries() {
    let server = FakeServer::start(vec![
        Reply::status(429, "{\"error\":\"slow down\"}"),
        Reply::sse(success_chunks("Hello")),
    ])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;
    let messages = warnings(&events);

    assert_eq!(messages.len(), 1, "one warning per retry: {events:?}");
    assert!(
        messages[0].contains("rate limited by the provider") && messages[0].contains("retry 2/5"),
        "{messages:?}"
    );
    assert_eq!(streamed_text(&events), "Hello", "{events:?}");
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn a_rate_limited_request_is_retried_after_its_retry_after() {
    let server = FakeServer::start(vec![
        Reply::status(429, "{\"error\":\"slow down\"}").with_header("retry-after", "0"),
        Reply::sse(success_chunks("Hello")),
    ])
    .await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
    let events = collect(&client, request("hi")).await;
    let messages = warnings(&events);

    assert_eq!(messages.len(), 1, "one warning per retry: {events:?}");
    assert!(
        messages[0].contains("rate limited by the provider")
            && messages[0].contains("retry 2/5")
            && messages[0].contains("in 0s"),
        "{messages:?}"
    );
    assert_eq!(streamed_text(&events), "Hello", "{events:?}");

    let recorded = server.requests();

    assert_eq!(recorded.len(), 2, "one rejection and one retry");
    assert_eq!(
        recorded[0].body, recorded[1].body,
        "the retry resends the same body"
    );
    assert_eq!(recorded[1].body["stream"], json!(true));
}

#[tokio::test]
async fn a_retry_after_past_the_cap_is_reported_instead_of_waited_out() {
    for header in ["121", "300"] {
        let server = FakeServer::start(vec![
            Reply::status(429, "{\"error\":\"slow down\"}").with_header("retry-after", header),
            Reply::sse(success_chunks("sentinel")),
        ])
        .await;
        let client = retrying_client(&server);
        let events = collect(&client, request("hi")).await;
        let retry_after = events.iter().find_map(|event| match event {
            Err(ProviderError::RateLimited { retry_after_ms, .. }) => Some(*retry_after_ms),
            _ => None,
        });

        assert_eq!(
            retry_after,
            Some(Some(header.parse::<u64>().unwrap() * 1_000)),
            "Retry-After: {header}: {events:?}"
        );
        assert!(
            warnings(&events).is_empty(),
            "an unaffordable wait must not announce a retry: {events:?}"
        );
        assert_eq!(server.requests().len(), 1, "Retry-After: {header}");
        assert_eq!(streamed_text(&events), "", "the sentinel stays unread");
    }
}

#[tokio::test]
async fn a_retry_after_http_date_falls_back_to_backoff() {
    let server = FakeServer::start(vec![
        Reply::status(429, "{\"error\":\"slow down\"}")
            .with_header("retry-after", "Wed, 21 Oct 2015 07:28:00 GMT"),
        Reply::sse(success_chunks("Hello")),
    ])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;

    assert_eq!(warnings(&events).len(), 1, "{events:?}");
    assert_eq!(streamed_text(&events), "Hello", "{events:?}");
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn a_mid_stream_error_before_output_retries() {
    for status in [429, 500, 503] {
        let frame = json!({
            "error": { "code": status, "message": "slow down" },
            "choices": []
        });
        let server = FakeServer::start(vec![
            Reply::sse(vec![sse_frame(&frame.to_string()).into_bytes()]),
            Reply::sse(success_chunks("Hello")),
        ])
        .await;
        let client = retrying_client(&server);
        let events = collect(&client, request("hi")).await;
        let messages = warnings(&events);

        assert_eq!(messages.len(), 1, "status {status}: {events:?}");
        assert!(messages[0].contains("retry 2/5"), "{messages:?}");
        assert_eq!(
            streamed_text(&events),
            "Hello",
            "status {status}: {events:?}"
        );
        assert_eq!(server.requests().len(), 2, "status {status}");
    }
}

#[tokio::test]
async fn a_mid_stream_failure_after_partial_text_retries_without_duplicate_deltas() {
    let frame = json!({
        "error": { "code": 429, "message": "slow down" },
        "choices": []
    });
    let server = FakeServer::start(vec![
        Reply::sse(vec![
            text_chunk("He"),
            sse_frame(&frame.to_string()).into_bytes(),
        ]),
        Reply::sse(success_chunks("Hello")),
    ])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;

    assert_eq!(warnings(&events).len(), 1, "{events:?}");
    assert_eq!(
        streamed_text(&events),
        "Hello",
        "no duplicated prefix: {events:?}"
    );
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::Finished(FinishReason::Stop)))),
        "{events:?}"
    );
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn an_incomplete_stream_after_partial_text_retries_without_duplicates() {
    let server = FakeServer::start(vec![
        Reply::sse(vec![text_chunk("Hel")]),
        Reply::sse(success_chunks("Hello")),
    ])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;

    assert_eq!(warnings(&events).len(), 1, "{events:?}");
    assert_eq!(streamed_text(&events), "Hello", "{events:?}");
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn a_retried_prefix_that_diverges_fails_without_forwarding_new_text() {
    let server = FakeServer::start(vec![
        Reply::sse(vec![text_chunk("Hello")]),
        Reply::sse(success_chunks("Held")),
        Reply::sse(success_chunks("sentinel")),
    ])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;

    assert_eq!(warnings(&events).len(), 1, "{events:?}");
    assert_eq!(streamed_text(&events), "Hello", "{events:?}");
    assert!(
        matches!(events.last(), Some(Err(ProviderError::MalformedStream(message))) if message.contains("did not match")),
        "{events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::Finished(_)))),
        "a divergent retry must not complete: {events:?}"
    );
    assert_eq!(
        server.requests().len(),
        2,
        "a divergent stream is not retried again"
    );
}

#[tokio::test]
async fn mid_stream_tool_output_is_never_replayed() {
    let frame = json!({
        "error": { "code": 429, "message": "slow down" },
        "choices": []
    });
    let server = FakeServer::start(vec![
        Reply::sse(vec![
            tool_call_chunk("call-1", "read_file", "{\"path\":\"a\"}"),
            finish_chunk("tool_calls"),
            sse_frame(&frame.to_string()).into_bytes(),
        ]),
        Reply::sse(success_chunks("sentinel")),
    ])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;

    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, Ok(ProviderEvent::ToolCallComplete(_))))
            .count(),
        1,
        "{events:?}"
    );
    assert!(
        matches!(events.last(), Some(Err(ProviderError::RateLimited { .. }))),
        "{events:?}"
    );
    assert_eq!(
        server.requests().len(),
        1,
        "a delivered tool call must not replay"
    );
    assert_eq!(streamed_text(&events), "");
}

#[tokio::test]
async fn a_partial_tool_call_that_never_completed_is_retried_without_emitting_it() {
    let server = FakeServer::start(vec![
        Reply::sse(vec![tool_call_chunk("call-1", "read_file", "{\"path\":")]),
        Reply::sse(success_chunks("done")),
    ])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("go")).await;

    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::ToolCallComplete(_)))),
        "{events:?}"
    );
    assert_eq!(streamed_text(&events), "done", "{events:?}");
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn an_in_flight_budget_refusal_is_retried_but_exhausted_credits_are_not() {
    let refusal = |source: &str| {
        Reply::status(
            402,
            json!({ "error": { "message": "payment required", "metadata": { "limit_source": source } } })
                .to_string(),
        )
        .with_header("retry-after", "0")
    };

    // A concurrency budget frees up on its own, so waiting can succeed.
    let server = FakeServer::start(vec![
        refusal("openrouter_in_flight_budget"),
        Reply::sse(vec![
            text_chunk("Hello"),
            finish_chunk("stop"),
            done_chunk(),
        ]),
    ])
    .await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
    let events = collect(&client, request("hi")).await;

    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::TextDelta(text)) if text == "Hello")),
        "{events:?}"
    );
    assert_eq!(server.requests().len(), 2);

    // An exhausted balance never clears by waiting, so it is reported at once
    // with the fix the user has to make.
    let server = FakeServer::start(vec![
        refusal("openrouter_credits"),
        Reply::sse(success_chunks("sentinel")),
    ])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;
    let message = events
        .iter()
        .find_map(|event| match event {
            Err(error) if matches!(error.unclassified(), ProviderError::PaymentRequired { .. }) => {
                assert_eq!(
                    error.category(),
                    Some(dx_core::error::ProviderFailure::CreditsExhausted)
                );
                Some(error.to_string())
            }
            _ => None,
        })
        .expect("a payment refusal");

    assert!(message.contains("add credits"), "{message}");
    assert!(warnings(&events).is_empty(), "{events:?}");
    assert_eq!(streamed_text(&events), "");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_in_band_refusal_keeps_the_openrouter_metadata_category() {
    let frame = json!({
        "error": {
            "code": 402,
            "message": "payment required",
            "metadata": { "limit_source": "openrouter_credits" },
        },
        "choices": []
    });
    let server = FakeServer::start(vec![
        Reply::sse(vec![sse_frame(&frame.to_string()).into_bytes()]),
        Reply::sse(success_chunks("sentinel")),
    ])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;
    let error = events
        .iter()
        .find_map(|event| event.as_ref().err())
        .expect("a refusal");

    assert_eq!(
        error.category(),
        Some(dx_core::error::ProviderFailure::CreditsExhausted)
    );
    // An in-band frame carries only the category: the response-status wording
    // that names the limit source belongs to a rejected request.
    assert!(
        matches!(
            error.unclassified(),
            ProviderError::PaymentRequired {
                limit_source: None,
                message,
                ..
            } if message == "payment required"
        ),
        "{error:?}"
    );
    assert!(
        warnings(&events).is_empty(),
        "an in-band refusal is not retried: {events:?}"
    );
    assert_eq!(streamed_text(&events), "");
    assert_eq!(
        server.requests().len(),
        1,
        "an in-band refusal is not retried"
    );
}

#[tokio::test]
async fn a_moderation_refusal_keeps_its_category_and_not_the_flagged_input() {
    let frame = json!({
        "error": {
            "code": 403,
            "message": "the input was flagged",
            "metadata": {
                "flagged_input": "SECRET-INPUT",
                "reasons": ["harassment"],
            },
        },
        "choices": []
    });
    for reply in [
        Reply::status(403, frame.to_string()),
        Reply::sse(vec![sse_frame(&frame.to_string()).into_bytes()]),
    ] {
        let server = FakeServer::start(vec![reply, Reply::sse(success_chunks("sentinel"))]).await;
        let client = retrying_client(&server);
        let events = collect(&client, request("hi")).await;
        let error = events
            .iter()
            .find_map(|event| event.as_ref().err())
            .expect("a refusal");
        let message = error.to_string();

        assert_eq!(
            error.category(),
            Some(dx_core::error::ProviderFailure::PolicyBlocked)
        );
        assert!(message.contains("the input was flagged"), "{message}");
        assert!(
            !message.contains("SECRET-INPUT"),
            "the flagged input must never reach the user: {message}"
        );
        assert!(warnings(&events).is_empty(), "{events:?}");
        assert_eq!(
            server.requests().len(),
            1,
            "a policy refusal is not retried"
        );
    }
}

#[tokio::test]
async fn payment_metadata_never_echoes_the_bearer_in_debug() {
    let secret = "sk-SECRET-PAYMENT-CANARY";
    let server = FakeServer::start(vec![Reply::status(
        402,
        json!({"error":{"metadata":{"limit_source":secret}}}).to_string(),
    )])
    .await;
    let client = OpenRouterClient::with_base_url(server.base_url(), secret).unwrap();
    let events = collect(&client, request("hi")).await;
    let error = events
        .iter()
        .find_map(|event| event.as_ref().err())
        .expect("payment error");
    assert!(!format!("{error:?}").contains(secret));
}

#[tokio::test]
async fn a_payment_refusal_without_a_limit_source_is_still_actionable() {
    let server = FakeServer::start(vec![
        Reply::status(
            402,
            json!({ "error": { "message": "payment required" } }).to_string(),
        ),
        Reply::sse(success_chunks("sentinel")),
    ])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;
    let error = events
        .iter()
        .find_map(|event| event.as_ref().err())
        .expect("a refusal");

    assert!(matches!(
        error.unclassified(),
        ProviderError::PaymentRequired {
            limit_source: None,
            ..
        }
    ));
    assert!(error.to_string().contains("payment required"), "{error}");
    assert!(warnings(&events).is_empty(), "{events:?}");
    assert_eq!(
        server.requests().len(),
        1,
        "a payment refusal without a hook is not retried"
    );
}

#[tokio::test]
async fn retryable_5xx_responses_retry_with_a_header_and_with_backoff() {
    for status in [500, 502, 503, 504, 529] {
        for header in [Some("0"), None] {
            let mut reply = Reply::status(status, "{\"error\":\"busy\"}");
            if let Some(header) = header {
                reply = reply.with_header("retry-after", header);
            }
            let server = FakeServer::start(vec![reply, Reply::sse(success_chunks("Hello"))]).await;
            let client = retrying_client(&server);
            let events = collect(&client, request("hi")).await;

            assert_eq!(
                warnings(&events).len(),
                1,
                "status {status} header {header:?}: {events:?}"
            );
            assert_eq!(
                streamed_text(&events),
                "Hello",
                "status {status} header {header:?}: {events:?}"
            );
            assert_eq!(
                server.requests().len(),
                2,
                "status {status} header {header:?}"
            );
        }
    }
}

#[tokio::test]
async fn five_rate_limits_exhaust_the_budget_without_a_sixth_request() {
    let mut replies =
        vec![Reply::status(429, "{\"error\":\"slow down\"}").with_header("retry-after", "0"); 5];
    replies.push(Reply::sse(success_chunks("sentinel")));
    let server = FakeServer::start(replies).await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;
    let messages = warnings(&events);

    assert_eq!(messages.len(), 4, "{events:?}");
    for (index, message) in messages.iter().enumerate() {
        let expected = format!("retry {}/5", index + 2);
        assert!(message.contains(&expected), "{message}");
    }
    assert!(
        matches!(events.last(), Some(Err(ProviderError::RateLimited { .. }))),
        "{events:?}"
    );
    assert_eq!(streamed_text(&events), "");
    assert_eq!(server.requests().len(), 5, "no sixth attempt");
}

#[tokio::test]
async fn non_retryable_statuses_are_not_retried_even_with_a_sentinel_queued() {
    type Case = (u16, fn(&ProviderError) -> bool);

    let cases: Vec<Case> = vec![
        (400, |error| {
            matches!(error, ProviderError::Upstream { status: 400, .. })
        }),
        (401, |error| matches!(error, ProviderError::Auth(_))),
        (403, |error| matches!(error, ProviderError::Auth(_))),
        (404, |error| {
            matches!(error, ProviderError::UnsupportedModel(_))
        }),
        (408, |error| {
            matches!(error, ProviderError::Upstream { status: 408, .. })
        }),
        (501, |error| {
            matches!(error, ProviderError::Upstream { status: 501, .. })
        }),
    ];

    for (status, expected) in cases {
        let server = FakeServer::start(vec![
            Reply::status(status, "{\"error\":\"no\"}"),
            Reply::sse(success_chunks("sentinel")),
        ])
        .await;
        let client = retrying_client(&server);
        let events = collect(&client, request("hi")).await;

        assert!(
            events
                .iter()
                .any(|event| matches!(event, Err(error) if expected(error))),
            "status {status}: {events:?}"
        );
        assert!(warnings(&events).is_empty(), "status {status}: {events:?}");
        assert_eq!(streamed_text(&events), "", "status {status}");
        assert_eq!(server.requests().len(), 1, "status {status}");
    }
}

#[tokio::test]
async fn structured_quota_and_policy_429s_are_not_retried() {
    let cases = [
        (
            "insufficient_quota",
            dx_core::error::ProviderFailure::QuotaExhausted,
        ),
        (
            "subscription_sharing_usage_limit_exceeded",
            dx_core::error::ProviderFailure::QuotaExhausted,
        ),
        (
            "content_policy_violation",
            dx_core::error::ProviderFailure::PolicyBlocked,
        ),
    ];

    for (code, category) in cases {
        let body = json!({ "error": { "code": code, "message": "no" } }).to_string();
        let server = FakeServer::start(vec![
            Reply::status(429, body).with_header("retry-after", "0"),
            Reply::sse(success_chunks("sentinel")),
        ])
        .await;
        let client = retrying_client(&server);
        let events = collect(&client, request("hi")).await;
        let error = events
            .iter()
            .find_map(|event| event.as_ref().err())
            .expect("an error");

        assert_eq!(error.category(), Some(category), "{code}: {events:?}");
        assert!(warnings(&events).is_empty(), "{code}: {events:?}");
        assert_eq!(streamed_text(&events), "", "{code}");
        assert_eq!(server.requests().len(), 1, "{code}");
    }
}

#[tokio::test]
async fn a_mid_stream_stall_after_partial_text_retries_without_duplicates() {
    let server = FakeServer::start(vec![
        Reply::sse(success_chunks("Hello")).with_delay(Duration::from_secs(1)),
        Reply::sse(success_chunks("Hello")),
    ])
    .await;
    let client = retrying_client(&server).with_stream_idle_timeout(Duration::from_millis(150));
    let events = collect(&client, request("hi")).await;
    let messages = warnings(&events);

    assert_eq!(messages.len(), 1, "{events:?}");
    assert!(messages[0].contains("stream failed"), "{messages:?}");
    assert_eq!(streamed_text(&events), "Hello", "{events:?}");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::Finished(FinishReason::Stop)))),
        "{events:?}"
    );
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn a_reset_mid_stream_retries_without_duplicating_delivered_text() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind reset server");
    let address = listener.local_addr().expect("address");
    let connections = std::sync::Arc::new(AtomicUsize::new(0));
    let counted = std::sync::Arc::clone(&connections);

    let server = tokio::spawn(async move {
        for index in 0..2 {
            let (mut socket, _) = listener.accept().await.expect("accept");
            counted.fetch_add(1, Ordering::SeqCst);
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let read = socket.read(&mut chunk).await.expect("read request");
                if read == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..read]);
            }
            if index == 0 {
                // Advertise a body far larger than what is sent, then close:
                // the client sees a mid-stream body read error after the
                // partial delta was already delivered.
                socket
                    .write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                          Cache-Control: no-cache\r\nContent-Length: 4096\r\n\r\n",
                    )
                    .await
                    .expect("write headers");
                socket
                    .write_all(&text_chunk("Hel"))
                    .await
                    .expect("write chunk");
                socket.flush().await.expect("flush");
            } else {
                let mut payload = Vec::new();
                for chunk in success_chunks("Hello") {
                    payload.extend_from_slice(&chunk);
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                     Cache-Control: no-cache\r\nContent-Length: {}\r\n\r\n",
                    payload.len()
                );
                socket
                    .write_all(head.as_bytes())
                    .await
                    .expect("write headers");
                socket.write_all(&payload).await.expect("write success");
                socket.flush().await.expect("flush");
            }
        }
    });

    let client = OpenRouterClient::with_base_url(format!("http://{address}"), "key")
        .expect("client")
        .with_retry_policy(instant_retry());
    let events = collect(&client, request("hi")).await;

    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server finished")
        .expect("server task");
    assert_eq!(connections.load(Ordering::SeqCst), 2);
    assert_eq!(warnings(&events).len(), 1, "{events:?}");
    assert_eq!(streamed_text(&events), "Hello", "{events:?}");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::Finished(FinishReason::Stop)))),
        "{events:?}"
    );
}

#[tokio::test]
async fn dropping_the_stream_during_a_retry_wait_stops_the_pump() {
    let server = FakeServer::start(vec![
        Reply::status(429, "{\"error\":\"slow down\"}").with_header("retry-after", "120"),
        Reply::sse(vec![text_chunk("late"), finish_chunk("stop"), done_chunk()]),
    ])
    .await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
    let mut stream = client.stream(request("hi"));

    // The first item is the retry notice; the pump is then sleeping out the
    // 120-second wait that the consumer no longer wants.
    let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("the retry notice arrives without waiting")
        .expect("an event");

    assert!(
        matches!(&first, Ok(ProviderEvent::Warning(message)) if message.contains("retry 2/5") && message.contains("in 120s")),
        "{first:?}"
    );

    drop(stream);
    tokio::time::sleep(Duration::from_millis(300)).await;

    assert_eq!(
        server.requests().len(),
        1,
        "an abandoned turn must not re-send the request"
    );
}

#[tokio::test]
async fn upstream_failures_are_bounded() {
    let body = format!("<html>{}</html>", "x".repeat(10_000));
    let server = FakeServer::start(vec![Reply::status(500, body)]).await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
    let mut prompt = request("hi");
    prompt.automatic_retries = false;
    let events = collect(&client, prompt).await;

    let message = events
        .iter()
        .find_map(|event| match event {
            Err(ProviderError::Upstream {
                status, message, ..
            }) => Some((*status, message.clone())),
            _ => None,
        })
        .expect("upstream error");

    assert_eq!(message.0, 500);
    assert!(message.1.chars().count() <= 513);
}

#[tokio::test]
async fn a_missing_attachment_is_reported_without_panicking() {
    let server = FakeServer::start(Vec::new()).await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let mut request = request("describe this image");

    std::sync::Arc::make_mut(&mut request.messages).push(dx_core::Message::user_with_images(
        Some("attachment".to_owned()),
        vec![dx_core::content::ImageInput::new(
            "image/png",
            std::path::PathBuf::from("/definitely/not/a/real-dx-image.png"),
            1,
            1,
            8,
        )],
    ));

    let events = collect(&client, request).await;
    let error = events
        .iter()
        .find_map(|event| match event {
            Err(error) => Some(error.to_string()),
            Ok(_) => None,
        })
        .expect("provider error");

    assert!(error.contains("missing or unreadable"), "{error}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_changed_attachment_is_rejected_before_the_request() {
    let path =
        std::env::temp_dir().join(format!("dx-changed-attachment-{}.png", std::process::id()));

    std::fs::write(&path, b"pixels").unwrap();

    let server = FakeServer::start(Vec::new()).await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "test-key").expect("client");
    let mut request = request("describe this image");

    std::sync::Arc::make_mut(&mut request.messages).push(dx_core::Message::user_with_images(
        Some("attachment".to_owned()),
        vec![dx_core::content::ImageInput::new(
            "image/png",
            path.clone(),
            1,
            1,
            6,
        )],
    ));

    std::fs::write(&path, b"expanded").unwrap();

    let events = collect(&client, request).await;
    let _ = std::fs::remove_file(&path);
    let error = events
        .iter()
        .find_map(|event| match event {
            Err(error) => Some(error.to_string()),
            Ok(_) => None,
        })
        .expect("provider error");

    assert!(error.contains("changed size"), "{error}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn missing_credentials_are_distinct_from_network_failures() {
    let server = FakeServer::start(Vec::new()).await;
    let client = OpenRouterClient::unauthenticated(server.base_url()).expect("client");
    let events = collect(&client, request("hi")).await;

    assert!(
        matches!(events.as_slice(), [Err(ProviderError::MissingCredentials)]),
        "{events:?}"
    );
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn model_discovery_reads_the_advertised_reasoning_efforts() {
    // Shapes taken from the live OpenRouter catalog: a model that lists its
    // efforts, a mandatory one that omits `none`, and one with the flag only.
    let body = json!({
        "data": [
            { "id": "vendor/sol", "supported_parameters": ["reasoning"],
              "reasoning": { "mandatory": true, "default_enabled": true,
                             "supported_efforts": ["max", "xhigh", "high", "medium", "low"],
                             "default_effort": "medium" } },
            { "id": "vendor/flexible", "supported_parameters": ["reasoning"],
              "reasoning": { "mandatory": false, "default_enabled": true,
                             "supported_efforts": ["high", "low", "none"] } },
            { "id": "vendor/flag-only", "supported_parameters": ["reasoning"] }
        ]
    });

    let server = FakeServer::start(vec![Reply::json(body.to_string())]).await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
    let models = client.list_models().await.expect("model list");
    let levels = |index: usize| models[index].reasoning.as_ref().map(|p| p.levels());

    assert_eq!(
        levels(0),
        Some(vec![
            ReasoningEffort::Default,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
            ReasoningEffort::XHigh,
            ReasoningEffort::Max,
        ])
    );
    assert_eq!(
        levels(1),
        Some(vec![
            ReasoningEffort::Default,
            ReasoningEffort::Off,
            ReasoningEffort::Low,
            ReasoningEffort::High,
        ])
    );
    // Without a list, the flag still decides between default/off and through high.
    assert_eq!(levels(2), None);
    assert_eq!(models[2].supports_reasoning, Some(true));
}

#[tokio::test]
async fn model_discovery_tolerates_missing_metadata() {
    let body = json!({
        "data": [
            { "id": "vendor/model-a", "name": "Model A", "context_length": 128000,
              "supported_parameters": ["tools", "reasoning", "parallel_tool_calls"],
              "pricing": { "prompt": "0.000001", "completion": 0.000002 } },
            { "id": "vendor/model-b" },
            { "id": "vendor/model-c", "supported_parameters": ["tools"] }
        ]
    });

    let server = FakeServer::start(vec![Reply::json(body.to_string())]).await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
    let models = client.list_models().await.expect("model list");

    assert_eq!(models.len(), 3);
    assert_eq!(models[0].id, "vendor/model-a");
    assert_eq!(models[0].context_length, Some(128_000));
    assert_eq!(models[0].supports_reasoning, Some(true));
    assert_eq!(models[0].supports_parallel_tool_calls, Some(true));
    assert_eq!(models[0].prompt_price.as_deref(), Some("0.000001"));
    assert_eq!(models[1].id, "vendor/model-b");
    assert!(models[1].context_length.is_none());
    assert_eq!(models[1].supports_reasoning, None);
    assert_eq!(models[1].supports_parallel_tool_calls, None);
    assert_eq!(models[2].supports_reasoning, Some(false));
    assert_eq!(models[2].supports_parallel_tool_calls, Some(false));

    let recorded = server.requests();

    assert_eq!(recorded[0].path, "/models");
}

#[tokio::test]
async fn an_oversized_model_catalogue_is_rejected_before_parsing() {
    let oversized = "x".repeat(4 * 1024 * 1024 + 1);
    let body = format!("{{\"data\":[{{\"id\":\"{oversized}\"}}]}}");
    let server = FakeServer::start(vec![Reply::json(body)]).await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
    let error = client.list_models().await.expect_err("oversized catalogue");

    assert!(
        matches!(error, ProviderError::MalformedStream(_)),
        "{error}"
    );
    assert!(error.to_string().contains("larger than"), "{error}");
}

#[tokio::test]
async fn error_bodies_are_read_only_to_the_cap() {
    let body = format!("{}{}", " ".repeat(64 * 1024), "AFTER-CAP");
    let server = FakeServer::start(vec![Reply::status(500, body)]).await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
    let mut prompt = request("hi");
    prompt.automatic_retries = false;
    let events = collect(&client, prompt).await;

    let message = events
        .iter()
        .find_map(|event| match event {
            Err(ProviderError::Upstream {
                status, message, ..
            }) => Some((*status, message.clone())),
            _ => None,
        })
        .expect("upstream error");

    assert_eq!(message.0, 500);
    assert!(
        !message.1.contains("AFTER-CAP"),
        "the error body was read past the cap: {}",
        message.1
    );
    assert!(message.1.contains("no error detail"), "{}", message.1);
}

#[tokio::test]
async fn the_system_prompt_is_sent_as_the_first_message() {
    let server =
        FakeServer::start(vec![Reply::sse(vec![finish_chunk("stop"), done_chunk()])]).await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
    let _ = collect(&client, request("hi")).await;

    let body = server.requests()[0].body.clone();

    assert_eq!(body["messages"][0]["role"], json!("system"));
    assert_eq!(body["messages"][0]["content"], json!("be helpful"));
    assert_eq!(body["messages"][1]["role"], json!("user"));
    assert_eq!(body["messages"][1]["content"], json!("hi"));
}

#[tokio::test]
async fn an_empty_system_prompt_is_not_sent() {
    let server =
        FakeServer::start(vec![Reply::sse(vec![finish_chunk("stop"), done_chunk()])]).await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
    let mut prompt = request("hi");

    prompt.system.clear();

    let _ = collect(&client, prompt).await;

    let body = server.requests()[0].body.clone();

    assert_eq!(body["messages"][0]["role"], json!("user"));
}

#[tokio::test]
async fn dropping_a_stalled_stream_closes_the_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("bind stalled server");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = Vec::new();
        let mut chunk = [0_u8; 1024];

        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut chunk).await.expect("read request");

            assert!(read > 0, "client closed before sending a request");
            request.extend_from_slice(&chunk[..read]);
        }

        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                  Cache-Control: no-cache\r\n\r\n",
            )
            .await
            .expect("write headers");
        socket
            .write_all(&text_chunk("first"))
            .await
            .expect("write chunk");
        socket.flush().await.expect("flush");

        let closed = tokio::time::timeout(Duration::from_secs(2), socket.read(&mut chunk)).await;

        assert!(
            matches!(closed, Ok(Ok(0))),
            "the abandoned HTTP connection stayed open: {closed:?}"
        );
    });

    let client =
        OpenRouterClient::with_base_url(format!("http://{address}"), "key").expect("client");
    let mut stream = client.stream(request("hi"));
    let first = stream.next().await.expect("first event").expect("text");

    assert!(matches!(first, ProviderEvent::TextDelta(_)));

    drop(stream);
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server observed the close")
        .expect("server task");
}

fn tool_call_chunk(id: &str, name: &str, arguments: &str) -> Vec<u8> {
    let value = json!({
        "choices": [{ "index": 0, "delta": { "tool_calls": [{
            "index": 0,
            "id": id,
            "function": { "name": name, "arguments": arguments }
        }] } }]
    });

    sse_frame(&value.to_string()).into_bytes()
}

async fn batch_events(chunks: Vec<Vec<u8>>) -> Vec<Result<ProviderEvent, ProviderError>> {
    let server = FakeServer::start(vec![Reply::sse(chunks)]).await;
    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
    let mut prompt = request("go");
    // These tests exercise stream assembly, not the retry loop.
    prompt.automatic_retries = false;

    collect(&client, prompt).await
}

#[tokio::test]
async fn tool_batch_valid_json_eof_without_finish_is_rejected() {
    let events = batch_events(vec![tool_call_chunk(
        "call-1",
        "read_file",
        "{\"path\":\"a.txt\"}",
    )])
    .await;

    assert!(
        events
            .iter()
            .any(|event| matches!(event, Err(ProviderError::IncompleteStream(_)))),
        "events: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::ToolCallComplete(_)))),
        "an incomplete batch must not emit calls: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::Finished(_)))),
        "an incomplete batch must not report completion: {events:?}"
    );
}

#[tokio::test]
async fn tool_batch_done_without_a_finish_reason_is_rejected() {
    let events = batch_events(vec![
        tool_call_chunk("call-1", "read_file", "{\"path\":\"a.txt\"}"),
        done_chunk(),
    ])
    .await;

    assert!(
        events.iter().any(|event| event.is_err()),
        "events: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::ToolCallComplete(_)))),
        "an unterminated batch must not emit calls: {events:?}"
    );
}

#[tokio::test]
async fn tool_batch_with_a_length_finish_is_rejected() {
    let events = batch_events(vec![
        tool_call_chunk("call-1", "read_file", "{\"path\":\"a.txt\"}"),
        finish_chunk("length"),
        done_chunk(),
    ])
    .await;

    assert!(
        events.iter().any(|event| event.is_err()),
        "events: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::ToolCallComplete(_)))),
        "a length-limited batch must not emit calls: {events:?}"
    );
}

#[tokio::test]
async fn tool_batch_with_a_stop_finish_is_rejected() {
    let events = batch_events(vec![
        tool_call_chunk("call-1", "read_file", "{\"path\":\"a.txt\"}"),
        finish_chunk("stop"),
        done_chunk(),
    ])
    .await;

    assert!(
        events.iter().any(|event| event.is_err()),
        "events: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::ToolCallComplete(_)))),
        "a stopped batch must not emit calls: {events:?}"
    );
}

#[tokio::test]
async fn tool_batch_with_a_tool_calls_finish_is_accepted() {
    let events = batch_events(vec![
        tool_call_chunk("call-1", "read_file", "{\"path\":\"a.txt\"}"),
        finish_chunk("tool_calls"),
        done_chunk(),
    ])
    .await;

    let calls = events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::ToolCallComplete(call)) => Some(call.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id.as_str(), "call-1");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::Finished(FinishReason::ToolCalls)))),
        "events: {events:?}"
    );
}

#[tokio::test]
async fn text_only_length_is_still_reported_as_length() {
    let events = batch_events(vec![
        text_chunk("partial"),
        finish_chunk("length"),
        done_chunk(),
    ])
    .await;

    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::Finished(FinishReason::Length)))),
        "events: {events:?}"
    );
}

#[tokio::test]
async fn parallel_tool_calls_keep_their_index_order() {
    let fragments = [
        json!({
            "choices": [{ "index": 0, "delta": { "tool_calls": [
                { "index": 0, "id": "call-a", "function": { "name": "read_file", "arguments": "{\"path\":\"a\"}" } },
                { "index": 1, "id": "call-b", "function": { "name": "read_file", "arguments": "{\"path\":\"b\"}" } }
            ] } }]
        }),
        json!({ "choices": [{ "index": 0, "delta": {}, "finish_reason": "tool_calls" }] }),
    ];

    let server = FakeServer::start(vec![Reply::sse(vec![
        sse_frame(&fragments[0].to_string()).into_bytes(),
        sse_frame(&fragments[1].to_string()).into_bytes(),
        done_chunk(),
    ])])
    .await;

    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
    let mut prompt = request("go");
    prompt.tools = vec![read_tool()];
    prompt.supports_parallel_tool_calls = Some(true);
    let events = collect(&client, prompt).await;

    let names = events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::ToolCallComplete(call)) => Some(call.id.as_str().to_owned()),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(names, vec!["call-a".to_owned(), "call-b".to_owned()]);

    let body: Value = server.requests()[0].body.clone();

    assert_eq!(body["messages"][1]["content"], json!("go"));
    assert_eq!(body["parallel_tool_calls"], json!(true));
}

#[tokio::test]
async fn parallel_tool_calls_is_omitted_without_tools_or_confirmed_support() {
    let cases = [
        ("unsupported", true, Some(false)),
        ("unknown", true, None),
        ("no tools", false, Some(true)),
    ];

    for (name, with_tools, support) in cases {
        let server =
            FakeServer::start(vec![Reply::sse(vec![finish_chunk("stop"), done_chunk()])]).await;
        let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");
        let mut prompt = request("hi");

        if with_tools {
            prompt.tools = vec![read_tool()];
        }

        prompt.supports_parallel_tool_calls = support;
        let _ = collect(&client, prompt).await;

        let body: Value = server.requests()[0].body.clone();

        assert!(body.get("parallel_tool_calls").is_none(), "{name}: {body}");
    }
}

/// A provider that accepts the request and then sends nothing must fail instead
/// of holding the turn open forever.
#[tokio::test]
async fn a_stalled_stream_fails_with_a_transport_error() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Instant;

    // Accept the connection and keep it open without writing a single byte: the
    // response headers never arrive.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stall server");
    let addr = listener.local_addr().expect("stall server address");
    let accepts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&accepts);

    tokio::spawn(async move {
        let mut held = Vec::new();

        while let Ok((stream, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            held.push(stream);
        }
    });

    let client = OpenRouterClient::with_base_url(format!("http://{addr}"), "key")
        .expect("client")
        .with_stream_idle_timeout(Duration::from_millis(150));

    let started = Instant::now();
    let events = collect(&client, request("hello")).await;

    assert!(
        started.elapsed() < Duration::from_secs(10),
        "the stalled stream took {:?} to fail",
        started.elapsed()
    );
    assert!(
        matches!(events.last(), Some(Err(ProviderError::Transport(message))) if message.contains("sent nothing")),
        "{events:?}"
    );
    assert_eq!(
        accepts.load(Ordering::SeqCst),
        1,
        "a pre-stream stall is not retried"
    );
}

/// A connection cut mid tool-call frame fails without emitting the partial
/// call or retrying the request.
#[tokio::test]
async fn a_stream_cut_mid_tool_call_frame_never_emits_a_call_or_retries() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = Arc::clone(&accepted);
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        count.fetch_add(1, Ordering::SeqCst);
        let mut request = Vec::new();
        let mut chunk = [0_u8; 1024];

        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut chunk).await.expect("read request");

            assert!(read > 0, "client closed before sending a request");
            request.extend_from_slice(&chunk[..read]);
        }

        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                  Cache-Control: no-cache\r\n\r\n",
            )
            .await
            .expect("write headers");
        // A tool-call frame cut before its newline and closing JSON.
        socket
            .write_all(
                b"data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\
                  \"id\":\"call-cut\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":",
            )
            .await
            .expect("write partial frame");
        socket.flush().await.expect("flush");
    });

    let client =
        OpenRouterClient::with_base_url(format!("http://{address}"), "key").expect("client");
    let events = tokio::time::timeout(Duration::from_secs(5), collect(&client, request("go")))
        .await
        .expect("the cut stream must end");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server task")
        .expect("server task");

    assert_eq!(
        accepted.load(Ordering::SeqCst),
        1,
        "a mid-stream cut is never retried"
    );
    assert!(
        events.iter().any(|event| event.is_err()),
        "the cut stream must report an error: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::ToolCallComplete(_)))),
        "a partial tool call must not be emitted: {events:?}"
    );
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::Finished(_)))),
        "an incomplete stream must not report completion: {events:?}"
    );
}

/// OpenRouter attributes traffic by these headers. Losing them silently removes
/// dx from the rankings it is meant to appear in, so both requests assert
/// them explicitly.
#[tokio::test]
async fn every_request_carries_the_openrouter_attribution_headers() {
    let models = json!({ "data": [{ "id": "vendor/model" }] }).to_string();
    let server = FakeServer::start(vec![
        Reply::json(models),
        Reply::sse(vec![finish_chunk("stop"), done_chunk()]),
    ])
    .await;

    let client = OpenRouterClient::with_base_url(server.base_url(), "key").expect("client");

    client.list_models().await.expect("catalog");
    let _ = collect(&client, request("hi")).await;

    let recorded = server.requests();

    assert_eq!(recorded.len(), 2, "{recorded:?}");

    for record in &recorded {
        let user_agent = record.header("user-agent").unwrap_or_default();

        assert!(
            user_agent.starts_with("dx/"),
            "{} sent user-agent {user_agent}",
            record.path
        );
        assert_eq!(
            record.header("http-referer"),
            Some("https://github.com/deathlesz/dioxide"),
            "{}",
            record.path
        );
        assert_eq!(record.header("x-openrouter-title"), Some("dx"));
        assert_eq!(record.header("x-openrouter-categories"), Some("cli-agent"));
    }
}
