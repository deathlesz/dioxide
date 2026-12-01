//! Hermetic behaviour tests for the Google Gemini adapter.
//!
//! Every test runs against the loopback fake server, so no key, network, or
//! account is involved. Signatures and call IDs are synthetic: no recorded
//! provider material is reproduced here.

use std::time::Duration;

use dx_core::content::ImageInput;
use dx_core::error::{ProviderError, ProviderFailure};
use dx_core::provider::{FinishReason, Provider, ProviderEvent, ProviderRequest, ReasoningEffort};
use dx_core::tool::{ToolCall, ToolResult, ToolSpec, ToolStatus};
use dx_core::{Content, Continuation, Message, Role};
use dx_google::{GoogleClient, PROVIDER_ID};
use dx_openai::test_support::{FakeServer, Reply, chunked, sse_frame};
use futures_util::StreamExt;
use serde_json::{Value, json};

const MODEL: &str = "gemini-3.5-flash";
const BUDGET_MODEL: &str = "gemini-2.5-flash";
const KEY: &str = "fake-google-key";

fn request(model: &str) -> ProviderRequest {
    ProviderRequest {
        model: model.to_owned(),
        system: "be useful".to_owned(),
        messages: vec![Message::user_text("hello")].into(),
        tools: Vec::new(),
        max_output_tokens: Some(2048),
        reasoning: ReasoningEffort::Default,
        reasoning_value: None,
        session_id: None,
        cache_policy: dx_core::CachePolicy::Default,
    }
}

fn frame(value: Value) -> Vec<u8> {
    sse_frame(&value.to_string()).into_bytes()
}

fn text_frame(text: &str) -> Vec<u8> {
    frame(json!({"candidates": [{"content": {"role": "model", "parts": [{"text": text}]}}]}))
}

fn finish_frame(reason: &str) -> Vec<u8> {
    frame(json!({
        "candidates": [{"content": {"role": "model", "parts": []}, "finishReason": reason}]
    }))
}

fn usage_frame(value: Value) -> Vec<u8> {
    frame(json!({"usageMetadata": value}))
}

fn call_part(id: Option<&str>, name: &str, args: Value, signature: Option<&str>) -> Value {
    let mut call = json!({"name": name, "args": args});

    if let Some(id) = id {
        call["id"] = json!(id);
    }

    let mut part = json!({"functionCall": call});

    if let Some(signature) = signature {
        part["thoughtSignature"] = json!(signature);
    }

    part
}

fn call_frame(parts: Vec<Value>, reason: &str) -> Vec<u8> {
    frame(json!({
        "candidates": [{"content": {"role": "model", "parts": parts}, "finishReason": reason}]
    }))
}

async fn loopback(server: &FakeServer) -> GoogleClient {
    GoogleClient::with_loopback_api_base(&server.base_url(), KEY).expect("loopback client")
}

async fn collect(
    client: &GoogleClient,
    request: ProviderRequest,
) -> Vec<Result<ProviderEvent, ProviderError>> {
    client.stream(request).collect().await
}

fn texts(events: &[Result<ProviderEvent, ProviderError>]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::TextDelta(text)) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn reasoning(events: &[Result<ProviderEvent, ProviderError>]) -> String {
    events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::ReasoningDelta(text)) => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

fn calls(events: &[Result<ProviderEvent, ProviderError>]) -> Vec<ToolCall> {
    events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::ToolCallComplete(call)) => Some(call.clone()),
            _ => None,
        })
        .collect()
}

fn continuation(events: &[Result<ProviderEvent, ProviderError>]) -> Continuation {
    events
        .iter()
        .find_map(|event| match event {
            Ok(ProviderEvent::Continuation(state)) => Some(state.clone()),
            _ => None,
        })
        .expect("one continuation event")
}

fn exactly_one(calls: Vec<ToolCall>) -> ToolCall {
    assert_eq!(calls.len(), 1, "expected exactly one tool call");

    calls.into_iter().next().expect("one call")
}

fn finished(events: &[Result<ProviderEvent, ProviderError>]) -> FinishReason {
    events
        .iter()
        .find_map(|event| match event {
            Ok(ProviderEvent::Finished(reason)) => Some(reason.clone()),
            _ => None,
        })
        .expect("a finish reason")
}

fn failure(events: &[Result<ProviderEvent, ProviderError>]) -> String {
    events
        .iter()
        .find_map(|event| match event {
            Err(error) => Some(error.to_string()),
            Ok(_) => None,
        })
        .expect("an error")
}

fn assistant_with(
    result: &ToolCall,
    continuation: Option<Continuation>,
    text: &str,
) -> Vec<Message> {
    let mut content = vec![Content::text(text)];

    content.push(Content::ToolCall(result.clone()));
    content.extend(continuation.map(Content::continuation));

    vec![
        Message::assistant(content),
        Message::tool_results([ToolResult::new(
            result,
            ToolStatus::Ok,
            "file contents",
            false,
        )]),
    ]
}

// --- catalog -------------------------------------------------------------

#[tokio::test]
async fn the_catalog_follows_page_tokens_and_sorts_and_dedupes_bare_ids() {
    let first = json!({
        "models": [
            {"name": "models/gemini-3.5-flash", "displayName": "Gemini 3.5 Flash",
             "inputTokenLimit": 1048576, "outputTokenLimit": 65536,
             "supportedGenerationMethods": ["generateContent", "countTokens"]},
            {"name": "models/gemini-embedding-001",
             "supportedGenerationMethods": ["embedContent"]}
        ],
        "nextPageToken": "page-two"
    });
    let second = json!({
        "models": [
            {"name": "models/gemini-2.5-flash", "displayName": "Gemini 2.5 Flash",
             "inputTokenLimit": 1048576, "outputTokenLimit": 65536,
             "supportedGenerationMethods": ["generateContent"]},
            {"name": "models/gemini-2.5-flash", "displayName": "Duplicate row",
             "supportedGenerationMethods": ["generateContent"]},
            {"name": "models/gemini-9-mystery-preview",
             "supportedGenerationMethods": ["generateContent"]}
        ]
    });
    let server = FakeServer::start(vec![
        Reply::json(first.to_string()),
        Reply::json(second.to_string()),
    ])
    .await;
    let client = loopback(&server).await;

    let models = client.list_models().await.expect("catalog");
    let ids = models
        .iter()
        .map(|model| model.id.as_str())
        .collect::<Vec<_>>();

    // `generateContent`-capable rows only, bare IDs, sorted, deduped.
    assert_eq!(
        ids,
        vec![
            "gemini-2.5-flash",
            "gemini-3.5-flash",
            "gemini-9-mystery-preview"
        ]
    );
    assert_eq!(models[1].name.as_deref(), Some("Gemini 3.5 Flash"));
    assert_eq!(models[1].context_length, Some(1_048_576));
    assert_eq!(models[1].max_output_tokens, Some(65_536));
    // Nothing locally establishes a price for this route.
    assert_eq!(models[1].prompt_price, None);
    assert_eq!(models[1].completion_price, None);

    let recorded = server.requests();

    assert_eq!(recorded.len(), 2, "{recorded:?}");
    assert!(
        recorded[0].path.starts_with("/models"),
        "{}",
        recorded[0].path
    );
    assert!(
        recorded[1].path.contains("pageToken=page-two"),
        "{}",
        recorded[1].path
    );
}

#[tokio::test]
async fn a_failed_later_page_returns_no_partial_catalog() {
    let server = FakeServer::start(vec![
        Reply::json(
            json!({"models": [{"name": "models/a-model"}], "nextPageToken": "more"}).to_string(),
        ),
        Reply::status(500, "{\"error\": {\"message\": \"boom\"}}"),
    ])
    .await;
    let client = loopback(&server).await;
    let error = client.list_models().await.expect_err("partial catalog");

    assert!(
        matches!(
            error.unclassified(),
            ProviderError::Upstream { status: 500, .. }
        ),
        "{error}"
    );
    assert_eq!(server.requests().len(), 2);
}

#[tokio::test]
async fn a_repeated_page_token_is_rejected() {
    let page = || Reply::json(json!({"models": [], "nextPageToken": "same"}).to_string());
    let server = FakeServer::start(vec![page(), page()]).await;
    let client = loopback(&server).await;
    let error = client.list_models().await.expect_err("repeated token");

    assert!(error.to_string().contains("page token"), "{error}");
    assert_eq!(
        server.requests().len(),
        2,
        "the second page is the one that repeats"
    );
}

#[tokio::test]
async fn the_page_count_is_bounded() {
    let pages = (0..32)
        .map(|index| {
            Reply::json(
                json!({"models": [], "nextPageToken": format!("token-{index}")}).to_string(),
            )
        })
        .collect::<Vec<_>>();
    let server = FakeServer::start(pages).await;
    let client = loopback(&server).await;
    let error = client.list_models().await.expect_err("endless pagination");

    assert!(error.to_string().contains("32 pages"), "{error}");
    assert_eq!(server.requests().len(), 32);
}

#[tokio::test]
async fn the_cumulative_catalog_size_is_bounded() {
    let padding = "x".repeat(3 * 1024 * 1024);
    let first = json!({
        "models": [{"name": "models/a-model", "padding": padding}],
        "nextPageToken": "more"
    });
    let second = json!({
        "models": [{"name": "models/b-model", "padding": "y".repeat(2 * 1024 * 1024)}]
    });
    let server = FakeServer::start(vec![
        Reply::json(first.to_string()),
        Reply::json(second.to_string()),
    ])
    .await;
    let client = loopback(&server).await;
    let error = client.list_models().await.expect_err("oversized catalog");

    assert!(error.to_string().contains("cumulative"), "{error}");
}

fn catalog_reply(models: Value) -> Reply {
    Reply::json(json!({"models": models}).to_string())
}

fn model_row(id: &str) -> Value {
    json!({
        "name": format!("models/{id}"),
        "displayName": id,
        "inputTokenLimit": 1048576,
        "outputTokenLimit": 65536,
        "supportedGenerationMethods": ["generateContent"]
    })
}

#[tokio::test]
async fn catalog_rows_carry_the_locally_evidenced_capability_rows() {
    let server = FakeServer::start(vec![catalog_reply(json!([
        model_row(MODEL),
        model_row(BUDGET_MODEL),
        model_row("gemini-2.5-flash-lite"),
        model_row("gemini-flash-latest"),
        model_row("gemini-9-mystery-preview"),
    ]))])
    .await;
    let client = loopback(&server).await;
    let models = client.list_models().await.expect("catalog");
    let row = |id: &str| {
        models
            .iter()
            .find(|model| model.id == id)
            .unwrap_or_else(|| panic!("{id} in {models:?}"))
    };
    let levels = |id: &str| row(id).reasoning.as_ref().map(|profile| profile.levels());

    // Recorded level-family row: no `off`, no extended levels.
    assert_eq!(row(MODEL).supports_images, Some(true));
    assert_eq!(row(MODEL).supports_reasoning, Some(true));
    assert_eq!(
        levels(MODEL),
        Some(vec![
            ReasoningEffort::Default,
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ])
    );

    // Recorded budget-family row: `off` plus the four budgets.
    assert_eq!(
        levels(BUDGET_MODEL),
        Some(vec![
            ReasoningEffort::Default,
            ReasoningEffort::Off,
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ])
    );

    // The lite row keeps every level: its only evidenced limit is the 512 floor
    // on the smallest budget, which does not touch `low`.
    assert_eq!(
        levels("gemini-2.5-flash-lite"),
        Some(vec![
            ReasoningEffort::Default,
            ReasoningEffort::Off,
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ])
    );

    assert_eq!(
        levels("gemini-flash-latest"),
        Some(vec![
            ReasoningEffort::Default,
            ReasoningEffort::Minimal,
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ])
    );

    // An ID with no local evidence advertises nothing it cannot prove.
    let unknown = "gemini-9-mystery-preview";

    assert_eq!(row(unknown).supports_images, None);
    assert_eq!(row(unknown).supports_reasoning, None);
    assert_eq!(levels(unknown), Some(vec![ReasoningEffort::Default]));
}

#[tokio::test]
async fn only_rows_that_advertise_generate_content_reach_the_catalog() {
    // The listing advertises IDs that say they serve `generateContent`; a row
    // whose method list is missing is not advertised back, and an ID with no
    // local row keeps unknown capabilities.
    let server = FakeServer::start(vec![catalog_reply(json!([
        model_row("gemini-9-unknown-preview"),
        {"name": "models/gemini-silent-preview", "displayName": "No methods"},
        {
            "name": "models/gemini-embedding-001",
            "supportedGenerationMethods": ["embedContent"]
        }
    ]))])
    .await;
    let client = loopback(&server).await;
    let models = client.list_models().await.expect("catalog");

    assert_eq!(
        models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["gemini-9-unknown-preview"],
        "only an advertised method makes a row"
    );
    assert_eq!(models[0].supports_images, None);
    assert_eq!(models[0].supports_reasoning, None);
}

#[tokio::test]
async fn catalog_requests_carry_only_the_google_key_header() {
    let server = FakeServer::start(vec![catalog_reply(json!([model_row(MODEL)]))]).await;
    let client = loopback(&server).await;

    client.list_models().await.expect("catalog");

    let recorded = server.requests();

    assert_eq!(recorded[0].method, "GET");
    assert_eq!(recorded[0].header("x-goog-api-key"), Some(KEY));
    assert_eq!(
        recorded[0].authorization, None,
        "the key travels in a header of its own"
    );
    assert!(
        !recorded[0].raw_body.contains(KEY),
        "the key is never in the body"
    );
}

// --- manual pins ---------------------------------------------------------

#[tokio::test]
async fn a_manual_pin_reads_one_model() {
    let server = FakeServer::start(vec![Reply::json(model_row(MODEL).to_string())]).await;
    let client = loopback(&server).await;
    let info = client
        .model_info(MODEL)
        .await
        .expect("model metadata")
        .expect("some metadata");

    assert_eq!(info.id, MODEL);
    assert_eq!(info.context_length, Some(1_048_576));
    assert_eq!(info.max_output_tokens, Some(65_536));
    assert_eq!(info.supports_images, Some(true));
    assert_eq!(server.requests()[0].path, format!("/models/{MODEL}"));
}

#[tokio::test]
async fn a_missing_pinned_model_is_reported_without_a_route_fallback() {
    let server = FakeServer::start(vec![Reply::status(
        404,
        "{\"error\": {\"message\": \"models/x is not found\"}}",
    )])
    .await;
    let client = loopback(&server).await;
    let error = client
        .model_info("gemini-3.5-flash")
        .await
        .expect_err("404");

    assert!(
        matches!(error.unclassified(), ProviderError::UnsupportedModel(_)),
        "{error}"
    );
}

#[tokio::test]
async fn a_pinned_model_that_does_not_serve_chat_is_reported_without_rerouting() {
    let server = FakeServer::start(vec![Reply::json(
        json!({
            "name": "models/gemini-embedding-001",
            "supportedGenerationMethods": ["embedContent"]
        })
        .to_string(),
    )])
    .await;
    let client = loopback(&server).await;
    let error = client
        .model_info("gemini-embedding-001")
        .await
        .expect_err("not a chat model");

    assert!(
        matches!(error.unclassified(), ProviderError::UnsupportedModel(_)),
        "{error}"
    );
    assert_eq!(
        server.requests().len(),
        1,
        "the pin is not retried elsewhere"
    );

    // A metadata read that omits the method list is unknown, not unsupported:
    // the pin still resolves and nothing is substituted for it.
    let server = FakeServer::start(vec![Reply::json(
        json!({"name": "models/gemini-3.5-flash"}).to_string(),
    )])
    .await;
    let client = loopback(&server).await;
    let info = client
        .model_info(MODEL)
        .await
        .expect("metadata without a method list")
        .expect("a row");

    assert_eq!(info.id, MODEL);
}

#[tokio::test]
async fn an_unsafe_model_id_never_reaches_a_request_url() {
    let server = FakeServer::start(Vec::new()).await;
    let client = loopback(&server).await;

    for id in ["../secrets", "a/b", "models/../../x", "with space", ""] {
        let error = client.model_info(id).await.expect_err(id);

        assert!(error.to_string().contains("model id"), "{id}: {error}");
    }

    let stream_error = collect(&client, request("../secrets")).await;

    assert!(failure(&stream_error).contains("model id"));
    assert!(
        server.requests().is_empty(),
        "no request may be built from an unsafe id"
    );
}

// --- request shape -------------------------------------------------------

#[tokio::test]
async fn the_stream_request_uses_the_gemini_body_shape() {
    let server = FakeServer::start(vec![Reply::sse(vec![
        text_frame("hi"),
        finish_frame("STOP"),
    ])])
    .await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.tools = vec![ToolSpec {
        name: "read_file".to_owned(),
        description: "Read a file".to_owned(),
        parameters: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
    }];

    let events = collect(&client, prompt).await;

    assert_eq!(texts(&events), "hi");
    assert_eq!(finished(&events), FinishReason::Stop);

    let recorded = server.requests();
    let body = &recorded[0].body;

    assert_eq!(
        recorded[0].path,
        format!("/models/{MODEL}:streamGenerateContent?alt=sse")
    );
    assert_eq!(recorded[0].header("x-goog-api-key"), Some(KEY));
    assert_eq!(recorded[0].authorization, None);
    assert_eq!(
        body["systemInstruction"],
        json!({"parts": [{"text": "be useful"}]})
    );
    assert_eq!(
        body["contents"],
        json!([{"role": "user", "parts": [{"text": "hello"}]}])
    );
    assert_eq!(
        body["tools"],
        json!([{"functionDeclarations": [{
            "name": "read_file",
            "description": "Read a file",
            "parametersJsonSchema": {"type": "object", "properties": {"path": {"type": "string"}}}
        }]}])
    );
    assert_eq!(body["generationConfig"], json!({"maxOutputTokens": 2048}));
}

#[tokio::test]
async fn a_tool_free_request_omits_the_tools_block() {
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;

    let _ = collect(&client, request(MODEL)).await;

    assert!(server.requests()[0].body.get("tools").is_none());
}

#[tokio::test]
async fn thinking_config_follows_the_evidenced_wire_form_of_each_row() {
    type Case = (&'static str, ReasoningEffort, Option<Value>);

    let cases: Vec<Case> = vec![
        (
            MODEL,
            ReasoningEffort::High,
            Some(json!({"includeThoughts": true, "thinkingLevel": "high"})),
        ),
        (
            MODEL,
            ReasoningEffort::Off,
            Some(json!({"includeThoughts": true, "thinkingLevel": "minimal"})),
        ),
        (
            BUDGET_MODEL,
            ReasoningEffort::Medium,
            Some(json!({"includeThoughts": true, "thinkingBudget": 8192})),
        ),
        (
            BUDGET_MODEL,
            ReasoningEffort::Off,
            Some(json!({"thinkingBudget": 0})),
        ),
        (
            "gemini-2.5-flash-lite",
            ReasoningEffort::Low,
            Some(json!({"includeThoughts": true, "thinkingBudget": 1024})),
        ),
        (
            "gemini-2.5-flash-lite",
            ReasoningEffort::Minimal,
            Some(json!({"includeThoughts": true, "thinkingBudget": 512})),
        ),
        (MODEL, ReasoningEffort::Default, None),
        ("gemini-9-mystery-preview", ReasoningEffort::High, None),
    ];

    for (model, effort, expected) in cases {
        let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
        let client = loopback(&server).await;
        let mut prompt = request(model);

        prompt.reasoning = effort;
        let _ = collect(&client, prompt).await;

        let config = &server.requests()[0].body["generationConfig"];

        match expected {
            Some(expected) => {
                assert_eq!(config["thinkingConfig"], expected, "{model} at {effort:?}")
            }
            None => assert!(
                config.get("thinkingConfig").is_none(),
                "{model} at {effort:?}: {config}"
            ),
        }
    }
}

#[tokio::test]
async fn a_reasoning_override_is_validated_against_the_model() {
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.reasoning = ReasoningEffort::High;
    prompt.reasoning_value = Some("medium".to_owned());
    let _ = collect(&client, prompt).await;

    assert_eq!(
        server.requests()[0].body["generationConfig"]["thinkingConfig"],
        json!({"includeThoughts": true, "thinkingLevel": "medium"})
    );

    let server = FakeServer::start(Vec::new()).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.reasoning = ReasoningEffort::High;
    prompt.reasoning_value = Some("turbo".to_owned());
    let events = collect(&client, prompt).await;

    assert!(failure(&events).contains("turbo"), "{events:?}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn user_images_travel_as_inline_data_in_content_order() {
    let (_file, image) = image_attachment();
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![Message::new(
        Role::User,
        vec![
            Content::text("look"),
            Content::image(image),
            Content::text(" again"),
        ],
    )]
    .into();
    let _ = collect(&client, prompt).await;

    let parts = &server.requests()[0].body["contents"][0]["parts"];

    assert_eq!(parts[0], json!({"text": "look"}));
    assert_eq!(
        parts[1],
        json!({"inlineData": {"mimeType": "image/png", "data": "iVBORw=="}})
    );
    assert_eq!(parts[2], json!({"text": " again"}));
}

// --- native tool calls and continuation replay ---------------------------

#[tokio::test]
async fn supplier_ids_are_preserved_and_missing_ids_are_filled_locally() {
    let parts = vec![
        call_part(
            Some("call_supplier"),
            "read_file",
            json!({"path": "a"}),
            None,
        ),
        call_part(None, "read_file", json!({"path": "b"}), None),
        call_part(
            Some("call_supplier"),
            "read_file",
            json!({"path": "c"}),
            None,
        ),
    ];
    let server = FakeServer::start(vec![Reply::sse(vec![call_frame(parts, "STOP")])]).await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;
    let dispatched = calls(&events);
    let ids = dispatched
        .iter()
        .map(|call| call.id.as_str().to_owned())
        .collect::<Vec<_>>();

    assert_eq!(ids.len(), 3, "{events:?}");
    assert_eq!(ids[0], "call_supplier");
    assert!(ids[1].starts_with("gcall_"), "{ids:?}");
    // A repeated supplier id would replay as two identical calls, so only the
    // first occurrence keeps it.
    assert_ne!(ids[2], ids[0]);
    assert!(ids[2].starts_with("gcall_"), "{ids:?}");
    assert_eq!(
        dispatched[2].arguments,
        json!({"path": "c"}),
        "each call keeps its own arguments"
    );
    assert_eq!(finished(&events), FinishReason::ToolCalls);

    // The state records which ids the model issued and which this adapter had to
    // allocate, so an invented id is never replayed as if the provider made it.
    let state = continuation(&events);

    assert!(state.is_from(PROVIDER_ID, MODEL), "{state:?}");

    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![
        Message::assistant(
            dispatched
                .iter()
                .cloned()
                .map(Content::ToolCall)
                .chain(std::iter::once(Content::continuation(state)))
                .collect(),
        ),
        Message::tool_results(
            dispatched
                .iter()
                .map(|call| ToolResult::new(call, ToolStatus::Ok, "contents", false)),
        ),
    ]
    .into();
    let _ = collect(&client, prompt).await;

    let parts = server.requests()[0].body["contents"][0]["parts"]
        .as_array()
        .expect("model parts")
        .clone();
    let wire_ids = parts
        .iter()
        .map(|part| part["functionCall"].get("id").cloned())
        .collect::<Vec<_>>();

    assert_eq!(wire_ids[0], Some(json!("call_supplier")));
    assert_eq!(wire_ids[1], None, "an allocated id is not a provider id");
    assert_eq!(wire_ids[2], None, "a deduplicated id is not a provider id");
}

#[tokio::test]
async fn a_signed_empty_text_part_and_call_signature_are_replayed_in_place() {
    let parts = vec![
        json!({"text": "Working."}),
        call_part(
            Some("call_1"),
            "read_file",
            json!({"path": "a.txt"}),
            Some("sig-call"),
        ),
        json!({"text": "", "thoughtSignature": "sig-text"}),
    ];
    let server = FakeServer::start(vec![Reply::sse(vec![call_frame(parts, "STOP")])]).await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;
    let dispatched = exactly_one(calls(&events));
    let state = continuation(&events);

    assert!(state.is_from(PROVIDER_ID, MODEL), "{state:?}");

    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = assistant_with(&dispatched, Some(state), "Working.").into();
    let _ = collect(&client, prompt).await;

    let contents = &server.requests()[0].body["contents"];

    assert_eq!(
        contents[0],
        json!({"role": "model", "parts": [
            {"text": "Working."},
            {"functionCall": {"id": "call_1", "name": "read_file", "args": {"path": "a.txt"}},
             "thoughtSignature": "sig-call"},
            {"text": "", "thoughtSignature": "sig-text"}
        ]}),
        "{contents}"
    );
    assert_eq!(
        contents[1],
        json!({"role": "user", "parts": [
            {"functionResponse": {"id": "call_1", "name": "read_file",
                                  "response": {"name": "read_file", "status": "ok",
                                               "content": "file contents"}}}
        ]})
    );
}

#[tokio::test]
async fn parallel_calls_keep_the_single_supplier_signature() {
    let parts = vec![
        call_part(
            Some("call_a"),
            "read_file",
            json!({"path": "a"}),
            Some("sig-first"),
        ),
        call_part(Some("call_b"), "read_file", json!({"path": "b"}), None),
    ];
    let server = FakeServer::start(vec![Reply::sse(vec![call_frame(parts, "STOP")])]).await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;
    let state = continuation(&events);
    let dispatched = calls(&events);

    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![
        Message::assistant(
            dispatched
                .iter()
                .cloned()
                .map(Content::ToolCall)
                .chain(std::iter::once(Content::continuation(state)))
                .collect(),
        ),
        Message::tool_results(
            dispatched
                .iter()
                .map(|call| ToolResult::new(call, ToolStatus::Ok, "contents", false)),
        ),
    ]
    .into();
    let events = collect(&client, prompt).await;

    assert!(events.iter().all(Result::is_ok), "{events:?}");

    let parts = &server.requests()[0].body["contents"][0]["parts"];

    assert_eq!(parts[0]["thoughtSignature"], json!("sig-first"));
    assert_eq!(parts[1]["functionCall"]["id"], json!("call_b"));
    assert!(
        parts[1].get("thoughtSignature").is_none(),
        "unsigned siblings stay unsigned once a signed call was seen: {parts}"
    );
}

#[tokio::test]
async fn thought_summaries_are_display_only_and_their_text_is_never_stored() {
    let parts = vec![json!({
        "text": "internal pondering",
        "thought": true,
        "thoughtSignature": "sig-thought"
    })];
    let server = FakeServer::start(vec![Reply::sse(vec![
        frame(json!({"candidates": [{"content": {"role": "model", "parts": parts}}]})),
        text_frame("Answer"),
        finish_frame("STOP"),
    ])])
    .await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;

    assert_eq!(reasoning(&events), "internal pondering");
    assert_eq!(texts(&events), "Answer");

    let state = continuation(&events);

    assert!(
        !state.payload.to_string().contains("internal pondering"),
        "thought text never enters stored state: {:?}",
        state.payload
    );

    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![Message::assistant(vec![
        Content::text("Answer"),
        Content::continuation(state),
    ])]
    .into();
    let _ = collect(&client, prompt).await;

    let body = &server.requests()[0].body;

    assert_eq!(
        body["contents"][0]["parts"],
        json!([
            {"text": "", "thought": true, "thoughtSignature": "sig-thought"},
            {"text": "Answer"}
        ])
    );
    assert!(!body.to_string().contains("internal pondering"));
}

#[tokio::test]
async fn foreign_history_uses_the_replay_marker_only_where_evidence_supports_it() {
    let call = ToolCall::new("call_foreign", "read_file", json!({"path": "a"}));

    // A level-family model accepts unsigned calls behind Google's documented
    // marker, and keeps the call id because those models carry one.
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = assistant_with(&call, None, "text").into();
    let _ = collect(&client, prompt).await;

    let parts = &server.requests()[0].body["contents"][0]["parts"];

    assert_eq!(
        parts[1],
        json!({"functionCall": {"id": "call_foreign", "name": "read_file",
                                "args": {"path": "a"}},
               "thoughtSignature": "skip_thought_signature_validator"}),
        "{parts}"
    );
    assert_eq!(
        server.requests()[0].body["contents"][1]["parts"][0]["functionResponse"]["id"],
        json!("call_foreign")
    );

    // A recorded budget-family model omits explicit call ids and carries no
    // signature at all.
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(BUDGET_MODEL);

    prompt.messages = assistant_with(&call, None, "text").into();
    let _ = collect(&client, prompt).await;

    let body = &server.requests()[0].body;
    let model_part = &body["contents"][0]["parts"][1];
    let result_part = &body["contents"][1]["parts"][0];

    assert_eq!(
        model_part.clone(),
        json!({"functionCall": {"name": "read_file", "args": {"path": "a"}}}),
        "{model_part}"
    );
    assert!(result_part["functionResponse"].get("id").is_none());
}

#[tokio::test]
async fn stored_state_is_only_replayed_by_its_exact_origin_model() {
    let parts = vec![call_part(
        Some("call_1"),
        "read_file",
        json!({"path": "a"}),
        Some("sig-call"),
    )];
    let server = FakeServer::start(vec![Reply::sse(vec![call_frame(parts, "STOP")])]).await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;
    let state = continuation(&events);
    let dispatched = exactly_one(calls(&events));

    // Another model of the same route must not receive the signature.
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request("gemini-3-flash-preview");

    prompt.messages = assistant_with(&dispatched, Some(state.clone()), "Working.").into();
    let _ = collect(&client, prompt).await;

    let parts = &server.requests()[0].body["contents"][0]["parts"];

    assert_eq!(
        parts[1]["thoughtSignature"],
        json!("skip_thought_signature_validator"),
        "{parts}"
    );
    assert!(!server.requests()[0].raw_body.contains("sig-call"));
}

#[tokio::test]
async fn corrupt_native_state_is_rejected_instead_of_masked() {
    // Two text parts and one call give the payload positions to tamper with.
    let parts = vec![
        json!({"text": "Work", "thoughtSignature": "sig-a"}),
        json!({"text": "ing."}),
        call_part(Some("call_1"), "read_file", json!({"path": "a"}), None),
    ];
    let server = FakeServer::start(vec![Reply::sse(vec![call_frame(parts, "STOP")])]).await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;
    let call = exactly_one(calls(&events));
    let state = continuation(&events);

    // The untouched state replays exactly.
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = assistant_with(&call, Some(state.clone()), "Working.").into();

    let events = collect(&client, prompt).await;

    assert!(events.iter().all(Result::is_ok), "{events:?}");

    let replayed = &server.requests()[0].body["contents"][0]["parts"];

    assert_eq!(
        replayed,
        &json!([
            {"text": "Work", "thoughtSignature": "sig-a"},
            {"text": "ing."},
            {"functionCall": {"id": "call_1", "name": "read_file", "args": {"path": "a"}},
             "thoughtSignature": "skip_thought_signature_validator"}
        ]),
        "{replayed}"
    );

    type Tamper = (&'static str, fn(&mut Value));
    let tampers: Vec<Tamper> = vec![
        ("a different version", |payload| {
            payload["version"] = json!(2)
        }),
        ("a different text length", |payload| {
            payload["text_len"] = json!(7)
        }),
        ("a dropped tail range", |payload| {
            payload["parts"].as_array_mut().expect("parts").remove(1);
        }),
        ("a dropped leading range", |payload| {
            payload["parts"].as_array_mut().expect("parts").remove(0);
        }),
        ("an unreplayed call", |payload| {
            payload["parts"].as_array_mut().expect("parts").pop();
        }),
    ];

    for (label, tamper) in tampers {
        let mut payload = state.payload.clone();

        tamper(&mut payload);

        let corrupt = Continuation::new(PROVIDER_ID, MODEL, payload);
        let server = FakeServer::start(Vec::new()).await;
        let client = loopback(&server).await;
        let mut prompt = request(MODEL);

        prompt.messages = assistant_with(&call, Some(corrupt), "Working.").into();

        let events = collect(&client, prompt).await;
        let message = failure(&events);

        assert!(message.contains("continuation"), "{label}: {message}");
        assert!(
            server.requests().is_empty(),
            "{label}: corrupt native state must not be papered over with the marker"
        );
    }
}

#[tokio::test]
async fn foreign_structured_calls_and_results_survive_a_model_switch() {
    let call = ToolCall::new("call_foreign", "read_file", json!({"path": "a"}));
    let result = ToolResult::new(&call, ToolStatus::Error, "no such file", false);
    let foreign = Continuation::new("openai", "gpt-x", json!({"id": "resp_1"}));
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![
        Message::assistant(vec![
            Content::text("trying"),
            Content::ToolCall(call),
            Content::continuation(foreign),
        ]),
        Message::tool_results([result]),
    ]
    .into();
    let events = collect(&client, prompt).await;

    assert!(events.iter().all(Result::is_ok), "{events:?}");

    let body = &server.requests()[0].body;

    assert_eq!(
        body["contents"][1]["parts"][0]["functionResponse"]["response"],
        json!({"name": "read_file", "status": "error", "content": "no such file"})
    );
    assert!(!body.to_string().contains("resp_1"));
}

// --- tool result media ---------------------------------------------------

/// A stored attachment plus the file that has to outlive the request.
fn image_attachment() -> (tempfile::NamedTempFile, ImageInput) {
    let file = tempfile::Builder::new()
        .prefix("dx-google-")
        .suffix(".png")
        .tempfile()
        .expect("attachment file");

    std::fs::write(file.path(), [0x89, b'P', b'N', b'G']).expect("attachment");

    let image = ImageInput::new("image/png", file.path().to_path_buf(), 1, 1, 4);

    (file, image)
}

async fn tool_media_body(model: &str, image: ImageInput) -> Value {
    // The caller keeps the backing file alive for the whole request.
    let call = ToolCall::new("call_1", "read_file", json!({"path": "shot.png"}));
    let result = ToolResult::new(&call, ToolStatus::Ok, "captured", false).with_images(vec![image]);
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(model);

    prompt.messages = vec![
        Message::assistant(vec![Content::ToolCall(call)]),
        Message::tool_results([result]),
    ]
    .into();
    let _ = collect(&client, prompt).await;

    server.requests()[0].body.clone()
}

#[tokio::test]
async fn tool_images_nest_inside_the_function_response_on_supported_models() {
    let (_file, image) = image_attachment();
    let body = tool_media_body(MODEL, image).await;
    let result = &body["contents"][1]["parts"][0]["functionResponse"];

    assert_eq!(
        result["parts"],
        json!([{"inlineData": {"mimeType": "image/png", "data": "iVBORw=="}}]),
        "{result}"
    );
    assert_eq!(
        body["contents"].as_array().map(Vec::len),
        Some(2),
        "nested media needs no extra user turn: {body}"
    );
}

#[tokio::test]
async fn tool_images_are_hoisted_after_the_whole_result_group_elsewhere() {
    let first = ToolCall::new("call_1", "read_file", json!({"path": "a"}));
    let second = ToolCall::new("call_2", "read_file", json!({"path": "b"}));
    let (_file, image) = image_attachment();
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(BUDGET_MODEL);

    prompt.messages = vec![
        Message::assistant(vec![
            Content::ToolCall(first.clone()),
            Content::ToolCall(second.clone()),
        ]),
        Message::new(
            Role::Tool,
            vec![
                Content::ToolResult(
                    ToolResult::new(&first, ToolStatus::Ok, "first", false)
                        .with_images(vec![image]),
                ),
                Content::ToolResult(ToolResult::new(&second, ToolStatus::Ok, "second", false)),
            ],
        ),
    ]
    .into();
    let _ = collect(&client, prompt).await;

    let contents = &server.requests()[0].body["contents"];

    assert_eq!(
        contents[1]["parts"],
        json!([
            {"functionResponse": {"name": "read_file",
                                  "response": {"name": "read_file", "status": "ok", "content": "first"}}},
            {"functionResponse": {"name": "read_file",
                                  "response": {"name": "read_file", "status": "ok", "content": "second"}}}
        ]),
        "{contents}"
    );
    assert_eq!(
        contents[2],
        json!({"role": "user", "parts": [
            {"text": "Attached media from tool result:"},
            {"inlineData": {"mimeType": "image/png", "data": "iVBORw=="}}
        ]}),
        "{contents}"
    );
}

#[tokio::test]
async fn an_orphan_tool_result_is_rejected_before_sending() {
    let call = ToolCall::new("call_1", "read_file", json!({"path": "a"}));
    let orphan = ToolResult::new(
        &ToolCall::new("call_missing", "read_file", json!({})),
        ToolStatus::Ok,
        "x",
        false,
    );
    let server = FakeServer::start(Vec::new()).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![
        Message::assistant(vec![Content::ToolCall(call)]),
        Message::tool_results([orphan]),
    ]
    .into();
    let events = collect(&client, prompt).await;

    assert!(failure(&events).contains("call_missing"), "{events:?}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_leading_system_message_joins_the_system_instruction() {
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![
        Message::system_text("[earlier conversation summary]\ncompact context"),
        Message::user_text("hello"),
    ]
    .into();
    let _ = collect(&client, prompt).await;

    let body = &server.requests()[0].body;

    assert_eq!(
        body["systemInstruction"],
        json!({"parts": [{"text": "be useful\n\n[earlier conversation summary]\ncompact context"}]})
    );
    assert_eq!(body["contents"][0]["role"], json!("user"));
}

#[tokio::test]
async fn a_later_system_message_lowers_to_visible_user_text() {
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![
        Message::user_text("hello"),
        Message::system_text("<b>tighten</b>"),
    ]
    .into();
    let _ = collect(&client, prompt).await;

    let contents = &server.requests()[0].body["contents"];

    // The update keeps its place in the conversation but is visibly
    // lower-authority text, merged into the open user turn.
    assert_eq!(
        contents[0],
        json!({"role": "user", "parts": [
            {"text": "hello"},
            {"text": "<system-update>\n&lt;b&gt;tighten&lt;/b&gt;\n</system-update>"}
        ]}),
        "{contents}"
    );
    assert_eq!(contents.as_array().map(Vec::len), Some(1), "{contents}");
}

#[tokio::test]
async fn an_ambiguous_tool_result_is_rejected_before_sending() {
    let first = ToolCall::new("call_twin", "read_file", json!({"path": "a"}));
    let second = ToolCall::new("call_twin", "read_file", json!({"path": "b"}));
    let server = FakeServer::start(Vec::new()).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![
        Message::assistant(vec![Content::ToolCall(first), Content::ToolCall(second)]),
        Message::tool_results([ToolResult::new(
            &ToolCall::new("call_twin", "read_file", json!({})),
            ToolStatus::Ok,
            "x",
            false,
        )]),
    ]
    .into();
    let events = collect(&client, prompt).await;

    assert!(failure(&events).contains("ambiguous"), "{events:?}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn every_unanswered_call_is_rejected_before_another_turn_or_the_end() {
    let call = ToolCall::new("call_pending", "read_file", json!({"path": "a"}));

    // A later turn cannot arrive while a call is still unanswered.
    let server = FakeServer::start(Vec::new()).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![
        Message::assistant(vec![Content::ToolCall(call.clone())]),
        Message::user_text("carry on"),
    ]
    .into();
    let events = collect(&client, prompt).await;

    assert!(failure(&events).contains("call_pending"), "{events:?}");
    assert!(server.requests().is_empty());

    // Neither can the conversation end on one.
    let server = FakeServer::start(Vec::new()).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![Message::assistant(vec![Content::ToolCall(call)])].into();
    let events = collect(&client, prompt).await;

    assert!(failure(&events).contains("call_pending"), "{events:?}");
    assert!(server.requests().is_empty());
}

#[tokio::test]
async fn a_recovered_session_answers_every_call_the_journal_could_not_finish() {
    // The shape a resuming session loads: one synthesized result per dispatched
    // call, with `indeterminate`/`not_executed` standing in for a lost outcome.
    let settled = ToolCall::new("call_settled", "read_file", json!({"path": "a"}));
    let lost = ToolCall::new("call_lost", "bash", json!({"command": "true"}));
    let never = ToolCall::new("call_never", "bash", json!({"command": "true"}));
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![
        Message::assistant(vec![
            Content::ToolCall(settled.clone()),
            Content::ToolCall(lost.clone()),
            Content::ToolCall(never.clone()),
        ]),
        Message::tool_results([
            ToolResult::new(&settled, ToolStatus::Ok, "contents", false),
            ToolResult::new(
                &lost,
                ToolStatus::Indeterminate,
                "the outcome is unknown and the call will not be replayed",
                false,
            ),
            ToolResult::new(
                &never,
                ToolStatus::NotExecuted,
                "not executed: the turn was cancelled",
                false,
            ),
        ]),
    ]
    .into();
    let events = collect(&client, prompt).await;

    assert!(events.iter().all(Result::is_ok), "{events:?}");

    let responses = &server.requests()[0].body["contents"][1]["parts"];

    assert_eq!(responses.as_array().map(Vec::len), Some(3), "{responses}");
    assert_eq!(
        responses[1]["functionResponse"]["response"]["status"],
        json!("indeterminate")
    );
    assert_eq!(
        responses[2]["functionResponse"]["response"]["status"],
        json!("not_executed")
    );
}

#[tokio::test]
async fn parallel_result_groups_may_arrive_in_separate_turns() {
    let first = ToolCall::new("call_a", "read_file", json!({"path": "a"}));
    let second = ToolCall::new("call_b", "read_file", json!({"path": "b"}));
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("STOP")])]).await;
    let client = loopback(&server).await;
    let mut prompt = request(MODEL);

    prompt.messages = vec![
        Message::assistant(vec![
            Content::ToolCall(first.clone()),
            Content::ToolCall(second.clone()),
        ]),
        Message::tool_results([ToolResult::new(&first, ToolStatus::Ok, "first", false)]),
        Message::tool_results([ToolResult::new(&second, ToolStatus::Ok, "second", false)]),
    ]
    .into();
    let events = collect(&client, prompt).await;

    assert!(events.iter().all(Result::is_ok), "{events:?}");

    let contents = &server.requests()[0].body["contents"];

    // One merged answer turn for the batch, in the order the results arrived.
    assert_eq!(
        contents[1]["parts"],
        json!([
            {"functionResponse": {"id": "call_a", "name": "read_file",
                                  "response": {"name": "read_file", "status": "ok", "content": "first"}}},
            {"functionResponse": {"id": "call_b", "name": "read_file",
                                  "response": {"name": "read_file", "status": "ok", "content": "second"}}}
        ]),
        "{contents}"
    );
    assert_eq!(contents.as_array().map(Vec::len), Some(2), "{contents}");
}

#[tokio::test]
async fn a_partial_usage_frame_never_presents_a_subset_as_a_total() {
    // Only the cached and thought subsets are reported: the prompt and candidate
    // counts stay unknown instead of becoming zero-based totals.
    let server = FakeServer::start(vec![Reply::sse(vec![
        text_frame("partial"),
        usage_frame(json!({
            "toolUsePromptTokenCount": 7,
            "cachedContentTokenCount": 3,
            "thoughtsTokenCount": 5
        })),
        finish_frame("STOP"),
        // A metadata frame with no count at all adds nothing.
        usage_frame(json!({"trafficType": "ON_DEMAND"})),
    ])])
    .await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;
    let usage = events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::Usage(usage)) => Some(usage.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(usage.len(), 1, "one usage record: {events:?}");
    assert_eq!(usage[0].input_tokens, None);
    assert_eq!(usage[0].output_tokens, None);
    assert_eq!(usage[0].context_tokens(), None);
    assert_eq!(usage[0].cache_read_tokens, Some(3));
    assert_eq!(usage[0].reasoning_tokens, Some(5));
}

// --- stream validation ---------------------------------------------------

#[tokio::test]
async fn a_fragmented_stream_reports_one_cumulative_usage() {
    let first_usage = json!({
        "promptTokenCount": 100,
        "toolUsePromptTokenCount": 5,
        "cachedContentTokenCount": 60,
        "candidatesTokenCount": 10,
        "thoughtsTokenCount": 4,
        "totalTokenCount": 119
    });
    let payload = [
        text_frame("Hel"),
        text_frame("lo"),
        usage_frame(first_usage.clone()),
        frame(json!({
            "candidates": [{"content": {"role": "model", "parts": []}, "finishReason": "STOP"}],
            "usageMetadata": first_usage
        })),
        // Cumulative usage may follow the finish frame in a trailer of its own.
        usage_frame(
            json!({"candidatesTokenCount": 12, "thoughtsTokenCount": 4, "totalTokenCount": 121}),
        ),
    ]
    .concat();
    let server = FakeServer::start(vec![Reply::sse(chunked(payload, 3))]).await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;
    let usage = events
        .iter()
        .filter_map(|event| match event {
            Ok(ProviderEvent::Usage(usage)) => Some(usage.clone()),
            _ => None,
        })
        .collect::<Vec<_>>();

    assert_eq!(texts(&events), "Hello", "{events:?}");
    assert_eq!(finished(&events), FinishReason::Stop);
    assert_eq!(usage.len(), 1, "one final cumulative usage: {events:?}");
    assert_eq!(usage[0].input_tokens, Some(105));
    assert_eq!(usage[0].output_tokens, Some(16));
    assert_eq!(usage[0].cache_read_tokens, Some(60));
    assert_eq!(usage[0].reasoning_tokens, Some(4));
    assert_eq!(usage[0].cost_usd, None, "no cost is fabricated");
    assert_eq!(usage[0].context_tokens(), Some(121));
}

#[tokio::test]
async fn a_text_only_length_finish_is_reported_as_length() {
    let server = FakeServer::start(vec![Reply::sse(vec![
        text_frame("half a thought"),
        finish_frame("MAX_TOKENS"),
    ])])
    .await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;

    assert_eq!(texts(&events), "half a thought");
    assert_eq!(finished(&events), FinishReason::Length);
}

#[tokio::test]
async fn a_continuation_finish_is_not_resumed() {
    let server = FakeServer::start(vec![Reply::sse(vec![
        text_frame("part"),
        finish_frame("CONTINUATION"),
    ])])
    .await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;

    assert_eq!(finished(&events), FinishReason::Length);
    assert_eq!(
        server.requests().len(),
        1,
        "a continuation finish never re-sends the request"
    );
}

#[tokio::test]
async fn a_malformed_finish_dispatches_nothing() {
    let parts = vec![call_part(
        Some("call_1"),
        "read_file",
        json!({"path": "a"}),
        None,
    )];
    let server = FakeServer::start(vec![Reply::sse(vec![call_frame(
        parts,
        "MALFORMED_FUNCTION_CALL",
    )])])
    .await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;
    let message = failure(&events);

    assert!(message.contains("MALFORMED_FUNCTION_CALL"), "{message}");
    assert!(calls(&events).is_empty());
    assert!(!message.contains("skip_thought_signature_validator"));
}

#[tokio::test]
async fn a_length_finish_with_calls_dispatches_nothing() {
    let parts = vec![call_part(
        Some("call_1"),
        "read_file",
        json!({"path": "a"}),
        None,
    )];
    let server = FakeServer::start(vec![Reply::sse(vec![call_frame(parts, "MAX_TOKENS")])]).await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;

    assert!(calls(&events).is_empty(), "{events:?}");
    assert!(failure(&events).contains("output limit"), "{events:?}");
}

#[tokio::test]
async fn a_truncated_stream_dispatches_nothing() {
    let parts = vec![call_part(
        Some("call_1"),
        "read_file",
        json!({"path": "a"}),
        None,
    )];
    let mut frame = sse_frame(
        &json!({
            "candidates": [{"content": {"role": "model", "parts": parts}}]
        })
        .to_string(),
    );
    // Drop the frame terminator: the connection ends mid-response.
    frame.truncate(frame.len() - 1);
    let server = FakeServer::start(vec![Reply::sse(vec![frame.into_bytes()])]).await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;

    assert!(calls(&events).is_empty(), "{events:?}");
    assert!(
        events.iter().any(|event| matches!(
            event,
            Err(error) if matches!(error.unclassified(), ProviderError::IncompleteStream(_))
        )),
        "{events:?}"
    );
}

#[tokio::test]
async fn a_blocked_prompt_is_reported_as_a_policy_failure() {
    let server = FakeServer::start(vec![Reply::sse(vec![frame(json!({
        "promptFeedback": {"blockReason": "SAFETY", "blockReasonMessage": "blocked by policy"}
    }))])])
    .await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;
    let error = events
        .iter()
        .find_map(|event| event.as_ref().err())
        .expect("a policy error");

    assert_eq!(error.category(), Some(ProviderFailure::PolicyBlocked));
    assert!(error.to_string().contains("SAFETY"), "{error}");
}

#[tokio::test]
async fn a_withheld_finish_is_a_policy_failure() {
    let server = FakeServer::start(vec![Reply::sse(vec![finish_frame("SAFETY")])]).await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;
    let error = events
        .iter()
        .find_map(|event| event.as_ref().err())
        .expect("a policy error");

    assert_eq!(error.category(), Some(ProviderFailure::PolicyBlocked));
}

#[tokio::test]
async fn an_extra_candidate_is_rejected() {
    let server = FakeServer::start(vec![Reply::sse(vec![frame(json!({
        "candidates": [
            {"content": {"role": "model", "parts": [{"text": "one"}]}, "index": 0},
            {"content": {"role": "model", "parts": [{"text": "two"}]}, "index": 1}
        ]
    }))])])
    .await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;

    assert!(failure(&events).contains("candidate"), "{events:?}");
}

#[tokio::test]
async fn an_in_band_error_frame_is_classified_without_echoing_the_body() {
    let server = FakeServer::start(vec![Reply::sse(vec![frame(json!({
        "error": {"code": 429, "message": "quota exceeded", "status": "RESOURCE_EXHAUSTED"}
    }))])])
    .await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;
    let error = events
        .iter()
        .find_map(|event| event.as_ref().err())
        .expect("an error");

    assert!(
        matches!(error.unclassified(), ProviderError::RateLimited { .. }),
        "{error}"
    );
    let rendered = error.to_string();

    assert!(!rendered.contains(KEY), "{rendered}");
    assert!(!rendered.contains("RESOURCE_EXHAUSTED"), "{rendered}");
}

#[tokio::test]
async fn a_redirect_is_not_followed() {
    let server = FakeServer::start(vec![
        Reply::status(302, "").with_header("location", "http://[IP_ADDRESS]:1/elsewhere"),
    ])
    .await;
    let client = loopback(&server).await;
    let events = collect(&client, request(MODEL)).await;
    let message = failure(&events);

    assert!(message.contains("302"), "{message}");
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn a_stalled_stream_fails_within_its_idle_deadline() {
    use std::time::Instant;

    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");

    tokio::spawn(async move {
        let mut held = Vec::new();

        while let Ok((stream, _)) = listener.accept().await {
            held.push(stream);
        }
    });

    let client = GoogleClient::with_loopback_api_base(&format!("http://{address}"), KEY)
        .expect("client")
        .with_stream_idle_timeout(Duration::from_millis(150));
    let started = Instant::now();
    let events = collect(&client, request(MODEL)).await;

    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, Err(ProviderError::Transport(message)) if message.contains("sent nothing"))),
        "{events:?}"
    );
}

#[tokio::test]
async fn dropping_the_stream_closes_the_connection_and_dispatches_nothing() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let address = listener.local_addr().expect("address");
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.expect("accept");
        let mut request = Vec::new();
        let mut chunk = [0_u8; 1024];

        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = socket.read(&mut chunk).await.expect("read request");

            assert!(read > 0, "the client closed before sending a request");
            request.extend_from_slice(&chunk[..read]);
        }

        socket
            .write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
                  Cache-Control: no-cache\r\n\r\n",
            )
            .await
            .expect("write headers");
        // A text delta, then a buffered call that must never be dispatched.
        socket
            .write_all(&text_frame("working"))
            .await
            .expect("text");
        socket
            .write_all(&call_frame(
                vec![call_part(
                    Some("call_1"),
                    "read_file",
                    json!({"path": "a"}),
                    None,
                )],
                "STOP",
            ))
            .await
            .expect("call");
        socket.flush().await.expect("flush");

        let closed = tokio::time::timeout(Duration::from_secs(5), socket.read(&mut chunk)).await;

        assert!(
            matches!(closed, Ok(Ok(0))),
            "the abandoned connection stayed open: {closed:?}"
        );
    });

    let client =
        GoogleClient::with_loopback_api_base(&format!("http://{address}"), KEY).expect("client");
    let mut stream = client.stream(request(MODEL));
    let first = stream.next().await.expect("first event").expect("text");

    assert!(matches!(first, ProviderEvent::TextDelta(_)));

    drop(stream);
    tokio::time::timeout(Duration::from_secs(10), server)
        .await
        .expect("the server saw the close")
        .expect("server task");
}

#[tokio::test]
async fn an_empty_key_is_reported_as_missing_credentials() {
    let error = GoogleClient::new("  ").expect_err("blank key");

    assert!(matches!(error, ProviderError::MissingCredentials));
}

#[tokio::test]
async fn the_loopback_seam_refuses_a_public_origin() {
    let error = GoogleClient::with_loopback_api_base("https://example.test/v1beta", KEY)
        .expect_err("public origin");

    assert!(error.to_string().contains("loopback"), "{error}");
}

#[tokio::test]
async fn implicit_cache_prefix_fields_stay_byte_identical_across_turns() {
    let reply = || {
        Reply::sse(vec![
            text_frame("ok"),
            usage_frame(json!({
                "promptTokenCount": 4096,
                "candidatesTokenCount": 4,
                "cachedContentTokenCount": 3000
            })),
            finish_frame("STOP"),
        ])
    };
    let server = FakeServer::start(vec![reply(), reply()]).await;
    let client = GoogleClient::with_loopback_api_base(&server.base_url(), KEY).expect("client");

    let mut req = request(MODEL);
    req.reasoning = ReasoningEffort::Medium;
    req.tools = vec![
        ToolSpec {
            name: "alpha".to_owned(),
            description: "First tool".to_owned(),
            parameters: json!({"type": "object", "properties": {"a": {"type": "string"}}}),
        },
        ToolSpec {
            name: "beta".to_owned(),
            description: "Second tool".to_owned(),
            parameters: json!({"type": "object", "properties": {"b": {"type": "integer"}}}),
        },
    ];

    let _: Vec<_> = client.stream(req.clone()).collect().await;

    let messages = std::sync::Arc::make_mut(&mut req.messages);
    messages.push(Message::assistant(vec![Content::text("ok")]));
    messages.push(Message::user_text("follow-up"));

    let _: Vec<_> = client.stream(req).collect().await;

    let recorded = server.requests();
    assert_eq!(recorded.len(), 2);

    let first = &recorded[0].body;
    let second = &recorded[1].body;

    assert_eq!(
        serde_json::to_string(&first["systemInstruction"]).unwrap(),
        serde_json::to_string(&second["systemInstruction"]).unwrap(),
        "systemInstruction must stay byte-identical for implicit caching"
    );
    assert_eq!(
        serde_json::to_string(&first["tools"]).unwrap(),
        serde_json::to_string(&second["tools"]).unwrap(),
        "tool declarations must stay byte-identical for implicit caching"
    );
    assert_eq!(
        serde_json::to_string(&first["generationConfig"]).unwrap(),
        serde_json::to_string(&second["generationConfig"]).unwrap(),
        "generationConfig must stay byte-identical for implicit caching"
    );
    assert_eq!(
        serde_json::to_string(&first["contents"][0]).unwrap(),
        serde_json::to_string(&second["contents"][0]).unwrap(),
        "prior conversation prefix must stay byte-identical"
    );
}
