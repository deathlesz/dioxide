//! The streamed chat request: send, decode, assemble, and forward.

use std::time::Duration;

use dx_core::Secret;
use dx_core::error::ProviderError;
use dx_core::provider::{ProviderEvent, ProviderRequest};
use futures_util::StreamExt;
use tokio::sync::mpsc;

use crate::error::{check_response_with_secret, stalled, transport_error};
use crate::replay::ReplayGuard;
use crate::retry::{RetryPolicy, RetryStage, retry_delay_for, retry_warning, wait_for_retry};
use crate::sse::SseDecoder;
use crate::stream::Assembler;
use crate::wire::WireHooks;

/// Most bytes accepted for one model catalogue response.
pub const MAX_MODEL_CATALOG_BYTES: usize = 4 * 1024 * 1024;

/// How long a chat request may go without sending a byte before it is abandoned.
///
/// A provider that accepts the connection and then stalls would otherwise hold
/// the turn open with no way back except cancelling it, so the wait for the
/// response and every later chunk are bounded separately from the catalog
/// deadline. A stream that keeps sending resets the deadline on each read.
pub const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

/// One chat completion as the pump sends it: transport, credential, and body.
///
/// `headers` carries everything provider-specific except the bearer
/// authorization, which comes from `secret`. The provider builds its own body
/// and supplies the hooks for the envelopes it reads differently, so the pump
/// never decides a provider's wire shape. `idle` bounds each read, not the
/// whole response.
pub struct StreamRequest<'a> {
    pub http: &'a reqwest::Client,
    pub url: &'a str,
    pub headers: &'a [(String, String)],
    pub secret: &'a Secret,
    pub request: &'a ProviderRequest,
    /// Builds the provider's finished request body: the shared
    /// chat-completions fields plus the ones only this provider sends.
    pub body: fn(&ProviderRequest) -> Result<serde_json::Value, ProviderError>,
    pub hooks: WireHooks,
    pub idle: Duration,
    pub retry: RetryPolicy,
    /// Billing route id recorded on request measurements when known.
    pub route: Option<&'static str>,
}

struct AttemptFailure {
    error: ProviderError,
    stage: RetryStage,
}

impl AttemptFailure {
    fn mid(error: ProviderError) -> Self {
        Self {
            error,
            stage: RetryStage::MidStream,
        }
    }
}

/// Send one chat completion and forward every assembled event to `sender`.
///
/// A retryable failure re-sends within the shared attempt budget. Pre-stream
/// retries repeat only the request. A retry after deltas were forwarded is
/// allowed only while no terminal output was delivered, and the retried stream
/// suppresses the delivered prefix through [`ReplayGuard`].
pub async fn pump_stream(
    stream: StreamRequest<'_>,
    sender: &mpsc::Sender<Result<ProviderEvent, ProviderError>>,
) -> Result<(), ProviderError> {
    if let Some(route) = stream.route {
        stream.request.set_route(route);
    }
    let body = (stream.body)(stream.request)?;

    stream
        .request
        .set_context_with(|| dx_core::metrics::context::openai(&body));

    let mut output = if stream.request.automatic_retries {
        ReplayGuard::new()
    } else {
        ReplayGuard::without_replay()
    };
    let mut attempt = 0;

    loop {
        attempt += 1;
        stream.request.begin_transport_attempt();
        output.begin_attempt();

        let failure = match attempt_stream(&stream, &body, sender, &mut output).await {
            Ok(()) => return Ok(()),
            Err(failure) => failure,
        };

        let error = failure.error;
        if matches!(error, ProviderError::Cancelled) {
            return Err(error);
        }
        if !stream.request.automatic_retries || !output.can_retry() {
            return Err(error);
        }

        let Some(delay) =
            retry_delay_for(&error, attempt, stream.hooks, failure.stage, stream.retry)
        else {
            return Err(error);
        };

        let warning =
            ProviderEvent::Warning(retry_warning(&error, attempt + 1, delay, stream.retry));
        stream.request.observe_event(&warning);
        send_event(sender, warning).await?;
        wait_for_retry(sender, delay).await?;
    }
}

/// One send and its response stream, with every failure tagged by the stage
/// that decides which retries are legal.
async fn attempt_stream(
    stream: &StreamRequest<'_>,
    body: &serde_json::Value,
    sender: &mpsc::Sender<Result<ProviderEvent, ProviderError>>,
    output: &mut ReplayGuard,
) -> Result<(), AttemptFailure> {
    let response = send_once(stream, body)
        .await
        .map_err(|error| AttemptFailure {
            error,
            stage: RetryStage::Rejected,
        })?;

    let mut decoder = SseDecoder::new();
    let mut assembler = Assembler::with_hooks_and_secret(stream.hooks, stream.secret);

    if stream.hooks.replay_reasoning
        && let Some(provider) = stream.route
    {
        assembler = assembler.with_reasoning_replay(provider, &stream.request.model);
    }
    let mut bytes = response.bytes_stream();
    // The terminal marker ends the response. Anything after it, in the same
    // chunk or a later one, is not part of this completion: processing it would
    // make the outcome depend on where the chunk boundaries fell.
    let mut terminal = false;

    'stream: loop {
        let next = tokio::time::timeout(stream.idle, bytes.next())
            .await
            .map_err(|_| AttemptFailure::mid(stalled(stream.idle)))?;
        let Some(chunk) = next else {
            break 'stream;
        };
        let chunk = chunk.map_err(|error| AttemptFailure::mid(transport_error(error)))?;

        for sse in decoder.push(&chunk).map_err(|error| {
            AttemptFailure::mid(ProviderError::MalformedStream(error.to_string()))
        })? {
            for event in assembler.on_sse(&sse).map_err(AttemptFailure::mid)? {
                deliver(stream, sender, output, event).await?;
            }

            if assembler.is_done() {
                terminal = true;

                break 'stream;
            }
        }
    }

    // Only a stream that ended without the marker needs its trailing partial
    // frame flushed; a terminal marker means the bytes after it are ignored.
    if !terminal {
        for sse in decoder.finish().map_err(|error| {
            AttemptFailure::mid(ProviderError::MalformedStream(error.to_string()))
        })? {
            for event in assembler.on_sse(&sse).map_err(AttemptFailure::mid)? {
                deliver(stream, sender, output, event).await?;
            }
        }
    }

    for event in assembler.finish().map_err(AttemptFailure::mid)? {
        deliver(stream, sender, output, event).await?;
    }

    Ok(())
}

async fn deliver(
    stream: &StreamRequest<'_>,
    sender: &mpsc::Sender<Result<ProviderEvent, ProviderError>>,
    output: &mut ReplayGuard,
    event: ProviderEvent,
) -> Result<(), AttemptFailure> {
    let Some(event) = output.forward(event).map_err(AttemptFailure::mid)? else {
        return Ok(());
    };

    stream.request.observe_event(&event);
    send_event(sender, event).await.map_err(AttemptFailure::mid)
}

/// POST the request body once.
///
async fn send_once(
    stream: &StreamRequest<'_>,
    body: &serde_json::Value,
) -> Result<reqwest::Response, ProviderError> {
    // `send()` consumes the builder, so every attempt rebuilds it from the
    // one body, and no attempt can drift from the others.
    let mut builder = stream
        .http
        .post(stream.url)
        .bearer_auth(stream.secret.expose());

    for (name, value) in stream.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }

    let response = tokio::time::timeout(stream.idle, builder.json(body).send())
        .await
        .map_err(|_| stalled(stream.idle))?
        .map_err(transport_error)?;

    check_response_with_secret(response, stream.hooks, Some(stream.secret)).await
}

async fn send_event(
    sender: &mpsc::Sender<Result<ProviderEvent, ProviderError>>,
    event: ProviderEvent,
) -> Result<(), ProviderError> {
    sender
        .send(Ok(event))
        .await
        .map_err(|_| ProviderError::Cancelled)
}

#[cfg(test)]
mod tests {
    use dx_core::provider::{ProviderEvent, ProviderRequest, ReasoningEffort};

    use super::*;
    use crate::messages::request_body;
    use crate::test_support::{FakeServer, Reply, sse_frame};

    /// Run one request against `reply` and collect every forwarded event.
    async fn collect(reply: Reply) -> Vec<Result<ProviderEvent, ProviderError>> {
        let server = FakeServer::start(vec![reply]).await;
        let http =
            dx_http::client::build_client(dx_http::client::ClientPolicy::PROXIED).expect("client");
        let request = ProviderRequest {
            model: "vendor/model".into(),
            system: String::new(),
            messages: Vec::new().into(),
            tools: Vec::new(),
            supports_parallel_tool_calls: None,
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: None,
            cache_policy: dx_core::CachePolicy::Default,
            measurement: None,
            automatic_retries: true,
        };
        let (sender, mut receiver) = mpsc::channel(32);
        let url = format!("{}/chat/completions", server.base_url());
        let secret = Secret::new("test-key");
        let pump = async move {
            let result = pump_stream(
                StreamRequest {
                    http: &http,
                    url: &url,
                    headers: &[],
                    secret: &secret,
                    request: &request,
                    body: request_body,
                    hooks: WireHooks::default(),
                    idle: STREAM_IDLE_TIMEOUT,
                    retry: RetryPolicy::default(),
                    route: Some("openrouter"),
                },
                &sender,
            )
            .await;

            drop(sender);
            result
        };
        let drain = async move {
            let mut events = Vec::new();

            while let Some(event) = receiver.recv().await {
                events.push(event);
            }

            events
        };
        let (pumped, mut events) = tokio::join!(pump, drain);

        if let Err(error) = pumped {
            events.push(Err(error));
        }

        events
    }

    #[tokio::test]
    async fn collect_drains_more_deltas_than_the_channel_capacity() {
        let payload = text_frame("x").repeat(40) + &finish_frame() + "data: [DONE]\n\n";
        let events = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            collect(Reply::sse(vec![payload.into_bytes()])),
        )
        .await
        .expect("collector stalled");
        assert_eq!(texts(&events).concat(), "x".repeat(40));
    }

    fn text_frame(text: &str) -> String {
        sse_frame(&format!(
            r#"{{"choices":[{{"index":0,"delta":{{"content":"{text}"}}}}]}}"#
        ))
    }

    fn finish_frame() -> String {
        sse_frame(r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}"#)
    }

    fn texts(events: &[Result<ProviderEvent, ProviderError>]) -> Vec<String> {
        events
            .iter()
            .filter_map(|event| match event {
                Ok(ProviderEvent::TextDelta(text)) => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    fn finishes(events: &[Result<ProviderEvent, ProviderError>]) -> usize {
        events
            .iter()
            .filter(|event| matches!(event, Ok(ProviderEvent::Finished(_))))
            .count()
    }

    fn tool_call_frame(fragment: &serde_json::Value) -> String {
        sse_frame(
            &serde_json::json!({
                "choices": [{ "index": 0, "delta": { "tool_calls": [fragment] } }]
            })
            .to_string(),
        )
    }

    #[tokio::test]
    async fn an_unattributable_tool_fragment_fails_the_stream_before_dispatch() {
        let fragments = [
            serde_json::json!({
                "index": 0,
                "id": "call_a",
                "function": { "name": "read_file", "arguments": "{}" }
            }),
            serde_json::json!({
                "index": 1,
                "id": "call_b",
                "function": { "name": "write_file", "arguments": "{}" }
            }),
            // Neither an index nor an id: it could extend either open call.
            serde_json::json!({ "function": { "arguments": "{}" } }),
        ];
        let mut payload = fragments.iter().map(tool_call_frame).collect::<String>();
        payload.push_str(&sse_frame(
            r#"{"choices":[{"index":0,"delta":{},"finish_reason":"tool_calls"}]}"#,
        ));

        let events = collect(Reply::sse(vec![payload.into_bytes()])).await;

        assert!(
            events
                .iter()
                .all(|event| !matches!(event, Ok(ProviderEvent::ToolCallComplete(_)))),
            "an ambiguous fragment must not dispatch a call: {events:?}"
        );
        assert!(
            matches!(events.last(), Some(Err(ProviderError::MalformedStream(_)))),
            "the rejection must surface as a provider error: {events:?}"
        );
    }

    #[tokio::test]
    async fn frames_after_the_terminal_marker_are_never_processed() {
        // The trailing frame is incomplete on purpose: only the decoder's
        // end-of-stream flush could turn it into an event, and that flush must
        // not run once the terminal marker has been seen.
        let first = format!(
            "{}data: [DONE]\n\ndata: {}",
            text_frame("kept"),
            r#"{"choices":[{"index":0,"delta":{"content":"after done"}}]}"#
        );
        let later_chunk = format!("{}{}", text_frame("later"), finish_frame());
        // The delay keeps the two writes in separate reads, so the trailing
        // frame is decoded by the decoder's end-of-stream flush rather than
        // arriving as a frame the loop already had in hand.
        let events = collect(
            Reply::sse(vec![first.into_bytes(), later_chunk.into_bytes()])
                .with_delay(std::time::Duration::from_millis(100)),
        )
        .await;

        assert_eq!(texts(&events), ["kept"], "{events:?}");
        assert_eq!(finishes(&events), 1, "{events:?}");
        assert!(events.iter().all(Result::is_ok), "{events:?}");
    }

    #[tokio::test]
    async fn eof_without_the_terminal_marker_still_flushes_the_last_frame() {
        // No trailing blank line and no `[DONE]`: the decoder's end-of-stream
        // flush is what makes the final partial frame count.
        let partial = format!("{}{}", text_frame("tail"), finish_frame())
            .trim_end()
            .to_owned();
        let events = collect(Reply::sse(vec![partial.into_bytes()])).await;

        assert_eq!(texts(&events), ["tail"], "{events:?}");
        assert_eq!(finishes(&events), 1, "{events:?}");
    }
    #[tokio::test]
    async fn metrics_transport_attempts_count_retried_sends() {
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

        let server = FakeServer::start(vec![
            Reply::status(429, "{}").with_header("Retry-After", "0"),
            Reply::sse(vec![format!(
                "{}{}data: [DONE]\n\n",
                text_frame("hello"),
                sse_frame(
                    r#"{"choices":[{"index":0,"delta":{},"finish_reason":"stop"}],"usage":{"prompt_tokens":12,"completion_tokens":3,"cost":0.25,"generation_id":"gen-1"}}"#
                )
            )
            .into_bytes()]),
        ])
        .await;
        let http =
            dx_http::client::build_client(dx_http::client::ClientPolicy::PROXIED).expect("client");
        let sink = Arc::new(RecordingSink {
            events: Mutex::new(Vec::new()),
        });
        let context = MeasurementContext::new(
            Some(sink.clone()),
            "session-a",
            Some("session-a".to_owned()),
            "root",
        );
        let tracker = context.start_request("req-1", "vendor/model", Purpose::Turn, Some(1), None);
        let request = ProviderRequest {
            model: "vendor/model".into(),
            system: "Keep it short.".into(),
            messages: Vec::new().into(),
            tools: Vec::new(),
            supports_parallel_tool_calls: None,
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: None,
            cache_policy: dx_core::CachePolicy::Default,
            measurement: Some(Arc::clone(&tracker)),
            automatic_retries: true,
        };
        let (sender, mut receiver) = mpsc::channel(32);
        let url = format!("{}/chat/completions", server.base_url());
        let secret = Secret::new("test-key");
        let pumped = pump_stream(
            StreamRequest {
                http: &http,
                url: &url,
                headers: &[],
                secret: &secret,
                request: &request,
                body: request_body,
                hooks: WireHooks::default(),
                idle: STREAM_IDLE_TIMEOUT,
                retry: RetryPolicy::default(),
                route: Some("openrouter"),
            },
            &sender,
        )
        .await;

        drop(sender);
        while receiver.recv().await.is_some() {}
        pumped.expect("retry succeeds");
        tracker.finish(Outcome::Ok, None);

        assert_eq!(server.requests().len(), 2, "two transport attempts");
        let events = sink.events.lock().unwrap();
        let MeasurementV1::Request(request) = events
            .iter()
            .find(|event| matches!(event, MeasurementV1::Request(_)))
            .expect("request measurement")
        else {
            unreachable!()
        };
        assert_eq!(request.attempts, 2);
        let expected_context = dx_core::metrics::ContextBucketCounts {
            instructions: "Keep it short.".len() as u64,
            ..dx_core::metrics::ContextBucketCounts::default()
        };

        assert_eq!(request.context, Some(expected_context));
        assert_eq!(request.route.as_deref(), Some("openrouter"));
        assert!(request.first_delta_ms.is_some());
        assert_eq!(request.envelope.agent, "root");
    }

    #[tokio::test]
    async fn a_request_without_automatic_retries_never_resends_a_rate_limit() {
        let server = FakeServer::start(vec![
            Reply::status(429, "{}").with_header("Retry-After", "0"),
            Reply::sse(vec![
                format!("{}{}", text_frame("sentinel"), finish_frame()).into_bytes(),
            ]),
        ])
        .await;
        let http =
            dx_http::client::build_client(dx_http::client::ClientPolicy::PROXIED).expect("client");
        let request = ProviderRequest {
            model: "vendor/model".into(),
            system: String::new(),
            messages: Vec::new().into(),
            tools: Vec::new(),
            supports_parallel_tool_calls: None,
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: None,
            cache_policy: dx_core::CachePolicy::Default,
            measurement: None,
            automatic_retries: false,
        };
        let (sender, mut receiver) = mpsc::channel(32);
        let url = format!("{}/chat/completions", server.base_url());
        let secret = Secret::new("test-key");
        let pumped = pump_stream(
            StreamRequest {
                http: &http,
                url: &url,
                headers: &[],
                secret: &secret,
                request: &request,
                body: request_body,
                hooks: WireHooks::default(),
                idle: STREAM_IDLE_TIMEOUT,
                retry: RetryPolicy::default(),
                route: Some("openrouter"),
            },
            &sender,
        )
        .await;

        drop(sender);
        while receiver.recv().await.is_some() {}

        assert!(matches!(pumped, Err(ProviderError::RateLimited { .. })));
        assert_eq!(
            server.requests().len(),
            1,
            "a one-shot request must not resend after a rejection"
        );
    }

    fn route_retry_wait(_error: &ProviderError) -> Option<u64> {
        Some(0)
    }

    #[tokio::test]
    async fn a_request_without_automatic_retries_never_resends_a_route_retry_class() {
        let server = FakeServer::start(vec![
            Reply::status(402, "{}"),
            Reply::sse(vec![
                format!("{}{}", text_frame("sentinel"), finish_frame()).into_bytes(),
            ]),
        ])
        .await;
        let http =
            dx_http::client::build_client(dx_http::client::ClientPolicy::PROXIED).expect("client");
        let request = ProviderRequest {
            model: "vendor/model".into(),
            system: String::new(),
            messages: Vec::new().into(),
            tools: Vec::new(),
            supports_parallel_tool_calls: None,
            max_output_tokens: None,
            reasoning: ReasoningEffort::Default,
            reasoning_value: None,
            session_id: None,
            cache_policy: dx_core::CachePolicy::Default,
            measurement: None,
            automatic_retries: false,
        };
        let (sender, mut receiver) = mpsc::channel(32);
        let url = format!("{}/chat/completions", server.base_url());
        let secret = Secret::new("test-key");
        let hooks = WireHooks {
            retry_wait: Some(route_retry_wait),
            ..WireHooks::default()
        };
        let pumped = pump_stream(
            StreamRequest {
                http: &http,
                url: &url,
                headers: &[],
                secret: &secret,
                request: &request,
                body: request_body,
                hooks,
                idle: STREAM_IDLE_TIMEOUT,
                retry: RetryPolicy::default(),
                route: Some("openrouter"),
            },
            &sender,
        )
        .await;

        drop(sender);
        while receiver.recv().await.is_some() {}

        assert!(matches!(pumped, Err(ProviderError::PaymentRequired { .. })));
        assert_eq!(
            server.requests().len(),
            1,
            "a route-specific retry class must not resend a one-shot request"
        );
    }
}
