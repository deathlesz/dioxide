//! Agent-owned dispatch broker for one codemode invocation.

use std::collections::{BTreeMap, VecDeque};
use std::future::ready;

use futures_util::{FutureExt, StreamExt, future::BoxFuture, stream::FuturesUnordered};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::time::{Instant, sleep_until};

use super::*;
use crate::CallId;
use crate::codemode::{
    self, ARGUMENT_LIMIT, AuditCall, ImageMetadata, OUTPUT_LIMIT, Reply, Request, Worker,
    WorkerEvent,
};
use crate::metrics::Outcome as MetricOutcome;
use crate::metrics::unix_seconds;
use crate::tool::{Tool, truncate_output};
use crate::tool_search::MAX_QUERY_BYTES;

const MAX_CALLS: usize = 32;
const PARALLEL_CALLS: usize = 8;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    code: String,
}

impl Agent {
    fn codemode_eligible(&self, name: &str, tool: &dyn Tool, caller: &AgentId) -> bool {
        codemode::target_name(name)
            && !matches!(tool.availability(caller), Availability::Unavailable(_))
            && self.policy.mode_denial(tool).is_none()
            && (name != tool_search::NAME || self.searchable_tools(caller).next().is_some())
    }

    pub(super) fn codemode_available(&self, caller: &AgentId) -> bool {
        self.codemode_runner.is_some()
            && self
                .tools
                .iter()
                .any(|(name, tool)| self.codemode_eligible(name, tool, caller))
    }

    async fn wait_mode_request(&self) {
        while !self.has_pending_mode_request() {
            self.mode_requested.notified().await;
        }
    }

    pub(super) async fn run_codemode(
        &self,
        parent: &ToolCall,
        events: &EventEmitter,
        cancel: &CancellationToken,
    ) -> Result<ToolResult, AgentError> {
        let deadline = Instant::now() + self.codemode_timeout;
        let Some(runner) = self.codemode_runner.as_ref() else {
            return Ok(ToolResult::denied(
                parent,
                "codemode has no worker runner; use direct tool calls",
            ));
        };
        let Ok(Arguments { code }) = serde_json::from_value(parent.arguments.clone()) else {
            return Ok(ToolResult::new(
                parent,
                ToolStatus::Error,
                "codemode takes only a `code` string",
                false,
            ));
        };
        if code.trim().is_empty() || code.len() > ARGUMENT_LIMIT {
            return Ok(ToolResult::new(
                parent,
                ToolStatus::Error,
                "codemode source must be nonblank and at most 64 KiB",
                false,
            ));
        }

        let mut broker = Broker {
            agent: self,
            parent: &parent.id,
            events,
            cancel,
            deadline,
            caller: AgentId::new(self.config.agent_id.clone()),
            expected_id: 1,
            attempts: 0,
            queued: VecDeque::new(),
            running: FuturesUnordered::new(),
            active: BTreeMap::new(),
            effects: Vec::new(),
        };
        let started = tokio::select! {
            biased;
            () = cancel.cancelled() => Err(Stop::Cancelled),
            () = self.wait_mode_request() => Err(Stop::Mode),
            () = sleep_until(deadline) => Err(Stop::Timeout),
            worker = runner.start(deadline) => worker.map_err(|_| Stop::Failed("codemode isolation or worker startup failed; use direct tool calls")),
        };
        let (stop, stopped_at) = match started {
            Err(stop) => (Ok(stop), None),
            Ok(mut worker) => {
                let handshake = tokio::select! {
                    biased;
                    () = cancel.cancelled() => Err(Stop::Cancelled),
                    () = self.wait_mode_request() => Err(Stop::Mode),
                    () = sleep_until(deadline) => Err(Stop::Timeout),
                    ready = worker.handshake(code) => ready.map_err(|_| Stop::Failed("codemode isolation or worker startup failed; use direct tool calls")),
                };
                let driven = match handshake {
                    Ok(()) => broker.drive(worker.as_mut()).await,
                    Err(stop) => Ok(stop),
                };
                let stopped = match driven {
                    Ok(Stop::Mode) => broker.finish_active().await,
                    other => other,
                };
                // No other branch may drop this cleanup future. The runner also
                // owns the process deadline, even during journal I/O. Capture
                // the stop instant before cleanup so worker shutdown is not
                // charged to nested call durations.
                let stopped_at = Instant::now();
                broker.running.clear();
                worker.close().await;
                (stopped, Some(stopped_at))
            }
        };

        let stop_kind = match &stop {
            Ok(stop) => stop.kind(),
            Err(_) => StopKind::Failed,
        };
        let cleanup = broker.finalize(stop_kind, stopped_at).await;
        let stop = stop?;
        cleanup?;
        if let Stop::Complete(content) = stop {
            return Ok(ToolResult::new(parent, ToolStatus::Ok, content, false));
        }
        let (status, reason) = match stop {
            Stop::Cancelled => (ToolStatus::Indeterminate, "codemode cancelled"),
            Stop::Mode => (ToolStatus::Error, "codemode stopped for a mode change"),
            Stop::Timeout => (ToolStatus::Error, "codemode exceeded its wall deadline"),
            Stop::Failed(reason) => (ToolStatus::Error, reason),
            Stop::Complete(_) => unreachable!(),
        };
        Ok(ToolResult::new(
            parent,
            status,
            broker.failure(reason),
            false,
        ))
    }
}

enum Stop {
    Complete(String),
    Cancelled,
    Mode,
    Timeout,
    Failed(&'static str),
}

#[derive(Clone, Copy)]
enum StopKind {
    Complete,
    Cancelled,
    Mode,
    Timeout,
    Failed,
}

impl Stop {
    fn kind(&self) -> StopKind {
        match self {
            Self::Complete(_) => StopKind::Complete,
            Self::Cancelled => StopKind::Cancelled,
            Self::Mode => StopKind::Mode,
            Self::Timeout => StopKind::Timeout,
            Self::Failed(_) => StopKind::Failed,
        }
    }
}

struct Work {
    id: u32,
    call: ToolCall,
    /// Tools that opt into overlap may share a batch. All other calls,
    /// including unknown tools, are exclusive barriers in submission order.
    parallel: bool,
}

#[derive(Clone, Copy)]
struct StartedCall {
    at: Instant,
    wall: u64,
}

struct Active {
    work: Work,
    started: Arc<std::sync::Mutex<Option<StartedCall>>>,
    intent_recorded: bool,
    /// The deferred-schema scope this call was dispatched with, so a successful
    /// nested `tool_search` activates exactly what it could see.
    search_scope: Option<SearchScope>,
}
struct ToolMetric {
    dispatched: bool,
    outcome: MetricOutcome,
    elapsed_ms: Option<u64>,
    timestamp: Option<u64>,
    result_bytes: Option<u64>,
    truncated: Option<bool>,
}
struct Outcome {
    audit: AuditCall,
    event: AgentEvent,
    metric: ToolMetric,
}

struct StagedReply {
    id: u32,
    outcome: Outcome,
    reply: Reply,
    search_scope: Option<SearchScope>,
}

type Completion<'a> = BoxFuture<'a, (u32, Invocation)>;

struct Broker<'a> {
    agent: &'a Agent,
    parent: &'a CallId,
    events: &'a EventEmitter,
    cancel: &'a CancellationToken,
    deadline: Instant,
    caller: AgentId,
    expected_id: u32,
    attempts: usize,
    queued: VecDeque<Work>,
    running: FuturesUnordered<Completion<'a>>,
    active: BTreeMap<u32, Active>,
    effects: Vec<(String, ToolStatus)>,
}

impl<'a> Broker<'a> {
    async fn drive(&mut self, worker: &mut dyn Worker) -> Result<Stop, AgentError> {
        loop {
            let can_start = self.can_start();
            let event = tokio::select! {
                biased;
                () = self.cancel.cancelled() => return Ok(Stop::Cancelled),
                () = self.agent.wait_mode_request() => return Ok(Stop::Mode),
                () = sleep_until(self.deadline) => return Ok(Stop::Timeout),
                message = worker.receive() => match message {
                    Ok(WorkerEvent::Request { id, request }) => {
                        if id != self.expected_id || id == u32::MAX {
                            return Ok(Stop::Failed("invalid codemode request sequence"));
                        }
                        self.expected_id += 1;
                        self.admit(id, request)
                            .await
                            .map(|reply| reply.into_iter().collect::<Vec<_>>())
                    }
                    Ok(WorkerEvent::Finished(Ok(content))) if !self.pending() && content.len() <= OUTPUT_LIMIT => return Ok(Stop::Complete(content)),
                    Ok(WorkerEvent::Finished(_)) if self.pending() => return Ok(Stop::Failed("codemode stopped with pending calls")),
                    Ok(WorkerEvent::Finished(_)) => return Ok(Stop::Failed("codemode JavaScript failed or returned an unsupported or oversized value")),
                    Err(_) => return Ok(Stop::Failed("codemode worker stopped or sent invalid IPC")),
                },
                () = ready(()), if can_start => Ok(self.start_ready().await?),
                Some((id, invocation)) = self.running.next(), if !self.running.is_empty() => {
                    Ok(self.complete_ready(id, invocation).await?)
                }
            };
            let replies = match event {
                Err(stop) => return Ok(stop),
                Ok(replies) => replies,
            };

            for (id, reply) in replies {
                if worker.reply(id, reply).is_err() {
                    return Ok(Stop::Failed("codemode reply could not be sent"));
                }
            }
        }
    }

    fn pending(&self) -> bool {
        !self.active.is_empty() || !self.queued.is_empty()
    }

    async fn admit(&mut self, id: u32, request: Request) -> Result<Option<(u32, Reply)>, Stop> {
        let reply = match request {
            Request::Search { query } => {
                let query = query.trim();
                if query.is_empty() || query.len() > MAX_QUERY_BYTES {
                    Reply::Invalid(
                        "search query must contain 1–256 UTF-8 bytes after trimming".to_owned(),
                    )
                } else {
                    let specs = self
                        .agent
                        .tools
                        .iter()
                        .filter(|(name, tool)| {
                            self.agent.codemode_eligible(name, *tool, &self.caller)
                        })
                        .map(|(_, tool)| tool.spec());
                    Reply::Json(
                        SearchScope::new(specs)
                            .map_or_else(|| json!([]), |scope| scope.discover(query)),
                    )
                }
            }
            Request::Schema { name } if !valid_name(&name) => {
                Reply::Invalid("expected a bounded tool name".to_owned())
            }
            Request::Schema { name } => {
                let schema = self.agent.tools.get(&name).filter(|tool| {
                    self.agent
                        .codemode_eligible(&name, tool.as_ref(), &self.caller)
                });
                match schema {
                    None => Reply::Json(Value::Null),
                    Some(tool) => match serde_json::to_vec(&tool.spec()) {
                        Ok(bytes) if bytes.len() <= OUTPUT_LIMIT => Reply::Json(
                            serde_json::from_slice(&bytes).expect("serialized ToolSpec"),
                        ),
                        _ => Reply::Invalid("tool schema exceeds 32 KiB".to_owned()),
                    },
                }
            }
            Request::Call { name, args } => {
                if self.attempts >= MAX_CALLS {
                    return Err(Stop::Failed("codemode exceeded 32 nested call attempts"));
                }
                self.attempts += 1;
                let valid = valid_name(&name)
                    && args.is_object()
                    && serde_json::to_vec(&args).is_ok_and(|bytes| bytes.len() <= ARGUMENT_LIMIT);
                if !valid {
                    return Ok(Some((
                        id,
                        Reply::Invalid(
                            "call requires a bounded tool name and a JSON object at most 64 KiB"
                                .to_owned(),
                        ),
                    )));
                }

                let call = ToolCall::new(format!("nested-{}", uuid::Uuid::new_v4()), name, args);
                self.events
                    .send(AgentEvent::ToolCallStarted {
                        call_id: call.id.as_str().to_owned(),
                        parent_call_id: Some(self.parent.as_str().to_owned()),
                        tool: call.name.clone(),
                        arguments: call.arguments.clone(),
                    })
                    .await;
                let parallel = self
                    .agent
                    .tools
                    .get(&call.name)
                    .is_some_and(|tool| tool.codemode_can_overlap());
                self.queued.push_back(Work { id, call, parallel });

                return Ok(None);
            }
        };
        Ok(Some((id, reply)))
    }

    fn can_start(&self) -> bool {
        self.queued.front().is_some_and(|next| {
            self.active.is_empty()
                || (next.parallel
                    && self.active.len() < PARALLEL_CALLS
                    && self.active.values().all(|active| active.work.parallel))
        })
    }

    fn admission_stopped(&self) -> bool {
        self.agent.has_pending_mode_request()
            || self.cancel.is_cancelled()
            || Instant::now() >= self.deadline
    }

    async fn start_ready(&mut self) -> Result<Vec<(u32, Reply)>, AgentError> {
        let mut prepared = Vec::new();
        let mut denied = Vec::new();

        // The queue is already populated by drive's biased worker receive.
        // Never wait for another request or cross an exclusive call to fill slots.
        while !self.admission_stopped() && self.can_start() {
            let work = self.queued.pop_front().expect("scheduled a queued call");
            let id = work.id;
            self.active.insert(
                id,
                Active {
                    work,
                    started: Arc::new(std::sync::Mutex::new(None)),
                    intent_recorded: false,
                    search_scope: None,
                },
            );

            match self.authorize(&self.active[&id].work.call) {
                Ok((tool, search_scope)) => {
                    self.agent
                        .journal
                        .record_nested_dispatch(self.parent, &self.active[&id].work.call)
                        .await
                        .map_err(|error| AgentError::Journal(error.0))?;
                    if let Some(active) = self.active.get_mut(&id) {
                        active.intent_recorded = true;
                    }
                    prepared.push((id, tool, search_scope));
                }
                Err(reason) => denied.push((id, reason)),
            }
        }

        if !prepared.is_empty() {
            self.sync_nested().await?;
        }

        if !self.admission_stopped() {
            for (id, tool, search_scope) in prepared {
                self.start(id, tool, search_scope);
            }
        }

        let mut replies = Vec::new();
        for (id, reason) in denied {
            let call = &self.active[&id].work.call;
            let invocation = Invocation::plain(ToolResult::denied(call, reason));
            replies.push((id, self.complete(id, invocation).await?));
        }

        Ok(replies)
    }

    fn authorize(&self, call: &ToolCall) -> Result<(Arc<dyn Tool>, Option<SearchScope>), String> {
        let tool = self.agent.authorize_tool(call, &self.caller)?;
        if !self
            .agent
            .codemode_eligible(&call.name, tool.as_ref(), &self.caller)
        {
            return Err("tool is not an eligible codemode target".to_owned());
        }

        // A nested search sees exactly what a direct one would: the caller's
        // deferred, enabled, mode-eligible schemas.
        let search_scope =
            if call.name == tool_search::NAME {
                Some(self.agent.search_scope(&self.caller).ok_or_else(|| {
                    "no eligible deferred tools are available for search".to_owned()
                })?)
            } else {
                None
            };

        Ok((tool, search_scope))
    }

    fn start(&mut self, id: u32, tool: Arc<dyn Tool>, search_scope: Option<SearchScope>) {
        let active = self.active.get_mut(&id).expect("starting an active call");
        let call = &active.work.call;
        let started = Arc::clone(&active.started);
        let agent = self.agent;
        let call = call.clone();
        let mut context = agent.tool_context_for(&call, self.events, Some(OUTPUT_LIMIT));
        context.search_scope = search_scope.clone();
        active.search_scope = search_scope;
        let cancel = self.cancel;
        let deadline = self.deadline;
        let caller = self.caller.clone();
        self.running.push(Box::pin(async move {
            let invocation = if agent.has_pending_mode_request()
                || cancel.is_cancelled()
                || Instant::now() >= deadline
                || !agent.codemode_eligible(&call.name, tool.as_ref(), &caller)
                || agent.policy.evaluate(tool.as_ref(), &call, &caller) != Decision::Allow
            {
                Invocation::plain(ToolResult::not_executed(
                    &call,
                    "codemode stopped admission or the target became unavailable",
                ))
            } else {
                *started.lock().unwrap_or_else(|poison| poison.into_inner()) = Some(StartedCall {
                    at: Instant::now(),
                    wall: unix_seconds(),
                });
                invoke_tool(tool.as_ref(), &call, &context).await
            };
            (id, invocation)
        }));
    }

    async fn complete(&mut self, id: u32, invocation: Invocation) -> Result<Reply, AgentError> {
        let staged = self.stage_reply(id, invocation);
        if let Err(error) = self.append_outcome(&staged.outcome).await {
            self.record_unresolved(&staged.outcome);
            return Err(error);
        }
        if let Err(error) = self.sync_nested().await {
            self.record_unresolved(&staged.outcome);
            return Err(error);
        }
        Ok(self.publish_reply(staged).await.1)
    }

    async fn complete_ready(
        &mut self,
        id: u32,
        invocation: Invocation,
    ) -> Result<Vec<(u32, Reply)>, AgentError> {
        let mut staged = vec![self.stage_reply(id, invocation)];

        // A pending poll ends the group; a slow sibling never holds a reply.
        while let Some(Some((id, invocation))) = self.running.next().now_or_never() {
            staged.push(self.stage_reply(id, invocation));
        }

        for reply in &staged {
            if let Err(error) = self.append_outcome(&reply.outcome).await {
                for staged in &staged {
                    self.record_unresolved(&staged.outcome);
                }
                return Err(error);
            }
        }
        if let Err(error) = self.sync_nested().await {
            for staged in &staged {
                self.record_unresolved(&staged.outcome);
            }
            return Err(error);
        }

        let mut published = Vec::with_capacity(staged.len());

        for reply in staged {
            published.push(self.publish_reply(reply).await);
        }

        Ok(published)
    }

    fn stage_reply(&mut self, id: u32, invocation: Invocation) -> StagedReply {
        let Invocation {
            mut result,
            process_id,
            metadata,
        } = invocation;
        let active = self
            .active
            .remove(&id)
            .expect("completion for active codemode call");
        let images = std::mem::take(&mut result.images)
            .into_iter()
            .take(32)
            .filter(|image| image.media_type.len() <= 128)
            .map(|image| ImageMetadata {
                mime_type: image.media_type,
            })
            .collect();
        let (content, truncated) = truncate_output(result.content, OUTPUT_LIMIT);
        result.content = content;
        result.truncated |= truncated;
        // The script sees metadata, the journal never does, and an absurd value
        // cannot crowd the frame budget.
        let metadata = metadata.filter(|value| {
            serde_json::to_vec(value).is_ok_and(|bytes| bytes.len() <= OUTPUT_LIMIT)
        });
        let reply = Reply::Tool {
            status: result.status,
            content: result.content.clone(),
            truncated: result.truncated,
            images,
            metadata,
        };
        let started = *active
            .started
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let metric = live_metric(active.intent_recorded, started, &result);

        StagedReply {
            id,
            outcome: self.outcome(active.work, result, process_id, metric),
            reply,
            search_scope: active.search_scope,
        }
    }

    async fn publish_reply(&mut self, staged: StagedReply) -> (u32, Reply) {
        self.publish_outcome(staged.outcome).await;

        // Activation follows the journal: an unrecorded search offers
        // nothing to the next request.
        if let (
            Some(scope),
            Reply::Tool {
                status: ToolStatus::Ok,
                metadata: Some(selected),
                ..
            },
        ) = (staged.search_scope, &staged.reply)
        {
            let mut activation = self
                .agent
                .activation
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            scope.apply(&mut activation, selected);
        }

        (staged.id, staged.reply)
    }

    fn outcome(
        &self,
        work: Work,
        result: ToolResult,
        process_id: Option<String>,
        metric: ToolMetric,
    ) -> Outcome {
        let mut event = tool_result_event(&result, process_id);
        if let AgentEvent::ToolResult {
            parent_call_id,
            nested_arguments,
            ..
        } = &mut event
        {
            *parent_call_id = Some(self.parent.as_str().to_owned());
            *nested_arguments = Some(work.call.arguments.clone());
        }

        Outcome {
            audit: AuditCall {
                parent_call_id: self.parent.clone(),
                turn: 0,
                parent_occurrence: 0,
                pending: false,
                call: work.call,
                result,
            },
            event,
            metric,
        }
    }

    fn record_metric(&self, metric: &ToolMetric, call: &ToolCall) {
        self.agent.record_tool_observation(
            call,
            Some(self.parent),
            metric.dispatched,
            metric.outcome,
            metric.elapsed_ms,
            metric.timestamp,
            metric.result_bytes,
            metric.truncated,
        );
    }

    fn record_unresolved(&self, outcome: &Outcome) {
        let metric = ToolMetric {
            dispatched: outcome.metric.dispatched,
            outcome: MetricOutcome::Unresolved,
            elapsed_ms: outcome.metric.elapsed_ms,
            timestamp: outcome.metric.timestamp,
            result_bytes: None,
            truncated: None,
        };
        self.record_metric(&metric, &outcome.audit.call);
    }

    async fn append_outcome(&mut self, outcome: &Outcome) -> Result<(), AgentError> {
        self.agent
            .journal
            .record_nested_result(&outcome.audit)
            .await
            .map_err(|error| AgentError::Journal(error.0))
    }

    async fn sync_nested(&mut self) -> Result<(), AgentError> {
        self.agent
            .journal
            .sync_nested()
            .await
            .map_err(|error| AgentError::Journal(error.0))
    }

    async fn publish_outcome(&mut self, outcome: Outcome) {
        self.record_metric(&outcome.metric, &outcome.audit.call);
        self.effects
            .push((outcome.audit.call.name, outcome.audit.result.status));
        self.events.send(outcome.event).await;
    }

    async fn persist(
        &mut self,
        work: Work,
        result: ToolResult,
        process_id: Option<String>,
        metric: ToolMetric,
    ) -> Result<(), AgentError> {
        let outcome = self.outcome(work, result, process_id, metric);
        if let Err(error) = self.append_outcome(&outcome).await {
            self.record_unresolved(&outcome);
            return Err(error);
        }
        if let Err(error) = self.sync_nested().await {
            self.record_unresolved(&outcome);
            return Err(error);
        }
        self.publish_outcome(outcome).await;
        Ok(())
    }

    async fn finish_active(&mut self) -> Result<Stop, AgentError> {
        while !self.running.is_empty() {
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => return Ok(Stop::Cancelled),
                () = sleep_until(self.deadline) => return Ok(Stop::Timeout),
                Some((id, invocation)) = self.running.next() => { self.complete(id, invocation).await?; }
            }
        }
        Ok(Stop::Mode)
    }

    async fn finalize(
        &mut self,
        stop: StopKind,
        stopped_at: Option<Instant>,
    ) -> Result<(), AgentError> {
        self.running.clear();
        let stopped_at = stopped_at.unwrap_or_else(Instant::now);
        let mut failure = None;
        for active in std::mem::take(&mut self.active).into_values() {
            let started = *active
                .started
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let result = if started.is_some() {
                ToolResult::new(
                    &active.work.call,
                    ToolStatus::Indeterminate,
                    "codemode stopped after dispatch; the outcome is unknown and will not be replayed",
                    false,
                )
            } else {
                ToolResult::not_executed(&active.work.call, "codemode stopped before dispatch")
            };
            let (outcome, elapsed_ms, dispatched, timestamp) = if let Some(started) = started {
                let outcome = match stop {
                    StopKind::Cancelled => MetricOutcome::Cancelled,
                    StopKind::Timeout | StopKind::Failed | StopKind::Mode => MetricOutcome::Error,
                    StopKind::Complete => MetricOutcome::Unresolved,
                };
                let elapsed_ms = Some(
                    u64::try_from(stopped_at.saturating_duration_since(started.at).as_millis())
                        .unwrap_or(u64::MAX),
                );
                (outcome, elapsed_ms, true, Some(started.wall))
            } else {
                let outcome = match stop {
                    StopKind::Cancelled => MetricOutcome::Cancelled,
                    _ => MetricOutcome::NotExecuted,
                };
                (outcome, None, active.intent_recorded, None)
            };
            let metric = ToolMetric {
                dispatched,
                outcome,
                elapsed_ms,
                timestamp,
                result_bytes: None,
                truncated: None,
            };
            if let Err(error) = self.persist(active.work, result, None, metric).await {
                failure.get_or_insert(error);
            }
        }
        while let Some(work) = self.queued.pop_front() {
            let result = ToolResult::not_executed(&work.call, "codemode stopped before dispatch");
            let outcome = match stop {
                StopKind::Cancelled => MetricOutcome::Cancelled,
                _ => MetricOutcome::NotExecuted,
            };
            let metric = ToolMetric {
                dispatched: false,
                outcome,
                elapsed_ms: None,
                timestamp: None,
                result_bytes: None,
                truncated: None,
            };
            if let Err(error) = self.persist(work, result, None, metric).await {
                failure.get_or_insert(error);
            }
        }
        failure.map_or(Ok(()), Err)
    }

    fn failure(&self, reason: &str) -> String {
        let count = |status| self.effects.iter().filter(|(_, s)| *s == status).count();
        if self.effects.is_empty() {
            return reason.to_owned();
        }
        let finished = self.effects.len()
            - count(ToolStatus::Indeterminate)
            - count(ToolStatus::Denied)
            - count(ToolStatus::NotExecuted);
        let mut summary = format!(
            "{reason}. Nested audit: {finished} finished, {} denied, {} not started, {} uncertain.",
            count(ToolStatus::Denied),
            count(ToolStatus::NotExecuted),
            count(ToolStatus::Indeterminate)
        );
        for (name, _) in self
            .effects
            .iter()
            .filter(|(_, status)| *status == ToolStatus::Indeterminate)
            .take(4)
        {
            use std::fmt::Write as _;
            let _ = write!(summary, " {name}: outcome unknown.");
        }
        summary
    }
}

fn live_metric(
    intent_recorded: bool,
    started: Option<StartedCall>,
    result: &ToolResult,
) -> ToolMetric {
    if result.status == ToolStatus::Denied && !intent_recorded {
        return ToolMetric {
            dispatched: false,
            outcome: MetricOutcome::Denied,
            elapsed_ms: None,
            timestamp: None,
            result_bytes: None,
            truncated: None,
        };
    }

    if result.status == ToolStatus::NotExecuted {
        return ToolMetric {
            dispatched: intent_recorded,
            outcome: MetricOutcome::NotExecuted,
            elapsed_ms: None,
            timestamp: None,
            result_bytes: None,
            truncated: None,
        };
    }

    let has_output = matches!(
        result.status,
        ToolStatus::Ok | ToolStatus::Error | ToolStatus::InputRequired
    );
    let elapsed_ms =
        started.map(|started| u64::try_from(started.at.elapsed().as_millis()).unwrap_or(u64::MAX));

    ToolMetric {
        dispatched: intent_recorded || started.is_some(),
        outcome: super::tool_metric_outcome(result.status),
        elapsed_ms,
        timestamp: started.map(|started| started.wall),
        result_bytes: has_output.then_some(result.content.len() as u64),
        truncated: has_output.then_some(result.truncated),
    }
}

fn valid_name(name: &str) -> bool {
    !name.trim().is_empty()
        && name.len() <= MAX_QUERY_BYTES
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}

#[cfg(test)]
mod tests;
