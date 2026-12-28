//! ChatGPT subscription inference using the public Responses API.
mod request;
mod response;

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
use dx_openai::error::{bounded_error_body, parse_retry_after, status_error};
use dx_openai::{
    MAX_MODEL_CATALOG_BYTES, ReplayGuard, RetryPolicy, RetryStage, STREAM_IDLE_TIMEOUT,
    retry_delay_for, retry_warning, stalled, wait_for_retry,
};
use futures_util::StreamExt;
use serde::Deserialize;

pub use request::PROVIDER_ID;
const ORIGIN: &str = "https://api.openai.com";
pub const CATALOG_ENDPOINT: &str = "https://api.openai.com/v1/models";
type Sender = tokio::sync::mpsc::Sender<Result<ProviderEvent, ProviderError>>;

struct AttemptFailure {
    error: ProviderError,
    stage: RetryStage,
}

impl AttemptFailure {
    fn rejected(error: ProviderError) -> Self {
        Self {
            error,
            stage: RetryStage::Rejected,
        }
    }

    fn mid(error: ProviderError) -> Self {
        Self {
            error,
            stage: RetryStage::MidStream,
        }
    }
}

#[async_trait]
pub trait SubscriptionCredentials: Send + Sync {
    async fn access_token(&self) -> Result<Secret, ProviderError>;
}

#[derive(Clone)]
pub struct ChatGptClient {
    http: reqwest::Client,
    origin: String,
    credentials: Arc<dyn SubscriptionCredentials>,
    stream_idle_timeout: Duration,
    retry_policy: RetryPolicy,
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
            stream_idle_timeout: STREAM_IDLE_TIMEOUT,
            retry_policy: RetryPolicy::default(),
        })
    }

    /// Replace the idle deadline, so a test can observe it without waiting.
    pub fn with_stream_idle_timeout(mut self, timeout: Duration) -> Self {
        self.stream_idle_timeout = timeout;
        self
    }

    /// Replace the retry limits, so tests can shrink the backoff schedule.
    pub fn with_retry_policy(mut self, policy: RetryPolicy) -> Self {
        self.retry_policy = policy;
        self
    }

    async fn pump(&self, request: ProviderRequest, sender: &Sender) -> Result<(), ProviderError> {
        request.set_route(PROVIDER_ID);
        let body = request::body(&request)?;
        let url = format!("{}/v1/responses", self.origin);

        let mut output = if request.automatic_retries {
            ReplayGuard::new()
        } else {
            ReplayGuard::without_replay()
        };
        let mut attempt = 0;

        loop {
            let token = self.credentials.access_token().await?;
            if sender.is_closed() {
                return Err(ProviderError::Cancelled);
            }
            request.set_context_with(|| dx_core::metrics::context::chatgpt(&body));
            attempt += 1;
            request.begin_transport_attempt();
            output.begin_attempt();

            let failure = match self
                .attempt(&request, &url, &token, &body, sender, &mut output)
                .await
            {
                Ok(()) => return Ok(()),
                Err(failure) => failure,
            };

            let error = failure.error;
            if matches!(error, ProviderError::Cancelled) {
                return Err(error);
            }
            if !request.automatic_retries || !output.can_retry() {
                return Err(error);
            }

            let Some(delay) = retry_delay_for(
                &error,
                attempt,
                dx_openai::WireHooks::default(),
                failure.stage,
                self.retry_policy,
            ) else {
                return Err(error);
            };

            let warning = ProviderEvent::Warning(retry_warning(
                &error,
                attempt + 1,
                delay,
                self.retry_policy,
            ));
            request.observe_event(&warning);
            sender
                .send(Ok(warning))
                .await
                .map_err(|_| ProviderError::Cancelled)?;
            wait_for_retry(sender, delay).await?;
        }
    }

    async fn attempt(
        &self,
        request: &ProviderRequest,
        url: &str,
        token: &Secret,
        body: &serde_json::Value,
        sender: &Sender,
        output: &mut ReplayGuard,
    ) -> Result<(), AttemptFailure> {
        let mut builder = self.http.post(url).bearer_auth(token.expose()).json(body);
        if let Some(session_id) = request::session_id(request)
            && let Ok(value) = reqwest::header::HeaderValue::from_str(session_id)
        {
            builder = builder
                .header("session-id", value.clone())
                .header("x-client-request-id", value);
        }
        let response = tokio::time::timeout(self.stream_idle_timeout, builder.send())
            .await
            .map_err(|_| AttemptFailure::rejected(stalled(self.stream_idle_timeout)))?
            .map_err(|error| AttemptFailure::rejected(transport_error(error)))?;

        if !response.status().is_success() {
            return Err(AttemptFailure::rejected(rejection(response).await));
        }

        let mut bytes = response.bytes_stream();
        let mut decoder = SseDecoder::new();
        let mut state = response::Assembler::new(&request.model);

        loop {
            let chunk = tokio::time::timeout(self.stream_idle_timeout, bytes.next())
                .await
                .map_err(|_| AttemptFailure::mid(stalled(self.stream_idle_timeout)))?;

            let (frames, at_eof) = match chunk {
                Some(Ok(chunk)) => (
                    decoder.push(&chunk).map_err(|error| {
                        AttemptFailure::mid(response::malformed(&error.to_string()))
                    })?,
                    false,
                ),
                Some(Err(error)) => {
                    return Err(AttemptFailure::mid(transport_error(error)));
                }
                None => (
                    decoder.finish().map_err(|error| {
                        AttemptFailure::mid(response::malformed(&error.to_string()))
                    })?,
                    true,
                ),
            };

            for frame in frames {
                let (events, done) = state.event(&frame.data).map_err(AttemptFailure::mid)?;
                for event in events {
                    let Some(event) = output.forward(event).map_err(AttemptFailure::mid)? else {
                        continue;
                    };
                    request.observe_event(&event);
                    sender
                        .send(Ok(event))
                        .await
                        .map_err(|_| AttemptFailure::mid(ProviderError::Cancelled))?;
                }
                if done {
                    return Ok(());
                }
            }

            if at_eof {
                return Err(AttemptFailure::mid(ProviderError::IncompleteStream(
                    "the response ended before a terminal response".to_owned(),
                )));
            }
        }
    }
}

async fn rejection(response: reqwest::Response) -> ProviderError {
    let status = response.status().as_u16();
    let retry_after_ms = parse_retry_after(response.headers());
    let body = bounded_error_body(response).await;
    let error: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
    let category = dx_openai::error::structured_failure(&error["error"]);
    tracing::warn!(status, ?category, "ChatGPT error response");

    let message = subscription_error(error["error"]["code"].as_str())
        .map(|(_, message)| message)
        .unwrap_or(match status {
            401 => "ChatGPT credentials rejected; reconnect with `dx login chatgpt`",
            403 => "ChatGPT plan use denied; check account and workspace permissions",
            404 => "Model not found on the ChatGPT subscription route",
            429 => "ChatGPT plan limit reached; check ChatGPT Settings → Usage",
            _ => "ChatGPT subscription request failed",
        });

    status_error(status, message.into(), retry_after_ms).classified(category)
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
                        supports_parallel_tool_calls: None,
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
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use dx_core::{
        Content, Continuation, FinishReason, Message, Provider, ProviderError, ProviderEvent,
        ProviderRequest, ReasoningEffort,
    };
    use dx_http::ProxyPolicy;
    use dx_openai::RetryPolicy;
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

    struct RotatingCredentials {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl SubscriptionCredentials for RotatingCredentials {
        async fn access_token(&self) -> Result<dx_openai::Secret, dx_core::ProviderError> {
            let call = self.calls.fetch_add(1, Ordering::SeqCst);
            let token = if call == 0 {
                "first-token"
            } else {
                "second-token"
            };

            Ok(dx_openai::Secret::new(token))
        }
    }

    struct ReconnectOnRetry {
        calls: AtomicUsize,
    }

    #[async_trait::async_trait]
    impl SubscriptionCredentials for ReconnectOnRetry {
        async fn access_token(&self) -> Result<dx_openai::Secret, dx_core::ProviderError> {
            if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
                return Ok(dx_openai::Secret::new("first-token"));
            }

            Err(dx_core::ProviderError::Auth(
                "reconnect with `dx login chatgpt`".into(),
            ))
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

    /// A client whose fallback backoff is zero, so retry tests finish instantly.
    fn retrying_client(server: &FakeServer) -> ChatGptClient {
        client(server).with_retry_policy(RetryPolicy {
            base_backoff: Duration::ZERO,
            max_backoff: Duration::ZERO,
            ..RetryPolicy::default()
        })
    }

    fn success_reply(text: &str) -> Reply {
        sse(&[
            json!({"type":"response.output_text.delta","delta":text}),
            json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
        ])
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
            supports_parallel_tool_calls: None,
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
            ProviderEvent::Continuation(continuation),
            ProviderEvent::Usage(usage),
            ProviderEvent::Finished(FinishReason::ToolCalls),
        ] = events.as_slice()
        else {
            panic!("unexpected events: {events:?}")
        };
        assert_eq!(summary, "Thinking");
        assert_eq!(continuation.provider, "chatgpt");
        assert_eq!(continuation.model, "gpt-5-mini");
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
        assert!(body.get("instructions").is_none());
        assert_eq!(
            body["input"][0],
            json!({"role":"developer","content":"instructions"})
        );
        assert_eq!(
            body["reasoning"],
            json!({"effort": "low", "summary": "auto"})
        );
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));
        assert!(body.get("max_output_tokens").is_none());
        assert_eq!(body["tools"][0]["type"], "namespace");
        assert_eq!(body["tools"][0]["name"], "dx");
        assert_eq!(body["tools"][0]["tools"][0]["strict"], false);
        assert_eq!(body["parallel_tool_calls"], json!(true));
        assert_eq!(body["input"][2]["call_id"], "call_openai");
        assert_eq!(body["input"][2]["call_id"], body["input"][3]["call_id"]);
        assert_ne!(body["input"][4]["call_id"], "legacy/1");
        assert_eq!(body["input"][4]["call_id"], body["input"][5]["call_id"]);
        assert_eq!(
            body["input"][6],
            json!({"role":"assistant","content":"previous assistant text"})
        );
        assert!(!body.to_string().contains("Thinking"));
    }

    #[tokio::test]
    async fn chatgpt_summary_once_dedupes_streamed_and_completed() {
        struct Case {
            name: &'static str,
            events: Vec<Value>,
            reasoning: Vec<&'static str>,
            text: &'static str,
        }

        let cases = [
            Case {
                name: "split summary followed by the same completed item",
                events: vec![
                    json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_split","output_index":0,"summary_index":0,"delta":""}),
                    json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_split","output_index":0,"summary_index":0,"delta":"Fi"}),
                    json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_split","output_index":0,"summary_index":0,"delta":"rst"}),
                    json!({"type":"response.output_text.delta","delta":"answer"}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[
                        {"id":"rs_split","type":"reasoning","summary":[{"type":"summary_text","text":"First"}]},
                        {"id":"msg_1","type":"message","content":[{"type":"output_text","text":"answer"}]}
                    ]}}),
                ],
                reasoning: vec!["Fi", "rst"],
                text: "answer",
            },
            Case {
                name: "completed item only, repeated in the terminal output",
                events: vec![
                    json!({"type":"response.output_item.done","output_index":0,"item":{"id":"rs_done","type":"reasoning","summary":[{"type":"summary_text","text":"Completed only"}]}}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[
                        {"id":"rs_done","type":"reasoning","summary":[{"type":"summary_text","text":"Completed only"}]}
                    ]}}),
                ],
                reasoning: vec!["Completed only"],
                text: "",
            },
            Case {
                name: "summary text and part done events, with a duplicate",
                events: vec![
                    json!({"type":"response.reasoning_summary_text.done","item_id":"rs_text","output_index":1,"summary_index":0,"text":"Done text"}),
                    json!({"type":"response.reasoning_summary_part.done","item_id":"rs_text","output_index":1,"summary_index":0,"part":{"type":"summary_text","text":"Done text"}}),
                    json!({"type":"response.reasoning_summary_part.done","item_id":"rs_part","output_index":2,"summary_index":1,"part":{"type":"summary_text","text":"Part done"}}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
                ],
                reasoning: vec!["Done text", "Part done"],
                text: "",
            },
            Case {
                name: "output item, text done, part done and completed agree once",
                events: vec![
                    json!({"type":"response.output_item.done","output_index":0,"item":{"id":"rs_combo","type":"reasoning","summary":[{"type":"summary_text","text":"Combined"}]}}),
                    json!({"type":"response.reasoning_summary_text.done","item_id":"rs_combo","output_index":0,"summary_index":0,"text":"Combined"}),
                    json!({"type":"response.reasoning_summary_part.done","item_id":"rs_combo","output_index":0,"summary_index":0,"part":{"type":"summary_text","text":"Combined"}}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[
                        {"id":"rs_combo","type":"reasoning","summary":[{"type":"summary_text","text":"Combined"}]}
                    ]}}),
                ],
                reasoning: vec!["Combined"],
                text: "",
            },
            Case {
                name: "two distinct reasoning items with identical summary text",
                events: vec![
                    json!({"type":"response.completed","response":{"status":"completed","output":[
                        {"id":"rs_same_a","type":"reasoning","summary":[{"type":"summary_text","text":"same thought"}]},
                        {"id":"rs_same_b","type":"reasoning","summary":[{"type":"summary_text","text":"same thought"}]}
                    ]}}),
                ],
                reasoning: vec!["same thought", "same thought"],
                text: "",
            },
            Case {
                name: "delta missing item_id matches the completed item by output index",
                events: vec![
                    json!({"type":"response.reasoning_summary_text.delta","output_index":0,"summary_index":0,"delta":"First"}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[
                        {"id":"rs_from_delta","type":"reasoning","summary":[{"type":"summary_text","text":"First"}]}
                    ]}}),
                ],
                reasoning: vec!["First"],
                text: "",
            },
            Case {
                name: "events without item id or output index share the reasoning fallback",
                events: vec![
                    json!({"type":"response.reasoning_summary_text.delta","summary_index":0,"delta":"Only"}),
                    json!({"type":"response.output_item.done","item":{"type":"reasoning","summary":[{"type":"summary_text","text":"Only"}]}}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
                ],
                reasoning: vec!["Only"],
                text: "",
            },
            Case {
                name: "two summary parts and multiple completed items",
                events: vec![
                    json!({"type":"response.completed","response":{"status":"completed","output":[
                        {"id":"rs_multi","type":"reasoning","summary":[
                            {"type":"summary_text","text":"part zero"},
                            {"type":"summary_text","text":"part one"}
                        ]},
                        {"id":"rs_second","type":"reasoning","summary":[{"type":"summary_text","text":"other item"}]}
                    ]}}),
                ],
                reasoning: vec!["part zero", "part one", "other item"],
                text: "",
            },
            Case {
                name: "completed item supplies only the unstreamed suffix",
                events: vec![
                    json!({"type":"response.reasoning_summary_text.delta","item_id":"rs_ext","output_index":0,"summary_index":0,"delta":"Com"}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[
                        {"id":"rs_ext","type":"reasoning","summary":[{"type":"summary_text","text":"Completed"}]}
                    ]}}),
                ],
                reasoning: vec!["Com", "pleted"],
                text: "",
            },
            Case {
                name: "no summary",
                events: vec![
                    json!({"type":"response.output_text.delta","delta":"just answer"}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[
                        {"id":"msg_1","type":"message","content":[{"type":"output_text","text":"just answer"}]}
                    ]}}),
                ],
                reasoning: Vec::new(),
                text: "just answer",
            },
            Case {
                name: "encrypted and raw reasoning only",
                events: vec![
                    json!({"type":"response.output_item.done","output_index":0,"item":{"id":"rs_secret","type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"RAW-REASONING-SENTINEL"}],"encrypted_content":"ENCRYPTED-SENTINEL","opaque":"OPAQUE-SENTINEL"}}),
                    json!({"type":"response.output_text.delta","delta":"visible answer"}),
                    json!({"type":"response.completed","response":{"status":"completed","output":[
                        {"id":"rs_secret","type":"reasoning","content":[{"type":"reasoning_text","text":"RAW-REASONING-SENTINEL"}],"encrypted_content":"ENCRYPTED-SENTINEL","opaque":"OPAQUE-SENTINEL"}
                    ]}}),
                ],
                reasoning: Vec::new(),
                text: "visible answer",
            },
        ];
        let replies = cases.iter().map(|case| sse(&case.events)).collect();
        let server = FakeServer::start(replies).await;
        let client = client(&server);

        for case in &cases {
            let events: Vec<_> = client.stream(request()).collect().await;
            let reasoning: Vec<String> = events
                .iter()
                .filter_map(|event| match event {
                    Ok(ProviderEvent::ReasoningDelta(text)) => Some(text.clone()),
                    _ => None,
                })
                .collect();

            assert_eq!(reasoning, case.reasoning, "{}", case.name);
            assert_eq!(streamed_text(&events), case.text, "{}", case.name);
            assert!(
                events
                    .iter()
                    .any(|event| matches!(event, Ok(ProviderEvent::Finished(FinishReason::Stop)))),
                "{} did not finish as a stop: {events:?}",
                case.name
            );
            let concatenated = reasoning.concat();
            let visible = format!("{concatenated}{}", case.text);
            let debug = format!("{events:?}");
            for sentinel in [
                "RAW-REASONING-SENTINEL",
                "ENCRYPTED-SENTINEL",
                "OPAQUE-SENTINEL",
            ] {
                assert!(
                    !visible.contains(sentinel),
                    "{} displayed hidden reasoning: {visible:?}",
                    case.name
                );
                assert!(
                    !debug.contains(sentinel),
                    "{} leaked hidden payload through event Debug: {debug}",
                    case.name
                );
            }
        }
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
        let (sink, _) = dx_core::BoundedEventSink::new(256);
        let events = sink.emitter(Default::default());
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
    async fn truncation_retries_and_redirect_never_emits_tools_or_replays() {
        let server = FakeServer::start(vec![
            sse(&[json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","id":"fc_1","call_id":"call_1","namespace":"dx","name":"read_file","arguments":"{}"}})]),
            Reply::status(307, "").with_header("Location", "/unexpected"),
            success_reply("done"),
        ])
        .await;
        let client = client(&server);

        let first: Vec<_> = client.stream(request()).collect().await;
        assert!(matches!(first.last(), Some(Err(_))), "{first:?}");
        assert!(
            !first.iter().any(|event| matches!(
                event,
                Ok(ProviderEvent::ToolCallComplete(_) | ProviderEvent::Finished(_))
            )),
            "{first:?}"
        );
        assert_eq!(
            server.requests().len(),
            2,
            "the truncated stream retries, then the redirect is rejected"
        );

        let second: Vec<_> = client.stream(request()).collect().await;
        assert!(second.iter().all(Result::is_ok), "{second:?}");
        assert_eq!(streamed_text(&second), "done");
        assert_eq!(server.requests().len(), 3);
        assert!(
            server
                .requests()
                .iter()
                .all(|record| record.path == "/v1/responses"),
            "the fixed-origin client must never follow the redirect"
        );
    }

    #[tokio::test]
    async fn provider_warnings_exclude_response_content() {
        let server = FakeServer::start(vec![Reply::status(
            429,
            r#"{"error":{"code":"insufficient_quota","message":"private-prompt test-key","metadata":"other-secret"}}"#,
        )]).await;
        let (reader, writer) = std::io::pipe().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_writer(std::sync::Arc::new(writer))
            .with_ansi(false)
            .finish();
        let guard = tracing::subscriber::set_default(subscriber);

        let error = client(&server).list_models().await.unwrap_err();
        drop(guard);

        assert_eq!(
            error.category(),
            Some(dx_core::error::ProviderFailure::QuotaExhausted)
        );
        let logged = std::io::read_to_string(reader).unwrap();
        assert!(logged.contains("ChatGPT error response"), "{logged}");
        assert!(
            logged.contains("429") && logged.contains("QuotaExhausted"),
            "{logged}"
        );
        for marker in ["test-key", "other-secret", "private-prompt"] {
            assert!(!logged.contains(marker), "{logged}");
        }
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
        let [Err(error)] = events.as_slice() else {
            panic!("expected a quota refusal: {events:?}")
        };
        assert!(!error.to_string().contains("secret body"));
        assert_eq!(
            error.category(),
            Some(dx_core::error::ProviderFailure::QuotaExhausted)
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, Ok(ProviderEvent::Warning(_))))
        );
        let records = server.requests();
        assert_eq!(records.len(), 2, "the quota refusal is not retried");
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
            let mut request = request();
            // Assert each terminal failure in isolation, not the retry policy.
            request.automatic_retries = false;
            let events: Vec<_> = client.stream(request).collect().await;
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
    async fn quota_stream_failures_do_not_retry_or_leak_the_body() {
        let server = FakeServer::start(vec![
            sse(&[json!({"type":"response.failed", "response":{"error":{
                "code":"subscription_sharing_usage_limit_exceeded", "message":"private quota body"
            }}})]),
            success_reply("sentinel"),
        ])
        .await;
        let client = retrying_client(&server);
        let events: Vec<_> = client.stream(request()).collect().await;
        let [Err(error)] = events.as_slice() else {
            panic!("expected terminal failure: {events:?}")
        };

        assert!(error.to_string().contains("ChatGPT plan limit reached"));
        assert!(!error.to_string().contains("private"));
        assert_eq!(
            error.category(),
            Some(dx_core::error::ProviderFailure::QuotaExhausted)
        );
        assert!(warnings(&events).is_empty(), "{events:?}");
        assert_eq!(server.requests().len(), 1, "a quota failure is not retried");
    }

    #[tokio::test]
    async fn chatgpt_429_rate_limit_retries_and_honors_retry_after() {
        let server = FakeServer::start(vec![
            Reply::status(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"private"}}"#,
            )
            .with_header("Retry-After", "0"),
            success_reply("done"),
        ])
        .await;
        let events: Vec<_> = retrying_client(&server).stream(request()).collect().await;
        let messages = warnings(&events);

        assert_eq!(messages.len(), 1, "{events:?}");
        assert!(
            messages[0].contains("rate limited by the provider")
                && messages[0].contains("retry 2/5")
                && messages[0].contains("in 0s"),
            "{messages:?}"
        );
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        assert_eq!(streamed_text(&events), "done");
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn chatgpt_retry_resolves_credentials_before_each_send() {
        let server = FakeServer::start(vec![
            Reply::status(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"private"}}"#,
            )
            .with_header("Retry-After", "0"),
            success_reply("done"),
        ])
        .await;
        let credentials = std::sync::Arc::new(RotatingCredentials {
            calls: AtomicUsize::new(0),
        });
        let client = ChatGptClient::with_credentials(
            &server.base_url(),
            credentials.clone(),
            &ProxyPolicy::direct(),
        )
        .unwrap();
        let events: Vec<_> = client.stream(request()).collect().await;

        assert_eq!(streamed_text(&events), "done", "{events:?}");
        let records = server.requests();

        assert_eq!(records.len(), 2);
        assert_eq!(
            records[0].authorization.as_deref(),
            Some("Bearer first-token")
        );
        assert_eq!(
            records[1].authorization.as_deref(),
            Some("Bearer second-token")
        );
        assert_eq!(credentials.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn chatgpt_retry_credential_failure_stops_before_the_next_send() {
        let server = FakeServer::start(vec![
            Reply::status(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"private"}}"#,
            )
            .with_header("Retry-After", "0"),
            success_reply("sentinel"),
        ])
        .await;
        let credentials = std::sync::Arc::new(ReconnectOnRetry {
            calls: AtomicUsize::new(0),
        });
        let client = ChatGptClient::with_credentials(
            &server.base_url(),
            credentials.clone(),
            &ProxyPolicy::direct(),
        )
        .unwrap();
        let events: Vec<_> = client.stream(request()).collect().await;
        let [Ok(ProviderEvent::Warning(_)), Err(error)] = events.as_slice() else {
            panic!("expected a warning and credential failure: {events:?}")
        };

        assert!(
            matches!(error.unclassified(), ProviderError::Auth(_)),
            "{error:?}"
        );
        assert_eq!(server.requests().len(), 1);
        assert_eq!(credentials.calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn chatgpt_429_without_a_header_backs_off_and_retries() {
        let server = FakeServer::start(vec![
            Reply::status(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"private"}}"#,
            ),
            success_reply("done"),
        ])
        .await;
        let events: Vec<_> = retrying_client(&server).stream(request()).collect().await;

        assert_eq!(warnings(&events).len(), 1, "{events:?}");
        assert_eq!(streamed_text(&events), "done", "{events:?}");
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn chatgpt_429_over_cap_retry_after_is_reported_not_omitted() {
        let server = FakeServer::start(vec![
            Reply::status(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"private"}}"#,
            )
            .with_header("Retry-After", "121"),
            success_reply("sentinel"),
        ])
        .await;
        let events: Vec<_> = retrying_client(&server).stream(request()).collect().await;
        let [Err(error)] = events.as_slice() else {
            panic!("expected an error: {events:?}")
        };

        assert!(
            matches!(
                error.unclassified(),
                ProviderError::RateLimited {
                    retry_after_ms: Some(121_000),
                    ..
                }
            ),
            "{error:?}"
        );
        assert!(warnings(&events).is_empty(), "{events:?}");
        assert_eq!(streamed_text(&events), "");
        assert_eq!(
            server.requests().len(),
            1,
            "an over-cap wait is reported, not retried"
        );
    }

    #[tokio::test]
    async fn chatgpt_5xx_statuses_retry_with_header_and_fallback() {
        for status in [500, 502, 503, 504, 529] {
            for header in [Some("0"), None] {
                let mut reply = Reply::status(status, "private transient body");
                if let Some(header) = header {
                    reply = reply.with_header("Retry-After", header);
                }
                let server = FakeServer::start(vec![reply, success_reply("done")]).await;
                let events: Vec<_> = retrying_client(&server).stream(request()).collect().await;

                assert_eq!(
                    warnings(&events).len(),
                    1,
                    "status {status} header {header:?}: {events:?}"
                );
                assert_eq!(
                    streamed_text(&events),
                    "done",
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
    async fn chatgpt_non_retryable_statuses_and_quota_429_are_not_retried() {
        for status in [400, 401, 403, 404, 501] {
            let server = FakeServer::start(vec![
                Reply::status(status, "private transient body"),
                success_reply("sentinel"),
            ])
            .await;
            let events: Vec<_> = retrying_client(&server).stream(request()).collect().await;

            assert!(
                matches!(events.last(), Some(Err(_))),
                "{status}: {events:?}"
            );
            assert!(warnings(&events).is_empty(), "{status}: {events:?}");
            assert_eq!(streamed_text(&events), "", "{status}");
            assert_eq!(server.requests().len(), 1, "status {status}");
        }

        let server = FakeServer::start(vec![
            Reply::status(
                429,
                r#"{"error":{"code":"insufficient_quota","message":"private"}}"#,
            )
            .with_header("Retry-After", "0"),
            success_reply("sentinel"),
        ])
        .await;
        let events: Vec<_> = retrying_client(&server).stream(request()).collect().await;
        let error = events
            .iter()
            .find_map(|event| event.as_ref().err())
            .expect("an error");

        assert_eq!(
            error.category(),
            Some(dx_core::error::ProviderFailure::QuotaExhausted)
        );
        assert!(warnings(&events).is_empty(), "{events:?}");
        assert_eq!(streamed_text(&events), "");
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn chatgpt_five_rate_limits_exhaust_the_budget() {
        let mut replies = vec![
            Reply::status(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"private"}}"#,
            )
            .with_header("Retry-After", "0");
            5
        ];
        replies.push(success_reply("sentinel"));
        let server = FakeServer::start(replies).await;
        let events: Vec<_> = retrying_client(&server).stream(request()).collect().await;
        let messages = warnings(&events);

        assert_eq!(messages.len(), 4, "{events:?}");
        for (index, message) in messages.iter().enumerate() {
            assert!(
                message.contains(&format!("retry {}/5", index + 2)),
                "{message}"
            );
        }
        assert!(
            matches!(events.last(), Some(Err(ProviderError::RateLimited { .. }))),
            "{events:?}"
        );
        assert_eq!(streamed_text(&events), "");
        assert_eq!(server.requests().len(), 5, "no sixth attempt");
    }

    #[tokio::test]
    async fn chatgpt_automatic_retries_false_never_resends() {
        let server = FakeServer::start(vec![
            Reply::status(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"private"}}"#,
            )
            .with_header("Retry-After", "0"),
            success_reply("sentinel"),
        ])
        .await;
        let mut request = request();
        request.automatic_retries = false;
        let events: Vec<_> = retrying_client(&server).stream(request).collect().await;

        assert!(
            matches!(
                events.last(),
                Some(Err(ProviderError::RateLimited {
                    retry_after_ms: Some(0),
                    ..
                }))
            ),
            "{events:?}"
        );
        assert!(warnings(&events).is_empty(), "{events:?}");
        assert_eq!(streamed_text(&events), "");
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn chatgpt_mid_stream_errors_before_output_retry() {
        let failures = [
            sse(&[json!({"type":"error","code":"rate_limit_exceeded"})]),
            sse(&[
                json!({"type":"response.failed","response":{"error":{"code":"server_error","message":"private"}}}),
            ]),
        ];

        for failure in failures {
            let server = FakeServer::start(vec![failure, success_reply("done")]).await;
            let events: Vec<_> = retrying_client(&server).stream(request()).collect().await;

            assert_eq!(warnings(&events).len(), 1, "{events:?}");
            assert!(events.iter().all(Result::is_ok), "{events:?}");
            assert_eq!(streamed_text(&events), "done");
            assert_eq!(server.requests().len(), 2);
        }
    }

    #[tokio::test]
    async fn chatgpt_mid_stream_partial_text_retries_without_duplicate_deltas() {
        let server = FakeServer::start(vec![
            sse(&[json!({"type":"response.output_text.delta","delta":"Hel"})]),
            success_reply("Hello"),
        ])
        .await;
        let events: Vec<_> = retrying_client(&server).stream(request()).collect().await;

        assert_eq!(warnings(&events).len(), 1, "{events:?}");
        assert_eq!(streamed_text(&events), "Hello", "{events:?}");
        assert!(events.iter().all(Result::is_ok), "{events:?}");
        assert!(
            events
                .iter()
                .any(|event| matches!(event, Ok(ProviderEvent::Finished(FinishReason::Stop)))),
            "{events:?}"
        );
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn chatgpt_retry_prefix_divergence_fails_without_duplicate_output() {
        let server = FakeServer::start(vec![
            sse(&[json!({"type":"response.output_text.delta","delta":"Hello"})]),
            success_reply("Held"),
            success_reply("sentinel"),
        ])
        .await;
        let events: Vec<_> = retrying_client(&server).stream(request()).collect().await;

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
            "{events:?}"
        );
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn chatgpt_dropping_the_stream_during_a_retry_wait_stops_the_pump() {
        let server = FakeServer::start(vec![
            Reply::status(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"private"}}"#,
            )
            .with_header("Retry-After", "120"),
            success_reply("late"),
        ])
        .await;
        let client = client(&server);
        let mut stream = client.stream(request());

        let first = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("the retry notice arrives without waiting")
            .expect("an event");

        assert!(
            matches!(&first, Ok(ProviderEvent::Warning(message)) if message.contains("retry 2/5") && message.contains("in 120s")),
            "{first:?}"
        );

        drop(stream);
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(
            server.requests().len(),
            1,
            "an abandoned turn must not re-send the request"
        );
    }

    #[tokio::test]
    async fn chatgpt_mid_stream_stall_after_partial_text_retries_without_duplicates() {
        let server = FakeServer::start(vec![
            Reply::sse(vec![
                sse_frame(&json!({"type":"response.output_text.delta","delta":"Hel"}).to_string()).into_bytes(),
                sse_frame(&json!({"type":"response.output_text.delta","delta":"lo"}).to_string()).into_bytes(),
                sse_frame(&json!({"type":"response.completed","response":{"status":"completed","output":[]}}).to_string()).into_bytes(),
            ])
            .with_delay(Duration::from_secs(1)),
            success_reply("Hello"),
        ])
        .await;
        let client = retrying_client(&server).with_stream_idle_timeout(Duration::from_millis(150));
        let events: Vec<_> = client.stream(request()).collect().await;
        let messages = warnings(&events);

        assert_eq!(messages.len(), 1, "{events:?}");
        assert!(messages[0].contains("stream failed"), "{messages:?}");
        assert_eq!(streamed_text(&events), "Hello", "{events:?}");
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
    async fn the_selected_effort_and_summary_are_the_only_reasoning_fields_on_the_wire() {
        // (effort, mapped provider value, expected `reasoning` object)
        let cases: Vec<(ReasoningEffort, Option<&str>, Value)> = vec![
            (ReasoningEffort::Default, None, json!({"summary": "auto"})),
            (ReasoningEffort::Off, None, json!({"effort": "none"})),
            (
                ReasoningEffort::Minimal,
                None,
                json!({"effort": "minimal", "summary": "auto"}),
            ),
            (
                ReasoningEffort::Low,
                None,
                json!({"effort": "low", "summary": "auto"}),
            ),
            (
                ReasoningEffort::Medium,
                None,
                json!({"effort": "medium", "summary": "auto"}),
            ),
            (
                ReasoningEffort::High,
                None,
                json!({"effort": "high", "summary": "auto"}),
            ),
            (
                ReasoningEffort::XHigh,
                None,
                json!({"effort": "xhigh", "summary": "auto"}),
            ),
            (
                ReasoningEffort::Max,
                None,
                json!({"effort": "max", "summary": "auto"}),
            ),
            (
                ReasoningEffort::High,
                Some("catalog-spelling"),
                json!({"effort": "catalog-spelling", "summary": "auto"}),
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
            assert_eq!(
                &record.body["reasoning"], expected,
                "{effort:?} with {value:?} sent the wrong reasoning field"
            );

            if *effort == ReasoningEffort::Off {
                assert!(record.body.get("include").is_none());
            } else {
                assert_eq!(
                    record.body["include"],
                    json!(["reasoning.encrypted_content"]),
                    "{effort:?} forgot encrypted reasoning"
                );
            }
            assert!(
                record.body.get("max_output_tokens").is_none(),
                "the output budget stays local on this route"
            );
            assert_eq!(record.body["store"], false);
            assert!(record.body.get("instructions").is_none());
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
            json!("sess-abc")
        );

        req.session_id = Some("   ".into());
        assert!(
            crate::request::body(&req)
                .unwrap()
                .get("prompt_cache_key")
                .is_none(),
            "blank session id omits prompt_cache_key"
        );

        req.session_id = Some("  sess-abc  ".into());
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
    fn prompt_cache_key_is_capped_to_64_chars_on_a_char_boundary() {
        let mut req = request();
        // A multi-byte tail proves the cap counts chars and cuts UTF-8 safely.
        req.session_id = Some(format!("{}{}", "a".repeat(60), "\u{00e9}".repeat(10)));
        req.cache_policy = dx_core::CachePolicy::Default;

        let body = crate::request::body(&req).unwrap();
        let key = body["prompt_cache_key"].as_str().unwrap();

        assert_eq!(key.chars().count(), 64, "{key:?}");
        assert!(key.starts_with("aaaa"), "{key:?}");
        assert!(!key.starts_with("dx:"), "{key:?}");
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
    #[tokio::test]
    async fn chatgpt_cache_request_headers_and_wire_body() {
        let server = FakeServer::start(vec![success_reply("ok")]).await;
        let session = "  session-0123456789abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUV  ";
        let mut req = request();

        req.session_id = Some(session.into());
        req.system = "stable system\nwith exact bytes".into();
        req.reasoning = ReasoningEffort::High;

        let events: Vec<_> = client(&server).stream(req).collect().await;

        assert!(events.iter().all(Result::is_ok), "{events:?}");

        let records = server.requests();
        let record = &records[0];
        let trimmed = session.trim();

        assert_eq!(record.header("session-id"), Some(trimmed));
        assert_eq!(record.header("x-client-request-id"), Some(trimmed));
        assert!(record.body.get("instructions").is_none());
        assert_eq!(
            record.body["input"][0],
            json!({"role":"developer","content":"stable system\nwith exact bytes"})
        );
        assert_eq!(
            record.body["include"],
            json!(["reasoning.encrypted_content"])
        );
        let key = record.body["prompt_cache_key"].as_str().unwrap();

        assert_eq!(key.chars().count(), 64);
        assert_eq!(key, trimmed.chars().take(64).collect::<String>());
        assert!(!key.starts_with("dx:"));
    }

    #[tokio::test]
    async fn chatgpt_cache_headers_apply_every_attempt_and_omit_invalid_values() {
        let server = FakeServer::start(vec![
            Reply::status(
                429,
                r#"{"error":{"code":"rate_limit_exceeded","message":"private"}}"#,
            )
            .with_header("Retry-After", "0"),
            success_reply("done"),
        ])
        .await;
        let mut req = request();

        req.session_id = Some("session-retry".into());
        let events: Vec<_> = retrying_client(&server).stream(req).collect().await;

        assert_eq!(streamed_text(&events), "done", "{events:?}");
        let records = server.requests();

        assert_eq!(records.len(), 2);
        for record in &records {
            assert_eq!(record.header("session-id"), Some("session-retry"));
            assert_eq!(record.header("x-client-request-id"), Some("session-retry"));
        }

        let server = FakeServer::start(vec![success_reply("ok")]).await;
        let mut req = request();

        req.session_id = Some("invalid\nheader-value".into());
        let events: Vec<_> = client(&server).stream(req).collect().await;

        assert!(events.iter().all(Result::is_ok), "{events:?}");
        let record = &server.requests()[0];

        assert_eq!(record.header("session-id"), None);
        assert_eq!(record.header("x-client-request-id"), None);
    }

    #[tokio::test]
    async fn chatgpt_reasoning_continuity_capture_replay_and_resume() {
        let reasoning = json!({
            "type":"reasoning","id":"rs_1","status":"completed",
            "summary":[{"type":"summary_text","text":"plan"}],
            "content":[{"type":"reasoning_text","text":"RAW-REASONING-SENTINEL"}],
            "encrypted_content":"ENCRYPTED-SENTINEL",
            "opaque":"OPAQUE-SENTINEL"
        });
        let message = json!({
            "type":"message","id":"msg_1","phase":"commentary","status":"completed",
            "content":[{"type":"output_text","text":"answer","annotations":[]}]
        });
        let call_item = json!({
            "type":"function_call","id":"fc_1","call_id":"call_1","namespace":"dx",
            "name":"read_file","arguments":"{\"path\":\"a\"}","status":"completed"
        });
        let server = FakeServer::start(vec![sse(&[
            json!({"type":"response.output_item.done","output_index":0,"item":reasoning.clone()}),
            json!({"type":"response.output_item.done","output_index":1,"item":message.clone()}),
            json!({"type":"response.output_item.added","output_index":2,"item":call_item.clone()}),
            json!({"type":"response.output_item.done","output_index":2,"item":call_item.clone()}),
            json!({"type":"response.output_text.delta","delta":"answer"}),
            json!({"type":"response.completed","response":{"status":"completed","output":[reasoning,message,call_item],"usage":{"input_tokens":10,"output_tokens":5}}}),
        ])])
        .await;
        let events: Vec<_> = client(&server).stream(request()).collect().await;

        assert!(events.iter().all(Result::is_ok), "{events:?}");
        assert_eq!(streamed_text(&events), "answer");

        let continuations: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Ok(ProviderEvent::Continuation(continuation)) => Some(continuation.clone()),
                _ => None,
            })
            .collect();

        assert_eq!(continuations.len(), 1, "{events:?}");
        let continuation = &continuations[0];
        let continuation_position = events
            .iter()
            .position(|event| matches!(event, Ok(ProviderEvent::Continuation(_))))
            .unwrap();
        let finished_position = events
            .iter()
            .position(|event| matches!(event, Ok(ProviderEvent::Finished(_))))
            .unwrap();
        assert!(continuation_position < finished_position);
        assert_eq!(continuation.provider, "chatgpt");
        assert_eq!(continuation.model, "gpt-5-mini");

        let debug = format!("{events:?}");
        let continuation_debug = format!("{continuation:?}");
        for sentinel in [
            "RAW-REASONING-SENTINEL",
            "OPAQUE-SENTINEL",
            "ENCRYPTED-SENTINEL",
        ] {
            assert!(!debug.contains(sentinel), "{debug}");
            assert!(!continuation_debug.contains(sentinel));
        }

        let items = continuation.payload["items"].as_array().unwrap();
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["type"], json!("reasoning"));
        assert_eq!(items[0]["id"], json!("rs_1"));
        assert_eq!(items[0]["encrypted_content"], json!("ENCRYPTED-SENTINEL"));
        assert_eq!(
            items[0]["summary"],
            json!([{"type":"summary_text","text":"plan"}])
        );
        assert_eq!(items[0]["status"], json!("completed"));
        assert!(items[0].get("content").is_none());
        assert!(items[0].get("opaque").is_none());
        assert!(!items[0].to_string().contains("RAW-REASONING-SENTINEL"));
        assert_eq!(items[1]["type"], json!("message"));
        assert_eq!(items[1]["id"], json!("msg_1"));
        assert_eq!(items[1]["phase"], json!("commentary"));
        assert_eq!(items[1]["status"], json!("completed"));
        assert_eq!(items[1]["text"], json!("answer"));
        assert_eq!(items[2]["type"], json!("function_call"));
        assert_eq!(items[2]["id"], json!("fc_1"));
        assert_eq!(items[2]["call_id"], json!("call_1"));
        assert_eq!(items[2]["name"], json!("read_file"));
        assert_eq!(items[2]["arguments"], json!("{\"path\":\"a\"}"));
        assert_eq!(items[2]["status"], json!("completed"));
        assert_eq!(items[2]["namespace"], json!("dx"));

        let call = events
            .iter()
            .find_map(|event| match event {
                Ok(ProviderEvent::ToolCallComplete(call)) => Some(call.clone()),
                _ => None,
            })
            .expect("tool call");
        let assistant = Message::assistant(vec![
            Content::text("answer"),
            Content::ToolCall(call.clone()),
            Content::continuation(continuation.clone()),
        ]);
        assert!(!format!("{assistant:?}").contains("ENCRYPTED-SENTINEL"));

        // Journal encoding is the resume path: the same state survives a
        // round-trip and still replays on the original model.
        let encoded = serde_json::to_string(&assistant).expect("encode assistant");
        let resumed: Message = serde_json::from_str(&encoded).expect("decode assistant");
        let mut next = request();

        next.messages = vec![
            Message::user_text("go"),
            resumed,
            Message::tool_results([ToolResult::new(&call, ToolStatus::Ok, "read", false)]),
            Message::user_text("next"),
        ]
        .into();
        let body = crate::request::body(&next).unwrap();

        assert!(body.get("instructions").is_none());
        let input = body["input"].as_array().unwrap();
        assert_eq!(
            input[0],
            json!({"role":"developer","content":"instructions"})
        );
        assert_eq!(input[1]["role"], json!("user"));
        assert_eq!(input[2]["type"], json!("reasoning"));
        assert_eq!(input[2]["id"], json!("rs_1"));
        assert_eq!(input[2]["encrypted_content"], json!("ENCRYPTED-SENTINEL"));
        assert_eq!(
            input[2]["summary"],
            json!([{"type":"summary_text","text":"plan"}])
        );
        assert_eq!(input[2]["status"], json!("completed"));
        assert!(input[2].get("content").is_none());
        assert!(input[2].get("opaque").is_none());
        assert_eq!(
            input[3],
            json!({
                "type":"message","role":"assistant",
                "content":[{"type":"output_text","text":"answer","annotations":[]}],
                "status":"completed","id":"msg_1","phase":"commentary"
            })
        );
        assert_eq!(
            input[4],
            json!({
                "type":"function_call","id":"fc_1","call_id":"call_1",
                "status":"completed","namespace":"dx","name":"read_file",
                "arguments":"{\"path\":\"a\"}"
            })
        );
        assert_eq!(input[5]["type"], json!("function_call_output"));
        assert_eq!(input[5]["call_id"], json!("call_1"));
        assert_eq!(input[6]["role"], json!("user"));
        assert!(!body.to_string().contains("RAW-REASONING-SENTINEL"));
        assert!(!body.to_string().contains("OPAQUE-SENTINEL"));

        // A stale continuation from another model is dropped and the history
        // replays through the simplified easy-input shape.
        let mut changed = next.clone();

        changed.model = "gpt-6.2-sol".into();
        let body = crate::request::body(&changed).unwrap();
        let rendered = body.to_string();

        assert!(!rendered.contains("ENCRYPTED-SENTINEL"));
        assert!(!rendered.contains("rs_1"));
        let input = body["input"].as_array().unwrap();
        assert_eq!(input[2], json!({"role":"assistant","content":"answer"}));
        assert_eq!(input[3]["type"], json!("function_call"));
        assert_eq!(input[3]["call_id"], json!("call_1"));
        assert!(input[3].get("id").is_none());
        assert_eq!(input[4]["type"], json!("function_call_output"));
        assert_eq!(input[4]["call_id"], json!("call_1"));
    }

    #[test]
    fn chatgpt_continuation_rejects_cross_provider_and_malformed() {
        let call = ToolCall::new("call_1", "read_file", json!({"path":"a"}));
        let valid_payload = json!({
            "v": 1,
            "items": [
                {"type":"reasoning","id":"rs_cross","encrypted_content":"CROSS-ENCRYPTED-SENTINEL","summary":[],"status":"completed"},
                {"type":"message","id":"msg_cross","phase":"final_answer","status":"completed","text":"answer"},
                {"type":"function_call","id":"fc_cross","call_id":"call_1","status":"completed","namespace":"dx","name":"read_file","arguments":"{\"path\":\"a\"}"}
            ]
        });
        let cases = vec![
            Continuation::new("openai", "gpt-5-mini", valid_payload.clone()),
            Continuation::new("chatgpt", "other-model", valid_payload.clone()),
            Continuation::new("chatgpt", "gpt-5-mini", json!({})),
            Continuation::new("chatgpt", "gpt-5-mini", json!({"v":2,"items":[]})),
            Continuation::new(
                "chatgpt",
                "gpt-5-mini",
                json!({"v":1,"items":[{"type":"bogus","opaque":"CONTINUATION-SENTINEL"}]}),
            ),
            Continuation::new(
                "chatgpt",
                "gpt-5-mini",
                json!({
                    "v":1,
                    "items":[
                        {"type":"reasoning","id":"rs_mal","encrypted_content":"MALFORMED-ENCRYPTED-SENTINEL","summary":[],"status":"completed"},
                        {"type":"message","id":"msg_mal","status":"completed","text":"wrong answer"}
                    ]
                }),
            ),
            Continuation::new(
                "chatgpt",
                "gpt-5-mini",
                json!({
                    "v":1,
                    "items":[
                        {"type":"message","id":"msg_mal","status":"completed","text":"answer"},
                        {"type":"function_call","id":"fc_mal","call_id":"other_call","status":"completed","namespace":"dx","name":"read_file","arguments":"{\"path\":\"a\"}"}
                    ]
                }),
            ),
            Continuation::new(
                "chatgpt",
                "gpt-5-mini",
                json!({
                    "v":1,
                    "items":[
                        {"type":"message","id":"msg_mal","status":"completed","text":"answer"},
                        {"type":"function_call","id":"fc_mal","call_id":"call_1","status":"completed","namespace":"other","name":"read_file","arguments":"{\"path\":\"a\"}"}
                    ]
                }),
            ),
        ];

        for (index, continuation) in cases.into_iter().enumerate() {
            let mut req = request();

            req.messages = vec![
                Message::user_text("go"),
                Message::assistant(vec![
                    Content::text("answer"),
                    Content::ToolCall(call.clone()),
                    Content::continuation(continuation),
                ]),
                Message::tool_results([ToolResult::new(&call, ToolStatus::Ok, "read", false)]),
            ]
            .into();
            let body = crate::request::body(&req).unwrap_or_else(|error| {
                panic!("case {index} broke tool pairing: {error}");
            });
            let rendered = body.to_string();

            for sentinel in [
                "CONTINUATION-SENTINEL",
                "CROSS-ENCRYPTED-SENTINEL",
                "MALFORMED-ENCRYPTED-SENTINEL",
                "rs_cross",
                "msg_cross",
                "fc_cross",
                "rs_mal",
                "msg_mal",
                "fc_mal",
            ] {
                assert!(
                    !rendered.contains(sentinel),
                    "case {index} leaked {sentinel}: {rendered}"
                );
            }
            let input = body["input"].as_array().unwrap();
            assert_eq!(
                input[0],
                json!({"role":"developer","content":"instructions"}),
                "case {index}"
            );
            assert_eq!(input[1]["role"], json!("user"), "case {index}");
            assert_eq!(
                input[2],
                json!({"role":"assistant","content":"answer"}),
                "case {index}"
            );
            assert_eq!(input[3]["type"], json!("function_call"), "case {index}");
            assert_eq!(input[3]["call_id"], json!("call_1"), "case {index}");
            assert!(input[3].get("id").is_none(), "case {index}");
            assert_eq!(
                input[4]["type"],
                json!("function_call_output"),
                "case {index}"
            );
            assert_eq!(input[4]["call_id"], json!("call_1"), "case {index}");
        }
    }
}
