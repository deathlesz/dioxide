//! Versioned local measurements and offline usage snapshots.
//!
//! These types are the contract shared by measurement collection, the offline
//! reducer, the usage panel, and saved HTML reports. `schema_version` versions
//! the contract: additive fields stay in version 1, and a missing reading stays
//! null or absent instead of becoming zero.
//!
//! Read [`UsageSnapshotV1`] totals once. Agent and purpose breakdowns group
//! the same requests, so adding them together would double-count usage.
//! Keep [`ChargeSource`] categories separate: a subscription allowance or
//! fallback list price is not a reported cash charge. A missing cost means
//! the provider gave no price, not that the request was free.

pub mod context;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::time::Instant;

use crate::usage::{Decimal, Total, Usage};

/// Version of the measurement and snapshot contract.
pub const SCHEMA_VERSION: u32 = 1;

/// Estimator method used for v1 context composition.
///
/// It counts raw UTF-8 text bytes and compact JSON schema bytes, omitting
/// structural wire framing.
pub const CONTEXT_METHOD_SERIALIZED_UTF8_BYTES_V1: &str = "serialized_utf8_bytes_v1";

/// Version of the v1 context estimator method.
pub const CONTEXT_METHOD_VERSION: u32 = 1;

fn schema_version() -> u32 {
    SCHEMA_VERSION
}

fn dropped_default() -> u64 {
    1
}

/// Where a reported charge came from.
///
/// `LegacyUnknown` is reserved for old records that carry a cost without
/// provenance; its amount is preserved but is never summed as reported cash.
/// `Unavailable` means no charge amount was reported at all (for example
/// ChatGPT, which does not publish an API cost).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum ChargeSource {
    /// Provider-reported USD in the standard cost field.
    ReportedUsd,
    /// The amount charged against an OpenCode Go subscription allowance.
    GoAllowance,
    /// OpenCode Go list cost used only when the allowance was absent.
    GoListCostFallback,
    /// A historical record whose cost has no provenance; not a cash charge.
    LegacyUnknown,
    /// No charge was reported (including ChatGPT missing cost).
    #[default]
    Unavailable,
}

impl ChargeSource {
    pub const ALL: [Self; 5] = [
        Self::ReportedUsd,
        Self::GoAllowance,
        Self::GoListCostFallback,
        Self::LegacyUnknown,
        Self::Unavailable,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ReportedUsd => "reported_usd",
            Self::GoAllowance => "go_allowance",
            Self::GoListCostFallback => "go_list_cost_fallback",
            Self::LegacyUnknown => "legacy_unknown",
            Self::Unavailable => "unavailable",
        }
    }
}

/// Resolve the effective provenance of a raw cost reading.
///
/// A missing cost is always `Unavailable`. A cost with no stored source, or
/// with a stored `Unavailable` source, is `LegacyUnknown`: `Unavailable` only
/// describes a null amount and must never carry one.
///
pub fn effective_charge_source(
    cost_usd: Option<&str>,
    stored: Option<ChargeSource>,
) -> ChargeSource {
    match (cost_usd, stored) {
        (None, _) => ChargeSource::Unavailable,
        (Some(_), None | Some(ChargeSource::Unavailable)) => ChargeSource::LegacyUnknown,
        (Some(_), Some(source)) => source,
    }
}

/// Why a provider request was made.
///
/// Purposes are an orthogonal dimension to agents: they are never added to
/// agent totals. A record whose purpose word this build does not recognize is
/// reported as `LegacyUnknown`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum Purpose {
    /// Normal session work.
    Turn,
    /// A summarizer request.
    Compaction,
    /// A transient session-warming keep-alive request.
    Warming,
    /// A `/btw` side question.
    Btw,
    /// A saved-report design or generation request.
    Report,
    /// An unrecognized or legacy purpose word.
    #[default]
    LegacyUnknown,
}

impl Purpose {
    pub const ALL: [Self; 6] = [
        Self::Turn,
        Self::Compaction,
        Self::Warming,
        Self::Btw,
        Self::Report,
        Self::LegacyUnknown,
    ];

    /// Read the journal's purpose word; an unknown word is legacy/unknown.
    pub fn from_kind(kind: &str) -> Self {
        match kind {
            "turn" => Self::Turn,
            "compaction" => Self::Compaction,
            "warming" => Self::Warming,
            "btw" => Self::Btw,
            "report" => Self::Report,
            _ => Self::LegacyUnknown,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Turn => "turn",
            Self::Compaction => "compaction",
            Self::Warming => "warming",
            Self::Btw => "btw",
            Self::Report => "report",
            Self::LegacyUnknown => "legacy_unknown",
        }
    }
}

/// Terminal outcome of a measured request or tool call.
///
/// `Unresolved` means the call or request started but its terminal record is
/// missing; it is never treated as a success. `Denied` is a policy refusal and
/// `NotExecuted` is an admitted call that never started.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Error,
    Cancelled,
    Denied,
    Unresolved,
    NotExecuted,
    Other,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
            Self::Denied => "denied",
            Self::Unresolved => "unresolved",
            Self::NotExecuted => "not_executed",
            Self::Other => "other",
        }
    }
}

/// The fields common to every v1 measurement record.
///
/// `schema_version` is 1 and `kind` is supplied by [`MeasurementV1`]'s tag.
/// Identifiers are local correlation keys shared with journals and the usage
/// ledger; timestamps are never used to join records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasurementEnvelope {
    /// Schema version; always 1 for this contract.
    #[serde(default = "schema_version")]
    pub schema_version: u32,
    /// Owning local session id shared with the journal and ledger. For child
    /// work this is the parent/root session, not the provider wire session id.
    pub session_id: String,
    /// Owning root session when known; absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub root_session_id: Option<String>,
    /// Agent id within the session (`root` or a member id).
    pub agent: String,
    /// Turn index when the record belongs to a turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<u64>,
    /// Wall-clock start time in Unix seconds; absent when unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<u64>,
    /// Terminal outcome of the measured operation.
    pub outcome: Outcome,
    /// Monotonic elapsed milliseconds; absent when timing was not measured.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
}

impl MeasurementEnvelope {
    pub fn new(session_id: impl Into<String>, agent: impl Into<String>, outcome: Outcome) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            session_id: session_id.into(),
            root_session_id: None,
            agent: agent.into(),
            turn: None,
            timestamp: None,
            outcome,
            elapsed_ms: None,
        }
    }
}

/// Measured token counts and exact charge for one request.
///
/// Each token field is absent when the provider did not report it. Cash
/// subsets (cache read/write and reasoning) are reported but never added to
/// input/output totals. `charge_usd` is an exact decimal string; a reported
/// zero is `Some("0")`, distinct from an absent value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeasuredUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub charge_usd: Option<String>,
    #[serde(default)]
    pub charge_source: ChargeSource,
}

impl From<&Usage> for MeasuredUsage {
    fn from(usage: &Usage) -> Self {
        Self {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            charge_usd: usage.cost_usd.clone(),
            charge_source: usage.effective_charge_source(),
        }
    }
}

impl From<Usage> for MeasuredUsage {
    fn from(usage: Usage) -> Self {
        Self::from(&usage)
    }
}

/// Context byte estimates by bucket for one logical submission.
///
/// These are relative size estimates, not provider token counts. Text fields
/// count their raw (unescaped) UTF-8 byte length and tool schema parameters
/// count their compact serialized JSON byte length. Structural wire framing is
/// omitted from every bucket rather than counted in `excluded`. `excluded`
/// counts unsupported media or non-text parts and unrecognized structures and
/// is kept out of the share denominator.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextBucketCounts {
    #[serde(default)]
    pub instructions: u64,
    #[serde(default)]
    pub tool_definitions: u64,
    #[serde(default)]
    pub conversation: u64,
    #[serde(default)]
    pub tool_calls: u64,
    #[serde(default)]
    pub tool_results: u64,
    #[serde(default)]
    pub summary: u64,
    #[serde(default)]
    pub other: u64,
    #[serde(default)]
    pub excluded: u64,
}

impl ContextBucketCounts {
    pub fn get(&self, bucket: ContextBucket) -> u64 {
        match bucket {
            ContextBucket::Instructions => self.instructions,
            ContextBucket::ToolDefinitions => self.tool_definitions,
            ContextBucket::Conversation => self.conversation,
            ContextBucket::ToolCalls => self.tool_calls,
            ContextBucket::ToolResults => self.tool_results,
            ContextBucket::Summary => self.summary,
            ContextBucket::Other => self.other,
            ContextBucket::Excluded => self.excluded,
        }
    }

    pub fn add(&mut self, bucket: ContextBucket, bytes: u64) {
        let slot = match bucket {
            ContextBucket::Instructions => &mut self.instructions,
            ContextBucket::ToolDefinitions => &mut self.tool_definitions,
            ContextBucket::Conversation => &mut self.conversation,
            ContextBucket::ToolCalls => &mut self.tool_calls,
            ContextBucket::ToolResults => &mut self.tool_results,
            ContextBucket::Summary => &mut self.summary,
            ContextBucket::Other => &mut self.other,
            ContextBucket::Excluded => &mut self.excluded,
        };

        *slot = slot.saturating_add(bytes);
    }

    /// Bytes counted in the share denominator (everything except `excluded`).
    pub fn covered_bytes(&self) -> u64 {
        ContextBucket::ALL
            .into_iter()
            .filter(|bucket| *bucket != ContextBucket::Excluded)
            .fold(0_u64, |total, bucket| {
                total.saturating_add(self.get(bucket))
            })
    }

    /// Add another request's bucket counts, saturating on overflow.
    pub fn merge(&mut self, other: &Self) {
        for bucket in ContextBucket::ALL {
            self.add(bucket, other.get(bucket));
        }
    }

    /// Build one estimate from summed counts; buckets are divided only after
    /// aggregation, and excluded bytes stay out of the denominator.
    pub fn estimate(&self, covered_requests: u64, eligible_requests: u64) -> ContextEstimate {
        let covered = self.covered_bytes();
        let shares = ContextBucket::ALL
            .into_iter()
            .map(|bucket| {
                let bytes = self.get(bucket);
                let percent = if bucket == ContextBucket::Excluded || covered == 0 {
                    None
                } else {
                    Some(bytes as f64 * 100.0 / covered as f64)
                };

                ContextShare {
                    bucket,
                    bytes,
                    percent,
                }
            })
            .collect();

        ContextEstimate {
            method: CONTEXT_METHOD_SERIALIZED_UTF8_BYTES_V1.to_owned(),
            version: CONTEXT_METHOD_VERSION,
            shares,
            covered_requests,
            eligible_requests,
        }
    }
}

/// Stable local key linking a request measurement with the usage ledger.
///
/// Timestamps are never part of this key: the session and request ids are the
/// correlation identities recorded by the journal, ledger, and measurements.
/// For child-agent work, `session_id` is the owning parent/root session that
/// holds the child journal and ledger entry, never the provider wire session
/// id (`<session>-<agent>`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct RequestKey {
    pub session_id: String,
    pub request_id: String,
}

impl RequestKey {
    pub fn new(session_id: impl Into<String>, request_id: impl Into<String>) -> Self {
        Self {
            session_id: session_id.into(),
            request_id: request_id.into(),
        }
    }
}

/// One request measurement.
///
/// One record describes one logical request; `attempts` is the number of
/// pump-visible transport attempts made for it, so a retried request still has
/// one logical request. `generation_id` is the provider's billable generation
/// identity used by existing deduplication, separate from transport attempts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestMeasurement {
    #[serde(flatten)]
    pub envelope: MeasurementEnvelope,
    /// Local request identity shared with journals and the usage ledger.
    pub request_id: String,
    /// Pump-visible transport attempts made for this logical request (0 if none).
    #[serde(default)]
    pub attempts: u32,
    /// Provider generation identity when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_id: Option<String>,
    /// Billing route id when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    /// Model id the request named.
    pub model: String,
    /// Why the request was made.
    pub purpose: Purpose,
    #[serde(flatten)]
    pub usage: MeasuredUsage,
    /// Monotonic ms from request start to the first nonempty generated delta.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_delta_ms: Option<u64>,
    /// Monotonic ms from the first nonempty generated delta to completion.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation_ms: Option<u64>,
    /// Final serialized context bucket counts for this logical submission.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<ContextBucketCounts>,
}

impl RequestMeasurement {
    /// The stable key correlating this measurement with the usage ledger.
    pub fn key(&self) -> RequestKey {
        RequestKey::new(&self.envelope.session_id, &self.request_id)
    }
}

/// One direct or nested tool call observation.
///
/// `parent_call_id` is present for nested codemode calls and absent for direct
/// calls. `dispatched` is false for a blocked/denied proposal that never
/// reached a tool body. Argument and result bytes are serialized lengths only;
/// arguments and results themselves are never stored here.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolMeasurement {
    #[serde(flatten)]
    pub envelope: MeasurementEnvelope,
    /// Local tool call identity shared with dispatch/result journals.
    pub call_id: String,
    /// Parent call identity when this call is nested.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_call_id: Option<String>,
    /// Canonical tool name.
    pub name: String,
    /// Whether the call passed policy and reached dispatch.
    #[serde(default)]
    pub dispatched: bool,
    /// Serialized argument byte length, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub arguments_bytes: Option<u64>,
    /// Serialized result byte length, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result_bytes: Option<u64>,
    /// Whether the result was truncated, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

/// Which measurement area lost data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapMetric {
    Request,
    Tool,
    Context,
    Usage,
    All,
}

/// Why a measurement gap was recorded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GapReason {
    /// A bounded queue dropped records.
    Overflow,
    /// A batched flush failed.
    FlushFailed,
    /// Input ended in a truncated record.
    TruncatedTail,
    /// Input contained a malformed record.
    MalformedTail,
    /// The session's metrics sidecar was missing.
    MissingMetrics,
    Other,
}

/// A measurement gap marker.
///
/// A gap describes lost or unreadable measurements; it is not a request and
/// never adds to request, token, or charge totals.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GapMeasurement {
    #[serde(flatten)]
    pub envelope: MeasurementEnvelope,
    /// Which area the lost records belonged to.
    pub metric: GapMetric,
    /// Why records were lost.
    pub reason: GapReason,
    /// How many records are known to be affected (at least one).
    #[serde(default = "dropped_default")]
    pub dropped: u64,
}

/// One versioned local measurement event, tagged by `kind`.
///
/// Each JSON line carries `schema_version: 1` and a `kind` tag of `request`,
/// `tool`, or `gap`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MeasurementV1 {
    Request(Box<RequestMeasurement>),
    Tool(ToolMeasurement),
    Gap(GapMeasurement),
}

impl MeasurementV1 {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Request(_) => "request",
            Self::Tool(_) => "tool",
            Self::Gap(_) => "gap",
        }
    }

    pub fn schema_version(&self) -> u32 {
        match self {
            Self::Request(measurement) => measurement.envelope.schema_version,
            Self::Tool(measurement) => measurement.envelope.schema_version,
            Self::Gap(measurement) => measurement.envelope.schema_version,
        }
    }
}

/// Non-blocking receiver of local measurement events.
///
/// [`MetricsSink::record`] must not wait on I/O. Session barriers call
/// [`MetricsSink::flush`] to make the queued records durable.
pub trait MetricsSink: Send + Sync {
    fn record(&self, event: MeasurementV1);
    fn flush(&self);
}

/// Sink used when no measurement storage is installed.
#[derive(Debug, Clone, Copy, Default)]
pub struct NullMetrics;

impl MetricsSink for NullMetrics {
    fn record(&self, _event: MeasurementV1) {}
    fn flush(&self) {}
}

/// Wall-clock Unix seconds for a record envelope.
pub(crate) fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

struct ByteCounter {
    bytes: u64,
}

impl io::Write for ByteCounter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);

        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Serialized JSON byte length of a value without building a serialized copy.
///
/// Tool arguments are bounded only by the provider transport's request limit,
/// so measuring them must not allocate a second copy of a multi-megabyte value.
pub fn json_byte_len(value: &serde_json::Value) -> Option<u64> {
    let mut counter = ByteCounter { bytes: 0 };

    serde_json::to_writer(&mut counter, value)
        .ok()
        .map(|()| counter.bytes)
}

fn elapsed_ms(duration: std::time::Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Owning identity for measurements emitted by one local agent.
///
/// The owning session id is carried here explicitly and never inferred from a
/// provider wire session id: child agents send `<root>-<agent>` on the wire but
/// their measurements belong to the root session that holds the journal and
/// ledger. The same context starts report requests as well as turn requests.
#[derive(Clone, Default)]
pub struct MeasurementContext {
    sink: Option<Arc<dyn MetricsSink>>,
    session_id: String,
    root_session_id: Option<String>,
    agent: String,
}

impl MeasurementContext {
    pub fn new(
        sink: Option<Arc<dyn MetricsSink>>,
        session_id: impl Into<String>,
        root_session_id: Option<String>,
        agent: impl Into<String>,
    ) -> Self {
        Self {
            sink,
            session_id: session_id.into(),
            root_session_id,
            agent: agent.into(),
        }
    }

    pub fn sink(&self) -> Option<Arc<dyn MetricsSink>> {
        self.sink.clone()
    }

    pub fn has_sink(&self) -> bool {
        self.sink.is_some()
    }

    /// Start one logical request measurement.
    ///
    /// `request_id` is the same identity the journal and usage ledger record.
    /// The route may be supplied now or later by the transport that serves the
    /// request.
    pub fn start_request(
        &self,
        request_id: impl Into<String>,
        model: impl Into<String>,
        purpose: Purpose,
        turn: Option<u64>,
        route: Option<String>,
    ) -> Arc<RequestTracker> {
        Arc::new(RequestTracker::new(
            self.clone(),
            request_id.into(),
            model.into(),
            purpose,
            turn,
            route,
        ))
    }

    /// Build the common envelope this context stamps on one observation.
    pub fn envelope(
        &self,
        turn: Option<u64>,
        outcome: Outcome,
        timestamp: Option<u64>,
        elapsed_ms: Option<u64>,
    ) -> MeasurementEnvelope {
        MeasurementEnvelope {
            schema_version: SCHEMA_VERSION,
            session_id: self.session_id.clone(),
            root_session_id: self.root_session_id.clone(),
            agent: self.agent.clone(),
            turn,
            timestamp,
            outcome,
            elapsed_ms,
        }
    }

    /// Queue one measurement when a sink is installed.
    pub fn record(&self, event: MeasurementV1) {
        if let Some(sink) = &self.sink {
            sink.record(event);
        }
    }

    /// Flush queued measurements without blocking an async worker.
    pub async fn flush(&self) {
        flush_sink(self.sink.clone()).await;
    }
}

/// Flush a metrics sink on the blocking pool.
///
/// Callers invoke this only at explicit turn, session, stop, or shutdown
/// boundaries; dispatch barriers never flush measurements.
pub async fn flush_sink(sink: Option<Arc<dyn MetricsSink>>) {
    if let Some(sink) = sink {
        let _ = tokio::task::spawn_blocking(move || sink.flush()).await;
    }
}

struct RequestState {
    context: MeasurementContext,
    request_id: String,
    model: String,
    purpose: Purpose,
    turn: Option<u64>,
    route: Option<String>,
    timestamp: Option<u64>,
    started_at: Instant,
    first_delta_at: Option<Instant>,
    context_bytes: Option<ContextBucketCounts>,
    attempts: u32,
    finished: bool,
}

/// Live observation of one logical model request.
///
/// Shared between the consumer (which knows the terminal outcome and provider
/// usage) and the transport (which counts pump-visible send attempts and
/// observes the first nonempty generated delta). Finishing is idempotent; a
/// tracker dropped without a terminal outcome records `unresolved`, never
/// success.
pub struct RequestTracker {
    state: Mutex<RequestState>,
    /// Set once the first delta is recorded or the tracker finishes so later
    /// duplicate observations skip the state mutex.
    first_delta_seen: AtomicBool,
}

impl fmt::Debug for RequestTracker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        formatter
            .debug_struct("RequestTracker")
            .field("request_id", &state.request_id)
            .field("model", &state.model)
            .field("purpose", &state.purpose)
            .finish()
    }
}

impl RequestTracker {
    fn new(
        context: MeasurementContext,
        request_id: String,
        model: String,
        purpose: Purpose,
        turn: Option<u64>,
        route: Option<String>,
    ) -> Self {
        let timestamp = Some(unix_seconds());

        Self {
            state: Mutex::new(RequestState {
                context,
                request_id,
                model,
                purpose,
                turn,
                route,
                timestamp,
                started_at: Instant::now(),
                first_delta_at: None,
                context_bytes: None,
                attempts: 0,
                finished: false,
            }),
            first_delta_seen: AtomicBool::new(false),
        }
    }

    /// The sink this tracker reports to, when measurement storage is installed.
    pub fn sink(&self) -> Option<Arc<dyn MetricsSink>> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        state.context.sink.clone()
    }

    /// Count one actual transport send attempt for this logical request.
    pub fn attempt_started(&self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        if !state.finished {
            state.attempts = state.attempts.saturating_add(1);
        }
    }

    /// Observe a generated delta; only the first nonempty one fixes the start
    /// of the generation window. Both the transport and the consumer observe
    /// each delta, so repeats after the first take an atomic fast path.
    pub fn observe_delta(&self, text: &str) {
        if text.is_empty() || self.first_delta_seen.load(Ordering::Relaxed) {
            return;
        }

        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        if !state.finished && state.first_delta_at.is_none() {
            state.first_delta_at = Some(Instant::now());
        }

        self.first_delta_seen.store(true, Ordering::Relaxed);
    }

    /// Record the billing route that actually served this request.
    pub fn set_route(&self, route: &str) {
        let route = route.trim();

        if route.is_empty() {
            return;
        }

        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        if !state.finished {
            state.route = Some(route.to_owned());
        }
    }

    /// Set the finalized submission's context bucket counts once.
    ///
    /// The first finalized body for the logical request wins; transport retries
    /// reuse it instead of replacing it.
    pub fn set_context(&self, context: ContextBucketCounts) -> bool {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        if state.finished || state.context_bytes.is_some() {
            return false;
        }

        state.context_bytes = Some(context);

        true
    }

    /// Finish the logical request and queue its single measurement record.
    pub fn finish(&self, outcome: Outcome, usage: Option<&Usage>) {
        let (sink, event) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            if state.finished {
                self.first_delta_seen.store(true, Ordering::Relaxed);

                return;
            }

            state.finished = true;
            self.first_delta_seen.store(true, Ordering::Relaxed);

            let now = Instant::now();
            let elapsed = elapsed_ms(now.saturating_duration_since(state.started_at));
            let first_delta = state
                .first_delta_at
                .map(|at| elapsed_ms(at.saturating_duration_since(state.started_at)));
            let generation = state
                .first_delta_at
                .map(|at| elapsed_ms(now.saturating_duration_since(at)));
            let measured = usage.map(MeasuredUsage::from).unwrap_or_default();
            let generation_id = usage.and_then(|usage| {
                usage
                    .generation_id
                    .as_ref()
                    .map(|id| id.as_str().to_owned())
            });
            let envelope = MeasurementEnvelope {
                schema_version: SCHEMA_VERSION,
                session_id: state.context.session_id.clone(),
                root_session_id: state.context.root_session_id.clone(),
                agent: state.context.agent.clone(),
                turn: state.turn,
                timestamp: state.timestamp,
                outcome,
                elapsed_ms: Some(elapsed),
            };
            let measurement = RequestMeasurement {
                envelope,
                request_id: state.request_id.clone(),
                attempts: state.attempts,
                generation_id,
                route: state.route.clone(),
                model: state.model.clone(),
                purpose: state.purpose,
                usage: measured,
                first_delta_ms: first_delta,
                generation_ms: generation,
                context: state.context_bytes,
            };

            (
                state.context.sink.clone(),
                MeasurementV1::Request(Box::new(measurement)),
            )
        };

        if let Some(sink) = sink {
            sink.record(event);
        }
    }
}

impl Drop for RequestTracker {
    fn drop(&mut self) {
        let unfinished = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            !state.finished
        };

        if unfinished {
            self.finish(Outcome::Unresolved, None);
        }
    }
}

/// Which collection this snapshot describes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum UsageScope {
    Session { session_id: String },
    AllTime,
}

/// What one coverage counter covers.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoverageMetric {
    /// Observations with a known value.
    #[serde(default)]
    pub known: u64,
    /// Observations that should have had a value.
    #[serde(default)]
    pub eligible: u64,
    /// Recorded gaps affecting this area.
    #[serde(default)]
    pub gaps: u64,
}

/// How much of the requested scope could be measured.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Coverage {
    /// Unix seconds when this snapshot was computed.
    pub generated_at: u64,
    /// Number of root sessions included.
    pub sessions: u64,
    /// Earliest known original record timestamp in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub earliest_at: Option<u64>,
    /// Latest known original record timestamp in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_at: Option<u64>,
    /// Whether every included source was readable with no recorded gaps.
    pub complete: bool,
    /// Gap counts by cause, including missing sidecars and rejected records.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub gap_reasons: BTreeMap<GapReason, u64>,
    /// Included records whose original timestamp was unknown.
    #[serde(default)]
    pub unknown_timestamps: u64,
    /// Included records whose agent attribution was unknown.
    #[serde(default)]
    pub unknown_agents: u64,
    /// Per-metric coverage, keyed by open metric names such as `requests`,
    /// `request_timing`, `tokens`, `charges`, `tools`, `context`, `dates`, and
    /// `agents`.
    #[serde(default)]
    pub metrics: BTreeMap<String, CoverageMetric>,
}

/// Charge totals separated by provenance.
///
/// Each source keeps its own [`Total`], so a Go allowance is never mixed with
/// a list-cost fallback, and legacy costs stay under `legacy_unknown` rather
/// than cash. `unavailable` has a null value and records how many requests had
/// no reported charge.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChargesBySource {
    #[serde(default)]
    pub reported_usd: Total<Decimal>,
    #[serde(default)]
    pub go_allowance: Total<Decimal>,
    #[serde(default)]
    pub go_list_cost_fallback: Total<Decimal>,
    #[serde(default)]
    pub legacy_unknown: Total<Decimal>,
    #[serde(default)]
    pub unavailable: Total<Decimal>,
}

impl ChargesBySource {
    pub fn record(&mut self, source: ChargeSource, amount: Option<Decimal>) {
        self.get_mut(source).record(amount);
    }

    /// Record a raw cost reading and its stored provenance using the shared
    /// effective-provenance rule and exact decimal parsing.
    pub fn record_cost(&mut self, cost_usd: Option<&str>, charge_source: Option<ChargeSource>) {
        self.record(
            effective_charge_source(cost_usd, charge_source),
            cost_usd.and_then(Decimal::parse),
        );
    }

    /// Record one usage reading under its effective provenance.
    pub fn record_usage(&mut self, usage: &Usage) {
        self.record_cost(usage.cost_usd.as_deref(), usage.charge_source);
    }

    pub fn get(&self, source: ChargeSource) -> &Total<Decimal> {
        match source {
            ChargeSource::ReportedUsd => &self.reported_usd,
            ChargeSource::GoAllowance => &self.go_allowance,
            ChargeSource::GoListCostFallback => &self.go_list_cost_fallback,
            ChargeSource::LegacyUnknown => &self.legacy_unknown,
            ChargeSource::Unavailable => &self.unavailable,
        }
    }

    pub fn get_mut(&mut self, source: ChargeSource) -> &mut Total<Decimal> {
        match source {
            ChargeSource::ReportedUsd => &mut self.reported_usd,
            ChargeSource::GoAllowance => &mut self.go_allowance,
            ChargeSource::GoListCostFallback => &mut self.go_list_cost_fallback,
            ChargeSource::LegacyUnknown => &mut self.legacy_unknown,
            ChargeSource::Unavailable => &mut self.unavailable,
        }
    }

    pub fn merge(&mut self, other: &Self) {
        for source in ChargeSource::ALL {
            self.get_mut(source).merge(other.get(source));
        }
    }
}

/// Counts and exact token/charge totals for a scope or breakdown row.
///
/// `logical_requests` counts distinct request identities after the existing
/// billing merge. `physical_attempts`, `retries`, `failures`, and
/// `billable_generations` keep their own [`Total`] counts; they are different
/// units and never substitute for one another.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageTotalsV1 {
    #[serde(default)]
    pub logical_requests: u64,
    #[serde(default)]
    pub physical_attempts: Total<u64>,
    #[serde(default)]
    pub retries: Total<u64>,
    #[serde(default)]
    pub failures: Total<u64>,
    #[serde(default)]
    pub billable_generations: Total<u64>,
    #[serde(default)]
    pub input_tokens: Total<u64>,
    #[serde(default)]
    pub output_tokens: Total<u64>,
    #[serde(default)]
    pub cache_read_tokens: Total<u64>,
    #[serde(default)]
    pub cache_write_tokens: Total<u64>,
    #[serde(default)]
    pub reasoning_tokens: Total<u64>,
    #[serde(default)]
    pub charges: ChargesBySource,
}

impl UsageTotalsV1 {
    pub fn merge(&mut self, other: &Self) {
        self.logical_requests = self.logical_requests.saturating_add(other.logical_requests);
        self.physical_attempts.merge(&other.physical_attempts);
        self.retries.merge(&other.retries);
        self.failures.merge(&other.failures);
        self.billable_generations.merge(&other.billable_generations);
        self.input_tokens.merge(&other.input_tokens);
        self.output_tokens.merge(&other.output_tokens);
        self.cache_read_tokens.merge(&other.cache_read_tokens);
        self.cache_write_tokens.merge(&other.cache_write_tokens);
        self.reasoning_tokens.merge(&other.reasoning_tokens);
        self.charges.merge(&other.charges);
    }
}

/// Per-model (and route) breakdown row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelBreakdown {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    pub model: String,
    #[serde(flatten)]
    pub totals: UsageTotalsV1,
}

/// Per-agent breakdown row; `agent` is null for unknown legacy attribution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentBreakdown {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(flatten)]
    pub totals: UsageTotalsV1,
}

/// Per-purpose breakdown row; purposes are orthogonal to agents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PurposeBreakdown {
    pub purpose: Purpose,
    #[serde(flatten)]
    pub totals: UsageTotalsV1,
}

/// Percentile and sample count for measured monotonic durations.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct DurationStats {
    /// Median duration in milliseconds; null when no duration was measured.
    #[serde(default)]
    pub p50_ms: Option<f64>,
    /// 95th percentile duration in milliseconds; null when no duration was measured.
    #[serde(default)]
    pub p95_ms: Option<f64>,
    /// Number of measured durations included.
    #[serde(default)]
    pub samples: u64,
}

/// Per-tool call counts, outcomes, timing, and byte lengths.
///
/// `direct` and `nested` count dispatched observations partitioned by whether
/// `parent_call_id` was absent or present; `blocked` counts denied proposals
/// that never dispatched. Outcome counts partition every observation,
/// including blocked ones, so outcomes sum to `direct + nested + blocked`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolBreakdown {
    pub name: String,
    #[serde(default)]
    pub direct: u64,
    #[serde(default)]
    pub nested: u64,
    #[serde(default)]
    pub blocked: u64,
    #[serde(default)]
    pub ok: u64,
    #[serde(default)]
    pub error: u64,
    #[serde(default)]
    pub cancelled: u64,
    #[serde(default)]
    pub denied: u64,
    #[serde(default)]
    pub unresolved: u64,
    #[serde(default)]
    pub not_executed: u64,
    #[serde(default)]
    pub other: u64,
    #[serde(default)]
    pub duration: DurationStats,
    /// Serialized argument bytes summed over known observations.
    #[serde(default)]
    pub argument_bytes: Total<u64>,
    /// Serialized result bytes summed over known observations.
    #[serde(default)]
    pub result_bytes: Total<u64>,
    /// Results marked truncated where truncation was known.
    #[serde(default)]
    pub truncated_results: u64,
}

/// Speed and reliability measurements for a scope.
///
/// Empty denominators yield null. Rates are fractions from 0.0 through 1.0;
/// context shares in `context_estimates` are percentages from 0 through 100.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Performance {
    #[serde(default)]
    pub request_duration: DurationStats,
    #[serde(default)]
    pub tool_duration: DurationStats,
    #[serde(default)]
    pub time_to_first_delta: DurationStats,
    /// Output tokens per second over valid measured generation windows.
    #[serde(default)]
    pub output_tokens_per_second: Option<f64>,
    /// Number of valid generation windows used for output speed.
    #[serde(default)]
    pub output_speed_samples: u64,
    /// Terminal failed logical requests divided by terminal logical requests.
    #[serde(default)]
    pub failure_rate: Option<f64>,
    /// Number of terminal logical requests used for `failure_rate`.
    #[serde(default)]
    pub terminal_requests: u64,
    /// Known compatible cache-read tokens divided by known compatible input.
    #[serde(default)]
    pub cache_read_fraction: Option<f64>,
    /// Number of requests with compatible cache/input counts.
    #[serde(default)]
    pub cache_samples: u64,
}

/// A disjoint bucket of estimated context size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextBucket {
    Instructions,
    ToolDefinitions,
    Conversation,
    ToolCalls,
    ToolResults,
    Summary,
    Other,
    Excluded,
}

impl ContextBucket {
    pub const ALL: [Self; 8] = [
        Self::Instructions,
        Self::ToolDefinitions,
        Self::Conversation,
        Self::ToolCalls,
        Self::ToolResults,
        Self::Summary,
        Self::Other,
        Self::Excluded,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Instructions => "instructions",
            Self::ToolDefinitions => "tool_definitions",
            Self::Conversation => "conversation",
            Self::ToolCalls => "tool_calls",
            Self::ToolResults => "tool_results",
            Self::Summary => "summary",
            Self::Other => "other",
            Self::Excluded => "excluded",
        }
    }
}

/// One context bucket's byte estimate and share of covered bytes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextShare {
    pub bucket: ContextBucket,
    /// Summed estimated bytes in this bucket (raw text lengths, not escaped
    /// wire bytes).
    #[serde(default)]
    pub bytes: u64,
    /// Percentage of covered bytes in 0..=100; null for an empty denominator
    /// or for the excluded bucket.
    #[serde(default)]
    pub percent: Option<f64>,
}

/// Estimated context composition over the covered requests.
///
/// This is a relative text-size breakdown, not a provider token count.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextEstimate {
    /// Estimator method, for example `serialized_utf8_bytes_v1` (raw UTF-8 text
    /// bytes and compact serialized JSON schema bytes).
    pub method: String,
    /// Estimator method version.
    pub version: u32,
    #[serde(default)]
    pub shares: Vec<ContextShare>,
    /// Requests whose context buckets were measured.
    #[serde(default)]
    pub covered_requests: u64,
    /// Requests eligible for context estimation.
    #[serde(default)]
    pub eligible_requests: u64,
}

impl Default for ContextEstimate {
    fn default() -> Self {
        Self {
            method: CONTEXT_METHOD_SERIALIZED_UTF8_BYTES_V1.to_owned(),
            version: CONTEXT_METHOD_VERSION,
            shares: Vec::new(),
            covered_requests: 0,
            eligible_requests: 0,
        }
    }
}

/// One daily or weekly trend bucket with the same totals shape as the snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrendBucket {
    /// Daily `YYYY-MM-DD` or ISO-week `YYYY-Www` label in UTC.
    pub bucket: String,
    /// Unix seconds of the bucket start (UTC midnight).
    pub starts_at: u64,
    #[serde(flatten)]
    pub totals: UsageTotalsV1,
}

/// Time-bucketed history for All time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Trends {
    /// Timezone used for buckets; v1 always records `UTC`.
    pub timezone: String,
    /// Earliest known original record timestamp in Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage_start: Option<u64>,
    /// Daily UTC buckets in ascending order.
    #[serde(default)]
    pub daily: Vec<TrendBucket>,
    /// Weekly ISO-week UTC buckets in ascending order.
    #[serde(default)]
    pub weekly: Vec<TrendBucket>,
}

impl Default for Trends {
    fn default() -> Self {
        Self {
            timezone: "UTC".to_owned(),
            coverage_start: None,
            daily: Vec::new(),
            weekly: Vec::new(),
        }
    }
}

/// The single versioned offline metrics snapshot.
///
/// The top-level keys are stable for schema version 1: `schema_version`,
/// `scope`, `coverage`, `totals`, `by_model`, `by_agent`, `by_purpose`,
/// `tools`, `performance`, `context_estimates`, and `trends`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UsageSnapshotV1 {
    /// Schema version; always 1 for this contract.
    #[serde(default = "schema_version")]
    pub schema_version: u32,
    pub scope: UsageScope,
    pub coverage: Coverage,
    pub totals: UsageTotalsV1,
    #[serde(default)]
    pub by_model: Vec<ModelBreakdown>,
    #[serde(default)]
    pub by_agent: Vec<AgentBreakdown>,
    #[serde(default)]
    pub by_purpose: Vec<PurposeBreakdown>,
    #[serde(default)]
    pub tools: Vec<ToolBreakdown>,
    #[serde(default)]
    pub performance: Performance,
    #[serde(default)]
    pub context_estimates: ContextEstimate,
    #[serde(default)]
    pub trends: Trends,
}

/// Counts distinct billable provider generations in a stream of readings.
///
/// A non-empty generation id identifies one billable generation even when
/// several records repeat it; each distinct id counts once. A reading without
/// a generation id makes the count partial instead of inventing an identity.
/// This counter is separate from the `(session_id, request_id)` billing merge:
/// two distinct requests that happen to share a generation id stay distinct
/// billable requests, and the generation id is counted once here.
#[derive(Debug, Clone, Default)]
pub struct GenerationCounter {
    seen: BTreeSet<String>,
    unknown: u64,
}

impl GenerationCounter {
    pub fn record(&mut self, generation_id: Option<&str>) {
        match generation_id {
            Some(id) if !id.is_empty() => {
                self.seen.insert(id.to_owned());
            }
            _ => self.unknown = self.unknown.saturating_add(1),
        }
    }

    /// The number of distinct known generation ids.
    pub fn distinct(&self) -> u64 {
        self.seen.len() as u64
    }

    /// Readings without a generation id.
    pub fn unknown(&self) -> u64 {
        self.unknown
    }

    /// Distinct known generations as a total, partial when some reading had
    /// no generation id to deduplicate on.
    pub fn total(&self) -> Total<u64> {
        let mut total = Total::default();

        for _ in 0..self.seen.len() {
            total.record(Some(1));
        }

        for _ in 0..self.unknown {
            total.record(None);
        }

        total
    }
}

/// Count distinct billable provider generations; repeated ids count once.
/// Keep this count separate from the `(session_id, request_id)` merge used for
/// billing, which keeps distinct requests even when their provider generation
/// ids collide.
pub fn count_billable_generations<'a>(
    generations: impl IntoIterator<Item = Option<&'a str>>,
) -> Total<u64> {
    let mut counter = GenerationCounter::default();

    for generation in generations {
        counter.record(generation);
    }

    counter.total()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::{
        ChargeSource, ChargesBySource, Coverage, GapMeasurement, GapMetric, GapReason,
        MeasurementEnvelope, MeasurementV1, MetricsSink, Outcome, RequestMeasurement,
        SCHEMA_VERSION, ToolMeasurement, UsageSnapshotV1, count_billable_generations,
    };
    use crate::usage::{Decimal, Usage};

    #[test]
    fn metrics_charge_provenance() {
        let reported_zero = Usage {
            cost_usd: Some("0".to_owned()),
            charge_source: Some(ChargeSource::ReportedUsd),
            ..Usage::default()
        };
        let missing = Usage::default();

        assert_eq!(
            reported_zero.effective_charge_source(),
            ChargeSource::ReportedUsd
        );
        assert_eq!(missing.effective_charge_source(), ChargeSource::Unavailable);
        assert!(reported_zero.charge().is_some());
        assert!(missing.charge().is_none());

        let mut charges = ChargesBySource::default();

        charges.record_usage(&reported_zero);
        charges.record_usage(&missing);

        assert_eq!(charges.reported_usd.value(), Some(Decimal::zero()));
        assert_eq!(charges.reported_usd.known(), 1);
        assert_eq!(charges.reported_usd.eligible(), 1);
        assert_eq!(charges.unavailable.value(), None);
        assert_eq!(charges.unavailable.known(), 0);
        assert_eq!(charges.unavailable.eligible(), 1);
        assert!(charges.unavailable.is_partial());

        let allowance = Usage {
            cost_usd: Some("0.00002016".to_owned()),
            charge_source: Some(ChargeSource::GoAllowance),
            ..Usage::default()
        };
        let list_cost = Usage {
            cost_usd: Some("0.0000336".to_owned()),
            charge_source: Some(ChargeSource::GoListCostFallback),
            ..Usage::default()
        };
        let mut go = ChargesBySource::default();

        go.record_usage(&allowance);
        go.record_usage(&list_cost);

        assert_eq!(
            go.go_allowance.value().map(Decimal::render),
            Some("0.00002016".to_owned())
        );
        assert_eq!(
            go.go_list_cost_fallback.value().map(Decimal::render),
            Some("0.0000336".to_owned())
        );
        assert_eq!(go.reported_usd.eligible(), 0);

        // A stored Unavailable source with a known cost is contradictory; it is
        // normalized to legacy/unknown and never records an amount as unavailable.
        let contradictory = Usage {
            cost_usd: Some("0.5".to_owned()),
            charge_source: Some(ChargeSource::Unavailable),
            ..Usage::default()
        };
        let mut mixed = ChargesBySource::default();

        mixed.record_usage(&contradictory);

        assert_eq!(
            contradictory.effective_charge_source(),
            ChargeSource::LegacyUnknown
        );
        assert_eq!(mixed.unavailable.value(), None);
        assert_eq!(mixed.unavailable.eligible(), 0);
        assert_eq!(
            mixed.legacy_unknown.value().map(Decimal::render),
            Some("0.5".to_owned())
        );

        let generations = count_billable_generations([Some("gen-a"), Some("gen-a"), Some("gen-b")]);

        assert_eq!(generations.value(), Some(2));
        assert_eq!(generations.known(), 2);
        assert_eq!(generations.eligible(), 2);
        assert!(!generations.is_partial());
    }

    #[test]
    fn metrics_context_counts_sum_before_dividing_and_exclude_media() {
        let mut first = super::ContextBucketCounts::default();

        first.add(super::ContextBucket::Conversation, 100);
        first.add(super::ContextBucket::Excluded, 900);

        let mut second = super::ContextBucketCounts::default();

        second.add(super::ContextBucket::Conversation, 300);
        second.add(super::ContextBucket::ToolResults, 400);

        first.merge(&second);

        let estimate = first.estimate(2, 3);

        assert_eq!(
            estimate.method,
            super::CONTEXT_METHOD_SERIALIZED_UTF8_BYTES_V1
        );
        assert_eq!(estimate.covered_requests, 2);
        assert_eq!(estimate.eligible_requests, 3);

        let percent_sum: f64 = estimate
            .shares
            .iter()
            .filter_map(|share| share.percent)
            .sum();

        assert!((percent_sum - 100.0).abs() < 1e-9, "{percent_sum}");

        let share = |bucket| {
            estimate
                .shares
                .iter()
                .find(|share| share.bucket == bucket)
                .expect("bucket share")
        };

        assert_eq!(share(super::ContextBucket::Conversation).bytes, 400);
        assert_eq!(share(super::ContextBucket::ToolResults).bytes, 400);
        assert!(
            (share(super::ContextBucket::Conversation)
                .percent
                .expect("percent")
                - 50.0)
                .abs()
                < 1e-9
        );
        assert_eq!(share(super::ContextBucket::Excluded).bytes, 900);
        assert_eq!(share(super::ContextBucket::Excluded).percent, None);

        let empty = super::ContextBucketCounts::default().estimate(0, 0);

        assert!(empty.shares.iter().all(|share| share.percent.is_none()));
    }

    #[test]
    fn metrics_measurement_roundtrip_preserves_kind_and_envelope() {
        let envelope = MeasurementEnvelope::new("session-a", "root", Outcome::Ok);
        let request_measurement = RequestMeasurement {
            envelope: envelope.clone(),
            request_id: "run-0-1".to_owned(),
            attempts: 2,
            generation_id: Some("gen-a".to_owned()),
            route: Some("openrouter".to_owned()),
            model: "vendor/model".to_owned(),
            purpose: super::Purpose::Turn,
            usage: super::MeasuredUsage::from(Usage {
                input_tokens: Some(10),
                output_tokens: Some(3),
                cost_usd: Some("0.25".to_owned()),
                charge_source: Some(ChargeSource::ReportedUsd),
                ..Usage::default()
            }),
            first_delta_ms: Some(120),
            generation_ms: Some(800),
            context: None,
        };
        let request = MeasurementV1::Request(Box::new(request_measurement.clone()));
        let value = serde_json::to_value(&request).expect("serialize request");

        assert_eq!(value["kind"], json!("request"));
        assert_eq!(value["schema_version"], json!(SCHEMA_VERSION));
        assert_eq!(value["attempts"], json!(2));
        assert_eq!(value["charge_source"], json!("reported_usd"));
        assert_eq!(value["charge_usd"], json!("0.25"));
        assert_eq!(value["root_session_id"], serde_json::Value::Null);

        let decoded: MeasurementV1 = serde_json::from_value(value).expect("decode request");
        assert_eq!(decoded, request);
        assert_eq!(
            request_measurement.key(),
            super::RequestKey::new("session-a", "run-0-1")
        );

        let tool = MeasurementV1::Tool(ToolMeasurement {
            envelope: MeasurementEnvelope::new("session-a", "a1", Outcome::Unresolved),
            call_id: "call-2".to_owned(),
            parent_call_id: Some("call-1".to_owned()),
            name: "read_file".to_owned(),
            dispatched: true,
            arguments_bytes: Some(25),
            result_bytes: None,
            truncated: None,
        });
        let value = serde_json::to_value(&tool).expect("serialize tool");
        assert_eq!(value["kind"], json!("tool"));
        assert_eq!(value["schema_version"], json!(1));
        let decoded: MeasurementV1 = serde_json::from_value(value).expect("decode tool");
        assert_eq!(decoded, tool);

        let gap = MeasurementV1::Gap(GapMeasurement {
            envelope: MeasurementEnvelope::new("session-a", "root", Outcome::Unresolved),
            metric: GapMetric::Tool,
            reason: GapReason::Overflow,
            dropped: 3,
        });
        let value = serde_json::to_value(&gap).expect("serialize gap");
        assert_eq!(value["kind"], json!("gap"));
        assert_eq!(value["schema_version"], json!(1));
        let decoded: MeasurementV1 = serde_json::from_value(value).expect("decode gap");
        assert_eq!(decoded, gap);
    }

    #[test]
    fn metrics_snapshot_has_the_contracted_keys_and_nulls_empty_denominators() {
        let snapshot = UsageSnapshotV1 {
            schema_version: SCHEMA_VERSION,
            scope: super::UsageScope::AllTime,
            coverage: Coverage::default(),
            totals: super::UsageTotalsV1::default(),
            by_model: Vec::new(),
            by_agent: Vec::new(),
            by_purpose: Vec::new(),
            tools: Vec::new(),
            performance: super::Performance::default(),
            context_estimates: super::ContextEstimate::default(),
            trends: super::Trends::default(),
        };
        let value = serde_json::to_value(&snapshot).expect("snapshot");

        let mut keys: Vec<&str> = value
            .as_object()
            .expect("snapshot object")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "by_agent",
                "by_model",
                "by_purpose",
                "context_estimates",
                "coverage",
                "performance",
                "schema_version",
                "scope",
                "tools",
                "totals",
                "trends"
            ]
        );
        assert_eq!(value["schema_version"], json!(1));
        assert_eq!(value["scope"], json!({ "kind": "all_time" }));
        assert!(value["totals"]["input_tokens"]["value"].is_null());
        assert_eq!(value["totals"]["input_tokens"]["eligible"], json!(0));
        assert_eq!(value["totals"]["input_tokens"]["partial"], json!(false));
        assert!(value["performance"]["failure_rate"].is_null());
        assert!(value["performance"]["output_tokens_per_second"].is_null());
        assert!(value["performance"]["cache_read_fraction"].is_null());
        assert_eq!(
            value["context_estimates"]["method"],
            json!("serialized_utf8_bytes_v1")
        );
        assert_eq!(value["trends"]["timezone"], json!("UTC"));

        let decoded: UsageSnapshotV1 = serde_json::from_value(value).expect("decode snapshot");
        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn metrics_pinned_snapshot_example_matches_the_schema() {
        let json = r#"{
  "schema_version": 1,
  "scope": {"kind": "all_time"},
  "coverage": {
    "generated_at": 1797249600,
    "sessions": 1,
    "earliest_at": 1797206400,
    "latest_at": 1797206400,
    "complete": true,
    "unknown_timestamps": 0,
    "unknown_agents": 0,
    "metrics": {
      "requests": {"known": 1, "eligible": 1, "gaps": 0},
      "request_timing": {"known": 1, "eligible": 1, "gaps": 0},
      "tokens": {"known": 1, "eligible": 1, "gaps": 0},
      "charges": {"known": 1, "eligible": 1, "gaps": 0},
      "tools": {"known": 1, "eligible": 1, "gaps": 0},
      "context": {"known": 1, "eligible": 1, "gaps": 0},
      "dates": {"known": 1, "eligible": 1, "gaps": 0},
      "agents": {"known": 1, "eligible": 1, "gaps": 0}
    }
  },
  "totals": {
    "logical_requests": 1,
    "physical_attempts": {"value": 1, "partial": false, "known": 1, "eligible": 1},
    "retries": {"value": 0, "partial": false, "known": 1, "eligible": 1},
    "failures": {"value": 0, "partial": false, "known": 1, "eligible": 1},
    "billable_generations": {"value": 1, "partial": false, "known": 1, "eligible": 1},
    "input_tokens": {"value": 120, "partial": false, "known": 1, "eligible": 1},
    "output_tokens": {"value": 30, "partial": false, "known": 1, "eligible": 1},
    "cache_read_tokens": {"value": 64, "partial": false, "known": 1, "eligible": 1},
    "cache_write_tokens": {"value": 16, "partial": false, "known": 1, "eligible": 1},
    "reasoning_tokens": {"value": 12, "partial": false, "known": 1, "eligible": 1},
    "charges": {
      "reported_usd": {"value": "0.00042", "partial": false, "known": 1, "eligible": 1},
      "go_allowance": {"value": null, "partial": false, "known": 0, "eligible": 0},
      "go_list_cost_fallback": {"value": null, "partial": false, "known": 0, "eligible": 0},
      "legacy_unknown": {"value": null, "partial": false, "known": 0, "eligible": 0},
      "unavailable": {"value": null, "partial": false, "known": 0, "eligible": 0}
    }
  },
  "by_model": [
    {
      "route": "openrouter",
      "model": "vendor/model",
      "logical_requests": 1,
      "physical_attempts": {"value": 1, "partial": false, "known": 1, "eligible": 1},
      "retries": {"value": 0, "partial": false, "known": 1, "eligible": 1},
      "failures": {"value": 0, "partial": false, "known": 1, "eligible": 1},
      "billable_generations": {"value": 1, "partial": false, "known": 1, "eligible": 1},
      "input_tokens": {"value": 120, "partial": false, "known": 1, "eligible": 1},
      "output_tokens": {"value": 30, "partial": false, "known": 1, "eligible": 1},
      "cache_read_tokens": {"value": 64, "partial": false, "known": 1, "eligible": 1},
      "cache_write_tokens": {"value": 16, "partial": false, "known": 1, "eligible": 1},
      "reasoning_tokens": {"value": 12, "partial": false, "known": 1, "eligible": 1},
      "charges": {
        "reported_usd": {"value": "0.00042", "partial": false, "known": 1, "eligible": 1},
        "go_allowance": {"value": null, "partial": false, "known": 0, "eligible": 0},
        "go_list_cost_fallback": {"value": null, "partial": false, "known": 0, "eligible": 0},
        "legacy_unknown": {"value": null, "partial": false, "known": 0, "eligible": 0},
        "unavailable": {"value": null, "partial": false, "known": 0, "eligible": 0}
      }
    }
  ],
  "by_agent": [
    {
      "agent": "root",
      "logical_requests": 1,
      "physical_attempts": {"value": 1, "partial": false, "known": 1, "eligible": 1},
      "retries": {"value": 0, "partial": false, "known": 1, "eligible": 1},
      "failures": {"value": 0, "partial": false, "known": 1, "eligible": 1},
      "billable_generations": {"value": 1, "partial": false, "known": 1, "eligible": 1},
      "input_tokens": {"value": 120, "partial": false, "known": 1, "eligible": 1},
      "output_tokens": {"value": 30, "partial": false, "known": 1, "eligible": 1},
      "cache_read_tokens": {"value": 64, "partial": false, "known": 1, "eligible": 1},
      "cache_write_tokens": {"value": 16, "partial": false, "known": 1, "eligible": 1},
      "reasoning_tokens": {"value": 12, "partial": false, "known": 1, "eligible": 1},
      "charges": {
        "reported_usd": {"value": "0.00042", "partial": false, "known": 1, "eligible": 1},
        "go_allowance": {"value": null, "partial": false, "known": 0, "eligible": 0},
        "go_list_cost_fallback": {"value": null, "partial": false, "known": 0, "eligible": 0},
        "legacy_unknown": {"value": null, "partial": false, "known": 0, "eligible": 0},
        "unavailable": {"value": null, "partial": false, "known": 0, "eligible": 0}
      }
    }
  ],
  "by_purpose": [
    {
      "purpose": "turn",
      "logical_requests": 1,
      "physical_attempts": {"value": 1, "partial": false, "known": 1, "eligible": 1},
      "retries": {"value": 0, "partial": false, "known": 1, "eligible": 1},
      "failures": {"value": 0, "partial": false, "known": 1, "eligible": 1},
      "billable_generations": {"value": 1, "partial": false, "known": 1, "eligible": 1},
      "input_tokens": {"value": 120, "partial": false, "known": 1, "eligible": 1},
      "output_tokens": {"value": 30, "partial": false, "known": 1, "eligible": 1},
      "cache_read_tokens": {"value": 64, "partial": false, "known": 1, "eligible": 1},
      "cache_write_tokens": {"value": 16, "partial": false, "known": 1, "eligible": 1},
      "reasoning_tokens": {"value": 12, "partial": false, "known": 1, "eligible": 1},
      "charges": {
        "reported_usd": {"value": "0.00042", "partial": false, "known": 1, "eligible": 1},
        "go_allowance": {"value": null, "partial": false, "known": 0, "eligible": 0},
        "go_list_cost_fallback": {"value": null, "partial": false, "known": 0, "eligible": 0},
        "legacy_unknown": {"value": null, "partial": false, "known": 0, "eligible": 0},
        "unavailable": {"value": null, "partial": false, "known": 0, "eligible": 0}
      }
    }
  ],
  "tools": [
    {
      "name": "read_file",
      "direct": 1,
      "nested": 0,
      "blocked": 0,
      "ok": 1,
      "error": 0,
      "cancelled": 0,
      "denied": 0,
      "unresolved": 0,
      "not_executed": 0,
      "other": 0,
      "duration": {"p50_ms": 8.0, "p95_ms": 8.0, "samples": 1},
      "argument_bytes": {"value": 25, "partial": false, "known": 1, "eligible": 1},
      "result_bytes": {"value": 12800, "partial": false, "known": 1, "eligible": 1},
      "truncated_results": 0
    }
  ],
  "performance": {
    "request_duration": {"p50_ms": 900.0, "p95_ms": 900.0, "samples": 1},
    "tool_duration": {"p50_ms": 8.0, "p95_ms": 8.0, "samples": 1},
    "time_to_first_delta": {"p50_ms": 120.0, "p95_ms": 120.0, "samples": 1},
    "output_tokens_per_second": 38.46153846153846,
    "output_speed_samples": 1,
    "failure_rate": 0.0,
    "terminal_requests": 1,
    "cache_read_fraction": 0.5333333333333333,
    "cache_samples": 1
  },
  "context_estimates": {
    "method": "serialized_utf8_bytes_v1",
    "version": 1,
    "shares": [
      {"bucket": "instructions", "bytes": 1000, "percent": 10.0},
      {"bucket": "tool_definitions", "bytes": 2000, "percent": 20.0},
      {"bucket": "conversation", "bytes": 3000, "percent": 30.0},
      {"bucket": "tool_calls", "bytes": 1000, "percent": 10.0},
      {"bucket": "tool_results", "bytes": 2500, "percent": 25.0},
      {"bucket": "summary", "bytes": 500, "percent": 5.0},
      {"bucket": "other", "bytes": 0, "percent": 0.0},
      {"bucket": "excluded", "bytes": 4096, "percent": null}
    ],
    "covered_requests": 1,
    "eligible_requests": 1
  },
  "trends": {
    "timezone": "UTC",
    "coverage_start": 1797206400,
    "daily": [
      {
        "bucket": "2026-12-14",
        "starts_at": 1797206400,
        "logical_requests": 1,
        "physical_attempts": {"value": 1, "partial": false, "known": 1, "eligible": 1},
        "retries": {"value": 0, "partial": false, "known": 1, "eligible": 1},
        "failures": {"value": 0, "partial": false, "known": 1, "eligible": 1},
        "billable_generations": {"value": 1, "partial": false, "known": 1, "eligible": 1},
        "input_tokens": {"value": 120, "partial": false, "known": 1, "eligible": 1},
        "output_tokens": {"value": 30, "partial": false, "known": 1, "eligible": 1},
        "cache_read_tokens": {"value": 64, "partial": false, "known": 1, "eligible": 1},
        "cache_write_tokens": {"value": 16, "partial": false, "known": 1, "eligible": 1},
        "reasoning_tokens": {"value": 12, "partial": false, "known": 1, "eligible": 1},
        "charges": {
          "reported_usd": {"value": "0.00042", "partial": false, "known": 1, "eligible": 1},
          "go_allowance": {"value": null, "partial": false, "known": 0, "eligible": 0},
          "go_list_cost_fallback": {"value": null, "partial": false, "known": 0, "eligible": 0},
          "legacy_unknown": {"value": null, "partial": false, "known": 0, "eligible": 0},
          "unavailable": {"value": null, "partial": false, "known": 0, "eligible": 0}
        }
      }
    ],
    "weekly": [
      {
        "bucket": "2026-W51",
        "starts_at": 1797206400,
        "logical_requests": 1,
        "physical_attempts": {"value": 1, "partial": false, "known": 1, "eligible": 1},
        "retries": {"value": 0, "partial": false, "known": 1, "eligible": 1},
        "failures": {"value": 0, "partial": false, "known": 1, "eligible": 1},
        "billable_generations": {"value": 1, "partial": false, "known": 1, "eligible": 1},
        "input_tokens": {"value": 120, "partial": false, "known": 1, "eligible": 1},
        "output_tokens": {"value": 30, "partial": false, "known": 1, "eligible": 1},
        "cache_read_tokens": {"value": 64, "partial": false, "known": 1, "eligible": 1},
        "cache_write_tokens": {"value": 16, "partial": false, "known": 1, "eligible": 1},
        "reasoning_tokens": {"value": 12, "partial": false, "known": 1, "eligible": 1},
        "charges": {
          "reported_usd": {"value": "0.00042", "partial": false, "known": 1, "eligible": 1},
          "go_allowance": {"value": null, "partial": false, "known": 0, "eligible": 0},
          "go_list_cost_fallback": {"value": null, "partial": false, "known": 0, "eligible": 0},
          "legacy_unknown": {"value": null, "partial": false, "known": 0, "eligible": 0},
          "unavailable": {"value": null, "partial": false, "known": 0, "eligible": 0}
        }
      }
    ]
  }
}"#;
        let snapshot: UsageSnapshotV1 =
            serde_json::from_str(json).expect("pinned snapshot example");

        assert_eq!(snapshot.schema_version, SCHEMA_VERSION);
        assert_eq!(snapshot.totals.logical_requests, 1);
        assert_eq!(
            snapshot
                .totals
                .charges
                .reported_usd
                .value()
                .map(Decimal::render),
            Some("0.00042".to_owned())
        );
        assert_eq!(snapshot.by_purpose[0].purpose, super::Purpose::Turn);
        assert_eq!(snapshot.trends.timezone, "UTC");
        assert_eq!(snapshot.trends.daily[0].bucket, "2026-12-14");
        assert_eq!(snapshot.trends.weekly[0].bucket, "2026-W51");
    }
    struct RecordingSink {
        events: std::sync::Mutex<Vec<MeasurementV1>>,
    }

    impl MetricsSink for RecordingSink {
        fn record(&self, event: MeasurementV1) {
            self.events.lock().unwrap().push(event);
        }

        fn flush(&self) {}
    }

    #[tokio::test(start_paused = true)]
    async fn metrics_request_tracker_times_first_delta_and_generation() {
        use std::sync::Arc;
        use std::time::Duration;

        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let context = super::MeasurementContext::new(
            Some(sink.clone()),
            "session-a",
            Some("session-a".to_owned()),
            "root",
        );
        let tracker = context.start_request(
            "req-1",
            "vendor/model",
            super::Purpose::Turn,
            Some(1),
            Some("openrouter".to_owned()),
        );

        tracker.attempt_started();
        tracker.attempt_started();
        tokio::time::advance(Duration::from_millis(10)).await;
        tracker.observe_delta("");
        assert!(tracker.set_context(super::ContextBucketCounts {
            conversation: 12,
            ..super::ContextBucketCounts::default()
        }));
        assert!(!tracker.set_context(super::ContextBucketCounts::default()));
        tracker.observe_delta("hello");
        tokio::time::advance(Duration::from_millis(20)).await;
        let usage = crate::usage::Usage {
            input_tokens: Some(9),
            output_tokens: Some(3),
            cost_usd: Some("0.25".to_owned()),
            charge_source: Some(ChargeSource::ReportedUsd),
            generation_id: Some(crate::GenerationId::new("gen-1")),
            ..crate::usage::Usage::default()
        };
        tracker.finish(super::Outcome::Ok, Some(&usage));
        tracker.finish(super::Outcome::Error, None);
        let events = sink.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let MeasurementV1::Request(request) = &events[0] else {
            panic!("expected request measurement");
        };
        assert_eq!(request.attempts, 2);
        assert_eq!(request.envelope.elapsed_ms, Some(30));
        assert_eq!(request.first_delta_ms, Some(10));
        assert_eq!(request.generation_ms, Some(20));
        assert_eq!(request.route.as_deref(), Some("openrouter"));
        assert_eq!(request.usage.charge_usd.as_deref(), Some("0.25"));
        assert_eq!(request.generation_id.as_deref(), Some("gen-1"));
        assert_eq!(request.context.expect("context").conversation, 12);
    }

    #[tokio::test(start_paused = true)]
    async fn metrics_request_tracker_duplicate_delta_keeps_first_delta() {
        use std::sync::Arc;
        use std::time::Duration;

        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let context = super::MeasurementContext::new(
            Some(sink.clone()),
            "session-a",
            Some("session-a".to_owned()),
            "root",
        );
        let tracker = context.start_request(
            "req-duplicate",
            "vendor/model",
            super::Purpose::Turn,
            None,
            None,
        );

        tokio::time::advance(Duration::from_millis(10)).await;
        tracker.observe_delta("first");
        assert!(
            tracker
                .first_delta_seen
                .load(std::sync::atomic::Ordering::Relaxed),
            "the first delta arms the duplicate fast path"
        );
        tokio::time::advance(Duration::from_millis(20)).await;
        tracker.observe_delta("first");
        tracker.observe_delta("later");
        tokio::time::advance(Duration::from_millis(30)).await;
        tracker.finish(super::Outcome::Ok, None);

        let events = sink.events.lock().unwrap();
        assert_eq!(events.len(), 1);
        let MeasurementV1::Request(request) = &events[0] else {
            panic!("expected request measurement");
        };
        assert_eq!(request.first_delta_ms, Some(10));
        assert_eq!(request.generation_ms, Some(50));
        assert_eq!(request.envelope.elapsed_ms, Some(60));
    }

    #[tokio::test(start_paused = true)]
    async fn metrics_request_tracker_drop_records_unresolved_once() {
        use std::sync::Arc;
        use std::time::Duration;

        let sink = Arc::new(RecordingSink {
            events: std::sync::Mutex::new(Vec::new()),
        });
        let context = super::MeasurementContext::new(
            Some(sink.clone()),
            "session-a",
            Some("session-a".to_owned()),
            "root",
        );

        {
            let tracker = context.start_request(
                "req-dropped",
                "vendor/model",
                super::Purpose::Turn,
                None,
                None,
            );
            tracker.attempt_started();
            tokio::time::advance(Duration::from_millis(7)).await;
        }

        let finished = context.start_request(
            "req-finished",
            "vendor/model",
            super::Purpose::Turn,
            None,
            None,
        );
        finished.finish(super::Outcome::Ok, None);
        drop(finished);

        let events = sink.events.lock().unwrap();
        assert_eq!(events.len(), 2, "finish then drop records nothing new");
        let MeasurementV1::Request(dropped) = &events[0] else {
            panic!("expected dropped request measurement");
        };
        assert_eq!(dropped.envelope.outcome, super::Outcome::Unresolved);
        assert_eq!(dropped.envelope.elapsed_ms, Some(7));
        assert_eq!(dropped.attempts, 1);
        assert_eq!(dropped.first_delta_ms, None);
        assert_eq!(dropped.generation_ms, None);
        assert_eq!(dropped.usage, super::MeasuredUsage::default());
        let MeasurementV1::Request(finished) = &events[1] else {
            panic!("expected finished request measurement");
        };
        assert_eq!(finished.envelope.outcome, super::Outcome::Ok);
    }

    #[test]
    fn metrics_json_byte_counter_matches_serialized_bounds() {
        let large = serde_json::json!({
            "path": "x".repeat(100 * 1024),
            "token": "CANARY",
        });
        let expected = serde_json::to_vec(&large).expect("serialize").len() as u64;
        let counted = super::json_byte_len(&large).expect("count");
        assert_eq!(counted, expected);
        assert!(
            counted > 64 * 1024,
            "direct arguments are not 64 KiB bounded"
        );
    }
}
