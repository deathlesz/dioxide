use std::time::Duration;

use dx_core::error::{ProviderError, ProviderFailure};
use dx_core::message::Conversation;
use dx_core::provider::{FinishReason, Provider, ProviderEvent, ProviderRequest, ReasoningEffort};
use dx_litellm::{DEFAULT_BASE_URL, LiteLlmClient, PROVIDER_ID};
use dx_openai::retry::RetryPolicy;
use dx_openai::test_support::{FakeServer, Reply, sse_frame};
use futures_util::StreamExt;
use serde_json::{Value, json};

fn request(prompt: &str) -> ProviderRequest {
    let mut conversation = Conversation::new();

    conversation.push_user_text(prompt);

    ProviderRequest {
        model: "gpt-4o".to_owned(),
        system: "be helpful".to_owned(),
        messages: conversation.messages().to_vec().into(),
        tools: Vec::new(),
        supports_parallel_tool_calls: None,
        max_output_tokens: None,
        reasoning: ReasoningEffort::Default,
        reasoning_value: None,
        session_id: Some("ses_conversation".to_owned()),
        cache_policy: dx_core::CachePolicy::Default,
        measurement: None,
        automatic_retries: true,
    }
}

fn text_chunk(text: &str) -> Vec<u8> {
    let value = json!({
        "id": "chatcmpl-1",
        "choices": [{ "index": 0, "delta": { "content": text } }]
    });

    sse_frame(&value.to_string()).into_bytes()
}

fn finish_chunk(reason: &str) -> Vec<u8> {
    let value = json!({
        "id": "chatcmpl-1",
        "choices": [{ "index": 0, "delta": {}, "finish_reason": reason }]
    });

    sse_frame(&value.to_string()).into_bytes()
}

fn usage_chunk(usage: Value) -> Vec<u8> {
    sse_frame(&json!({ "choices": [], "usage": usage }).to_string()).into_bytes()
}

fn done_chunk() -> Vec<u8> {
    sse_frame("[DONE]").into_bytes()
}

fn instant_retry() -> RetryPolicy {
    RetryPolicy {
        base_backoff: Duration::ZERO,
        max_backoff: Duration::ZERO,
        ..RetryPolicy::default()
    }
}

fn retrying_client(server: &FakeServer) -> LiteLlmClient {
    LiteLlmClient::with_base_url(server.base_url(), "sk-litellm-test")
        .expect("client")
        .with_retry_policy(instant_retry())
}

async fn collect(
    client: &LiteLlmClient,
    request: ProviderRequest,
) -> Vec<Result<ProviderEvent, ProviderError>> {
    client.stream(request).collect().await
}

fn text_of(events: &[Result<ProviderEvent, ProviderError>]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::TextDelta(text)) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn failure(events: &[Result<ProviderEvent, ProviderError>]) -> &ProviderError {
    match events.last() {
        Some(Err(error)) => error,
        other => panic!("expected a terminal error, got {other:?}"),
    }
}

#[tokio::test]
async fn float_token_limits_and_odd_metadata_do_not_fail_the_catalog() {
    // A real LiteLLM gateway serializes token limits as JSON floats and sends
    // fields like `supports_vision` as strings; none of that may drop the whole
    // catalog.
    let body = json!({
        "data": [
            {
                "model_group": "deepseek-chat",
                "mode": "chat",
                "supports_vision": false,
                "max_input_tokens": 1000000.0,
                "max_output_tokens": 65536.0
            },
            {
                "model_group": "vision-model",
                "mode": "chat",
                "supports_vision": "true",
                "max_input_tokens": "262144",
                "max_output_tokens": null
            }
        ]
    });
    let server = FakeServer::start(vec![Reply::json(body.to_string())]).await;
    let client =
        LiteLlmClient::with_base_url(server.base_url(), "sk-litellm-test").expect("client");

    let models = client.list_models().await.expect("catalog");

    assert_eq!(
        models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["deepseek-chat", "vision-model"]
    );
    assert_eq!(models[0].context_length, Some(1_000_000));
    assert_eq!(models[0].max_output_tokens, Some(65_536));
    assert_eq!(models[1].context_length, Some(262_144));
    assert_eq!(models[1].max_output_tokens, None);
    assert_eq!(models[1].supports_images, Some(true));
}

#[tokio::test]
async fn the_catalog_maps_model_group_info_fields() {
    let body = json!({
        "data": [
            {
                "model_group": "gpt-4o",
                "mode": "chat",
                "supports_vision": true,
                "max_input_tokens": 128_000,
                "max_output_tokens": 16_384,
                "supported_reasoning_efforts": ["none", "low", "high"],
                "input_cost_per_token": 0.0000025,
                "output_cost_per_token": "0.00001"
            },
            { "model_group": "text-embedding-3", "mode": "embedding" },
            { "model_group": "claude-sonnet", "mode": "chat" }
        ]
    });
    let server = FakeServer::start(vec![Reply::json(body.to_string())]).await;
    let client =
        LiteLlmClient::with_base_url(server.base_url(), "sk-litellm-test").expect("client");

    let models = client.list_models().await.expect("catalog");

    assert_eq!(
        models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["gpt-4o", "claude-sonnet"]
    );

    let gpt = &models[0];

    assert_eq!(gpt.provider, None);
    assert_eq!(gpt.name, None);
    assert_eq!(gpt.context_length, Some(128_000));
    assert_eq!(gpt.max_output_tokens, Some(16_384));
    assert_eq!(gpt.supports_images, Some(true));
    assert_eq!(gpt.supports_reasoning, Some(true));
    assert_eq!(gpt.prompt_price.as_deref(), Some("2.5e-6"));
    assert_eq!(gpt.completion_price.as_deref(), Some("0.00001"));
    assert!(
        gpt.reasoning
            .as_ref()
            .is_some_and(|profile| profile.supports(ReasoningEffort::High)
                && profile.supports(ReasoningEffort::Off))
    );

    let claude = &models[1];

    assert_eq!(claude.supports_images, None);
    assert_eq!(claude.supports_reasoning, None);
    assert_eq!(claude.reasoning, None);
    assert_eq!(claude.prompt_price, None);

    let requests = server.requests();

    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/model_group/info");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer sk-litellm-test")
    );
    assert!(
        requests[0]
            .header("user-agent")
            .is_some_and(|value| value.starts_with("dx/"))
    );
}

#[tokio::test]
async fn a_plain_array_catalog_and_a_prefixed_gateway_url_build_the_root_paths() {
    let server = FakeServer::start(vec![
        Reply::json(r#"[{"model_group":"local-model","mode":"chat"}]"#.to_owned()),
        Reply::sse(vec![text_chunk("ok"), finish_chunk("stop"), done_chunk()]),
    ])
    .await;
    let gateway = format!("{}/proxy/v1", server.base_url());
    let client = LiteLlmClient::with_base_url(&gateway, "sk-litellm-test").expect("client");

    assert_eq!(client.base_url(), format!("{}/proxy/v1", server.base_url()));

    let models = client.list_models().await.expect("catalog");

    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "local-model");
    assert_eq!(server.requests()[0].path, "/proxy/model_group/info");

    let events = collect(&client, request("hi")).await;

    assert_eq!(text_of(&events), "ok");
    assert_eq!(server.requests()[1].path, "/proxy/v1/chat/completions");
}

#[tokio::test]
async fn the_bare_root_and_host_port_shorthand_are_accepted() {
    let server = FakeServer::start(vec![
        Reply::json(r#"{"data":[{"model_group":"m"}]}"#),
        Reply::json(r#"{"data":[{"model_group":"m"}]}"#),
    ])
    .await;
    let shorthand = server.base_url().replace("http://", "");

    let bare = LiteLlmClient::with_base_url(server.base_url(), "k").expect("bare root");
    let short = LiteLlmClient::with_base_url(&shorthand, "k").expect("host:port");

    assert_eq!(bare.base_url(), format!("{}/v1", server.base_url()));
    assert_eq!(short.base_url(), format!("{}/v1", server.base_url()));
    assert_eq!(bare.list_models().await.expect("bare catalog").len(), 1);
    assert_eq!(short.list_models().await.expect("short catalog").len(), 1);

    let requests = server.requests();

    assert_eq!(requests[0].path, "/model_group/info");
    assert_eq!(requests[1].path, "/model_group/info");
}

#[tokio::test]
async fn a_rejected_gateway_url_fails_the_client_build() {
    let error = LiteLlmClient::with_base_url("ftp://gateway.example.com", "k")
        .expect_err("unsupported scheme");
    let message = error.to_string();

    assert!(message.contains("LiteLLM URL"), "{message}");
    assert!(message.contains("http"), "{message}");

    let with_secret = LiteLlmClient::with_base_url("http://user:sk-secret@localhost:4000", "k")
        .expect_err("userinfo rejected");

    assert!(
        !with_secret.to_string().contains("sk-secret"),
        "{with_secret}"
    );
}

#[tokio::test]
async fn a_404_model_group_info_falls_back_to_the_openai_model_list() {
    let gap = "RAW-MODEL-GROUP-404-BODY";
    let server = FakeServer::start(vec![
        Reply::status(404, format!(r#"{{"error":"{gap}"}}"#)),
        Reply::json(r#"{"object":"list","data":[{"id":"gpt-4o"},{"id":"claude-sonnet"}]}"#),
    ])
    .await;
    let client =
        LiteLlmClient::with_base_url(server.base_url(), "sk-litellm-test").expect("client");

    let models = client.list_models().await.expect("fallback catalog");

    assert_eq!(
        models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        ["gpt-4o", "claude-sonnet"]
    );
    assert!(models.iter().all(|model| model.provider.is_none()
        && model.context_length.is_none()
        && model.prompt_price.is_none()));

    let requests = server.requests();

    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].path, "/model_group/info");
    assert_eq!(requests[1].method, "GET");
    assert_eq!(requests[1].path, "/v1/models");
    assert_eq!(
        requests[1].authorization.as_deref(),
        Some("Bearer sk-litellm-test")
    );
    assert!(
        requests[1]
            .header("user-agent")
            .is_some_and(|value| value.starts_with("dx/"))
    );
}

#[tokio::test]
async fn a_403_model_group_info_is_reported_without_falling_back() {
    let canary = "RAW-CATALOG-BODY-CANARY";
    let server = FakeServer::start(vec![Reply::status(
        403,
        format!(r#"{{"error":{{"message":"{canary}"}}}}"#),
    )])
    .await;
    let client =
        LiteLlmClient::with_base_url(server.base_url(), "sk-litellm-test").expect("client");

    let error = client.list_models().await.expect_err("forbidden catalog");
    let message = error.to_string();

    assert!(
        matches!(error.unclassified(), ProviderError::Auth(_)),
        "{error:?}"
    );
    assert!(message.contains("LiteLLM"), "{message}");
    assert!(message.contains("model catalog"), "{message}");
    assert!(message.contains("/login litellm"), "{message}");
    assert!(!message.contains(canary), "{message}");

    let requests = server.requests();

    assert_eq!(requests.len(), 1, "a 403 must not fall back");
    assert_eq!(requests[0].path, "/model_group/info");
}

#[tokio::test]
async fn a_401_model_group_info_names_both_login_commands() {
    let server = FakeServer::start(vec![Reply::status(401, r#"{"error":"bad key"}"#)]).await;
    let client =
        LiteLlmClient::with_base_url(server.base_url(), "sk-litellm-test").expect("client");

    let error = client
        .list_models()
        .await
        .expect_err("unauthorized catalog");
    let message = error.to_string();

    assert!(matches!(error.unclassified(), ProviderError::Auth(_)));
    assert!(message.contains("dx login litellm"), "{message}");
    assert!(message.contains("/login litellm"), "{message}");
    assert_eq!(server.requests().len(), 1, "a 401 must not fall back");
}

#[tokio::test]
async fn a_500_model_group_info_is_reported_without_falling_back() {
    let server =
        FakeServer::start(vec![Reply::status(500, r#"{"error":"database is down"}"#)]).await;
    let client =
        LiteLlmClient::with_base_url(server.base_url(), "sk-litellm-test").expect("client");

    let error = client
        .list_models()
        .await
        .expect_err("server error catalog");

    assert!(
        matches!(
            error.unclassified(),
            ProviderError::Upstream { status: 500, .. }
        ),
        "{error:?}"
    );
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn an_unauthenticated_client_refuses_every_bearer_request() {
    let server = FakeServer::start(Vec::new()).await;
    let client = LiteLlmClient::unauthenticated(server.base_url()).expect("client");

    assert!(!client.has_credentials());
    assert!(
        matches!(
            client.list_models().await,
            Err(ProviderError::MissingCredentials)
        ),
        "the catalogue needs the bearer key"
    );
    assert!(
        matches!(
            client.key_info().await,
            Err(ProviderError::MissingCredentials)
        ),
        "key info needs the bearer key"
    );

    let events = collect(&client, request("hi")).await;

    assert!(
        matches!(events.last(), Some(Err(ProviderError::MissingCredentials))),
        "{events:?}"
    );
    assert!(
        server.requests().is_empty(),
        "an unauthenticated client sends nothing"
    );
}

#[tokio::test]
async fn the_default_client_targets_the_documented_gateway() {
    let client = LiteLlmClient::new("sk-litellm-test").expect("default client");

    assert_eq!(client.base_url(), DEFAULT_BASE_URL);
    assert_eq!(PROVIDER_ID, "litellm");
}

#[tokio::test]
async fn chat_streams_text_with_litellm_headers_and_no_openrouter_fields() {
    let server = FakeServer::start(vec![Reply::sse(vec![
        text_chunk("Hel"),
        text_chunk("lo"),
        finish_chunk("stop"),
        done_chunk(),
    ])])
    .await;
    let client =
        LiteLlmClient::with_base_url(server.base_url(), "sk-litellm-test").expect("client");
    let events = collect(&client, request("hi")).await;

    assert_eq!(text_of(&events), "Hello");
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Ok(ProviderEvent::Finished(FinishReason::Stop))))
    );

    let recorded = server.requests();

    assert_eq!(recorded.len(), 1);
    assert_eq!(recorded[0].method, "POST");
    assert_eq!(recorded[0].path, "/v1/chat/completions");
    assert_eq!(
        recorded[0].authorization.as_deref(),
        Some("Bearer sk-litellm-test")
    );
    assert_eq!(
        recorded[0].header("x-litellm-include-cost-in-streaming-usage"),
        Some("true")
    );
    assert_eq!(
        recorded[0].header("x-litellm-session-id"),
        Some("ses_conversation"),
        "the conversation identity travels in LiteLLM's session header"
    );
    assert!(
        recorded[0]
            .header("user-agent")
            .is_some_and(|value| value.starts_with("dx/"))
    );

    let body = &recorded[0].body;

    assert_eq!(body["stream"], json!(true));
    assert_eq!(body["model"], json!("gpt-4o"));
    assert_eq!(body["stream_options"], json!({ "include_usage": true }));
    assert!(body.get("session_id").is_none(), "{body}");
    assert!(body.get("cache_control").is_none(), "{body}");
    assert!(body.get("usage").is_none(), "{body}");
    assert!(body.get("reasoning").is_none(), "{body}");
    assert!(body.get("reasoning_effort").is_none(), "{body}");
    assert!(!body.to_string().contains("ses_conversation"), "{body}");
}

#[tokio::test]
async fn the_session_id_rides_a_litellm_header_and_stays_stable_per_conversation() {
    // LiteLLM translates `x-litellm-session-id` into the session header an
    // upstream provider needs (OpenCode Go's `x-opencode-session`), so the
    // generic LiteLLM route never names a provider-specific header itself.
    let server = FakeServer::start(vec![
        Reply::sse(vec![text_chunk("a"), finish_chunk("stop"), done_chunk()]),
        Reply::sse(vec![text_chunk("b"), finish_chunk("stop"), done_chunk()]),
        Reply::sse(vec![text_chunk("c"), finish_chunk("stop"), done_chunk()]),
    ])
    .await;
    let client =
        LiteLlmClient::with_base_url(server.base_url(), "sk-litellm-test").expect("client");

    let mut first = request("one");
    first.session_id = Some("ses_parent-a1".to_owned());
    let mut second = request("two");
    second.session_id = Some("  ses_parent-a2  ".to_owned());
    let mut anonymous = request("three");
    anonymous.session_id = None;

    for prompt in [first, second, anonymous] {
        let events = collect(&client, prompt).await;

        assert!(events.iter().all(Result::is_ok), "{events:?}");
    }

    let headers: Vec<String> = server
        .requests()
        .iter()
        .map(|record| {
            record
                .header("x-litellm-session-id")
                .unwrap_or_default()
                .to_owned()
        })
        .collect();

    assert_eq!(headers[0], "ses_parent-a1");
    assert_eq!(headers[1], "ses_parent-a2", "the id is trimmed");
    assert!(
        headers[2].starts_with("dx-process-"),
        "a run without a session gets a process-stable id: {}",
        headers[2]
    );

    for record in server.requests() {
        assert!(record.header("x-opencode-session").is_none());
    }
}

#[tokio::test]
async fn the_reasoning_effort_and_streaming_cost_usage_reach_the_wire() {
    let server = FakeServer::start(vec![
        Reply::sse(vec![finish_chunk("stop"), done_chunk()]),
        Reply::sse(vec![finish_chunk("stop"), done_chunk()]),
        Reply::sse(vec![
            usage_chunk(json!({
                "prompt_tokens": 10,
                "completion_tokens": 5,
                "cost": 0.00042
            })),
            finish_chunk("stop"),
            done_chunk(),
        ]),
    ])
    .await;
    let client =
        LiteLlmClient::with_base_url(server.base_url(), "sk-litellm-test").expect("client");

    let mut high = request("hi");

    high.reasoning = ReasoningEffort::High;

    let _ = collect(&client, high).await;
    assert_eq!(server.requests()[0].body["reasoning_effort"], json!("high"));

    let mut off = request("hi");

    off.reasoning = ReasoningEffort::Off;
    off.reasoning_value = Some("adaptive".to_owned());

    let _ = collect(&client, off).await;
    assert_eq!(server.requests()[1].body["reasoning_effort"], json!("none"));

    let events = collect(&client, request("hi")).await;
    let usage = events
        .iter()
        .find_map(|event| match event {
            Ok(ProviderEvent::Usage(usage)) => Some(usage.clone()),
            _ => None,
        })
        .expect("usage event");

    assert_eq!(usage.input_tokens, Some(10));
    assert_eq!(usage.output_tokens, Some(5));
    assert_eq!(usage.cost_usd.as_deref(), Some("0.00042"));
}

#[tokio::test]
async fn a_budget_exceeded_422_is_a_non_retryable_refusal() {
    let server = FakeServer::start(vec![Reply::status(
        422,
        r#"{"error":{"message":"Budget has been exceeded! Current cost: 1.0","type":"budget_exceeded","code":"422"}}"#,
    )])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;
    let error = failure(&events);

    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(error.category(), Some(ProviderFailure::CreditsExhausted));
    assert!(matches!(
        error.unclassified(),
        ProviderError::Upstream { status: 422, .. }
    ));

    let message = error.to_string();

    assert!(
        message.contains("LiteLLM key budget is exhausted"),
        "{message}"
    );
    assert!(message.contains("reset it and retry"), "{message}");
    assert!(!message.contains("Budget has been exceeded!"), "{message}");
    assert!(
        !error.is_context_overflow(),
        "a budget refusal is never an overflow: {error:?}"
    );
    assert_eq!(
        server.requests().len(),
        1,
        "the refusal must not be retried"
    );
}

#[tokio::test]
async fn an_http_422_budget_exceeded_mentioning_context_length_is_not_an_overflow() {
    let secret = "sk-litellm-CANARY-SECRET-TOKEN";
    let body = json!({
        "error": {
            "message": format!(
                "Budget exceeded for key {secret}: maximum context length is 128000 tokens"
            ),
            "type": "budget_exceeded",
            "code": "422"
        }
    });
    let server = FakeServer::start(vec![Reply::status(422, body.to_string())]).await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;
    let error = failure(&events);

    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(error.category(), Some(ProviderFailure::CreditsExhausted));
    assert!(!error.is_context_overflow(), "{error:?}");

    let message = error.to_string();

    assert!(
        !message.contains(secret),
        "a secret must not leak: {message}"
    );
    assert!(!message.contains("context length"), "{message}");
    assert!(message.contains("key budget is exhausted"), "{message}");
    assert_eq!(
        server.requests().len(),
        1,
        "the refusal must not be retried"
    );
}

#[tokio::test]
async fn an_in_band_budget_exceeded_frame_mentioning_context_length_is_neither_retried_nor_an_overflow()
 {
    let frame = json!({
        "error": {
            "message": "Budget exceeded before the context length limit; key sk-CANARY",
            "code": 422,
            "type": "budget_exceeded"
        }
    });
    let server = FakeServer::start(vec![Reply::sse(vec![
        sse_frame(&frame.to_string()).into_bytes(),
    ])])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;
    let error = failure(&events);

    assert_eq!(error.category(), Some(ProviderFailure::CreditsExhausted));
    assert!(
        !error.is_context_overflow(),
        "an in-band budget refusal is never an overflow: {error:?}"
    );
    assert_eq!(
        server.requests().len(),
        1,
        "the refusal must not be retried"
    );
}

#[tokio::test]
async fn a_budget_exceeded_429_is_a_non_retryable_refusal() {
    let server = FakeServer::start(vec![
        Reply::status(
            429,
            r#"{"error":{"message":"Budget has been exceeded!","type":"budget_exceeded"}}"#,
        )
        .with_header("Retry-After", "1"),
    ])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;
    let error = failure(&events);

    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(error.category(), Some(ProviderFailure::CreditsExhausted));
    assert!(matches!(
        error.unclassified(),
        ProviderError::Upstream { status: 429, .. }
    ));
    assert!(!error.is_context_overflow(), "{error:?}");
    assert_eq!(
        server.requests().len(),
        1,
        "the refusal must not be retried"
    );
}

#[tokio::test]
async fn an_in_band_budget_exceeded_frame_is_not_retried() {
    let server = FakeServer::start(vec![Reply::sse(vec![
        sse_frame(
            &json!({
                "error": {
                    "message": "Budget has been exceeded!",
                    "code": 429,
                    "type": "budget_exceeded"
                }
            })
            .to_string(),
        )
        .into_bytes(),
    ])])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;
    let error = failure(&events);

    assert_eq!(error.category(), Some(ProviderFailure::CreditsExhausted));
    assert_eq!(
        server.requests().len(),
        1,
        "the refusal must not be retried"
    );
}

#[tokio::test]
async fn a_model_access_denial_is_a_non_retryable_auth_refusal() {
    let server = FakeServer::start(vec![Reply::status(
        403,
        r#"{"error":{"message":"Team not allowed to access model","type":"team_model_access_denied"}}"#,
    )])
    .await;
    let client = retrying_client(&server);
    let events = collect(&client, request("hi")).await;
    let error = failure(&events);

    assert_eq!(events.len(), 1, "{events:?}");
    assert!(
        matches!(error.unclassified(), ProviderError::Auth(_)),
        "{error:?}"
    );
    assert_eq!(error.category(), Some(ProviderFailure::PolicyBlocked));

    let message = error.to_string();

    assert!(
        message.contains("not allowed to use this model"),
        "{message}"
    );
    assert!(message.contains("dx login litellm"), "{message}");
    assert!(
        !message.contains("Team not allowed to access model"),
        "the gateway's own summary is not relayed: {message}"
    );
    assert_eq!(server.requests().len(), 1, "the denial must not be retried");
}

#[tokio::test]
async fn gateway_refusals_never_echo_a_secret_from_the_error_body() {
    let secret = "sk-litellm-CANARY-SECRET-TOKEN";
    let budget = FakeServer::start(vec![Reply::status(
        422,
        json!({
            "error": {
                "message": format!("Budget exceeded for bearer {secret}"),
                "type": "budget_exceeded"
            }
        })
        .to_string(),
    )])
    .await;
    let client = retrying_client(&budget);
    let events = collect(&client, request("hi")).await;
    let error = failure(&events);

    assert!(!error.to_string().contains(secret), "{error}");
    assert!(
        error.to_string().contains("key budget is exhausted"),
        "{error}"
    );
    assert_eq!(budget.requests().len(), 1);

    let denied = FakeServer::start(vec![Reply::status(
        403,
        json!({
            "error": {
                "message": format!("team denied for key {secret}"),
                "type": "team_model_access_denied"
            }
        })
        .to_string(),
    )])
    .await;
    let client = retrying_client(&denied);
    let events = collect(&client, request("hi")).await;
    let error = failure(&events);

    assert!(!error.to_string().contains(secret), "{error}");
    assert!(
        error.to_string().contains("not allowed to use this model"),
        "{error}"
    );
    assert_eq!(denied.requests().len(), 1);
}

#[tokio::test]
async fn ordinary_and_in_band_errors_never_echo_the_bearer_token() {
    let secret = "sk-litellm-CANARY-SECRET-TOKEN";
    let message = format!("{}{secret}", "x".repeat(500));
    for (reply, structured) in [
        (Reply::status(500, message.clone()), false),
        (
            Reply::sse(vec![
                format!(
                    "data: {}\n\n",
                    json!({"error":{"code":502,"message":message}})
                )
                .into_bytes(),
            ]),
            true,
        ),
    ] {
        let server = FakeServer::start(vec![reply]).await;
        let client = LiteLlmClient::with_base_url(server.base_url(), secret).expect("client");
        let mut prompt = request("hi");
        prompt.automatic_retries = false;
        let events = collect(&client, prompt).await;
        let error = failure(&events);
        assert!(!format!("{error:?}").contains("sk-litellm"));
        if structured {
            assert!(error.to_string().contains("[redacted]"), "{error}");
        } else {
            assert!(
                error.to_string().contains("no error detail was provided"),
                "{error}"
            );
            assert!(!error.to_string().contains(&"x".repeat(500)), "{error}");
        }
    }
}

#[tokio::test]
async fn malformed_successes_never_echo_response_values() {
    let sentinel = "PRIVATE-RESPONSE-VALUE";
    let server = FakeServer::start(vec![
        Reply::sse(vec![
            format!(
                "data: {}\n\n",
                json!({"choices":[],"usage":{"prompt_tokens":sentinel}})
            )
            .into_bytes(),
        ]),
        Reply::json(json!({"data":sentinel}).to_string()),
    ])
    .await;
    let client = LiteLlmClient::with_base_url(server.base_url(), "test-key").unwrap();
    let events = collect(&client, request("hi")).await;
    let catalog_error = client.list_models().await.expect_err("invalid data array");
    for error in [failure(&events), &catalog_error] {
        assert!(matches!(error, ProviderError::MalformedStream(_)));
        assert!(!format!("{error:?}").contains(sentinel));
    }
}

#[tokio::test]
async fn a_context_overflow_and_a_transient_500_keep_shared_classification_and_retry() {
    let overloaded = FakeServer::start(vec![
        Reply::status(503, r#"{"error":{"message":"upstream busy"}}"#),
        Reply::sse(vec![text_chunk("ok"), finish_chunk("stop"), done_chunk()]),
    ])
    .await;
    let client = retrying_client(&overloaded);
    let events = collect(&client, request("hi")).await;

    assert_eq!(text_of(&events), "ok", "{events:?}");
    assert_eq!(overloaded.requests().len(), 2);

    let overflow = FakeServer::start(vec![Reply::status(
        400,
        r#"{"error":{"message":"This model's maximum context length is 128000 tokens","type":"invalid_request_error","code":"context_length_exceeded"}}"#,
    )])
    .await;
    let client = retrying_client(&overflow);
    let events = collect(&client, request("hi")).await;
    let error = failure(&events);

    assert!(error.is_context_overflow(), "{error:?}");
    assert_eq!(error.category(), Some(ProviderFailure::ContextOverflow));
    assert_eq!(overflow.requests().len(), 1);
}

#[tokio::test]
async fn key_info_reads_spend_budget_and_reset_with_bearer_auth() {
    let server = FakeServer::start(vec![Reply::json(
        r#"{"info":{"spend":1.25,"max_budget":10.0,"budget_reset_at":"2026-11-21T15:00:00.000Z"}}"#
            .to_owned(),
    )])
    .await;
    let client =
        LiteLlmClient::with_base_url(server.base_url(), "sk-litellm-test").expect("client");

    let info = client.key_info().await.expect("key info");

    assert_eq!(info.spend.as_deref(), Some("1.25"));
    assert_eq!(info.max_budget.as_deref(), Some("10.0"));
    assert_eq!(info.budget_reset_at, Some(1_795_273_200));

    let requests = server.requests();

    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].method, "GET");
    assert_eq!(requests[0].path, "/key/info", "no query string is sent");
    assert_eq!(
        requests[0].authorization.as_deref(),
        Some("Bearer sk-litellm-test")
    );
    assert!(
        requests[0]
            .header("user-agent")
            .is_some_and(|value| value.starts_with("dx/"))
    );
}

#[tokio::test]
async fn key_info_on_a_prefixed_gateway_reads_the_root_path() {
    let server = FakeServer::start(vec![Reply::json(
        r#"{"info":{"spend":0,"max_budget":null,"budget_reset_at":null}}"#,
    )])
    .await;
    let gateway = format!("{}/proxy/v1", server.base_url());
    let client = LiteLlmClient::with_base_url(&gateway, "sk-litellm-test").expect("client");

    let info = client.key_info().await.expect("key info");

    assert_eq!(info.spend.as_deref(), Some("0"));
    assert_eq!(info.max_budget, None);
    assert_eq!(info.budget_reset_at, None);
    assert_eq!(server.requests()[0].path, "/proxy/key/info");
}

#[tokio::test]
async fn key_info_failures_map_without_echoing_the_body() {
    let canary = "RAW-KEY-INFO-BODY-CANARY";
    let server = FakeServer::start(vec![
        Reply::status(401, format!(r#"{{"error":"{canary}"}}"#)),
        Reply::status(403, format!(r#"{{"error":"{canary}"}}"#)),
        Reply::status(429, format!(r#"{{"error":"{canary}"}}"#)).with_header("Retry-After", "3"),
        Reply::status(500, format!(r#"{{"error":"{canary}"}}"#)),
        Reply::json(format!(r#"{{"unexpected":"{canary}"}}"#)),
    ])
    .await;
    let client =
        LiteLlmClient::with_base_url(server.base_url(), "sk-litellm-test").expect("client");

    for expected in [
        "dx login litellm",
        "dx login litellm",
        "rate limited",
        "key info request failed",
        "invalid LiteLLM key info response",
    ] {
        let error = client.key_info().await.expect_err(expected);
        let message = error.to_string();

        assert!(message.contains(expected), "{message}");
        assert!(!message.contains(canary), "{message}");
    }

    let requests = server.requests();

    assert_eq!(requests.len(), 5);
    assert!(
        requests
            .iter()
            .all(|record| record.path == "/key/info" && !record.path.contains("key="))
    );
}

#[tokio::test]
async fn key_info_never_follows_redirects() {
    let target = FakeServer::start(vec![Reply::json(r#"{"info":{"spend":1}}"#)]).await;
    let origin = FakeServer::start(vec![
        Reply::status(307, "").with_header("Location", &format!("{}/key/info", target.base_url())),
    ])
    .await;
    let client =
        LiteLlmClient::with_base_url(origin.base_url(), "sk-litellm-test").expect("client");

    let error = client.key_info().await.expect_err("redirect refused");

    assert!(error.to_string().contains("307"), "{error}");
    assert!(target.requests().is_empty());
}
