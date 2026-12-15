//! The streamed chat request: send, decode, assemble, and forward.

use std::time::Duration;

use dx_core::Secret;
use dx_core::error::ProviderError;
use dx_core::provider::{ProviderEvent, ProviderRequest};
use futures_util::StreamExt;
use tokio::sync::mpsc;

use crate::error::{check_response_with, retry_delay, stalled, transport_error};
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
    /// Billing route id recorded on request measurements when known.
    pub route: Option<&'static str>,
}

/// Send one chat completion and forward every assembled event to `sender`.
pub async fn pump_stream(
    stream: StreamRequest<'_>,
    sender: &mpsc::Sender<Result<ProviderEvent, ProviderError>>,
) -> Result<(), ProviderError> {
    if let Some(route) = stream.route {
        stream.request.set_route(route);
    }
    let idle = stream.idle;
    let body = (stream.body)(stream.request)?;

    stream
        .request
        .set_context_with(|| dx_core::metrics::context::openai(&body));

    let response = send(&stream, &body, sender).await?;

    let mut decoder = SseDecoder::new();
    let mut assembler = Assembler::with_hooks(stream.hooks);
    let mut bytes = response.bytes_stream();
    // The terminal marker ends the response. Anything after it, in the same
    // chunk or a later one, is not part of this completion: processing it would
    // make the outcome depend on where the chunk boundaries fell.
    let mut terminal = false;

    'stream: loop {
        let next = tokio::time::timeout(idle, bytes.next())
            .await
            .map_err(|_| stalled(idle))?;
        let Some(chunk) = next else {
            break 'stream;
        };
        let chunk = chunk.map_err(transport_error)?;

        for sse in decoder
            .push(&chunk)
            .map_err(|error| ProviderError::MalformedStream(error.to_string()))?
        {
            for event in assembler.on_sse(&sse)? {
                stream.request.observe_event(&event);
                send_event(sender, event).await?;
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
        for sse in decoder
            .finish()
            .map_err(|error| ProviderError::MalformedStream(error.to_string()))?
        {
            for event in assembler.on_sse(&sse)? {
                stream.request.observe_event(&event);
                send_event(sender, event).await?;
            }
        }
    }

    for event in assembler.finish()? {
        stream.request.observe_event(&event);
        send_event(sender, event).await?;
    }

    Ok(())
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

/// POST the request body, re-sending it while the provider keeps rejecting it
/// with a `Retry-After` the caller can afford to wait out.
///
/// Only the send is repeated. A rejection means the provider refused the request
/// before generating anything, so nothing was billed and no output exists to
/// duplicate. A failure partway through the stream is never retried: the pump
/// has already forwarded deltas to the consumer.
async fn send(
    stream: &StreamRequest<'_>,
    body: &serde_json::Value,
    sender: &mpsc::Sender<Result<ProviderEvent, ProviderError>>,
) -> Result<reqwest::Response, ProviderError> {
    let StreamRequest {
        http,
        url,
        headers,
        secret,
        request,
        hooks,
        idle,
        ..
    } = *stream;
    let mut attempt = 0;

    loop {
        attempt += 1;
        request.begin_transport_attempt();

        // `send()` consumes the builder, so every attempt rebuilds it from the
        // one body, and no attempt can drift from the others.
        let mut builder = http.post(url).bearer_auth(secret.expose());

        for (name, value) in headers {
            builder = builder.header(name.as_str(), value.as_str());
        }

        let response = tokio::time::timeout(idle, builder.json(body).send())
            .await
            .map_err(|_| stalled(idle))?
            .map_err(transport_error)?;

        let error = match check_response_with(response, hooks).await {
            Ok(response) => return Ok(response),
            Err(error) => error,
        };
        if !request.automatic_retries {
            return Err(error);
        }
        let Some(delay) = retry_delay(&error, attempt, hooks) else {
            return Err(error);
        };

        let warning = ProviderEvent::Warning(retry_warning(&error, attempt + 1, delay));
        request.observe_event(&warning);
        send_event(sender, warning).await?;
        wait(sender, delay).await?;
    }
}

/// Wait out one retry delay, or give up as soon as the consumer is gone.
async fn wait(
    sender: &mpsc::Sender<Result<ProviderEvent, ProviderError>>,
    delay: Duration,
) -> Result<(), ProviderError> {
    tokio::select! {
        () = sender.closed() => Err(ProviderError::Cancelled),
        () = tokio::time::sleep(delay) => Ok(()),
    }
}

/// One line naming the rejection, the attempt, and the wait.
fn retry_warning(error: &ProviderError, attempt: u32, delay: Duration) -> String {
    let reason = match error.unclassified() {
        ProviderError::RateLimited { .. } => "rate limited by the provider",
        ProviderError::PaymentRequired { .. } => {
            "the provider's in-flight payment budget is exhausted"
        }
        _ => "the provider rejected the request",
    };

    format!(
        "{reason}; retry {attempt}/{max} in {}",
        describe(delay),
        max = crate::error::MAX_ATTEMPTS
    )
}

fn describe(delay: Duration) -> String {
    if delay.subsec_millis() == 0 {
        format!("{}s", delay.as_secs())
    } else {
        format!("{}ms", delay.as_millis())
    }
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
                route: Some("openrouter"),
            },
            &sender,
        )
        .await;
        drop(sender);

        let mut events = Vec::new();
        while let Some(event) = receiver.recv().await {
            events.push(event);
        }
        if let Err(error) = pumped {
            events.push(Err(error));
        }

        events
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
        ])
        .await;
        let http =
            dx_http::client::build_client(dx_http::client::ClientPolicy::PROXIED).expect("client");
        let request = ProviderRequest {
            model: "vendor/model".into(),
            system: String::new(),
            messages: Vec::new().into(),
            tools: Vec::new(),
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
            "a one-shot report request must not resend after a rejection"
        );
    }

    fn route_retry_wait(_error: &ProviderError) -> Option<u64> {
        Some(0)
    }

    #[tokio::test]
    async fn a_request_without_automatic_retries_never_resends_a_route_retry_class() {
        let server = FakeServer::start(vec![Reply::status(402, "{}")]).await;
        let http =
            dx_http::client::build_client(dx_http::client::ClientPolicy::PROXIED).expect("client");
        let request = ProviderRequest {
            model: "vendor/model".into(),
            system: String::new(),
            messages: Vec::new().into(),
            tools: Vec::new(),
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
            "a route-specific retry class must not resend a one-shot report request"
        );
    }
}
