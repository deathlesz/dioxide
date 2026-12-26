//! Pure reduction of scanned history into one versioned offline snapshot.
//!
//! Billing keeps the exact `(session_id, request_id)` merge rules from
//! [`crate::usage::summarize`], sharing its merge and exact-cost helpers.
//! Measurements join that billing identity by request id and tool observations
//! by call/parent identity, never by array position. Journal and ledger copies
//! are authoritative where they carry a field; measurement copies fill only
//! missing fields and never create a second request or tool observation.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use dx_core::ids::GenerationId;
use dx_core::metrics::{
    AgentBreakdown, ChargeSource, ChargesBySource, ContextBucketCounts, Coverage, CoverageMetric,
    DurationStats, GapMetric, GenerationCounter, MeasurementV1, ModelBreakdown, Outcome,
    Performance, Purpose, PurposeBreakdown, RequestMeasurement, SCHEMA_VERSION, ToolBreakdown,
    ToolMeasurement, TrendBucket, Trends, UsageScope, UsageSnapshotV1, UsageTotalsV1,
};
use dx_core::usage::{Decimal, Total, Usage};

use super::history::{HistoryScan, JournalUsage, ToolFact};
use crate::usage::LedgerEntry;

#[derive(Debug, Clone, Default)]
struct RequestMeta {
    attempts: Option<u32>,
    outcome: Option<Outcome>,
    elapsed_ms: Option<u64>,
    first_delta_ms: Option<u64>,
    generation_ms: Option<u64>,
    context: Option<ContextBucketCounts>,
    timestamp: Option<u64>,
    route: Option<String>,
}

#[derive(Debug, Clone)]
struct RequestFact {
    request_id: String,
    agent: Option<String>,
    model: String,
    kind: String,
    kind_locked: bool,
    route: Option<String>,
    billing: LedgerEntry,
    cache_read_tokens: Option<u64>,
    cache_write_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    timestamp: Option<u64>,
    measurement: Option<RequestMeta>,
}

impl RequestFact {
    fn new(
        billing: LedgerEntry,
        usage: &Usage,
        timestamp: Option<u64>,
        measurement: Option<RequestMeta>,
    ) -> Self {
        let agent = normalize_text(&billing.agent);
        let model = billing.model.clone();
        let kind = billing.kind.clone();
        let request_id = billing.request_id.clone();
        let kind_locked = measurement.is_none();
        let route = measurement.as_ref().and_then(|meta| meta.route.clone());

        Self {
            request_id,
            agent,
            model,
            kind,
            kind_locked,
            route,
            billing,
            cache_read_tokens: usage.cache_read_tokens,
            cache_write_tokens: usage.cache_write_tokens,
            reasoning_tokens: usage.reasoning_tokens,
            timestamp,
            measurement,
        }
    }

    fn fill_from_journal_or_ledger(
        &mut self,
        usage: Option<&Usage>,
        timestamp: Option<u64>,
        agent: Option<String>,
        model: &str,
        kind: &str,
    ) {
        if let Some(usage) = usage {
            if self.cache_read_tokens.is_none() {
                self.cache_read_tokens = usage.cache_read_tokens;
            }

            if self.cache_write_tokens.is_none() {
                self.cache_write_tokens = usage.cache_write_tokens;
            }

            if self.reasoning_tokens.is_none() {
                self.reasoning_tokens = usage.reasoning_tokens;
            }
        }

        if self.timestamp.is_none() {
            self.timestamp = timestamp;
        }

        if self.agent.is_none() {
            self.agent = agent;
        }

        if self.model.is_empty() && !model.is_empty() {
            self.model = model.to_owned();
        }

        if self.kind.is_empty() && !kind.is_empty() && !self.kind_locked {
            self.kind = kind.to_owned();
        }
    }

    fn fill_from_measurement(
        &mut self,
        measurement: &RequestMeasurement,
        meta: RequestMeta,
        entry: &LedgerEntry,
    ) {
        let had_cost = self.billing.cost_usd.is_some();
        let previous_source = self.billing.charge_source;

        crate::usage::merge_entry(&mut self.billing, entry);

        // A legacy journal record that carried a cost without provenance stays
        // legacy/unknown; a newer sidecar copy must not retroactively turn it
        // into a reported cash charge.
        if had_cost && previous_source.is_none() {
            self.billing.charge_source = None;
        }

        let usage = request_usage(measurement);

        if self.cache_read_tokens.is_none() {
            self.cache_read_tokens = usage.cache_read_tokens;
        }

        if self.cache_write_tokens.is_none() {
            self.cache_write_tokens = usage.cache_write_tokens;
        }

        if self.reasoning_tokens.is_none() {
            self.reasoning_tokens = usage.reasoning_tokens;
        }

        if self.timestamp.is_none() {
            self.timestamp = normalize_timestamp(measurement.envelope.timestamp);
        }

        if self.agent.is_none() {
            self.agent = normalize_text(&measurement.envelope.agent);
        }

        if self.model.is_empty() && !measurement.model.is_empty() {
            self.model = measurement.model.clone();
        }

        if !self.kind_locked && self.kind.is_empty() && !measurement.purpose.as_str().is_empty() {
            self.kind = measurement.purpose.as_str().to_owned();
        }

        if self.route.is_none() {
            self.route = measurement.route.as_deref().and_then(normalize_text);
        }

        match &mut self.measurement {
            Some(existing) => merge_meta(existing, meta),
            None => self.measurement = Some(meta),
        }
    }
}

fn request_usage(measurement: &RequestMeasurement) -> Usage {
    Usage {
        input_tokens: measurement.usage.input_tokens,
        output_tokens: measurement.usage.output_tokens,
        cache_read_tokens: measurement.usage.cache_read_tokens,
        cache_write_tokens: measurement.usage.cache_write_tokens,
        reasoning_tokens: measurement.usage.reasoning_tokens,
        cost_usd: measurement.usage.charge_usd.clone(),
        charge_source: measurement.usage.charge_usd.as_ref().map(|_| {
            match measurement.usage.charge_source {
                // A cost without a known provenance is legacy/unknown, never
                // an `unavailable` amount (which must stay null).
                ChargeSource::Unavailable => ChargeSource::LegacyUnknown,
                source => source,
            }
        }),
        generation_id: measurement
            .generation_id
            .as_deref()
            .and_then(normalize_text)
            .map(GenerationId::new),
    }
}

fn measurement_entry(owner: &str, measurement: &RequestMeasurement) -> LedgerEntry {
    let usage = request_usage(measurement);

    crate::usage::entry_from_usage(
        owner,
        &measurement.request_id,
        &measurement.model,
        &measurement.envelope.agent,
        measurement.purpose.as_str(),
        &usage,
        0,
    )
}

fn meta_from_measurement(measurement: &RequestMeasurement) -> RequestMeta {
    RequestMeta {
        attempts: Some(measurement.attempts),
        outcome: Some(measurement.envelope.outcome),
        elapsed_ms: measurement.envelope.elapsed_ms,
        first_delta_ms: measurement.first_delta_ms,
        generation_ms: measurement.generation_ms,
        context: measurement.context,
        timestamp: normalize_timestamp(measurement.envelope.timestamp),
        route: measurement.route.as_deref().and_then(normalize_text),
    }
}

fn merge_meta(existing: &mut RequestMeta, incoming: RequestMeta) {
    existing.attempts = match (existing.attempts, incoming.attempts) {
        (Some(left), Some(right)) => Some(left.max(right)),
        (left, right) => left.or(right),
    };

    existing.outcome = match (existing.outcome, incoming.outcome) {
        (Some(Outcome::Unresolved), Some(other)) if other != Outcome::Unresolved => Some(other),
        (Some(left), _) => Some(left),
        (None, right) => right,
    };

    existing.elapsed_ms = existing.elapsed_ms.or(incoming.elapsed_ms);
    existing.first_delta_ms = existing.first_delta_ms.or(incoming.first_delta_ms);
    existing.generation_ms = existing.generation_ms.or(incoming.generation_ms);
    existing.context = existing.context.or(incoming.context);
    existing.timestamp = existing.timestamp.or(incoming.timestamp);
    existing.route = existing.route.take().or(incoming.route);
}

#[derive(Debug, Clone)]
struct ToolObservation {
    owner_session: String,
    agent: Option<String>,
    call_id: String,
    parent_call_id: Option<String>,
    name: String,
    dispatched: bool,
    outcome: Outcome,
    has_result: bool,
    timestamp: Option<u64>,
    elapsed_ms: Option<u64>,
    arguments_bytes: Option<u64>,
    result_bytes: Option<u64>,
    truncated: Option<bool>,
    measurement_matched: bool,
}

type ToolOpenKey = (String, Option<String>, String, Option<String>);

fn outcome_from_status(status: &str) -> Outcome {
    match status {
        "ok" => Outcome::Ok,
        "error" => Outcome::Error,
        "denied" => Outcome::Denied,
        "not_executed" => Outcome::NotExecuted,
        "indeterminate" => Outcome::Unresolved,
        "input_required" => Outcome::Other,
        _ => Outcome::Other,
    }
}

fn merge_tool_outcome(journal: Outcome, has_result: bool, measured: Outcome) -> Outcome {
    match measured {
        Outcome::Unresolved if has_result => journal,
        other => other,
    }
}

#[derive(Default)]
struct TotalsAcc {
    logical_requests: u64,
    physical_attempts: Total<u64>,
    retries: Total<u64>,
    failures: Total<u64>,
    input_tokens: Total<u64>,
    output_tokens: Total<u64>,
    cache_read_tokens: Total<u64>,
    cache_write_tokens: Total<u64>,
    reasoning_tokens: Total<u64>,
    charges: ChargesBySource,
    generations: GenerationCounter,
}

impl TotalsAcc {
    fn add_request(&mut self, fact: &RequestFact) {
        self.logical_requests = self.logical_requests.saturating_add(1);

        let legacy = crate::usage::request_totals(&fact.billing);
        self.charges.merge(&legacy.charges);
        self.input_tokens.record(fact.billing.input_tokens);
        self.output_tokens.record(fact.billing.output_tokens);
        self.cache_read_tokens.record(fact.cache_read_tokens);
        self.cache_write_tokens.record(fact.cache_write_tokens);
        self.reasoning_tokens.record(fact.reasoning_tokens);
        self.generations
            .record(fact.billing.generation_id.as_deref());

        if let Some(meta) = &fact.measurement {
            self.physical_attempts.record(meta.attempts.map(u64::from));
            self.retries.record(
                meta.attempts
                    .map(|attempts| u64::from(attempts.saturating_sub(1))),
            );
            self.failures.record(meta.outcome.and_then(failure_reading));
        } else {
            self.physical_attempts.record(None);
            self.retries.record(None);
            self.failures.record(None);
        }
    }

    fn finish(self) -> UsageTotalsV1 {
        UsageTotalsV1 {
            logical_requests: self.logical_requests,
            physical_attempts: self.physical_attempts,
            retries: self.retries,
            failures: self.failures,
            billable_generations: self.generations.total(),
            input_tokens: self.input_tokens,
            output_tokens: self.output_tokens,
            cache_read_tokens: self.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens,
            reasoning_tokens: self.reasoning_tokens,
            charges: self.charges,
        }
    }
}

fn failure_reading(outcome: Outcome) -> Option<u64> {
    match outcome {
        Outcome::Ok | Outcome::Cancelled | Outcome::Denied | Outcome::Other => Some(0),
        Outcome::Error => Some(1),
        Outcome::Unresolved | Outcome::NotExecuted => None,
    }
}

fn terminal_outcome(outcome: Outcome) -> bool {
    matches!(
        outcome,
        Outcome::Ok | Outcome::Error | Outcome::Cancelled | Outcome::Denied | Outcome::Other
    )
}

#[derive(Default)]
struct ToolAcc {
    name: String,
    direct: u64,
    nested: u64,
    blocked: u64,
    ok: u64,
    error: u64,
    cancelled: u64,
    denied: u64,
    unresolved: u64,
    not_executed: u64,
    other: u64,
    durations: Vec<u64>,
    argument_bytes: Total<u64>,
    result_bytes: Total<u64>,
    truncated_results: u64,
}

impl ToolAcc {
    fn add(&mut self, observation: &ToolObservation) {
        if observation.dispatched {
            if observation.parent_call_id.is_some() {
                self.nested = self.nested.saturating_add(1);
            } else {
                self.direct = self.direct.saturating_add(1);
            }
        } else {
            self.blocked = self.blocked.saturating_add(1);
        }

        match observation.outcome {
            Outcome::Ok => self.ok = self.ok.saturating_add(1),
            Outcome::Error => self.error = self.error.saturating_add(1),
            Outcome::Cancelled => self.cancelled = self.cancelled.saturating_add(1),
            Outcome::Denied => self.denied = self.denied.saturating_add(1),
            Outcome::Unresolved => self.unresolved = self.unresolved.saturating_add(1),
            Outcome::NotExecuted => self.not_executed = self.not_executed.saturating_add(1),
            Outcome::Other => self.other = self.other.saturating_add(1),
        }

        if let Some(elapsed_ms) = observation.elapsed_ms {
            self.durations.push(elapsed_ms);
        }

        self.argument_bytes.record(observation.arguments_bytes);
        self.result_bytes.record(observation.result_bytes);

        if observation.truncated == Some(true) {
            self.truncated_results = self.truncated_results.saturating_add(1);
        }
    }

    fn finish(mut self) -> ToolBreakdown {
        let duration = duration_stats(&mut self.durations);

        ToolBreakdown {
            name: self.name,
            direct: self.direct,
            nested: self.nested,
            blocked: self.blocked,
            ok: self.ok,
            error: self.error,
            cancelled: self.cancelled,
            denied: self.denied,
            unresolved: self.unresolved,
            not_executed: self.not_executed,
            other: self.other,
            duration,
            argument_bytes: self.argument_bytes,
            result_bytes: self.result_bytes,
            truncated_results: self.truncated_results,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct EmptyIdentity {
    session: String,
    generation_id: Option<String>,
    model: String,
    agent: String,
    kind: String,
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cost_usd: Option<String>,
    charge_source: Option<ChargeSource>,
}

impl EmptyIdentity {
    fn from_entry(entry: &LedgerEntry) -> Self {
        Self {
            session: entry.session_id.clone(),
            generation_id: entry.generation_id.clone(),
            model: entry.model.clone(),
            agent: entry.agent.clone(),
            kind: entry.kind.clone(),
            input_tokens: entry.input_tokens,
            output_tokens: entry.output_tokens,
            cost_usd: entry.cost_usd.clone(),
            charge_source: entry.charge_source,
        }
    }
}

fn normalize_text(value: &str) -> Option<String> {
    if value.is_empty() {
        None
    } else {
        Some(value.to_owned())
    }
}

fn normalize_timestamp(timestamp: Option<u64>) -> Option<u64> {
    timestamp.and_then(|timestamp| (timestamp > 0).then_some(timestamp))
}

fn included(scope: &UsageScope, session: &str) -> bool {
    match scope {
        UsageScope::AllTime => true,
        UsageScope::Session { session_id } => session_id == session,
    }
}

fn synthetic_key(counter: &mut u64, prefix: &str) -> String {
    let value = *counter;
    *counter = counter.saturating_add(1);

    format!("\u{0}{prefix}-{value}")
}

fn build_requests(
    scan: &HistoryScan,
    scope: &UsageScope,
) -> BTreeMap<(String, String), RequestFact> {
    let mut facts: BTreeMap<(String, String), RequestFact> = BTreeMap::new();
    let mut synthetic = 0_u64;

    for JournalUsage {
        root_session,
        timestamp,
        record,
    } in &scan.journal_usages
    {
        if !included(scope, root_session) {
            continue;
        }

        let request_id = if record.request_id.is_empty() {
            synthetic_key(&mut synthetic, "journal")
        } else {
            record.request_id.clone()
        };
        let entry = crate::usage::entry_from_usage(
            root_session,
            &record.request_id,
            &record.model,
            record.agent.as_deref().unwrap_or_default(),
            &record.kind,
            &record.usage,
            0,
        );
        let key = (root_session.clone(), request_id);
        let agent = record.agent.clone();

        match facts.get_mut(&key) {
            Some(existing) => {
                crate::usage::merge_entry(&mut existing.billing, &entry);
                existing.fill_from_journal_or_ledger(
                    Some(&record.usage),
                    *timestamp,
                    agent,
                    &record.model,
                    &record.kind,
                );
            }
            None => {
                facts.insert(
                    key,
                    RequestFact::new(entry, &record.usage, *timestamp, None),
                );
            }
        }
    }

    let mut empty_journal: HashMap<EmptyIdentity, (String, String)> = HashMap::new();

    for (key, fact) in &facts {
        if fact.request_id.is_empty() {
            empty_journal
                .entry(EmptyIdentity::from_entry(&fact.billing))
                .or_insert_with(|| key.clone());
        }
    }

    let mut empty_ledger: HashMap<EmptyIdentity, (String, String)> = HashMap::new();

    for entry in &scan.ledger {
        if !included(scope, &entry.session_id) {
            continue;
        }

        let agent = normalize_text(&entry.agent);
        let usage = entry_usage(entry);

        if entry.request_id.is_empty() {
            let identity = EmptyIdentity::from_entry(entry);

            if let Some(existing) = empty_journal
                .get(&identity)
                .and_then(|key| facts.get_mut(key))
            {
                crate::usage::merge_entry(&mut existing.billing, entry);
                existing.fill_from_journal_or_ledger(
                    Some(&usage),
                    None,
                    agent,
                    &entry.model,
                    &entry.kind,
                );

                continue;
            }

            if let Some(existing) = empty_ledger
                .get(&identity)
                .and_then(|key| facts.get_mut(key))
            {
                crate::usage::merge_entry(&mut existing.billing, entry);
                existing.fill_from_journal_or_ledger(
                    Some(&usage),
                    None,
                    agent,
                    &entry.model,
                    &entry.kind,
                );

                continue;
            }

            let key = (
                entry.session_id.clone(),
                synthetic_key(&mut synthetic, "ledger"),
            );

            facts.insert(
                key.clone(),
                RequestFact::new(entry.clone(), &usage, None, None),
            );
            empty_ledger.insert(identity, key);

            continue;
        }

        let ledger_key = entry.request_key();
        let key = (ledger_key.session_id, ledger_key.request_id);

        match facts.get_mut(&key) {
            Some(existing) => {
                crate::usage::merge_entry(&mut existing.billing, entry);
                existing.fill_from_journal_or_ledger(
                    Some(&usage),
                    None,
                    agent,
                    &entry.model,
                    &entry.kind,
                );
            }
            None => {
                facts.insert(key, RequestFact::new(entry.clone(), &usage, None, None));
            }
        }
    }

    for owned in &scan.measurements {
        if !included(scope, &owned.root_session) {
            continue;
        }

        let MeasurementV1::Request(measurement) = &owned.measurement else {
            continue;
        };

        let request_id = if measurement.request_id.is_empty() {
            synthetic_key(&mut synthetic, "measurement")
        } else {
            measurement.request_id.clone()
        };
        let key = (owned.root_session.clone(), request_id);
        let entry = measurement_entry(&owned.root_session, measurement);
        let meta = meta_from_measurement(measurement);

        match facts.get_mut(&key) {
            Some(existing) => existing.fill_from_measurement(measurement, meta, &entry),
            None => {
                let usage = request_usage(measurement);
                let timestamp = normalize_timestamp(measurement.envelope.timestamp);

                facts.insert(key, RequestFact::new(entry, &usage, timestamp, Some(meta)));
            }
        }
    }

    facts
}

fn entry_usage(entry: &LedgerEntry) -> Usage {
    Usage {
        input_tokens: entry.input_tokens,
        output_tokens: entry.output_tokens,
        cache_read_tokens: entry.cache_read_tokens,
        cache_write_tokens: entry.cache_write_tokens,
        reasoning_tokens: None,
        cost_usd: entry.cost_usd.clone(),
        charge_source: entry.charge_source,
        generation_id: entry
            .generation_id
            .as_deref()
            .and_then(normalize_text)
            .map(GenerationId::new),
    }
}

fn build_tools(scan: &HistoryScan, scope: &UsageScope) -> Vec<ToolObservation> {
    let mut observations: Vec<ToolObservation> = Vec::new();
    let mut open: HashMap<ToolOpenKey, VecDeque<usize>> = HashMap::new();

    for event in &scan.journal_tools {
        if !included(scope, &event.root_session) {
            continue;
        }

        let agent = event.agent.clone();

        match &event.fact {
            ToolFact::Dispatch {
                call_id,
                name,
                parent_call_id,
            } => {
                let key = (
                    event.root_session.clone(),
                    agent.clone(),
                    call_id.clone(),
                    parent_call_id.clone(),
                );
                let index = observations.len();

                observations.push(ToolObservation {
                    owner_session: event.root_session.clone(),
                    agent,
                    call_id: call_id.clone(),
                    parent_call_id: parent_call_id.clone(),
                    name: name.clone(),
                    dispatched: true,
                    outcome: Outcome::Unresolved,
                    has_result: false,
                    timestamp: event.timestamp,
                    elapsed_ms: None,
                    arguments_bytes: None,
                    result_bytes: None,
                    truncated: None,
                    measurement_matched: false,
                });
                open.entry(key).or_default().push_back(index);
            }
            ToolFact::Result {
                call_id,
                name,
                status,
                parent_call_id,
                truncated,
            } => {
                let key = (
                    event.root_session.clone(),
                    agent.clone(),
                    call_id.clone(),
                    parent_call_id.clone(),
                );
                let outcome = outcome_from_status(status);

                if let Some(index) = open.get_mut(&key).and_then(VecDeque::pop_front) {
                    let observation = &mut observations[index];
                    let result_name = normalize_text(name);

                    if observation.name.is_empty()
                        && let Some(name) = result_name
                    {
                        observation.name = name;
                    }

                    observation.outcome = outcome;
                    observation.has_result = true;
                    observation.truncated = Some(*truncated);

                    if observation.timestamp.is_none() {
                        observation.timestamp = event.timestamp;
                    }
                } else {
                    observations.push(ToolObservation {
                        owner_session: event.root_session.clone(),
                        agent,
                        call_id: call_id.clone(),
                        parent_call_id: parent_call_id.clone(),
                        name: name.clone(),
                        dispatched: false,
                        outcome,
                        has_result: true,
                        timestamp: event.timestamp,
                        elapsed_ms: None,
                        arguments_bytes: None,
                        result_bytes: None,
                        truncated: Some(*truncated),
                        measurement_matched: false,
                    });
                }
            }
        }
    }

    for owned in &scan.measurements {
        if !included(scope, &owned.root_session) {
            continue;
        }

        let MeasurementV1::Tool(measurement) = &owned.measurement else {
            continue;
        };

        merge_tool_measurement(&mut observations, &owned.root_session, measurement);
    }

    observations
}

fn merge_tool_measurement(
    observations: &mut Vec<ToolObservation>,
    owner: &str,
    measurement: &ToolMeasurement,
) {
    let call_id = measurement.call_id.clone();
    let parent = measurement
        .parent_call_id
        .as_deref()
        .and_then(normalize_text);
    let measured_agent = normalize_text(&measurement.envelope.agent);
    let measured_name = normalize_text(&measurement.name);
    let timestamp = normalize_timestamp(measurement.envelope.timestamp);

    let matching = observations.iter().position(|observation| {
        !observation.measurement_matched
            && observation.owner_session == owner
            && observation.call_id == call_id
            && observation.parent_call_id == parent
            && (measured_name.is_none()
                || observation.name.is_empty()
                || observation.name == measurement.name)
            && (measured_agent.is_none()
                || observation.agent.is_none()
                || observation.agent == measured_agent)
    });

    if let Some(index) = matching {
        let observation = &mut observations[index];

        observation.measurement_matched = true;

        if observation.agent.is_none() {
            observation.agent = measured_agent;
        }

        if observation.name.is_empty() && !measurement.name.is_empty() {
            observation.name = measurement.name.clone();
        }

        observation.dispatched |= measurement.dispatched;
        observation.outcome = merge_tool_outcome(
            observation.outcome,
            observation.has_result,
            measurement.envelope.outcome,
        );

        if measurement.envelope.elapsed_ms.is_some() {
            observation.elapsed_ms = measurement.envelope.elapsed_ms;
        }

        if observation.timestamp.is_none() {
            observation.timestamp = timestamp;
        }

        observation.arguments_bytes = measurement.arguments_bytes.or(observation.arguments_bytes);
        observation.result_bytes = measurement.result_bytes.or(observation.result_bytes);
        observation.truncated = measurement.truncated.or(observation.truncated);

        return;
    }

    let duplicate = observations.iter().any(|observation| {
        observation.measurement_matched
            && observation.owner_session == owner
            && observation.call_id == call_id
            && observation.parent_call_id == parent
            && (measured_name.is_none()
                || observation.name.is_empty()
                || observation.name == measurement.name)
            && (measured_agent.is_none()
                || observation.agent.is_none()
                || observation.agent == measured_agent)
    });

    if duplicate {
        return;
    }

    observations.push(ToolObservation {
        owner_session: owner.to_owned(),
        agent: measured_agent,
        call_id,
        parent_call_id: parent,
        name: if measurement.name.is_empty() {
            "unknown".to_owned()
        } else {
            measurement.name.clone()
        },
        dispatched: measurement.dispatched,
        outcome: measurement.envelope.outcome,
        has_result: measurement.envelope.outcome != Outcome::Unresolved,
        timestamp,
        elapsed_ms: measurement.envelope.elapsed_ms,
        arguments_bytes: measurement.arguments_bytes,
        result_bytes: measurement.result_bytes,
        truncated: measurement.truncated,
        measurement_matched: true,
    });
}

/// Reduce scanned history in `scope` into the versioned snapshot.
pub(crate) fn reduce(scan: &HistoryScan, scope: UsageScope) -> UsageSnapshotV1 {
    let facts = build_requests(scan, &scope);
    let observations = build_tools(scan, &scope);
    let total_requests = facts.len() as u64;

    let mut overall = TotalsAcc::default();
    let mut by_model: BTreeMap<(String, Option<String>), TotalsAcc> = BTreeMap::new();
    let mut by_agent: BTreeMap<Option<String>, TotalsAcc> = BTreeMap::new();
    let mut by_role = BTreeMap::<&str, TotalsAcc>::new();
    let mut by_purpose: BTreeMap<Purpose, TotalsAcc> = BTreeMap::new();
    let mut daily: BTreeMap<u64, TotalsAcc> = BTreeMap::new();
    let mut weekly: BTreeMap<u64, TotalsAcc> = BTreeMap::new();

    let mut earliest_at: Option<u64> = None;
    let mut latest_at: Option<u64> = None;
    let mut unknown_timestamps = 0_u64;
    let mut unknown_agents = 0_u64;
    let mut requests_known = 0_u64;
    let mut request_timing_known = 0_u64;
    let mut tokens_known = 0_u64;
    let mut charges_known = 0_u64;
    let mut dates_known = 0_u64;
    let mut agents_known = 0_u64;
    let mut context_counts = ContextBucketCounts::default();
    let mut context_covered = 0_u64;
    let mut request_durations = Vec::new();
    let mut first_delta_durations = Vec::new();
    let mut output_tokens = 0_u128;
    let mut generation_ms = 0_u128;
    let mut output_speed_samples = 0_u64;
    let mut cache_read_tokens = 0_u128;
    let mut cache_input_tokens = 0_u128;
    let mut cache_samples = 0_u64;
    let mut terminal_requests = 0_u64;
    let mut failed_terminal_requests = 0_u64;

    let all_time = matches!(scope, UsageScope::AllTime);

    for ((session, _), fact) in &facts {
        overall.add_request(fact);
        if let Some(agent) = fact.agent.as_deref()
            && agent != "root"
            && let Some(Some(role)) = scan
                .roles
                .get(session)
                .and_then(|members| members.get(agent))
        {
            by_role.entry(role).or_default().add_request(fact);
        }

        by_model
            .entry((fact.model.clone(), fact.route.clone()))
            .or_default()
            .add_request(fact);
        by_agent
            .entry(fact.agent.clone())
            .or_default()
            .add_request(fact);
        by_purpose
            .entry(Purpose::from_kind(&fact.kind))
            .or_default()
            .add_request(fact);

        if let Some(timestamp) = fact.timestamp {
            earliest_at = Some(earliest_at.map_or(timestamp, |value| value.min(timestamp)));
            latest_at = Some(latest_at.map_or(timestamp, |value| value.max(timestamp)));
            dates_known = dates_known.saturating_add(1);

            if all_time {
                let day_start = (timestamp / 86_400) * 86_400;
                let week_start = iso_week_start(timestamp);

                daily.entry(day_start).or_default().add_request(fact);
                weekly.entry(week_start).or_default().add_request(fact);
            }
        } else {
            unknown_timestamps = unknown_timestamps.saturating_add(1);
        }

        if fact.agent.is_some() {
            agents_known = agents_known.saturating_add(1);
        } else {
            unknown_agents = unknown_agents.saturating_add(1);
        }

        if fact.billing.input_tokens.is_some()
            || fact.billing.output_tokens.is_some()
            || fact.cache_read_tokens.is_some()
            || fact.cache_write_tokens.is_some()
            || fact.reasoning_tokens.is_some()
        {
            tokens_known = tokens_known.saturating_add(1);
        }

        let source = fact.billing.effective_charge_source();

        if source != ChargeSource::Unavailable
            && fact
                .billing
                .cost_usd
                .as_deref()
                .and_then(Decimal::parse)
                .is_some()
        {
            charges_known = charges_known.saturating_add(1);
        }

        if let Some(meta) = &fact.measurement {
            requests_known = requests_known.saturating_add(1);

            if let Some(elapsed_ms) = meta.elapsed_ms {
                request_timing_known = request_timing_known.saturating_add(1);
                request_durations.push(elapsed_ms);
            }

            if let Some(first_delta_ms) = meta.first_delta_ms {
                first_delta_durations.push(first_delta_ms);
            }

            if let Some(ms) = meta.generation_ms
                && ms > 0
                && let Some(tokens) = fact.billing.output_tokens
            {
                output_tokens += u128::from(tokens);
                generation_ms += u128::from(ms);
                output_speed_samples = output_speed_samples.saturating_add(1);
            }

            if let Some(outcome) = meta.outcome
                && terminal_outcome(outcome)
            {
                terminal_requests = terminal_requests.saturating_add(1);

                if outcome == Outcome::Error {
                    failed_terminal_requests = failed_terminal_requests.saturating_add(1);
                }
            }

            if let Some(context) = meta.context {
                context_counts.merge(&context);
                context_covered = context_covered.saturating_add(1);
            }
        }

        if let (Some(input), Some(cache_read)) = (fact.billing.input_tokens, fact.cache_read_tokens)
            && cache_read <= input
        {
            cache_input_tokens += u128::from(input);
            cache_read_tokens += u128::from(cache_read);
            cache_samples = cache_samples.saturating_add(1);
        }
    }

    let totals = overall.finish();
    let by_model = by_model
        .into_iter()
        .map(|((model, route), accumulator)| ModelBreakdown {
            route,
            model,
            totals: accumulator.finish(),
        })
        .collect();
    let by_agent = by_agent
        .into_iter()
        .map(|(agent, accumulator)| AgentBreakdown {
            agent,
            totals: accumulator.finish(),
        })
        .collect();
    let by_purpose = by_purpose
        .into_iter()
        .map(|(purpose, accumulator)| PurposeBreakdown {
            purpose,
            totals: accumulator.finish(),
        })
        .collect();

    let mut tool_acc: BTreeMap<String, ToolAcc> = BTreeMap::new();
    let mut all_tool_durations = Vec::new();

    for observation in &observations {
        if let Some(elapsed_ms) = observation.elapsed_ms {
            all_tool_durations.push(elapsed_ms);
        }

        let name = if observation.name.is_empty() {
            "unknown".to_owned()
        } else {
            observation.name.clone()
        };

        tool_acc
            .entry(name.clone())
            .or_insert_with(|| ToolAcc {
                name,
                ..ToolAcc::default()
            })
            .add(observation);
    }

    let tools = tool_acc
        .into_values()
        .map(ToolAcc::finish)
        .collect::<Vec<_>>();

    let performance = Performance {
        request_duration: duration_stats(&mut request_durations),
        tool_duration: duration_stats(&mut all_tool_durations),
        time_to_first_delta: duration_stats(&mut first_delta_durations),
        output_tokens_per_second: (output_speed_samples > 0 && generation_ms > 0)
            .then(|| output_tokens as f64 * 1000.0 / generation_ms as f64),
        output_speed_samples,
        failure_rate: (terminal_requests > 0)
            .then(|| failed_terminal_requests as f64 / terminal_requests as f64),
        terminal_requests,
        cache_read_fraction: (cache_samples > 0 && cache_input_tokens > 0)
            .then(|| cache_read_tokens as f64 / cache_input_tokens as f64),
        cache_samples,
    };

    let context_estimates = context_counts.estimate(context_covered, total_requests);

    let mut metrics = BTreeMap::new();

    metrics.insert(
        "requests".to_owned(),
        CoverageMetric {
            known: requests_known,
            eligible: total_requests,
            gaps: 0,
        },
    );
    metrics.insert(
        "request_timing".to_owned(),
        CoverageMetric {
            known: request_timing_known,
            eligible: total_requests,
            gaps: 0,
        },
    );
    metrics.insert(
        "tokens".to_owned(),
        CoverageMetric {
            known: tokens_known,
            eligible: total_requests,
            gaps: 0,
        },
    );
    metrics.insert(
        "charges".to_owned(),
        CoverageMetric {
            known: charges_known,
            eligible: total_requests,
            gaps: 0,
        },
    );
    metrics.insert(
        "tools".to_owned(),
        CoverageMetric {
            known: observations.len() as u64,
            eligible: observations.len() as u64,
            gaps: 0,
        },
    );
    metrics.insert(
        "context".to_owned(),
        CoverageMetric {
            known: context_covered,
            eligible: total_requests,
            gaps: 0,
        },
    );
    metrics.insert(
        "dates".to_owned(),
        CoverageMetric {
            known: dates_known,
            eligible: total_requests,
            gaps: 0,
        },
    );
    metrics.insert(
        "agents".to_owned(),
        CoverageMetric {
            known: agents_known,
            eligible: total_requests,
            gaps: 0,
        },
    );

    let mut generation_counts: BTreeMap<&str, u64> = BTreeMap::new();

    for fact in facts.values() {
        if let Some(generation) = fact.billing.generation_id.as_deref()
            && !generation.is_empty()
        {
            *generation_counts.entry(generation).or_default() += 1;
        }
    }

    let collisions = generation_counts
        .values()
        .map(|count| count.saturating_sub(1))
        .sum::<u64>();

    if collisions > 0 {
        metrics.insert(
            "generation_collisions".to_owned(),
            CoverageMetric {
                known: generation_counts.len() as u64,
                eligible: generation_counts.values().sum(),
                gaps: collisions,
            },
        );
    }

    let mut all_gaps: Vec<_> = scan
        .gaps
        .iter()
        .map(|gap| (gap.metric, gap.reason, gap.dropped))
        .collect();

    for owned in &scan.measurements {
        if !included(&scope, &owned.root_session) {
            continue;
        }

        if let MeasurementV1::Gap(gap) = &owned.measurement {
            all_gaps.push((gap.metric, gap.reason, gap.dropped.max(1)));
        }
    }

    let mut gap_reasons = BTreeMap::new();
    for (metric, reason, dropped) in &all_gaps {
        let total = gap_reasons.entry(*reason).or_insert(0_u64);
        *total = total.saturating_add(*dropped);

        for key in gap_coverage_keys(*metric) {
            if let Some(coverage) = metrics.get_mut(*key) {
                coverage.gaps = coverage.gaps.saturating_add(*dropped);
            }
        }
    }

    let mut sessions: BTreeSet<String> = scan
        .root_sessions
        .iter()
        .filter(|session| included(&scope, session))
        .cloned()
        .collect();

    for entry in &scan.ledger {
        if included(&scope, &entry.session_id) && !entry.session_id.is_empty() {
            sessions.insert(entry.session_id.clone());
        }
    }

    let complete = !scan.unreadable && all_gaps.is_empty() && collisions == 0;
    let coverage = Coverage {
        generated_at: now_seconds(),
        sessions: sessions.len() as u64,
        earliest_at,
        latest_at,
        complete,
        gap_reasons,
        unknown_timestamps,
        unknown_agents,
        metrics,
    };

    let trends = if all_time {
        let daily = daily
            .into_iter()
            .map(|(starts_at, accumulator)| TrendBucket {
                bucket: daily_label(starts_at),
                starts_at,
                totals: accumulator.finish(),
            })
            .collect();
        let weekly = weekly
            .into_iter()
            .map(|(starts_at, accumulator)| TrendBucket {
                bucket: iso_week_label(starts_at),
                starts_at,
                totals: accumulator.finish(),
            })
            .collect();

        Trends {
            timezone: "UTC".to_owned(),
            coverage_start: earliest_at,
            daily,
            weekly,
        }
    } else {
        Trends::default()
    };

    UsageSnapshotV1 {
        schema_version: SCHEMA_VERSION,
        scope,
        coverage,
        totals,
        by_model,
        by_agent,
        by_role: by_role
            .into_iter()
            .map(|(role, totals)| (role.to_owned(), totals.finish()))
            .collect(),
        by_purpose,
        tools,
        performance,
        context_estimates,
        trends,
    }
}

fn gap_coverage_keys(metric: GapMetric) -> &'static [&'static str] {
    match metric {
        GapMetric::Request => &["requests", "request_timing"],
        GapMetric::Tool => &["tools"],
        GapMetric::Context => &["context"],
        GapMetric::Usage => &["tokens", "charges"],
        GapMetric::All => &[
            "requests",
            "request_timing",
            "tokens",
            "charges",
            "tools",
            "context",
            "dates",
            "agents",
        ],
    }
}

fn duration_stats(values: &mut [u64]) -> DurationStats {
    if values.is_empty() {
        return DurationStats::default();
    }

    values.sort_unstable();

    DurationStats {
        p50_ms: percentile(values, 0.5),
        p95_ms: percentile(values, 0.95),
        samples: values.len() as u64,
    }
}

fn percentile(sorted: &[u64], fraction: f64) -> Option<f64> {
    if sorted.is_empty() {
        return None;
    }

    if sorted.len() == 1 {
        return Some(sorted[0] as f64);
    }

    let rank = fraction * (sorted.len() - 1) as f64;
    let lower = rank.floor() as usize;
    let upper = rank.ceil() as usize;

    if lower == upper {
        return Some(sorted[lower] as f64);
    }

    let weight = rank - lower as f64;

    Some(sorted[lower] as f64 + weight * (sorted[upper] as f64 - sorted[lower] as f64))
}

fn iso_week_start(timestamp: u64) -> u64 {
    let days = (timestamp / 86_400) as i64;
    let weekday_monday_zero = (days + 3).rem_euclid(7);
    let monday = days - weekday_monday_zero;

    (monday * 86_400) as u64
}

fn daily_label(starts_at: u64) -> String {
    let (year, month, day) = civil_from_days((starts_at / 86_400) as i64);

    format!("{year:04}-{month:02}-{day:02}")
}

fn iso_week_label(starts_at: u64) -> String {
    let monday = (starts_at / 86_400) as i64;
    let thursday = monday + 3;
    let (year, _, _) = civil_from_days(thursday);
    let january_first = days_from_civil(i64::from(year), 1, 1);
    let week = (thursday - january_first) / 7 + 1;

    format!("{year:04}-W{week:02}")
}

fn civil_from_days(days: i64) -> (i32, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    let year = year + i64::from(month <= 2);

    (year as i32, month as u32, day as u32)
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month = i64::from(month);
    let day = i64::from(day);
    let day_of_year = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;

    era * 146_097 + day_of_era - 719_468
}

fn now_seconds() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use dx_core::metrics::{MeasurementV1, UsageScope};
    use serde_json::json;

    use super::{daily_label, iso_week_label, iso_week_start, reduce};
    use crate::metrics::history::{HistoryScan, JournalToolEvent, OwnedMeasurement, ToolFact};
    use crate::usage::LedgerEntry;

    fn tool_event(
        call: &str,
        name: &str,
        parent: Option<&str>,
        fact: ToolFact,
    ) -> JournalToolEvent {
        JournalToolEvent {
            root_session: "session-a".to_owned(),
            agent: Some("root".to_owned()),
            timestamp: Some(1797206400),
            fact: match fact {
                ToolFact::Dispatch { .. } => ToolFact::Dispatch {
                    call_id: call.to_owned(),
                    name: name.to_owned(),
                    parent_call_id: parent.map(str::to_owned),
                },
                ToolFact::Result {
                    status, truncated, ..
                } => ToolFact::Result {
                    call_id: call.to_owned(),
                    name: name.to_owned(),
                    status,
                    parent_call_id: parent.map(str::to_owned),
                    truncated,
                },
            },
        }
    }

    #[test]
    fn metrics_export_utc_daily_and_iso_week_boundaries() {
        assert_eq!(daily_label(0), "1970-01-01");
        assert_eq!(daily_label(1797206400), "2026-12-14");
        assert_eq!(iso_week_start(1797206400), 1797206400);
        assert_eq!(iso_week_label(1797206400), "2026-W51");

        // 2027-01-01 belongs to ISO week 2026-W53, whose Monday is 2026-12-28.
        assert_eq!(iso_week_start(1798761600), 1798416000);
        assert_eq!(iso_week_label(1798416000), "2026-W53");
        assert_eq!(iso_week_label(iso_week_start(1798761600)), "2026-W53");

        // 2026-01-01 (Thursday) belongs to 2026-W01, starting Monday 2025-12-29.
        assert_eq!(iso_week_start(1767225600), 1766966400);
        assert_eq!(iso_week_label(1766966400), "2026-W01");
        assert_eq!(iso_week_label(iso_week_start(1767225600)), "2026-W01");

        assert_eq!(iso_week_start(1799020800), 1799020800);
        assert_eq!(iso_week_label(1799020800), "2027-W01");
    }

    #[test]
    fn metrics_export_tool_outcomes_and_measured_durations_stay_distinct() {
        let mut scan = HistoryScan::default();

        scan.root_sessions.insert("session-a".to_owned());
        scan.journal_tools.extend([
            tool_event(
                "call-ok",
                "read_file",
                None,
                ToolFact::Dispatch {
                    call_id: String::new(),
                    name: String::new(),
                    parent_call_id: None,
                },
            ),
            tool_event(
                "call-ok",
                "read_file",
                None,
                ToolFact::Result {
                    call_id: String::new(),
                    name: String::new(),
                    status: "ok".to_owned(),
                    parent_call_id: None,
                    truncated: false,
                },
            ),
            tool_event(
                "call-error",
                "bash",
                None,
                ToolFact::Dispatch {
                    call_id: String::new(),
                    name: String::new(),
                    parent_call_id: None,
                },
            ),
            tool_event(
                "call-error",
                "bash",
                None,
                ToolFact::Result {
                    call_id: String::new(),
                    name: String::new(),
                    status: "error".to_owned(),
                    parent_call_id: None,
                    truncated: false,
                },
            ),
            tool_event(
                "call-denied",
                "write_file",
                None,
                ToolFact::Result {
                    call_id: String::new(),
                    name: String::new(),
                    status: "denied".to_owned(),
                    parent_call_id: None,
                    truncated: false,
                },
            ),
            tool_event(
                "call-unresolved",
                "read_file",
                None,
                ToolFact::Dispatch {
                    call_id: String::new(),
                    name: String::new(),
                    parent_call_id: None,
                },
            ),
            tool_event(
                "call-nested",
                "read_file",
                Some("outer"),
                ToolFact::Dispatch {
                    call_id: String::new(),
                    name: String::new(),
                    parent_call_id: None,
                },
            ),
            tool_event(
                "call-nested",
                "read_file",
                Some("outer"),
                ToolFact::Result {
                    call_id: String::new(),
                    name: String::new(),
                    status: "indeterminate".to_owned(),
                    parent_call_id: None,
                    truncated: false,
                },
            ),
            tool_event(
                "call-not-executed",
                "spawn_agents",
                None,
                ToolFact::Result {
                    call_id: String::new(),
                    name: String::new(),
                    status: "not_executed".to_owned(),
                    parent_call_id: None,
                    truncated: false,
                },
            ),
            tool_event(
                "call-other",
                "ask_user_question",
                None,
                ToolFact::Result {
                    call_id: String::new(),
                    name: String::new(),
                    status: "input_required".to_owned(),
                    parent_call_id: None,
                    truncated: false,
                },
            ),
        ]);

        let measurement: MeasurementV1 = serde_json::from_value(json!({
            "schema_version": 1,
            "kind": "tool",
            "session_id": "session-a",
            "agent": "root",
            "timestamp": 1797206400,
            "outcome": "cancelled",
            "elapsed_ms": 12,
            "call_id": "call-nested",
            "parent_call_id": "outer",
            "name": "read_file",
            "dispatched": true,
            "arguments_bytes": 3,
            "result_bytes": 7,
            "truncated": false
        }))
        .expect("tool measurement");

        scan.measurements.push(OwnedMeasurement {
            root_session: "session-a".to_owned(),
            measurement: measurement.clone(),
        });
        // A duplicate sidecar copy must not create a second tool call.
        scan.measurements.push(OwnedMeasurement {
            root_session: "session-a".to_owned(),
            measurement,
        });

        let snapshot = reduce(&scan, UsageScope::AllTime);
        let tool = |name: &str| {
            snapshot
                .tools
                .iter()
                .find(|row| row.name == name)
                .unwrap_or_else(|| panic!("missing tool {name}"))
        };

        let read_file = tool("read_file");

        assert_eq!(read_file.direct, 2);
        assert_eq!(read_file.nested, 1);
        assert_eq!(read_file.blocked, 0);
        assert_eq!(read_file.ok, 1);
        assert_eq!(read_file.cancelled, 1);
        assert_eq!(read_file.unresolved, 1);
        assert_eq!(read_file.duration.samples, 1);
        assert_eq!(read_file.duration.p50_ms, Some(12.0));
        assert_eq!(read_file.argument_bytes.value(), Some(3));
        assert_eq!(read_file.argument_bytes.eligible(), 3);

        let bash = tool("bash");
        assert_eq!(bash.direct, 1);
        assert_eq!(bash.error, 1);
        assert_eq!(bash.duration.samples, 0);

        let write_file = tool("write_file");
        assert_eq!(write_file.blocked, 1);
        assert_eq!(write_file.denied, 1);

        let spawn_agents = tool("spawn_agents");
        assert_eq!(spawn_agents.blocked, 1);
        assert_eq!(spawn_agents.not_executed, 1);

        let ask = tool("ask_user_question");
        assert_eq!(ask.blocked, 1);
        assert_eq!(ask.other, 1);

        let total_observations: u64 = snapshot
            .tools
            .iter()
            .map(|row| row.direct + row.nested + row.blocked)
            .sum();
        let total_outcomes: u64 = snapshot
            .tools
            .iter()
            .map(|row| {
                row.ok
                    + row.error
                    + row.cancelled
                    + row.denied
                    + row.unresolved
                    + row.not_executed
                    + row.other
            })
            .sum();

        assert_eq!(total_observations, 7);
        assert_eq!(total_outcomes, total_observations);
        assert_eq!(snapshot.performance.tool_duration.samples, 1);
        assert_eq!(snapshot.performance.tool_duration.p50_ms, Some(12.0));
    }

    #[test]
    fn metrics_export_request_failures_generations_and_speeds_use_valid_samples() {
        let mut scan = HistoryScan::default();

        scan.root_sessions.insert("session-a".to_owned());

        let measurement = |request_id: &str,
                           attempts: u32,
                           outcome: &str,
                           timings: [Option<u64>; 3],
                           output: Option<u64>,
                           generation: Option<&str>| {
            let [elapsed_ms, first_delta_ms, generation_ms] = timings;
            let mut value = json!({
                "schema_version": 1,
                "kind": "request",
                "session_id": "session-a",
                "root_session_id": "session-a",
                "agent": "root",
                "timestamp": 1797206400,
                "outcome": outcome,
                "request_id": request_id,
                "attempts": attempts,
                "model": "vendor/model",
                "purpose": "turn"
            });

            if let Some(elapsed_ms) = elapsed_ms {
                value["elapsed_ms"] = json!(elapsed_ms);
            }

            if let Some(first_delta_ms) = first_delta_ms {
                value["first_delta_ms"] = json!(first_delta_ms);
            }

            if let Some(generation_ms) = generation_ms {
                value["generation_ms"] = json!(generation_ms);
            }

            if let Some(output) = output {
                value["output_tokens"] = json!(output);
                value["input_tokens"] = json!(100);
            }

            if let Some(generation) = generation {
                value["generation_id"] = json!(generation);
            }

            MeasurementV1::Request(serde_json::from_value(value).expect("request measurement"))
        };

        scan.measurements.extend([
            OwnedMeasurement {
                root_session: "session-a".to_owned(),
                measurement: measurement(
                    "r-ok",
                    2,
                    "ok",
                    [Some(100), Some(10), Some(80)],
                    Some(20),
                    Some("gen-a"),
                ),
            },
            OwnedMeasurement {
                root_session: "session-a".to_owned(),
                measurement: measurement(
                    "r-error",
                    1,
                    "error",
                    [Some(50), None, None],
                    None,
                    Some("gen-b"),
                ),
            },
            OwnedMeasurement {
                root_session: "session-a".to_owned(),
                measurement: measurement(
                    "r-unresolved",
                    1,
                    "unresolved",
                    [None, None, None],
                    None,
                    Some("gen-c"),
                ),
            },
        ]);

        let snapshot = reduce(&scan, UsageScope::AllTime);

        assert_eq!(snapshot.totals.logical_requests, 3);
        assert_eq!(snapshot.totals.physical_attempts.value(), Some(4));
        assert_eq!(snapshot.totals.retries.value(), Some(1));
        assert_eq!(snapshot.totals.failures.value(), Some(1));
        assert_eq!(snapshot.totals.failures.known(), 2);
        assert_eq!(snapshot.performance.terminal_requests, 2);
        assert_eq!(snapshot.performance.failure_rate, Some(0.5));
        assert_eq!(snapshot.performance.output_speed_samples, 1);
        assert_eq!(snapshot.performance.output_tokens_per_second, Some(250.0));
        assert_eq!(snapshot.performance.request_duration.samples, 2);
        assert_eq!(snapshot.performance.request_duration.p50_ms, Some(75.0));
        assert_eq!(snapshot.performance.time_to_first_delta.samples, 1);
        assert_eq!(snapshot.coverage.metrics["requests"].known, 3);
        assert_eq!(snapshot.coverage.metrics["tokens"].known, 1);
        assert_eq!(snapshot.coverage.metrics["charges"].known, 0);
        assert_eq!(snapshot.totals.charges.reported_usd.value(), None);
        assert_eq!(snapshot.totals.charges.unavailable.value(), None);
        assert_eq!(snapshot.totals.charges.unavailable.eligible(), 3);
        assert_eq!(snapshot.context_estimates.covered_requests, 0);
        assert_eq!(snapshot.context_estimates.eligible_requests, 3);
    }
    #[test]
    fn ledger_cache_totals_reach_usage_snapshot() {
        let mut scan = HistoryScan::default();

        scan.root_sessions.insert("session-a".to_owned());
        scan.ledger.extend([
            LedgerEntry {
                v: 1,
                session_id: "session-a".to_owned(),
                request_id: "r1".to_owned(),
                generation_id: Some("gen-1".to_owned()),
                model: "vendor/model".to_owned(),
                agent: "root".to_owned(),
                kind: "turn".to_owned(),
                input_tokens: Some(120),
                output_tokens: Some(30),
                cache_read_tokens: Some(64),
                cache_write_tokens: Some(16),
                cost_usd: None,
                charge_source: None,
                recorded_at: 0,
            },
            LedgerEntry {
                v: 1,
                session_id: "session-a".to_owned(),
                request_id: "r2".to_owned(),
                generation_id: Some("gen-2".to_owned()),
                model: "vendor/model".to_owned(),
                agent: "root".to_owned(),
                kind: "turn".to_owned(),
                input_tokens: Some(40),
                output_tokens: Some(10),
                cache_read_tokens: None,
                cache_write_tokens: None,
                cost_usd: None,
                charge_source: None,
                recorded_at: 0,
            },
        ]);

        let snapshot = reduce(&scan, UsageScope::AllTime);

        assert_eq!(snapshot.totals.cache_read_tokens.value(), Some(64));
        assert!(snapshot.totals.cache_read_tokens.is_partial());
        assert_eq!(snapshot.totals.cache_read_tokens.known(), 1);
        assert_eq!(snapshot.totals.cache_read_tokens.eligible(), 2);
        assert_eq!(snapshot.totals.cache_write_tokens.value(), Some(16));
        assert!(snapshot.totals.cache_write_tokens.is_partial());
        assert_eq!(snapshot.totals.input_tokens.value(), Some(160));
    }
}
