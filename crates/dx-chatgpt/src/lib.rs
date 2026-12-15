//! ChatGPT subscription inference using the public Responses API.
mod request;
mod response;
mod usage;
pub use usage::UsageWindow;

use std::{collections::HashSet, sync::Arc, time::Duration};

use async_trait::async_trait;
use dx_core::provider::ProviderStream;
use dx_core::provider::ReasoningProfile;
use dx_core::{ModelInfo, Provider, ProviderError, ProviderEvent, ProviderRequest, Secret};
use dx_http::ProxyPolicy;
use dx_http::client::{
    ClientPolicy, HttpStream, build_client_with_proxy, read_capped_body, transport_error,
};
use dx_http::sse::SseDecoder;
use dx_openai::error::{bounded_error_body, status_error};
use dx_openai::{MAX_MODEL_CATALOG_BYTES, STREAM_IDLE_TIMEOUT, stalled};
use futures_util::StreamExt;
use serde::Deserialize;

pub const PROVIDER_ID: &str = "chatgpt";
const ORIGIN: &str = "https://api.openai.com";
pub const CATALOG_ENDPOINT: &str = "https://api.openai.com/v1/models";
type Sender = tokio::sync::mpsc::Sender<Result<ProviderEvent, ProviderError>>;

#[async_trait]
pub trait SubscriptionCredentials: Send + Sync {
    async fn access_token(&self) -> Result<Secret, ProviderError>;
}

#[derive(Clone)]
pub struct ChatGptClient {
    http: reqwest::Client,
    origin: String,
    credentials: Arc<dyn SubscriptionCredentials>,
}

impl ChatGptClient {
    pub fn new(credentials: Arc<dyn SubscriptionCredentials>) -> Result<Self, ProviderError> {
        Self::new_with_proxy(credentials, &ProxyPolicy::default())
    }

    pub fn new_with_proxy(
        credentials: Arc<dyn SubscriptionCredentials>,
        proxy: &ProxyPolicy,
    ) -> Result<Self, ProviderError> {
        Self::with_credentials(ORIGIN, credentials, proxy)
    }

    fn with_credentials(
        origin: &str,
        credentials: Arc<dyn SubscriptionCredentials>,
        proxy: &ProxyPolicy,
    ) -> Result<Self, ProviderError> {
        Ok(Self {
            // Fixed origin, no redirects, and no implicit retries: the token is
            // only valid for this host, and a generation request the caller did
            // not ask to repeat is never repeated.
            http: build_client_with_proxy(ClientPolicy::FIXED_ORIGIN, proxy)?,
            origin: origin.into(),
            credentials,
        })
    }

    async fn pump(&self, request: ProviderRequest, sender: &Sender) -> Result<(), ProviderError> {
        request.set_route(PROVIDER_ID);
        let body = request::body(&request)?;
        let url = format!("{}/v1/responses", self.origin);
        let idle = STREAM_IDLE_TIMEOUT;
        let token = self.credentials.access_token().await?;
        if sender.is_closed() {
            return Err(ProviderError::Cancelled);
        }
        request.set_context_with(|| dx_core::metrics::context::chatgpt(&body));

        request.begin_transport_attempt();
        let response = tokio::time::timeout(
            idle,
            self.http
                .post(url)
                .bearer_auth(token.expose())
                .json(&body)
                .send(),
        )
        .await
        .map_err(|_| stalled(idle))?
        .map_err(transport_error)?;
        if !response.status().is_success() {
            return Err(rejection(response).await);
        }

        let mut bytes = response.bytes_stream();
        let mut decoder = SseDecoder::new();
        let mut state = response::Assembler::default();
        loop {
            let chunk = tokio::time::timeout(idle, bytes.next())
                .await
                .map_err(|_| stalled(idle))?;
            let frames = if let Some(chunk) = &chunk {
                decoder.push(
                    chunk
                        .as_ref()
                        .map_err(|_| response::malformed("failed to read stream bytes"))?,
                )
            } else {
                decoder.finish()
            }
            .map_err(|error| response::malformed(&error.to_string()))?;
            for frame in frames {
                let (events, done) = state.event(&frame.data)?;
                for event in events {
                    request.observe_event(&event);
                    sender
                        .send(Ok(event))
                        .await
                        .map_err(|_| ProviderError::Cancelled)?;
                }
                if done {
                    return Ok(());
                }
            }
            if chunk.is_none() {
                return Err(response::malformed(
                    "stream ended before a terminal response",
                ));
            }
        }
    }
}

async fn rejection(response: reqwest::Response) -> ProviderError {
    let status = response.status().as_u16();
    let body = bounded_error_body(response).await;
    let error: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let message = subscription_error(error["error"]["code"].as_str())
        .map(|(_, message)| message)
        .unwrap_or(match status {
            401 => "ChatGPT credentials rejected; reconnect with `dx login chatgpt`",
            403 => "ChatGPT plan use denied; check account and workspace permissions",
            404 => "Model not found on the ChatGPT subscription route",
            429 => "ChatGPT plan limit reached; check ChatGPT Settings → Usage",
            _ => "ChatGPT subscription request failed",
        });
    status_error(status, message.into(), None)
        .classified(dx_openai::error::structured_failure(&error["error"]))
}

fn subscription_error(code: Option<&str>) -> Option<(&'static str, &'static str)> {
    // Only fixed strings may cross the diagnostics boundary. Even the code
    // itself can contain arbitrary server-supplied data.
    Some(match code? {
        "rate_limit_exceeded" => (
            "rate_limited",
            "ChatGPT rate limit reached (rate_limit_exceeded); try again later",
        ),
        "server_error" => (
            "server_error",
            "ChatGPT server error (server_error); try again later",
        ),
        "insufficient_quota" => (
            "insufficient_quota",
            "ChatGPT quota exhausted (insufficient_quota); check account usage",
        ),
        "context_length_exceeded" => (
            "context_length_exceeded",
            "ChatGPT context limit reached (context_length_exceeded); compact the session",
        ),
        "content_policy_violation" | "content_filter" => (
            "content_filter",
            "ChatGPT blocked this request under its content policy",
        ),
        "subscription_sharing_user_not_eligible" => (
            "plan_ineligible",
            "This ChatGPT account or workspace is not eligible for plan use",
        ),
        "subscription_sharing_usage_limit_exceeded" => (
            "plan_limit",
            "ChatGPT plan limit reached; check ChatGPT Settings → Usage",
        ),
        "subscription_sharing_usage_unavailable" | "subscription_sharing_user_unavailable" => (
            "plan_unavailable",
            "ChatGPT plan usage is temporarily unavailable",
        ),
        "subscription_sharing_invalid_user" => (
            "invalid_credentials",
            "ChatGPT account credentials rejected; reconnect with `dx login chatgpt`",
        ),
        "subscription_sharing_unsupported_capability"
        | "subscription_sharing_route_not_supported" => (
            "unsupported_capability",
            "ChatGPT plan does not support this request or capability",
        ),
        _ => return None,
    })
}

#[derive(Deserialize)]
struct ModelList {
    models: Vec<ModelId>,
}

#[derive(Deserialize)]
struct ModelId {
    slug: String,
    display_name: Option<String>,
    visibility: String,
    /// `false` marks a row the account can see but the API cannot serve.
    #[serde(default)]
    supported_in_api: Option<bool>,
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default)]
    input_modalities: Option<Vec<String>>,
    #[serde(default)]
    supported_reasoning_levels: Option<Vec<ReasoningLevel>>,
}

/// One reasoning level the subscription route advertises for a model.
#[derive(Deserialize)]
struct ReasoningLevel {
    #[serde(default)]
    effort: String,
}

#[async_trait]
impl Provider for ChatGptClient {
    async fn list_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let deadline = Duration::from_secs(30);
        tokio::time::timeout(deadline, async {
            let token = self.credentials.access_token().await?;
            let response = self
                .http
                .get(format!("{}/v1/models", self.origin))
                .bearer_auth(token.expose())
                .send()
                .await
                .map_err(transport_error)?;
            if !response.status().is_success() {
                return Err(rejection(response).await);
            }
            let body = read_capped_body(response, MAX_MODEL_CATALOG_BYTES).await?;
            let list: ModelList = serde_json::from_slice(&body)
                .map_err(|_| response::malformed("invalid model catalog"))?;
            let mut seen = HashSet::new();
            Ok(list
                .models
                .into_iter()
                .filter(|model| {
                    model.visibility == "list"
                        && model.supported_in_api != Some(false)
                        && !model.slug.trim().is_empty()
                        && seen.insert(model.slug.clone())
                })
                .map(|model| {
                    // The catalog is the only source of these capabilities, so
                    // an absent list means the route offers no reasoning at all
                    // rather than dx's unknown-model guess.
                    let efforts = model
                        .supported_reasoning_levels
                        .unwrap_or_default()
                        .into_iter()
                        .map(|level| level.effort)
                        .filter(|effort| !effort.trim().is_empty())
                        .collect::<Vec<_>>();

                    ModelInfo {
                        id: model.slug,
                        provider: Some(PROVIDER_ID.into()),
                        name: model.display_name,
                        context_length: model.context_window.filter(|window| *window > 0),
                        // ChatGPT does not publish an output limit, so the
                        // configured budget applies locally only.
                        max_output_tokens: None,
                        supports_images: model.input_modalities.map(|modalities| {
                            modalities.iter().any(|modality| modality == "image")
                        }),
                        supports_reasoning: Some(!efforts.is_empty()),
                        reasoning: Some(ReasoningProfile::from_efforts(&efforts, false)),
                        prompt_price: None,
                        completion_price: None,
                    }
                })
                .collect())
        })
        .await
        .map_err(|_| stalled(deadline))?
    }

    fn stream(&self, request: ProviderRequest) -> ProviderStream {
        let (sender, receiver) = tokio::sync::mpsc::channel(32);
        let client = self.clone();
        let task = tokio::spawn(async move {
            if let Err(error) = client.pump(request, &sender).await {
                let _ = sender.send(Err(error)).await;
            }
        });
        Box::pin(HttpStream::new(receiver, task))
    }
}

#[cfg(test)]
mod tests {
    use dx_core::tool::{ToolCall, ToolResult, ToolSpec, ToolStatus};
    use dx_core::{
        Content, FinishReason, Message, Provider, ProviderEvent, ProviderRequest, ReasoningEffort,
    };
    use dx_http::ProxyPolicy;
    use dx_openai::test_support::{FakeServer, Reply, chunked, sse_frame};
    use futures_util::StreamExt;
    use serde_json::{Value, json};

    use crate::{ChatGptClient, SubscriptionCredentials};

    struct FakeCredentials;

    #[async_trait::async_trait]
    impl SubscriptionCredentials for FakeCredentials {
        async fn access_token(&self) -> Result<dx_openai::Secret, dx_core::ProviderError> {
            Ok(dx_openai::Secret::new("test-key"))
        }
    }

    fn client(server: &FakeServer) -> ChatGptClient {
        ChatGptClient::with_credentials(
            &server.base_url(),
            std::sync::Arc::new(FakeCredentials),
            &ProxyPolicy::direct(),
        )
        .unwrap()
    }

    fn request() -> ProviderRequest {
        ProviderRequest {
            model: "gpt-5-mini".into(),
            system: "instructions".into(),
            messages: vec![Message::user_text("go")].into(),
            tools: vec![ToolSpec {
                name: "read_file".into(),
                description: "Read".into(),
                parameters: json!({"type":"object"}),
            }],
            max_output_tokens: Some(2048),
            reasoning: ReasoningEffort::Low,
            reasoning_value: None,
            session_id: None,
            cache_policy: dx_core::CachePolicy::Default,
            measurement: None,
            automatic_retries: true,
        }
    }

    fn sse(events: &[Value]) -> Reply {
        let payload: String = events
            .iter()
            .map(|event| sse_frame(&event.to_string()))
            .collect();
        Reply::sse(chunked(payload.into_bytes(), 13))
    }

    #[tokio::test]
    async fn tool_round_trip_and_usage() {
        let item = json!({"type":"function_call","id":"fc_1","call_id":"call_openai","namespace":"dx","name":"read_file","arguments":"{\"path\":\"a\"}"});
        let mut added = item.clone();
        added["arguments"] = json!("");
        let server = FakeServer::start(vec![sse(&[
        json!({"type":"response.reasoning_summary_text.delta","delta":"Thinking"}),
        json!({"type":"response.output_item.added","output_index":0,"item":added}),
        json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"{\"path\":"}),
        json!({"type":"response.function_call_arguments.delta","item_id":"fc_1","delta":"\"a\"}"}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"status":"completed","output":[item],"usage":{"input_tokens":10,"output_tokens":8,"input_tokens_details":{"cached_tokens":4,"cache_write_tokens":6},"output_tokens_details":{"reasoning_tokens":3}}}}),
    ]), sse(&[
        json!({"type":"response.output_text.delta","delta":"done"}),
        json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
    ])]).await;
        let client = client(&server);
        let mut request = request();
        let events: Vec<_> = client
            .stream(request.clone())
            .map(Result::unwrap)
            .collect()
            .await;
        let [
            ProviderEvent::ReasoningDelta(summary),
            ProviderEvent::ToolCallComplete(call),
            ProviderEvent::Usage(usage),
            ProviderEvent::Finished(FinishReason::ToolCalls),
        ] = events.as_slice()
        else {
            panic!("unexpected events: {events:?}")
        };
        assert_eq!(summary, "Thinking");
        assert_eq!(usage.cache_read_tokens, Some(4));
        assert_eq!(usage.cache_write_tokens, Some(6));
        assert_eq!(usage.reasoning_tokens, Some(3));
        let legacy = ToolCall::new("legacy/1", "read_file", json!({}));
        for call in [call, &legacy] {
            let messages = std::sync::Arc::make_mut(&mut request.messages);

            messages.push(Message::assistant(vec![Content::ToolCall(call.clone())]));
            messages.push(Message::tool_results([ToolResult::new(
                call,
                ToolStatus::Ok,
                "read",
                false,
            )]));
        }
        std::sync::Arc::make_mut(&mut request.messages).push(Message::assistant(vec![
            Content::text("previous assistant text"),
        ]));
        let events: Vec<_> = client.stream(request).map(Result::unwrap).collect().await;
        assert_eq!(events[0], ProviderEvent::TextDelta("done".into()));
        let records = server.requests();
        assert_eq!(records[0].path, "/v1/responses");
        assert_eq!(records[0].authorization.as_deref(), Some("Bearer test-key"));
        let body = &records[1].body;
        assert_eq!(body["store"], false);
        assert_eq!(body["reasoning"], json!({"effort": "low"}));
        assert!(body.get("max_output_tokens").is_none());
        assert_eq!(body["tools"][0]["type"], "namespace");
        assert_eq!(body["tools"][0]["name"], "dx");
        assert_eq!(body["tools"][0]["tools"][0]["strict"], false);
        assert_eq!(body["input"][1]["call_id"], "call_openai");
        assert_eq!(body["input"][1]["call_id"], body["input"][2]["call_id"]);
        assert_ne!(body["input"][3]["call_id"], "legacy/1");
        assert_eq!(body["input"][3]["call_id"], body["input"][4]["call_id"]);
        assert_eq!(
            body["input"][5],
            json!({"role":"assistant","content":"previous assistant text"})
        );
        assert!(!body.to_string().contains("Thinking"));
    }

    #[tokio::test]
    async fn a_search_activates_only_the_selected_schema_in_the_responses_namespace() {
        #[derive(Clone, Copy)]
        struct Deferred(&'static str);

        #[async_trait::async_trait]
        impl dx_core::Tool for Deferred {
            fn spec(&self) -> ToolSpec {
                ToolSpec {
                    name: self.0.to_owned(),
                    description: "Fixture".to_owned(),
                    parameters: json!({"type": "object", "required": ["id"]}),
                }
            }

            fn schema_deferred(&self) -> bool {
                true
            }

            async fn execute(
                &self,
                _: &ToolCall,
                _: &dx_core::ToolContext,
            ) -> Result<dx_core::ToolOutput, dx_core::ToolError> {
                panic!("a search must not dispatch the remote tool")
            }
        }

        let item = json!({
            "type": "function_call", "id": "fc_1", "call_id": "call_search",
            "namespace": "dx", "name": "tool_search", "arguments": "{\"query\":\"lookup\"}"
        });
        let server = FakeServer::start(vec![
            sse(&[
                json!({"type":"response.output_item.added","output_index":0,"item":item}),
                json!({"type":"response.output_item.done","output_index":0,"item":item}),
                json!({"type":"response.completed","response":{"status":"completed","output":[item]}}),
            ]),
            sse(&[
                json!({"type":"response.output_text.delta","delta":"done"}),
                json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
            ]),
        ]).await;
        let mut tools = dx_core::ToolRegistry::new();
        tools.register(dx_core::tool_search::ToolSearch);
        tools.register(Deferred("mcp__test__lookup"));
        tools.register(Deferred("mcp__test__other"));
        let agent = dx_core::Agent::new(
            std::sync::Arc::new(client(&server)),
            std::sync::Arc::new(tools),
            dx_core::Policy::new(dx_core::Mode::Coding),
            dx_core::AgentConfig::new("gpt-5-mini", "system"),
            dx_core::ToolContext::new("/tmp/project".into(), "/tmp/project".into()),
        );
        let mut conversation = dx_core::Conversation::new();
        conversation.push_user_text("go");
        let (events, _) = dx_core::EventEmitter::channel();
        agent
            .run(&mut conversation, &events, &Default::default())
            .await
            .unwrap();

        let requests = server.requests();
        let tools = |index: usize| {
            requests[index].body["tools"][0]["tools"]
                .as_array()
                .unwrap()
        };
        assert_eq!(tools(0).len(), 1);
        assert_eq!(tools(0)[0]["name"], "tool_search");
        assert_eq!(tools(1).len(), 2);
        let selected = tools(1)
            .iter()
            .find(|tool| tool["name"] == "mcp__test__lookup")
            .unwrap();
        assert_eq!(selected["parameters"]["required"], json!(["id"]));
        assert!(!requests[1].body.to_string().contains("mcp__test__other"));
    }

    #[test]
    fn continuation_state_never_reaches_the_responses_wire() {
        // The Responses dialect spells local history as easy-input items, so opaque
        // state must neither add an item nor ride inside one.
        let mut with_state = request();

        with_state.messages = vec![
            Message::assistant(vec![Content::text("answer")]),
            Message::assistant(vec![
                Content::text("later"),
                Content::continuation(dx_core::Continuation::new(
                    "signed-provider",
                    "signed-model",
                    json!({ "opaque": "CONTINUATION-SENTINEL" }),
                )),
            ]),
            Message::assistant(vec![Content::continuation(dx_core::Continuation::new(
                "signed-provider",
                "signed-model",
                json!({ "opaque": "CONTINUATION-SENTINEL" }),
            ))]),
        ]
        .into();

        let mut without_state = request();

        without_state.messages = vec![
            Message::assistant(vec![Content::text("answer")]),
            Message::assistant(vec![Content::text("later")]),
        ]
        .into();

        let with_state = crate::request::body(&with_state).expect("body");
        let without_state = crate::request::body(&without_state).expect("body");

        assert_eq!(with_state, without_state);
        assert!(!with_state.to_string().contains("CONTINUATION-SENTINEL"));
    }

    #[tokio::test]
    async fn truncation_and_redirect_never_emit_tools_or_replay() {
        let server = FakeServer::start(vec![sse(&[json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","namespace":"dx","name":"read_file","arguments":"{}"}})]), Reply::status(307, "").with_header("Location", "/unexpected"), Reply::json("{}")]).await;
        let client = client(&server);
        for _ in 0..2 {
            let events: Vec<_> = client.stream(request()).collect().await;
            assert!(matches!(events.as_slice(), [Err(_)]), "{events:?}");
        }
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn catalog_uses_subscription_visibility_and_quota_denial_is_not_retried() {
        let server = FakeServer::start(vec![
        Reply::json(r#"{"models":[{"slug":"gpt-5-mini","display_name":"Mini","visibility":"list"},{"slug":"hidden","display_name":"Hidden","visibility":"hide"},{"slug":"unknown-model","display_name":"New","visibility":"list"}]}"#),
        Reply::status(
            429,
            r#"{"error":{"code":"insufficient_quota","message":"secret body"}}"#,
        )
        .with_header("Retry-After", "0"),
        Reply::json("{}"),
    ])
    .await;
        let client = client(&server);
        let models = client.list_models().await.unwrap();
        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["gpt-5-mini", "unknown-model"]
        );
        let events: Vec<_> = client.stream(request()).collect().await;
        assert!(
            matches!(events.as_slice(), [Err(error)] if !error.to_string().contains("secret body"))
        );
        let records = server.requests();
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].method, "GET");
        assert_eq!(records[0].path, "/v1/models");
        assert_eq!(records[0].authorization.as_deref(), Some("Bearer test-key"));
    }

    #[tokio::test]
    async fn diagnostics_distinguish_terminal_failures_without_echoing_provider_data() {
        let server = FakeServer::start(vec![
            sse(&[json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"content_filter"},"output":"private"}})]),
            sse(&[json!({"type":"response.cancelled"})]),
            sse(&[json!({"type":"response.failed","response":{"error":{"code":"server_error","message":"private"}}})]),
            sse(&[json!({"type":"error","code":"rate_limit_exceeded"})]),
            Reply::status(429, r#"{"error":{"code":"rate_limit_exceeded","message":"private"}}"#),
            sse(&[json!({"type":"error","error":{"code":"private_code"}})]),
            sse(&[json!({"type":"response.failed","response":{"error":{"message":"private"}}})]),
        ]).await;
        let client = client(&server);

        for expected in [
            "content policy",
            "cancelled",
            "server_error",
            "rate_limit_exceeded",
            "rate_limit_exceeded",
            "stream error",
            "response.failed",
        ] {
            let events: Vec<_> = client.stream(request()).collect().await;
            let [Err(error)] = events.as_slice() else {
                panic!("expected terminal failure")
            };
            let message = error.to_string();
            assert!(
                message.contains(expected) && !message.contains("private"),
                "{message}"
            );
            assert!(!message.contains("failed or was cancelled"));
        }
    }

    #[tokio::test]
    async fn quota_events_and_transient_responses_do_not_retry_or_leak_the_body() {
        let server = FakeServer::start(vec![
            sse(&[json!({"type":"response.failed", "response":{"error":{
                "code":"subscription_sharing_usage_limit_exceeded", "message":"private quota body"
            }}})]),
            Reply::status(503, "private transient body").with_header("Retry-After", "0"),
            Reply::json("{}"),
        ])
        .await;
        let client = client(&server);
        for expected in [
            "ChatGPT plan limit reached",
            "ChatGPT subscription request failed",
        ] {
            let events: Vec<_> = client.stream(request()).collect().await;
            assert!(
                matches!(events.as_slice(), [Err(error)] if error.to_string().contains(expected)
            && !error.to_string().contains("private"))
            );
        }
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn a_foreign_function_namespace_cannot_dispatch_local_tools() {
        let item = json!({"type":"function_call","id":"fc_1","call_id":"call_1","namespace":"foreign","name":"read_file","arguments":"{}"});
        let server = FakeServer::start(vec![sse(&[
            json!({"type":"response.output_item.added","output_index":0,"item":item}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            json!({"type":"response.completed","response":{"status":"completed","output":[item]}}),
        ])])
        .await;
        let events: Vec<_> = client(&server).stream(request()).collect().await;
        assert!(
            matches!(events.as_slice(), [Err(error)] if error.to_string().contains("unknown function namespace"))
        );
    }

    #[tokio::test]
    async fn output_exhaustion_cannot_dispatch_a_partial_call() {
        let server = FakeServer::start(vec![sse(&[
        json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","namespace":"dx","name":"read_file","arguments":"{"}}),
        json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"}}}),
    ])]).await;
        let client = client(&server);
        let events: Vec<_> = client.stream(request()).map(Result::unwrap).collect().await;
        assert_eq!(events, [ProviderEvent::Finished(FinishReason::Length)]);
    }

    #[tokio::test]
    async fn metrics_limits_chatgpt_reads_only_reported_windows() {
        let server = FakeServer::start(vec![Reply::json(r#"{"rate_limit":{"allowed":true,"limit_reached":false,"primary_window":{"used_percent":30,"limit_window_seconds":18000,"reset_at":1900000000},"secondary_window":{"used_percent":0,"limit_window_seconds":604800}}}"#)]).await;
        let windows = client(&server)
            .read_limits(
                &server.base_url(),
                &dx_core::Secret::new("usage-only"),
                Some("workspace"),
            )
            .await
            .unwrap();
        assert_eq!(windows.len(), 2);
        assert_eq!(
            (
                windows[0].name,
                windows[0].percent_used,
                windows[0].reset_at
            ),
            ("rolling", 30, Some(1900000000))
        );
        assert_eq!(
            (
                windows[1].name,
                windows[1].percent_used,
                windows[1].reset_at
            ),
            ("weekly", 0, None)
        );
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
        assert_eq!(requests[0].path, "/backend-api/wham/usage");
        assert_eq!(
            requests[0].authorization.as_deref(),
            Some("Bearer usage-only")
        );
        assert_eq!(requests[0].header("chatgpt-account-id"), Some("workspace"));
    }

    #[tokio::test]
    async fn metrics_limits_chatgpt_monthly_and_backoff() {
        let server = FakeServer::start(vec![
            Reply::json(r#"{"rate_limit":{"primary_window":{"used_percent":100,"limit_window_seconds":2592000},"secondary_window":null}}"#),
            Reply::status(429, "private").with_header("Retry-After","7"),
        ]).await;
        let token = dx_core::Secret::new("usage-only");
        let client = client(&server);
        let windows = client
            .read_limits(&server.base_url(), &token, None)
            .await
            .unwrap();
        assert_eq!(windows.len(), 1);
        assert!(windows[0].limited && windows[0].name == "monthly");
        assert!(matches!(
            client.read_limits(&server.base_url(), &token, None).await,
            Err(dx_core::ProviderError::RateLimited {
                retry_after_ms: Some(7000),
                ..
            })
        ));
    }

    #[tokio::test]
    async fn metrics_limits_chatgpt_rejects_bad_data_and_redirects() {
        for reply in [
            Reply::json("{}"),
            Reply::json(
                r#"{"rate_limit":{"primary_window":{"used_percent":101,"limit_window_seconds":18000}}}"#,
            ),
            Reply::status(307, "private").with_header("Location", "/other"),
            Reply::status(403, "private"),
        ] {
            let server = FakeServer::start(vec![reply, Reply::json("{}")]).await;
            let error = client(&server)
                .read_limits(
                    &server.base_url(),
                    &dx_core::Secret::new("usage-only"),
                    None,
                )
                .await
                .unwrap_err();
            assert!(!error.to_string().contains("private"));
            assert_eq!(server.requests().len(), 1);
        }
    }

    #[tokio::test]
    async fn catalog_capabilities_come_from_the_subscription_response() {
        let body = json!({
            "models": [
                {
                    "slug": "gpt-5",
                    "display_name": "GPT-5",
                    "visibility": "list",
                    "supported_in_api": true,
                    "context_window": 400000,
                    "input_modalities": ["text", "image"],
                    "supported_reasoning_levels": [
                        {"effort": "minimal"},
                        {"effort": "low"},
                        {"effort": "high"},
                        {"effort": "none"}
                    ]
                },
                {
                    "slug": "gpt-5",
                    "display_name": "GPT-5 (duplicate row)",
                    "visibility": "list"
                },
                {"slug": "retired", "display_name": "Retired", "visibility": "list", "supported_in_api": false},
                {"slug": "hidden", "display_name": "Hidden", "visibility": "hide"},
                {"slug": "legacy", "display_name": "Legacy", "visibility": "list"},
                {
                    "slug": "text-only",
                    "display_name": "Text",
                    "visibility": "list",
                    "context_window": 0,
                    "input_modalities": ["text"],
                    "supported_reasoning_levels": []
                }
            ]
        });
        let server = FakeServer::start(vec![Reply::json(body.to_string())]).await;
        let client = client(&server);
        let models = client.list_models().await.unwrap();

        assert_eq!(
            models
                .iter()
                .map(|model| model.id.as_str())
                .collect::<Vec<_>>(),
            ["gpt-5", "legacy", "text-only"]
        );

        let row = |id: &str| models.iter().find(|model| model.id == id).unwrap();

        let full = row("gpt-5");
        assert_eq!(full.name.as_deref(), Some("GPT-5"), "the first row wins");
        assert_eq!(full.provider.as_deref(), Some("chatgpt"));
        assert_eq!(full.context_length, Some(400_000));
        assert_eq!(full.max_output_tokens, None);
        assert_eq!(full.supports_images, Some(true));
        assert_eq!(full.supports_reasoning, Some(true));
        assert_eq!(
            full.reasoning.as_ref().unwrap().levels(),
            [
                ReasoningEffort::Default,
                ReasoningEffort::Off,
                ReasoningEffort::Minimal,
                ReasoningEffort::Low,
                ReasoningEffort::High
            ]
        );

        // A row with no capability fields keeps the conservative reading: no
        // window, no image claim, and no reasoning levels to pick from.
        let legacy = row("legacy");
        assert_eq!(legacy.context_length, None);
        assert_eq!(legacy.supports_images, None);
        assert_eq!(legacy.supports_reasoning, Some(false));
        assert_eq!(
            legacy.reasoning.as_ref().unwrap().levels(),
            [ReasoningEffort::Default]
        );

        // An empty level list means the route offers no reasoning, and a zero
        // window is not a window.
        let text_only = row("text-only");
        assert_eq!(text_only.context_length, None);
        assert_eq!(text_only.supports_images, Some(false));
        assert_eq!(text_only.supports_reasoning, Some(false));
        assert_eq!(
            text_only.reasoning.as_ref().unwrap().levels(),
            [ReasoningEffort::Default]
        );
        assert!(models.iter().all(|model| model.max_output_tokens.is_none()));
    }

    #[tokio::test]
    async fn the_selected_effort_is_the_only_reasoning_field_on_the_wire() {
        // (effort, mapped provider value, expected `reasoning` object)
        let cases: Vec<(ReasoningEffort, Option<&str>, Option<Value>)> = vec![
            (ReasoningEffort::Default, None, None),
            (ReasoningEffort::Off, None, Some(json!({"effort": "none"}))),
            (
                ReasoningEffort::Minimal,
                None,
                Some(json!({"effort": "minimal"})),
            ),
            (ReasoningEffort::Low, None, Some(json!({"effort": "low"}))),
            (
                ReasoningEffort::Medium,
                None,
                Some(json!({"effort": "medium"})),
            ),
            (ReasoningEffort::High, None, Some(json!({"effort": "high"}))),
            (
                ReasoningEffort::XHigh,
                None,
                Some(json!({"effort": "xhigh"})),
            ),
            (ReasoningEffort::Max, None, Some(json!({"effort": "max"}))),
            (
                ReasoningEffort::High,
                Some("catalog-spelling"),
                Some(json!({"effort": "catalog-spelling"})),
            ),
        ];
        let replies = cases
            .iter()
            .map(|_| {
                sse(&[json!({
                    "type": "response.completed",
                    "response": {"status": "completed", "output": []}
                })])
            })
            .collect();
        let server = FakeServer::start(replies).await;
        let client = client(&server);

        for (effort, value, _) in &cases {
            let mut request = request();
            request.reasoning = *effort;
            request.reasoning_value = value.map(str::to_owned);
            let _: Vec<_> = client.stream(request).collect().await;
        }

        let records = server.requests();

        assert_eq!(records.len(), cases.len());

        for (record, (effort, value, expected)) in records.iter().zip(&cases) {
            match expected {
                None => assert!(
                    record.body.get("reasoning").is_none(),
                    "{effort:?} with {value:?} sent {}",
                    record.body["reasoning"]
                ),
                Some(expected) => assert_eq!(
                    &record.body["reasoning"], expected,
                    "{effort:?} with {value:?} sent the wrong reasoning field"
                ),
            }

            assert!(
                record.body.get("max_output_tokens").is_none(),
                "the output budget stays local on this route"
            );
            assert_eq!(record.body["store"], false);
        }
    }

    #[test]
    fn prompt_cache_key_tracks_session_id_and_cache_policy() {
        let mut req = request();

        assert!(
            crate::request::body(&req)
                .unwrap()
                .get("prompt_cache_key")
                .is_none(),
            "missing session id omits prompt_cache_key"
        );

        req.session_id = Some("  sess-abc  ".into());
        assert_eq!(
            crate::request::body(&req).unwrap()["prompt_cache_key"],
            json!("dx:sess-abc")
        );

        req.cache_policy = dx_core::CachePolicy::Disable;
        assert!(
            crate::request::body(&req)
                .unwrap()
                .get("prompt_cache_key")
                .is_none(),
            "disabled cache policy omits prompt_cache_key"
        );
    }

    #[test]
    fn prompt_cache_key_is_capped_to_256_bytes_on_a_char_boundary() {
        let mut req = request();
        // A multi-byte tail proves the cap cuts on a boundary instead of panicking.
        req.session_id = Some(format!("{}{}", "a".repeat(250), "\u{00e9}".repeat(10)));
        req.cache_policy = dx_core::CachePolicy::Default;

        let body = crate::request::body(&req).unwrap();
        let key = body["prompt_cache_key"].as_str().unwrap();

        assert!(key.len() <= 256, "{key:?} is {} bytes", key.len());
        assert!(key.starts_with("dx:aaa"), "{key:?}");
        assert!(key.is_char_boundary(key.len()), "{key:?}");
    }
    #[tokio::test]
    async fn metrics_chatgpt_attempt_start_and_route() {
        use std::sync::{Arc, Mutex};

        use dx_core::metrics::{MeasurementContext, MeasurementV1, MetricsSink, Outcome, Purpose};

        struct RecordingSink {
            events: Mutex<Vec<MeasurementV1>>,
        }

        impl MetricsSink for RecordingSink {
            fn record(&self, event: MeasurementV1) {
                self.events.lock().unwrap().push(event);
            }

            fn flush(&self) {}
        }

        struct RefreshingCredentials;

        #[async_trait::async_trait]
        impl SubscriptionCredentials for RefreshingCredentials {
            async fn access_token(&self) -> Result<dx_openai::Secret, dx_core::ProviderError> {
                Err(dx_core::ProviderError::Auth("refresh failed".to_owned()))
            }
        }

        let server = FakeServer::start(vec![]).await;
        let failed_client = ChatGptClient::with_credentials(
            &server.base_url(),
            Arc::new(RefreshingCredentials),
            &ProxyPolicy::default(),
        )
        .unwrap();
        let sink = Arc::new(RecordingSink {
            events: Mutex::new(Vec::new()),
        });
        let context = MeasurementContext::new(
            Some(sink.clone()),
            "session-a",
            Some("session-a".to_owned()),
            "root",
        );
        let tracker =
            context.start_request("req-refresh", "gpt-5-mini", Purpose::Turn, Some(1), None);
        let mut failed_request = request();

        failed_request.measurement = Some(Arc::clone(&tracker));

        let events: Vec<_> = failed_client.stream(failed_request).collect().await;

        assert!(events.iter().any(Result::is_err));
        tracker.finish(Outcome::Error, None);
        {
            let events = sink.events.lock().unwrap();
            let MeasurementV1::Request(measurement) = &events[0] else {
                panic!("request measurement");
            };
            assert_eq!(
                measurement.attempts, 0,
                "token refresh is not a generation attempt"
            );
            assert_eq!(
                measurement.context, None,
                "a failed token refresh must not classify context"
            );
            assert_eq!(measurement.route.as_deref(), Some(crate::PROVIDER_ID));
        }

        let server = FakeServer::start(vec![sse(&[
            json!({"type":"response.output_text.delta","delta":"done"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[],"usage":{"input_tokens":10,"output_tokens":2}}}),
        ])])
        .await;
        let client = client(&server);
        let tracker =
            context.start_request("req-generation", "gpt-5-mini", Purpose::Turn, Some(1), None);
        let mut request = request();

        request.measurement = Some(Arc::clone(&tracker));

        let events: Vec<_> = client.stream(request).map(Result::unwrap).collect().await;

        assert!(
            events
                .iter()
                .any(|event| matches!(event, ProviderEvent::TextDelta(_)))
        );
        tracker.finish(Outcome::Ok, None);
        {
            let events = sink.events.lock().unwrap();
            let MeasurementV1::Request(measurement) = events.last().unwrap() else {
                panic!("request measurement");
            };
            assert_eq!(measurement.attempts, 1);
            let expected_context = dx_core::metrics::ContextBucketCounts {
                instructions: "instructions".len() as u64,
                tool_definitions: ("read_file".len() + "Read".len() + r#"{"type":"object"}"#.len())
                    as u64,
                conversation: "go".len() as u64,
                ..dx_core::metrics::ContextBucketCounts::default()
            };

            assert_eq!(measurement.context, Some(expected_context));
            assert_eq!(measurement.route.as_deref(), Some(crate::PROVIDER_ID));
            assert!(measurement.first_delta_ms.is_some());
        }
    }
}
