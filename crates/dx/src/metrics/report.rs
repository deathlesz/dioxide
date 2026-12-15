//! Local saved HTML report backend for the usage panel.
//!
//! This module is independent of the driver, provider invocation, and TUI. It
//! owns the bounded prompt projection, the strict declarative layout contract,
//! local rendering, and owner-only atomic publication.
//!
//! # Backend API for the driver and TUI wiring
//!
//! 1. Freeze a [`UsageSnapshotV1`] for the selected scope.
//! 2. Call [`build_report_prompt`]. Send the returned [`ReportPrompt::system`]
//!    and [`ReportPrompt::messages`] as a separate, tool-free request with no
//!    conversation, no session correlation id, and `REPORT_MAX_OUTPUT_TOKENS`.
//!    Tell the user that aggregate snapshot data goes to the active model and
//!    may incur usage. Account for the request as [`Purpose::Report`] after
//!    freezing the snapshot; never retry automatically or fall back to another
//!    model. The prompt carries no conversation, local paths, account details,
//!    call IDs, or quota payloads.
//! 3. Parse only one JSON object with [`ReportLayoutV1::parse`], render it
//!    locally with [`render_report`], and save it with [`publish_report`].
//!    Check cancellation before publication; an invalid layout never creates a
//!    file. Show the returned path and never launch a browser.
//!
//! The prompt projection contains only safe aggregate numbers, fixed labels,
//! and opaque pseudonyms: no snapshot strings leave the process. The renderer
//! escapes every snapshot string, emits local CSS and inert charts, requires
//! restrictive CSP, and takes every displayed value from the frozen snapshot.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::fs::{File, Permissions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use dx_core::message::Message;
use dx_core::metrics::{
    CONTEXT_METHOD_SERIALIZED_UTF8_BYTES_V1, ChargesBySource, ContextBucket, Purpose,
    SCHEMA_VERSION, TrendBucket, UsageScope, UsageSnapshotV1, UsageTotalsV1,
};
use dx_core::usage::{Decimal, Total};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::state::StatePaths;

/// Schema version for [`ReportLayoutV1`].
pub(crate) const REPORT_LAYOUT_SCHEMA_VERSION: u32 = 1;

/// Maximum accepted byte size of a model-provided report layout response.
pub(crate) const MAX_REPORT_LAYOUT_BYTES: usize = 8 * 1024;

/// Maximum total byte size of the bounded report-layout prompt.
pub(crate) const MAX_REPORT_PROMPT_BYTES: usize = 24 * 1024;

/// Output token cap the caller should use for the report-layout request.
pub(crate) const REPORT_MAX_OUTPUT_TOKENS: u32 = 1_536;

/// Directory under the dx state root that holds saved report files.
pub(crate) const REPORTS_DIRECTORY: &str = "reports";

const MAX_LAYOUT_SECTIONS: usize = 11;
const MAX_PROMPT_MODELS: usize = 4;
const MAX_PROMPT_AGENTS: usize = 4;
const MAX_PROMPT_PURPOSES: usize = 6;
const MAX_PROMPT_TOOLS: usize = 8;
const MAX_PROMPT_SHARES: usize = 8;
const MAX_PROMPT_DAILY: usize = 7;
const MAX_PROMPT_WEEKLY: usize = 4;
const MAX_REPORT_NAME_ATTEMPTS: usize = 8;

/// A report backend failure.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ReportError {
    #[error("unsupported snapshot schema version {0}")]
    UnsupportedSnapshotVersion(u32),

    #[error("unsupported report layout schema version {0}")]
    UnsupportedLayoutVersion(u32),

    #[error("report prompt is {bytes} bytes, exceeding the {limit}-byte limit")]
    PromptTooLarge { bytes: usize, limit: usize },

    #[error("report layout response is {bytes} bytes, exceeding the {limit}-byte limit")]
    LayoutTooLarge { bytes: usize, limit: usize },

    #[error("invalid report layout JSON: {0}")]
    InvalidLayoutJson(String),

    #[error("invalid report layout: {0}")]
    InvalidLayout(String),

    #[error("report publication was cancelled")]
    Cancelled,

    #[error("cannot create the reports directory: {0}")]
    ReportsDirectory(#[source] std::io::Error),

    #[error("cannot create the report file: {0}")]
    CreateFile(#[source] std::io::Error),

    #[error("cannot write the report: {0}")]
    Write(#[source] std::io::Error),

    #[error("cannot publish the report: {0}")]
    Publish(#[source] std::io::Error),

    #[error("cannot sync the reports directory: {0}")]
    SyncDirectory(#[source] std::io::Error),

    #[error("could not choose a unique report file name")]
    NameExhausted,
}

/// Fixed presentation palette selected by the model-provided layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReportPalette {
    Ink,
    Ocean,
    Forest,
    Clay,
    Mono,
}

/// Allowed report section identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReportSectionId {
    Summary,
    Coverage,
    Totals,
    Charges,
    Models,
    Agents,
    Purposes,
    Tools,
    Performance,
    Context,
    Trends,
}

impl ReportSectionId {
    fn key(self) -> &'static str {
        match self {
            Self::Summary => "summary",
            Self::Coverage => "coverage",
            Self::Totals => "totals",
            Self::Charges => "charges",
            Self::Models => "models",
            Self::Agents => "agents",
            Self::Purposes => "purposes",
            Self::Tools => "tools",
            Self::Performance => "performance",
            Self::Context => "context",
            Self::Trends => "trends",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Summary => "Summary",
            Self::Coverage => "Coverage",
            Self::Totals => "Totals",
            Self::Charges => "Charges",
            Self::Models => "Models",
            Self::Agents => "Agents",
            Self::Purposes => "Purposes",
            Self::Tools => "Tools",
            Self::Performance => "Performance",
            Self::Context => "Context estimate",
            Self::Trends => "Trends",
        }
    }
}

/// Inert chart shape allowed for a report section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReportChartKind {
    Table,
    Bar,
    Line,
}

/// Declarative grouping selected for a report section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ReportGrouping {
    None,
    Source,
    Model,
    Route,
    Agent,
    Purpose,
    Tool,
    Bucket,
    Day,
    Week,
}

/// One validated section of a report layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReportSection {
    pub(crate) id: ReportSectionId,
    pub(crate) chart: ReportChartKind,
    pub(crate) grouping: ReportGrouping,
}

/// The bounded declarative report layout selected by the model.
///
/// The layout chooses allowed section IDs, their order, inert chart kinds,
/// grouping, and a fixed palette. It cannot carry labels, HTML, CSS, URLs, or
/// numbers; every displayed value is bound locally from the frozen snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ReportLayoutV1 {
    pub(crate) schema_version: u32,
    pub(crate) palette: ReportPalette,
    pub(crate) sections: Vec<ReportSection>,
}

impl ReportLayoutV1 {
    /// Parse and strictly validate one model-provided JSON layout object.
    ///
    /// Raw bytes above [`MAX_REPORT_LAYOUT_BYTES`] are rejected before JSON
    /// parsing. Unknown fields, wrong value types, duplicate sections, invalid
    /// chart/grouping combinations, and layouts without summary or coverage
    /// are rejected without touching the filesystem.
    pub(crate) fn parse(response: &str) -> Result<Self, ReportError> {
        if response.len() > MAX_REPORT_LAYOUT_BYTES {
            return Err(ReportError::LayoutTooLarge {
                bytes: response.len(),
                limit: MAX_REPORT_LAYOUT_BYTES,
            });
        }

        let layout: Self = serde_json::from_str(response)
            .map_err(|error| ReportError::InvalidLayoutJson(error.to_string()))?;

        layout.validate()?;

        Ok(layout)
    }

    /// Validate a layout constructed by any caller.
    pub(crate) fn validate(&self) -> Result<(), ReportError> {
        if self.schema_version != REPORT_LAYOUT_SCHEMA_VERSION {
            return Err(ReportError::UnsupportedLayoutVersion(self.schema_version));
        }

        if self.sections.len() > MAX_LAYOUT_SECTIONS {
            return Err(ReportError::InvalidLayout(format!(
                "at most {MAX_LAYOUT_SECTIONS} sections are allowed"
            )));
        }

        let mut seen = BTreeSet::new();

        for section in &self.sections {
            if !seen.insert(section.id) {
                return Err(ReportError::InvalidLayout(format!(
                    "section `{}` is repeated",
                    section.id.key()
                )));
            }

            if !chart_allowed(section.id, section.chart) {
                return Err(ReportError::InvalidLayout(format!(
                    "chart is not allowed for section `{}`",
                    section.id.key()
                )));
            }

            if !grouping_allowed(section.id, section.grouping) {
                return Err(ReportError::InvalidLayout(format!(
                    "grouping is not allowed for section `{}`",
                    section.id.key()
                )));
            }
        }

        if !seen.contains(&ReportSectionId::Summary) {
            return Err(ReportError::InvalidLayout(
                "the summary section is required".to_owned(),
            ));
        }

        if !seen.contains(&ReportSectionId::Coverage) {
            return Err(ReportError::InvalidLayout(
                "the coverage section is required".to_owned(),
            ));
        }

        Ok(())
    }
}

fn chart_allowed(section: ReportSectionId, chart: ReportChartKind) -> bool {
    matches!(
        (section, chart),
        (
            ReportSectionId::Summary
                | ReportSectionId::Coverage
                | ReportSectionId::Totals
                | ReportSectionId::Charges
                | ReportSectionId::Performance,
            ReportChartKind::Table
        ) | (
            ReportSectionId::Models
                | ReportSectionId::Agents
                | ReportSectionId::Purposes
                | ReportSectionId::Tools
                | ReportSectionId::Context,
            ReportChartKind::Table | ReportChartKind::Bar
        ) | (
            ReportSectionId::Trends,
            ReportChartKind::Table | ReportChartKind::Bar | ReportChartKind::Line
        )
    )
}

fn grouping_allowed(section: ReportSectionId, grouping: ReportGrouping) -> bool {
    matches!(
        (section, grouping),
        (
            ReportSectionId::Summary
                | ReportSectionId::Coverage
                | ReportSectionId::Totals
                | ReportSectionId::Performance,
            ReportGrouping::None
        ) | (ReportSectionId::Charges, ReportGrouping::Source)
            | (
                ReportSectionId::Models,
                ReportGrouping::Model | ReportGrouping::Route
            )
            | (ReportSectionId::Agents, ReportGrouping::Agent)
            | (ReportSectionId::Purposes, ReportGrouping::Purpose)
            | (ReportSectionId::Tools, ReportGrouping::Tool)
            | (ReportSectionId::Context, ReportGrouping::Bucket)
            | (
                ReportSectionId::Trends,
                ReportGrouping::Day | ReportGrouping::Week
            )
    )
}

const REPORT_SYSTEM_PROMPT: &str = "\
You design the presentation of a local usage report for dx. You choose only section ids, section order, inert chart types, grouping, and palette. The local renderer binds every value from one frozen snapshot; you must never provide numbers, labels, HTML, CSS, URLs, scripts, or extra fields.

Respond with exactly one JSON object and no Markdown fences or prose. Do not use tools. The object must contain only schema_version, palette, and sections:
{\"schema_version\":1,\"palette\":\"ink\",\"sections\":[{\"id\":\"summary\",\"chart\":\"table\",\"grouping\":\"none\"},{\"id\":\"coverage\",\"chart\":\"table\",\"grouping\":\"none\"}]}

Allowed palettes: ink, ocean, forest, clay, mono.
Allowed sections (at most 11 total, no duplicates; summary and coverage are required):
- summary: chart table; grouping none
- coverage: chart table; grouping none
- totals: chart table; grouping none
- charges: chart table; grouping source
- models: chart table or bar; grouping model or route
- agents: chart table or bar; grouping agent
- purposes: chart table or bar; grouping purpose
- tools: chart table or bar; grouping tool
- performance: chart table; grouping none
- context: chart table or bar; grouping bucket
- trends: chart table, bar, or line; grouping day or week

No other fields are allowed. The snapshot facts below contain only safe aggregate numbers, fixed labels, and opaque pseudonyms.";

/// A bounded, private prompt for one tool-free report-layout request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReportPrompt {
    pub(crate) system: String,
    pub(crate) user: String,
}

impl ReportPrompt {
    /// The single user message for the separate report-layout request.
    ///
    /// The caller must keep `tools` empty and must not attach conversation
    /// history or a session correlation id to this request.
    pub(crate) fn messages(&self) -> Arc<Vec<Message>> {
        Arc::new(vec![Message::user_text(self.user.clone())])
    }
}

/// Build a bounded, tool-free prompt from a frozen snapshot.
///
/// Every snapshot string (session id, model, route, agent, tool, coverage key,
/// context method, timezone, trend bucket) is replaced by a fixed label or an
/// opaque pseudonym. Only aggregate numbers, fixed labels, and pseudonyms are
/// emitted, row lists are capped, timestamps are omitted, and the total prompt
/// is bounded by [`MAX_REPORT_PROMPT_BYTES`].
pub(crate) fn build_report_prompt(snapshot: &UsageSnapshotV1) -> Result<ReportPrompt, ReportError> {
    if snapshot.schema_version != SCHEMA_VERSION {
        return Err(ReportError::UnsupportedSnapshotVersion(
            snapshot.schema_version,
        ));
    }

    let mut user = String::new();

    user.push_str(
        "Frozen snapshot facts (v1; aggregate numbers, fixed labels, and opaque pseudonyms only):\n",
    );
    append_snapshot_facts(&mut user, snapshot);

    let bytes = REPORT_SYSTEM_PROMPT.len() + user.len();

    if bytes > MAX_REPORT_PROMPT_BYTES {
        return Err(ReportError::PromptTooLarge {
            bytes,
            limit: MAX_REPORT_PROMPT_BYTES,
        });
    }

    Ok(ReportPrompt {
        system: REPORT_SYSTEM_PROMPT.to_owned(),
        user,
    })
}

const PROMPT_COVERAGE_METRICS: [&str; 8] = [
    "requests",
    "request_timing",
    "tokens",
    "charges",
    "tools",
    "context",
    "dates",
    "agents",
];

fn append_snapshot_facts(out: &mut String, snapshot: &UsageSnapshotV1) {
    let scope = match snapshot.scope {
        UsageScope::Session { .. } => "session",
        UsageScope::AllTime => "all_time",
    };

    writeln!(out, "scope={scope}").expect("writing to a String cannot fail");

    let coverage = &snapshot.coverage;

    writeln!(
        out,
        "coverage: complete={} sessions={} earliest_known={} latest_known={} unknown_timestamps={} unknown_agents={}",
        coverage.complete,
        coverage.sessions,
        coverage.earliest_at.is_some(),
        coverage.latest_at.is_some(),
        coverage.unknown_timestamps,
        coverage.unknown_agents,
    )
    .expect("writing to a String cannot fail");

    let mut matched_metrics = 0_usize;

    for name in PROMPT_COVERAGE_METRICS {
        if let Some(metric) = coverage.metrics.get(name) {
            matched_metrics += 1;

            writeln!(
                out,
                "  metric={name} known={} eligible={} gaps={}",
                metric.known, metric.eligible, metric.gaps,
            )
            .expect("writing to a String cannot fail");
        }
    }

    let other_metrics = coverage.metrics.len().saturating_sub(matched_metrics);

    writeln!(out, "  other_metrics={other_metrics}").expect("writing to a String cannot fail");

    let totals = &snapshot.totals;

    write!(out, "totals: logical_requests={}", totals.logical_requests)
        .expect("writing to a String cannot fail");
    append_u64_total(out, "physical_attempts", &totals.physical_attempts);
    append_u64_total(out, "retries", &totals.retries);
    append_u64_total(out, "failures", &totals.failures);
    append_u64_total(out, "billable_generations", &totals.billable_generations);
    append_u64_total(out, "input_tokens", &totals.input_tokens);
    append_u64_total(out, "output_tokens", &totals.output_tokens);
    append_u64_total(out, "cache_read_tokens", &totals.cache_read_tokens);
    append_u64_total(out, "cache_write_tokens", &totals.cache_write_tokens);
    append_u64_total(out, "reasoning_tokens", &totals.reasoning_tokens);
    writeln!(out).expect("writing to a String cannot fail");

    append_charges_fact(out, "charges", &totals.charges);

    let model_shown = snapshot.by_model.len().min(MAX_PROMPT_MODELS);
    let model_omitted = snapshot.by_model.len().saturating_sub(model_shown);

    writeln!(
        out,
        "models: total={} shown={model_shown} omitted={model_omitted}",
        snapshot.by_model.len(),
    )
    .expect("writing to a String cannot fail");

    for (index, row) in snapshot.by_model.iter().take(MAX_PROMPT_MODELS).enumerate() {
        write!(
            out,
            "  model-{} route={}",
            index + 1,
            if row.route.is_some() {
                "present"
            } else {
                "none"
            },
        )
        .expect("writing to a String cannot fail");
        append_breakdown_prompt(out, &row.totals);
        writeln!(out).expect("writing to a String cannot fail");
    }

    let agent_shown = snapshot.by_agent.len().min(MAX_PROMPT_AGENTS);
    let agent_omitted = snapshot.by_agent.len().saturating_sub(agent_shown);

    writeln!(
        out,
        "agents: total={} shown={agent_shown} omitted={agent_omitted}",
        snapshot.by_agent.len(),
    )
    .expect("writing to a String cannot fail");

    for (index, row) in snapshot.by_agent.iter().take(MAX_PROMPT_AGENTS).enumerate() {
        if row.agent.is_some() {
            write!(out, "  agent-{}", index + 1).expect("writing to a String cannot fail");
        } else {
            out.push_str("  agent=unknown");
        }

        append_breakdown_prompt(out, &row.totals);
        writeln!(out).expect("writing to a String cannot fail");
    }

    let purpose_shown = snapshot.by_purpose.len().min(MAX_PROMPT_PURPOSES);
    let purpose_omitted = snapshot.by_purpose.len().saturating_sub(purpose_shown);

    writeln!(
        out,
        "purposes: total={} shown={purpose_shown} omitted={purpose_omitted}",
        snapshot.by_purpose.len(),
    )
    .expect("writing to a String cannot fail");

    for row in snapshot.by_purpose.iter().take(MAX_PROMPT_PURPOSES) {
        write!(out, "  purpose={}", row.purpose.as_str()).expect("writing to a String cannot fail");
        append_breakdown_prompt(out, &row.totals);
        writeln!(out).expect("writing to a String cannot fail");
    }

    let tool_shown = snapshot.tools.len().min(MAX_PROMPT_TOOLS);
    let tool_omitted = snapshot.tools.len().saturating_sub(tool_shown);

    writeln!(
        out,
        "tools: total={} shown={tool_shown} omitted={tool_omitted}",
        snapshot.tools.len(),
    )
    .expect("writing to a String cannot fail");

    for (index, tool) in snapshot.tools.iter().take(MAX_PROMPT_TOOLS).enumerate() {
        write!(
            out,
            "  tool-{} direct={} nested={} blocked={} ok={} error={} cancelled={} denied={} unresolved={} not_executed={} other={} duration_p50_ms={} duration_p95_ms={} duration_samples={}",
            index + 1,
            tool.direct,
            tool.nested,
            tool.blocked,
            tool.ok,
            tool.error,
            tool.cancelled,
            tool.denied,
            tool.unresolved,
            tool.not_executed,
            tool.other,
            prompt_optional_f64(tool.duration.p50_ms),
            prompt_optional_f64(tool.duration.p95_ms),
            tool.duration.samples,
        )
        .expect("writing to a String cannot fail");
        append_u64_total(out, "argument_bytes", &tool.argument_bytes);
        append_u64_total(out, "result_bytes", &tool.result_bytes);
        write!(out, " truncated_results={}", tool.truncated_results)
            .expect("writing to a String cannot fail");
        writeln!(out).expect("writing to a String cannot fail");
    }

    let performance = &snapshot.performance;

    writeln!(
        out,
        "performance: request_p50_ms={} request_p95_ms={} request_samples={} tool_p50_ms={} tool_p95_ms={} tool_samples={} first_delta_p50_ms={} first_delta_p95_ms={} first_delta_samples={} output_tokens_per_second={} output_speed_samples={} failure_rate={} terminal_requests={} cache_read_fraction={} cache_samples={}",
        prompt_optional_f64(performance.request_duration.p50_ms),
        prompt_optional_f64(performance.request_duration.p95_ms),
        performance.request_duration.samples,
        prompt_optional_f64(performance.tool_duration.p50_ms),
        prompt_optional_f64(performance.tool_duration.p95_ms),
        performance.tool_duration.samples,
        prompt_optional_f64(performance.time_to_first_delta.p50_ms),
        prompt_optional_f64(performance.time_to_first_delta.p95_ms),
        performance.time_to_first_delta.samples,
        prompt_optional_f64(performance.output_tokens_per_second),
        performance.output_speed_samples,
        prompt_optional_f64(performance.failure_rate),
        performance.terminal_requests,
        prompt_optional_f64(performance.cache_read_fraction),
        performance.cache_samples,
    )
    .expect("writing to a String cannot fail");

    let context = &snapshot.context_estimates;
    let method = if context.method == CONTEXT_METHOD_SERIALIZED_UTF8_BYTES_V1 {
        "serialized_utf8_bytes_v1"
    } else {
        "other"
    };
    let share_shown = context.shares.len().min(MAX_PROMPT_SHARES);
    let share_omitted = context.shares.len().saturating_sub(share_shown);

    writeln!(
        out,
        "context: method={method} version={} covered_requests={} eligible_requests={} shares_total={} shares_shown={share_shown} shares_omitted={share_omitted}",
        context.version,
        context.covered_requests,
        context.eligible_requests,
        context.shares.len(),
    )
    .expect("writing to a String cannot fail");

    for share in context.shares.iter().take(MAX_PROMPT_SHARES) {
        writeln!(
            out,
            "  bucket={} bytes={} percent={}",
            share.bucket.as_str(),
            share.bytes,
            prompt_optional_f64(share.percent),
        )
        .expect("writing to a String cannot fail");
    }

    let trends = &snapshot.trends;
    let timezone = if trends.timezone == "UTC" {
        "utc"
    } else {
        "other"
    };
    let daily_shown = trends.daily.len().min(MAX_PROMPT_DAILY);
    let daily_omitted = trends.daily.len().saturating_sub(daily_shown);
    let weekly_shown = trends.weekly.len().min(MAX_PROMPT_WEEKLY);
    let weekly_omitted = trends.weekly.len().saturating_sub(weekly_shown);

    writeln!(
        out,
        "trends: timezone={timezone} coverage_start_known={} daily_total={} daily_shown={daily_shown} daily_omitted={daily_omitted} weekly_total={} weekly_shown={weekly_shown} weekly_omitted={weekly_omitted}",
        trends.coverage_start.is_some(),
        trends.daily.len(),
        trends.weekly.len(),
    )
    .expect("writing to a String cannot fail");

    append_trend_prompt(out, "day", &trends.daily, MAX_PROMPT_DAILY);
    append_trend_prompt(out, "week", &trends.weekly, MAX_PROMPT_WEEKLY);
}

fn append_trend_prompt(out: &mut String, prefix: &str, buckets: &[TrendBucket], cap: usize) {
    for (index, bucket) in buckets.iter().take(cap).enumerate() {
        write!(out, "  {prefix}-{}", index + 1).expect("writing to a String cannot fail");
        append_breakdown_prompt(out, &bucket.totals);
        writeln!(out).expect("writing to a String cannot fail");
    }
}

fn append_breakdown_prompt(out: &mut String, totals: &UsageTotalsV1) {
    write!(out, " requests={}", totals.logical_requests).expect("writing to a String cannot fail");
    append_u64_total(out, "attempts", &totals.physical_attempts);
    append_u64_total(out, "retries", &totals.retries);
    append_u64_total(out, "failures", &totals.failures);
    append_u64_total(out, "generations", &totals.billable_generations);
    append_u64_total(out, "input_tokens", &totals.input_tokens);
    append_u64_total(out, "output_tokens", &totals.output_tokens);
    append_u64_total(out, "cache_read_tokens", &totals.cache_read_tokens);
    append_u64_total(out, "cache_write_tokens", &totals.cache_write_tokens);
    append_u64_total(out, "reasoning_tokens", &totals.reasoning_tokens);
    append_decimal_total(out, "reported_usd", &totals.charges.reported_usd);
    append_decimal_total(out, "go_allowance", &totals.charges.go_allowance);
    append_decimal_total(
        out,
        "go_list_cost_fallback",
        &totals.charges.go_list_cost_fallback,
    );
    append_decimal_total(out, "legacy_unknown", &totals.charges.legacy_unknown);
    append_decimal_total(out, "unavailable", &totals.charges.unavailable);
}

fn append_charges_fact(out: &mut String, prefix: &str, charges: &ChargesBySource) {
    write!(out, "{prefix}:").expect("writing to a String cannot fail");

    for (name, total) in [
        ("reported_usd", &charges.reported_usd),
        ("go_allowance", &charges.go_allowance),
        ("go_list_cost_fallback", &charges.go_list_cost_fallback),
        ("legacy_unknown", &charges.legacy_unknown),
        ("unavailable", &charges.unavailable),
    ] {
        append_decimal_total(out, name, total);
    }

    writeln!(out).expect("writing to a String cannot fail");
}

fn append_u64_total(out: &mut String, name: &str, total: &Total<u64>) {
    let value = total
        .value()
        .map_or_else(|| "none".to_owned(), |value| value.to_string());

    write!(
        out,
        " {name}={value}[{}/{}]",
        total.known(),
        total.eligible()
    )
    .expect("writing to a String cannot fail");
}

fn append_decimal_total(out: &mut String, name: &str, total: &Total<Decimal>) {
    let value = total
        .value()
        .map_or_else(|| "none".to_owned(), |value| value.render());

    write!(
        out,
        " {name}={value}[{}/{}]",
        total.known(),
        total.eligible()
    )
    .expect("writing to a String cannot fail");
}

fn prompt_optional_f64(value: Option<f64>) -> String {
    match value {
        Some(value) if value.is_finite() => {
            if value == 0.0 || (1.0e-6..1.0e12).contains(&value.abs()) {
                value.to_string()
            } else {
                format!("{value:e}")
            }
        }
        _ => "none".to_owned(),
    }
}

/// Render a validated layout locally from one frozen snapshot.
///
/// All displayed values come from `snapshot`; `layout` only chooses section
/// order, inert charts, grouping, and a fixed palette. Every snapshot string is
/// HTML-escaped, the document has a restrictive CSP, and no scripts, remote
/// assets, or arbitrary model markup are emitted.
pub(crate) fn render_report(
    snapshot: &UsageSnapshotV1,
    layout: &ReportLayoutV1,
) -> Result<String, ReportError> {
    if snapshot.schema_version != SCHEMA_VERSION {
        return Err(ReportError::UnsupportedSnapshotVersion(
            snapshot.schema_version,
        ));
    }

    layout.validate()?;

    let mut html = String::with_capacity(16 * 1024);

    push_document_start(&mut html, snapshot, layout.palette);
    push_header(&mut html, snapshot);

    for section in &layout.sections {
        push_section(&mut html, snapshot, *section);
    }

    html.push_str("<footer>\nGenerated locally from one frozen UsageSnapshotV1. Values are read-only and were not recomputed in the browser.\n</footer>\n</main>\n</body>\n</html>\n");

    Ok(html)
}

const REPORT_CSS_BODY: &str = "\
* { box-sizing: border-box; }
body { margin: 0; background: var(--bg); color: var(--ink); font: 14px/1.5 ui-sans-serif, system-ui, -apple-system, \"Segoe UI\", sans-serif; }
main { max-width: 1120px; margin: 0 auto; padding: 24px; }
header { margin-bottom: 24px; }
h1 { margin: 0 0 8px; font-size: 24px; }
h2 { margin: 0 0 12px; font-size: 18px; }
h3 { margin: 16px 0 8px; font-size: 14px; color: var(--muted); }
section { background: var(--panel); border: 1px solid var(--line); border-radius: 10px; padding: 18px; margin: 0 0 18px; }
.meta, .notice { color: var(--muted); }
.cards { display: grid; grid-template-columns: repeat(auto-fit, minmax(150px, 1fr)); gap: 10px; margin-bottom: 16px; }
.card { border: 1px solid var(--line); border-radius: 8px; padding: 10px 12px; }
.card span { display: block; color: var(--muted); font-size: 12px; }
.card strong { display: block; margin-top: 4px; font-size: 16px; font-variant-numeric: tabular-nums; }
.scroll { overflow-x: auto; }
table { width: 100%; border-collapse: collapse; font-variant-numeric: tabular-nums; }
th, td { padding: 6px 8px; border-bottom: 1px solid var(--line); text-align: left; vertical-align: top; }
th { font-size: 12px; color: var(--muted); font-weight: 600; }
td.num, th.num { text-align: right; white-space: nowrap; }
tr:last-child th, tr:last-child td { border-bottom: 0; }
code { font: 12px/1.4 ui-monospace, SFMono-Regular, Menlo, Consolas, monospace; }
.chart { margin-top: 12px; }
.bar-row { display: grid; grid-template-columns: minmax(120px, 220px) 1fr auto; gap: 10px; align-items: center; margin: 6px 0; }
.bar-label { overflow-wrap: anywhere; }
.bar-track { height: 10px; background: var(--bg); border: 1px solid var(--line); border-radius: 999px; overflow: hidden; }
.bar-fill { height: 100%; background: var(--accent); }
.bar-value { min-width: 48px; text-align: right; font-variant-numeric: tabular-nums; }
.line-chart { width: 100%; height: 120px; color: var(--accent); }
footer { color: var(--muted); font-size: 12px; }
";

fn palette_css(palette: ReportPalette) -> &'static str {
    match palette {
        ReportPalette::Ink => {
            "--bg: #f6f4ef; --panel: #ffffff; --ink: #1d1c1a; --muted: #5f5b55; --line: #d8d2c7; --accent: #2d5f8b; --warn: #8a5a00;"
        }
        ReportPalette::Ocean => {
            "--bg: #f0f6f8; --panel: #ffffff; --ink: #102a36; --muted: #4e6873; --line: #c5d8df; --accent: #0e7490; --warn: #8a5a00;"
        }
        ReportPalette::Forest => {
            "--bg: #f3f7f1; --panel: #ffffff; --ink: #1b2b1d; --muted: #546457; --line: #cfdccc; --accent: #3f6b3f; --warn: #8a5a00;"
        }
        ReportPalette::Clay => {
            "--bg: #faf3ef; --panel: #ffffff; --ink: #33201a; --muted: #70574d; --line: #e3cfc5; --accent: #a0522d; --warn: #8a5a00;"
        }
        ReportPalette::Mono => {
            "--bg: #f7f7f7; --panel: #ffffff; --ink: #171717; --muted: #5c5c5c; --line: #d4d4d4; --accent: #404040; --warn: #8a5a00;"
        }
    }
}

fn scope_label(scope: &UsageScope) -> &'static str {
    match scope {
        UsageScope::Session { .. } => "Session",
        UsageScope::AllTime => "All time",
    }
}

fn purpose_label(purpose: Purpose) -> &'static str {
    match purpose {
        Purpose::Turn => "Normal work",
        Purpose::Compaction => "Compaction",
        Purpose::Warming => "Warming",
        Purpose::Btw => "/btw",
        Purpose::Report => "Report generation",
        Purpose::LegacyUnknown => "Unknown/legacy",
    }
}

fn bucket_label(bucket: ContextBucket) -> &'static str {
    match bucket {
        ContextBucket::Instructions => "Instructions",
        ContextBucket::ToolDefinitions => "Tool definitions",
        ContextBucket::Conversation => "Conversation",
        ContextBucket::ToolCalls => "Tool calls",
        ContextBucket::ToolResults => "Tool results",
        ContextBucket::Summary => "Summary",
        ContextBucket::Other => "Other",
        ContextBucket::Excluded => "Excluded",
    }
}

fn escape_html_into(out: &mut String, value: &str) {
    for character in value.chars() {
        match character {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(character),
        }
    }
}

fn push_document_start(html: &mut String, snapshot: &UsageSnapshotV1, palette: ReportPalette) {
    let scope = scope_label(&snapshot.scope);

    html.push_str("<!DOCTYPE html>\n<html lang=\"en\">\n<head>\n<meta charset=\"utf-8\">\n<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n<meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src 'none'; connect-src 'none'; font-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'\">\n<title>Usage report · ");
    html.push_str(scope);
    html.push_str("</title>\n<style>\n:root { ");
    html.push_str(palette_css(palette));
    html.push_str(" }\n");
    html.push_str(REPORT_CSS_BODY);
    html.push_str("</style>\n</head>\n<body>\n<main>\n");
}

fn push_header(html: &mut String, snapshot: &UsageSnapshotV1) {
    html.push_str("<header>\n<h1>Usage report</h1>\n<p class=\"meta\">Scope: <strong>");
    html.push_str(scope_label(&snapshot.scope));
    html.push_str("</strong>");

    if let UsageScope::Session { session_id } = &snapshot.scope {
        html.push_str(" · Session ID: <code>");
        escape_html_into(html, session_id);
        html.push_str("</code>");
    }

    html.push_str("</p>\n<p class=\"meta\">Snapshot time (Unix seconds): ");
    write!(html, "{}", snapshot.coverage.generated_at).expect("writing to a String cannot fail");
    html.push_str(" · Coverage: ");
    html.push_str(if snapshot.coverage.complete {
        "complete"
    } else {
        "incomplete"
    });
    html.push_str(" · Snapshot schema: v");
    write!(html, "{}", snapshot.schema_version).expect("writing to a String cannot fail");
    html.push_str("</p>\n</header>\n");
}

fn push_section(html: &mut String, snapshot: &UsageSnapshotV1, section: ReportSection) {
    html.push_str("<section id=\"");
    html.push_str(section.id.key());
    html.push_str("\">\n<h2>");
    html.push_str(section.id.label());
    html.push_str("</h2>\n");

    match section.id {
        ReportSectionId::Summary => push_summary(html, snapshot),
        ReportSectionId::Coverage => push_coverage(html, snapshot),
        ReportSectionId::Totals => push_totals_section(html, &snapshot.totals),
        ReportSectionId::Charges => push_charges_table(html, &snapshot.totals.charges),
        ReportSectionId::Models => push_models(html, snapshot, section),
        ReportSectionId::Agents => push_agents(html, snapshot, section),
        ReportSectionId::Purposes => push_purposes(html, snapshot, section),
        ReportSectionId::Tools => push_tools(html, snapshot, section),
        ReportSectionId::Performance => push_performance(html, snapshot),
        ReportSectionId::Context => push_context(html, snapshot, section),
        ReportSectionId::Trends => push_trends(html, snapshot, section),
    }

    html.push_str("</section>\n");
}

fn push_summary(html: &mut String, snapshot: &UsageSnapshotV1) {
    let totals = &snapshot.totals;

    html.push_str("<div class=\"cards\">\n");
    push_card(html, "Requests", &totals.logical_requests.to_string());
    push_card(
        html,
        "Input tokens",
        &render_u64_total(&totals.input_tokens),
    );
    push_card(
        html,
        "Output tokens",
        &render_u64_total(&totals.output_tokens),
    );
    push_card(
        html,
        "Cache read tokens",
        &render_u64_total(&totals.cache_read_tokens),
    );
    push_card(
        html,
        "Cache write tokens",
        &render_u64_total(&totals.cache_write_tokens),
    );
    push_card(
        html,
        "Reasoning tokens",
        &render_u64_total(&totals.reasoning_tokens),
    );
    push_card(
        html,
        "Reported USD",
        &render_decimal_total(&totals.charges.reported_usd),
    );
    push_card(
        html,
        "Coverage",
        if snapshot.coverage.complete {
            "complete"
        } else {
            "incomplete"
        },
    );
    html.push_str("</div>\n");

    push_charges_table(html, &totals.charges);
}

fn push_coverage(html: &mut String, snapshot: &UsageSnapshotV1) {
    let coverage = &snapshot.coverage;

    html.push_str("<p class=\"meta\">Snapshot time (Unix seconds): ");
    write!(html, "{}", coverage.generated_at).expect("writing to a String cannot fail");
    html.push_str(" · Sessions: ");
    write!(html, "{}", coverage.sessions).expect("writing to a String cannot fail");
    html.push_str(" · Status: ");
    html.push_str(if coverage.complete {
        "complete"
    } else {
        "incomplete"
    });
    html.push_str("</p>\n<p class=\"meta\">Earliest record: ");
    push_optional_u64(html, coverage.earliest_at);
    html.push_str(" · Latest record: ");
    push_optional_u64(html, coverage.latest_at);
    html.push_str(" · Unknown timestamps: ");
    write!(html, "{}", coverage.unknown_timestamps).expect("writing to a String cannot fail");
    html.push_str(" · Unknown agents: ");
    write!(html, "{}", coverage.unknown_agents).expect("writing to a String cannot fail");
    html.push_str("</p>\n");

    if coverage.metrics.is_empty() {
        html.push_str("<p class=\"notice\">No per-metric coverage recorded.</p>\n");

        return;
    }

    html.push_str("<div class=\"scroll\"><table>\n<thead><tr><th scope=\"col\">Metric</th><th scope=\"col\" class=\"num\">Known</th><th scope=\"col\" class=\"num\">Eligible</th><th scope=\"col\" class=\"num\">Gaps</th></tr></thead>\n<tbody>\n");

    for (name, metric) in &coverage.metrics {
        html.push_str("<tr><th scope=\"row\">");
        escape_html_into(html, name);
        html.push_str("</th>");
        push_num_cell(html, &metric.known.to_string());
        push_num_cell(html, &metric.eligible.to_string());
        push_num_cell(html, &metric.gaps.to_string());
        html.push_str("</tr>\n");
    }

    html.push_str("</tbody>\n</table></div>\n");
}

fn push_optional_u64(html: &mut String, value: Option<u64>) {
    match value {
        Some(value) => {
            write!(html, "{value}").expect("writing to a String cannot fail");
        }
        None => html.push('—'),
    }
}

fn push_totals_section(html: &mut String, totals: &UsageTotalsV1) {
    html.push_str("<table>\n<thead><tr><th scope=\"col\">Metric</th><th scope=\"col\" class=\"num\">Value</th></tr></thead>\n<tbody>\n");

    for (label, value) in [
        ("Logical requests", totals.logical_requests.to_string()),
        (
            "Physical attempts",
            render_u64_total(&totals.physical_attempts),
        ),
        ("Retries", render_u64_total(&totals.retries)),
        ("Failures", render_u64_total(&totals.failures)),
        (
            "Billable generations",
            render_u64_total(&totals.billable_generations),
        ),
        ("Input tokens", render_u64_total(&totals.input_tokens)),
        ("Output tokens", render_u64_total(&totals.output_tokens)),
        (
            "Cache read tokens",
            render_u64_total(&totals.cache_read_tokens),
        ),
        (
            "Cache write tokens",
            render_u64_total(&totals.cache_write_tokens),
        ),
        (
            "Reasoning tokens",
            render_u64_total(&totals.reasoning_tokens),
        ),
    ] {
        push_table_row(html, label, &value);
    }

    html.push_str("</tbody>\n</table>\n");

    push_charges_table(html, &totals.charges);
}

fn push_charges_table(html: &mut String, charges: &ChargesBySource) {
    html.push_str("<table>\n<thead><tr><th scope=\"col\">Charge source</th><th scope=\"col\" class=\"num\">Amount (USD)</th></tr></thead>\n<tbody>\n");

    for (label, total) in charge_sources(charges) {
        let rendered = render_decimal_total(total);

        html.push_str("<tr><th scope=\"row\">");
        escape_html_into(html, label);
        html.push_str("</th><td class=\"num\">");
        escape_html_into(html, &rendered);
        html.push_str("</td></tr>\n");
    }

    html.push_str("</tbody>\n</table>\n");
}

fn charge_sources(charges: &ChargesBySource) -> [(&'static str, &Total<Decimal>); 5] {
    [
        ("Reported USD", &charges.reported_usd),
        ("Go allowance", &charges.go_allowance),
        ("Go list-cost fallback", &charges.go_list_cost_fallback),
        ("Legacy unknown", &charges.legacy_unknown),
        ("Unavailable", &charges.unavailable),
    ]
}

fn push_models(html: &mut String, snapshot: &UsageSnapshotV1, section: ReportSection) {
    let mut rows = snapshot
        .by_model
        .iter()
        .map(|row| {
            let label = match &row.route {
                Some(route) => format!("{} · {}", row.model, route),
                None => row.model.clone(),
            };

            (row, label)
        })
        .collect::<Vec<_>>();

    match section.grouping {
        ReportGrouping::Route => rows.sort_by(|left, right| {
            left.0
                .route
                .cmp(&right.0.route)
                .then_with(|| left.0.model.cmp(&right.0.model))
        }),
        _ => rows.sort_by(|left, right| {
            left.0
                .model
                .cmp(&right.0.model)
                .then_with(|| left.0.route.cmp(&right.0.route))
        }),
    }

    if section.chart == ReportChartKind::Bar {
        let bars = rows
            .iter()
            .map(|(row, label)| (label.clone(), row.totals.logical_requests))
            .collect::<Vec<_>>();

        push_bar_chart(html, "Requests by model", &bars);
    }

    let table_rows = rows
        .iter()
        .map(|(row, label)| (label.as_str(), &row.totals))
        .collect::<Vec<_>>();

    push_breakdown_table(html, "Model / route", &table_rows);
}

fn push_agents(html: &mut String, snapshot: &UsageSnapshotV1, section: ReportSection) {
    let rows = snapshot
        .by_agent
        .iter()
        .map(|row| {
            let label = row.agent.clone().unwrap_or_else(|| "unknown".to_owned());

            (row, label)
        })
        .collect::<Vec<_>>();

    if section.chart == ReportChartKind::Bar {
        let bars = rows
            .iter()
            .map(|(row, label)| (label.clone(), row.totals.logical_requests))
            .collect::<Vec<_>>();

        push_bar_chart(html, "Requests by agent", &bars);
    }

    let table_rows = rows
        .iter()
        .map(|(row, label)| (label.as_str(), &row.totals))
        .collect::<Vec<_>>();

    push_breakdown_table(html, "Agent", &table_rows);
}

fn push_purposes(html: &mut String, snapshot: &UsageSnapshotV1, section: ReportSection) {
    let rows = snapshot
        .by_purpose
        .iter()
        .map(|row| (row, purpose_label(row.purpose).to_owned()))
        .collect::<Vec<_>>();

    if section.chart == ReportChartKind::Bar {
        let bars = rows
            .iter()
            .map(|(row, label)| (label.clone(), row.totals.logical_requests))
            .collect::<Vec<_>>();

        push_bar_chart(html, "Requests by purpose", &bars);
    }

    let table_rows = rows
        .iter()
        .map(|(row, label)| (label.as_str(), &row.totals))
        .collect::<Vec<_>>();

    push_breakdown_table(html, "Purpose", &table_rows);
}

fn push_tools(html: &mut String, snapshot: &UsageSnapshotV1, section: ReportSection) {
    if section.chart == ReportChartKind::Bar {
        let bars = snapshot
            .tools
            .iter()
            .map(|tool| {
                (
                    tool.name.clone(),
                    tool.direct
                        .saturating_add(tool.nested)
                        .saturating_add(tool.blocked),
                )
            })
            .collect::<Vec<_>>();

        push_bar_chart(html, "Calls by tool", &bars);
    }

    html.push_str("<div class=\"scroll\"><table>\n<thead><tr><th scope=\"col\">Tool</th>");

    for header in [
        "Direct",
        "Nested",
        "Blocked",
        "OK",
        "Error",
        "Cancelled",
        "Denied",
        "Unresolved",
        "Not executed",
        "Other",
        "p50",
        "p95",
        "Samples",
        "In bytes",
        "Out bytes",
        "Truncated",
    ] {
        html.push_str("<th scope=\"col\" class=\"num\">");
        html.push_str(header);
        html.push_str("</th>");
    }

    html.push_str("</tr></thead>\n<tbody>\n");

    for tool in &snapshot.tools {
        html.push_str("<tr><th scope=\"row\">");
        escape_html_into(html, &tool.name);
        html.push_str("</th>");
        push_num_cell(html, &tool.direct.to_string());
        push_num_cell(html, &tool.nested.to_string());
        push_num_cell(html, &tool.blocked.to_string());
        push_num_cell(html, &tool.ok.to_string());
        push_num_cell(html, &tool.error.to_string());
        push_num_cell(html, &tool.cancelled.to_string());
        push_num_cell(html, &tool.denied.to_string());
        push_num_cell(html, &tool.unresolved.to_string());
        push_num_cell(html, &tool.not_executed.to_string());
        push_num_cell(html, &tool.other.to_string());
        push_num_cell(html, &render_optional_f64_unit(tool.duration.p50_ms, " ms"));
        push_num_cell(html, &render_optional_f64_unit(tool.duration.p95_ms, " ms"));
        push_num_cell(html, &tool.duration.samples.to_string());
        push_num_cell(html, &render_u64_total(&tool.argument_bytes));
        push_num_cell(html, &render_u64_total(&tool.result_bytes));
        push_num_cell(html, &tool.truncated_results.to_string());
        html.push_str("</tr>\n");
    }

    html.push_str("</tbody>\n</table></div>\n");
}

fn push_performance(html: &mut String, snapshot: &UsageSnapshotV1) {
    let performance = &snapshot.performance;

    html.push_str("<table>\n<thead><tr><th scope=\"col\">Metric</th><th scope=\"col\" class=\"num\">Value</th><th scope=\"col\" class=\"num\">Samples</th></tr></thead>\n<tbody>\n");

    push_metric_row(
        html,
        "Request duration",
        &format!(
            "p50 {} · p95 {}",
            render_optional_f64_unit(performance.request_duration.p50_ms, " ms"),
            render_optional_f64_unit(performance.request_duration.p95_ms, " ms"),
        ),
        performance.request_duration.samples,
    );
    push_metric_row(
        html,
        "Tool duration",
        &format!(
            "p50 {} · p95 {}",
            render_optional_f64_unit(performance.tool_duration.p50_ms, " ms"),
            render_optional_f64_unit(performance.tool_duration.p95_ms, " ms"),
        ),
        performance.tool_duration.samples,
    );
    push_metric_row(
        html,
        "Time to first delta",
        &format!(
            "p50 {} · p95 {}",
            render_optional_f64_unit(performance.time_to_first_delta.p50_ms, " ms"),
            render_optional_f64_unit(performance.time_to_first_delta.p95_ms, " ms"),
        ),
        performance.time_to_first_delta.samples,
    );
    push_metric_row(
        html,
        "Output speed",
        &render_optional_f64_unit(performance.output_tokens_per_second, " tokens/s"),
        performance.output_speed_samples,
    );
    push_metric_row(
        html,
        "Failure rate (0..1)",
        &render_optional_f64_unit(performance.failure_rate, ""),
        performance.terminal_requests,
    );
    push_metric_row(
        html,
        "Cache-read fraction (0..1)",
        &render_optional_f64_unit(performance.cache_read_fraction, ""),
        performance.cache_samples,
    );

    html.push_str("</tbody>\n</table>\n");
}

fn push_context(html: &mut String, snapshot: &UsageSnapshotV1, section: ReportSection) {
    let context = &snapshot.context_estimates;

    html.push_str("<p class=\"notice\">Estimated context share by serialized text size, not billed tokens. Serialized UTF-8 bytes are relative estimates, not provider token counts.</p>\n<p class=\"meta\">Method: <code>");
    escape_html_into(html, &context.method);
    html.push_str("</code> · Version: ");
    write!(html, "{}", context.version).expect("writing to a String cannot fail");
    html.push_str(" · Covered requests: ");
    write!(html, "{}", context.covered_requests).expect("writing to a String cannot fail");
    html.push_str(" of ");
    write!(html, "{}", context.eligible_requests).expect("writing to a String cannot fail");
    html.push_str("</p>\n");

    if section.chart == ReportChartKind::Bar {
        let bars = context
            .shares
            .iter()
            .map(|share| (bucket_label(share.bucket).to_owned(), share.bytes))
            .collect::<Vec<_>>();

        push_bar_chart(html, "Bytes by context bucket", &bars);
    }

    html.push_str("<div class=\"scroll\"><table>\n<thead><tr><th scope=\"col\">Bucket</th><th scope=\"col\" class=\"num\">Bytes</th><th scope=\"col\" class=\"num\">Share</th></tr></thead>\n<tbody>\n");

    for share in &context.shares {
        html.push_str("<tr><th scope=\"row\">");
        escape_html_into(html, bucket_label(share.bucket));
        html.push_str("</th>");
        push_num_cell(html, &share.bytes.to_string());
        push_num_cell(html, &render_optional_f64_unit(share.percent, "%"));
        html.push_str("</tr>\n");
    }

    html.push_str("</tbody>\n</table></div>\n");
}

fn push_trends(html: &mut String, snapshot: &UsageSnapshotV1, section: ReportSection) {
    let trends = &snapshot.trends;
    let timezone = trends_timezone_label(&trends.timezone);
    let (title, buckets) = match section.grouping {
        ReportGrouping::Week => (format!("Weekly {timezone} buckets"), &trends.weekly),
        _ => (format!("Daily {timezone} buckets"), &trends.daily),
    };

    html.push_str("<p class=\"meta\">Time bucket timezone: <code>");
    escape_html_into(html, timezone);
    html.push_str("</code> · Coverage start (Unix seconds): ");
    push_optional_u64(html, trends.coverage_start);
    html.push_str("</p>\n");

    if section.chart == ReportChartKind::Bar {
        let bars = buckets
            .iter()
            .map(|bucket| (bucket.bucket.clone(), bucket.totals.logical_requests))
            .collect::<Vec<_>>();

        push_bar_chart(html, &title, &bars);
    } else if section.chart == ReportChartKind::Line {
        let points = buckets
            .iter()
            .map(|bucket| (bucket.bucket.clone(), bucket.totals.logical_requests))
            .collect::<Vec<_>>();

        push_line_chart(html, &title, &points);
    }

    let rows = buckets
        .iter()
        .map(|bucket| {
            (
                format!("{} · starts_at {}", bucket.bucket, bucket.starts_at),
                &bucket.totals,
            )
        })
        .collect::<Vec<_>>();
    let table_rows = rows
        .iter()
        .map(|(label, totals)| (label.as_str(), *totals))
        .collect::<Vec<_>>();

    push_breakdown_table(html, "Bucket", &table_rows);
}

fn trends_timezone_label(timezone: &str) -> &str {
    let timezone = timezone.trim();

    if timezone.is_empty() { "UTC" } else { timezone }
}

fn push_breakdown_table(html: &mut String, first_header: &str, rows: &[(&str, &UsageTotalsV1)]) {
    html.push_str("<div class=\"scroll\"><table>\n<thead><tr><th scope=\"col\">");
    html.push_str(first_header);

    for header in [
        "Requests",
        "Attempts",
        "Retries",
        "Failures",
        "Generations",
        "Input",
        "Output",
        "Cache read",
        "Cache write",
        "Reasoning",
        "Reported USD",
        "Go allowance",
        "Go fallback",
        "Legacy",
        "Unavailable",
    ] {
        html.push_str("<th scope=\"col\" class=\"num\">");
        html.push_str(header);
        html.push_str("</th>");
    }

    html.push_str("</tr></thead>\n<tbody>\n");

    for (label, totals) in rows {
        html.push_str("<tr><th scope=\"row\">");
        escape_html_into(html, label);
        html.push_str("</th>");
        push_num_cell(html, &totals.logical_requests.to_string());
        push_num_cell(html, &render_u64_total(&totals.physical_attempts));
        push_num_cell(html, &render_u64_total(&totals.retries));
        push_num_cell(html, &render_u64_total(&totals.failures));
        push_num_cell(html, &render_u64_total(&totals.billable_generations));
        push_num_cell(html, &render_u64_total(&totals.input_tokens));
        push_num_cell(html, &render_u64_total(&totals.output_tokens));
        push_num_cell(html, &render_u64_total(&totals.cache_read_tokens));
        push_num_cell(html, &render_u64_total(&totals.cache_write_tokens));
        push_num_cell(html, &render_u64_total(&totals.reasoning_tokens));
        push_num_cell(html, &render_decimal_total(&totals.charges.reported_usd));
        push_num_cell(html, &render_decimal_total(&totals.charges.go_allowance));
        push_num_cell(
            html,
            &render_decimal_total(&totals.charges.go_list_cost_fallback),
        );
        push_num_cell(html, &render_decimal_total(&totals.charges.legacy_unknown));
        push_num_cell(html, &render_decimal_total(&totals.charges.unavailable));
        html.push_str("</tr>\n");
    }

    html.push_str("</tbody>\n</table></div>\n");
}

fn push_table_row(html: &mut String, label: &str, value: &str) {
    html.push_str("<tr><th scope=\"row\">");
    escape_html_into(html, label);
    html.push_str("</th><td class=\"num\">");
    escape_html_into(html, value);
    html.push_str("</td></tr>\n");
}

fn push_card(html: &mut String, label: &str, value: &str) {
    html.push_str("<div class=\"card\"><span>");
    escape_html_into(html, label);
    html.push_str("</span><strong>");
    escape_html_into(html, value);
    html.push_str("</strong></div>\n");
}

fn push_num_cell(html: &mut String, value: &str) {
    html.push_str("<td class=\"num\">");
    escape_html_into(html, value);
    html.push_str("</td>");
}

fn push_metric_row(html: &mut String, label: &str, value: &str, samples: u64) {
    html.push_str("<tr><th scope=\"row\">");
    escape_html_into(html, label);
    html.push_str("</th><td class=\"num\">");
    escape_html_into(html, value);
    html.push_str("</td><td class=\"num\">");
    write!(html, "{samples}").expect("writing to a String cannot fail");
    html.push_str("</td></tr>\n");
}

fn push_bar_chart(html: &mut String, title: &str, rows: &[(String, u64)]) {
    html.push_str("<div class=\"chart\">\n<h3>");
    escape_html_into(html, title);
    html.push_str("</h3>\n");

    if rows.is_empty() {
        html.push_str("<p class=\"notice\">No recorded values.</p>\n</div>\n");

        return;
    }

    let max = rows.iter().map(|(_, value)| *value).max().unwrap_or(0);

    for (label, value) in rows {
        let percent = if max == 0 {
            0.0
        } else {
            (*value as f64) * 100.0 / (max as f64)
        };

        html.push_str("<div class=\"bar-row\"><span class=\"bar-label\">");
        escape_html_into(html, label);
        html.push_str("</span><div class=\"bar-track\"><div class=\"bar-fill\" style=\"width: ");
        write!(html, "{percent:.1}").expect("writing to a String cannot fail");
        html.push_str("%\"></div></div><span class=\"bar-value\">");
        write!(html, "{value}").expect("writing to a String cannot fail");
        html.push_str("</span></div>\n");
    }

    html.push_str("</div>\n");
}

fn push_line_chart(html: &mut String, title: &str, rows: &[(String, u64)]) {
    html.push_str("<div class=\"chart\">\n<h3>");
    escape_html_into(html, title);
    html.push_str("</h3>\n");

    if rows.is_empty() {
        html.push_str("<p class=\"notice\">No trend buckets recorded.</p>\n</div>\n");

        return;
    }

    let max = rows.iter().map(|(_, value)| *value).max().unwrap_or(0);

    html.push_str("<svg class=\"line-chart\" viewBox=\"0 0 100 30\" preserveAspectRatio=\"none\" role=\"img\" aria-label=\"");
    escape_html_into(html, title);
    if rows.len() == 1 {
        let y = if max == 0 { 28 } else { 2 };
        write!(
            html,
            r#""><circle cx="50" cy="{y}" r="1.5" fill="currentColor"/></svg></div>"#
        )
        .expect("writing to a String cannot fail");
        return;
    }
    html.push_str(
        "\"><polyline fill=\"none\" stroke=\"currentColor\" stroke-width=\"0.8\" points=\"",
    );

    let count = rows.len();

    for (index, (_, value)) in rows.iter().enumerate() {
        if index > 0 {
            html.push(' ');
        }

        let x = (index as f64) * 100.0 / ((count - 1) as f64);
        let y = if max == 0 {
            28.0
        } else {
            28.0 - (*value as f64) * 26.0 / (max as f64)
        };

        write!(html, "{x:.2},{y:.2}").expect("writing to a String cannot fail");
    }

    html.push_str("\"/></svg>\n</div>\n");
}

fn render_u64_total(total: &Total<u64>) -> String {
    match total.value() {
        Some(value) => {
            if total.is_partial() {
                format!(
                    "{value} (partial: {}/{} known)",
                    total.known(),
                    total.eligible()
                )
            } else {
                value.to_string()
            }
        }
        None if total.eligible() > 0 => format!("— (0/{} known)", total.eligible()),
        None => "—".to_owned(),
    }
}

fn render_decimal_total(total: &Total<Decimal>) -> String {
    match total.value() {
        Some(value) => {
            let rendered = value.render();

            if total.is_partial() {
                format!(
                    "{rendered} (partial: {}/{} known)",
                    total.known(),
                    total.eligible()
                )
            } else {
                rendered
            }
        }
        None if total.eligible() > 0 => format!("— (0/{} known)", total.eligible()),
        None => "—".to_owned(),
    }
}

fn render_optional_f64_unit(value: Option<f64>, suffix: &str) -> String {
    match value {
        Some(value) if value.is_finite() => format!("{value}{suffix}"),
        _ => "—".to_owned(),
    }
}

/// Save one rendered HTML report atomically under the private dx `reports/`
/// directory.
///
/// Publication is cancellable before any state is created and again immediately
/// before the atomic no-clobber publish. The target name is generated locally
/// with a timestamp and random UUID, so repeated saves never overwrite each
/// other; the temporary file is written owner-only, synced, linked into place
/// with `linkat`, and the directory entry is synced afterwards.
pub(crate) fn publish_report(
    paths: &StatePaths,
    html: &str,
    cancel: &CancellationToken,
) -> Result<PathBuf, ReportError> {
    if cancel.is_cancelled() {
        return Err(ReportError::Cancelled);
    }

    let reports = paths.root.join(REPORTS_DIRECTORY);

    use nix::fcntl::{AtFlags, OFlag, openat};
    use nix::sys::stat::Mode;
    use nix::unistd::{UnlinkatFlags, linkat, unlinkat};

    // Keep creation, chmod, publication and cleanup on the same directory
    // even if its pathname is replaced while a report is being written.
    let directory = (|| -> std::io::Result<File> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&reports)?;
        let dir = File::options()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_DIRECTORY)
            .open(&reports)?;
        dir.set_permissions(Permissions::from_mode(0o700))?;
        Ok(dir)
    })()
    .map_err(ReportError::ReportsDirectory)?;

    if cancel.is_cancelled() {
        return Err(ReportError::Cancelled);
    }

    let name = format!(".{}.tmp", report_filename());
    let fd = openat(
        &directory,
        name.as_str(),
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_CLOEXEC,
        Mode::S_IRUSR | Mode::S_IWUSR,
    )
    .map_err(|error| ReportError::CreateFile(error.into()))?;
    let mut temporary = File::from(fd);
    let result = (|| {
        temporary
            .write_all(html.as_bytes())
            .map_err(ReportError::Write)?;
        temporary.sync_all().map_err(ReportError::Write)?;

        for _ in 0..MAX_REPORT_NAME_ATTEMPTS {
            if cancel.is_cancelled() {
                return Err(ReportError::Cancelled);
            }
            let target = report_filename();
            match linkat(
                &directory,
                name.as_str(),
                &directory,
                target.as_str(),
                AtFlags::empty(),
            ) {
                Ok(()) => return Ok(reports.join(target)),
                Err(nix::errno::Errno::EEXIST) => continue,
                Err(error) => return Err(ReportError::Publish(error.into())),
            }
        }
        Err(ReportError::NameExhausted)
    })();
    let cleanup = unlinkat(&directory, name.as_str(), UnlinkatFlags::NoRemoveDir);
    let target = result?;
    cleanup.map_err(|error| ReportError::Publish(error.into()))?;
    directory.sync_all().map_err(ReportError::SyncDirectory)?;
    Ok(target)
}

fn report_filename() -> String {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();

    format!("usage-report-{timestamp}-{}.html", uuid::Uuid::new_v4())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use dx_core::metrics::{
        AgentBreakdown, CONTEXT_METHOD_SERIALIZED_UTF8_BYTES_V1, CONTEXT_METHOD_VERSION,
        ChargesBySource, ContextBucket, ContextEstimate, ContextShare, Coverage, CoverageMetric,
        DurationStats, ModelBreakdown, Performance, Purpose, PurposeBreakdown, SCHEMA_VERSION,
        ToolBreakdown, TrendBucket, Trends, UsageScope, UsageSnapshotV1, UsageTotalsV1,
    };
    use dx_core::usage::{Decimal, Total};
    use tempfile::TempDir;
    use tokio_util::sync::CancellationToken;

    use super::{
        MAX_REPORT_LAYOUT_BYTES, MAX_REPORT_PROMPT_BYTES, ReportError, ReportLayoutV1,
        ReportSectionId, build_report_prompt, publish_report, render_report,
    };
    use crate::state::StatePaths;

    const MINIMAL_LAYOUT_JSON: &str = r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"}]}"#;

    const ALL_SECTIONS_LAYOUT_JSON: &str = r#"{
        "schema_version": 1,
        "palette": "ink",
        "sections": [
            {"id": "summary", "chart": "table", "grouping": "none"},
            {"id": "coverage", "chart": "table", "grouping": "none"},
            {"id": "totals", "chart": "table", "grouping": "none"},
            {"id": "charges", "chart": "table", "grouping": "source"},
            {"id": "models", "chart": "bar", "grouping": "route"},
            {"id": "agents", "chart": "bar", "grouping": "agent"},
            {"id": "purposes", "chart": "table", "grouping": "purpose"},
            {"id": "tools", "chart": "table", "grouping": "tool"},
            {"id": "performance", "chart": "table", "grouping": "none"},
            {"id": "context", "chart": "bar", "grouping": "bucket"},
            {"id": "trends", "chart": "line", "grouping": "day"}
        ]
    }"#;

    fn u64_total(value: u64, known: u64, eligible: u64) -> Total<u64> {
        let mut total = Total::default();

        if known > 0 {
            total.record(Some(value));

            for _ in 1..known {
                total.record(Some(0));
            }
        }

        for _ in known..eligible {
            total.record(None);
        }

        total
    }

    fn decimal_total(value: &str, known: u64, eligible: u64) -> Total<Decimal> {
        let amount = Decimal::parse(value).expect("valid decimal");
        let mut total = Total::default();

        if known > 0 {
            total.record(Some(amount));

            for _ in 1..known {
                total.record(Some(Decimal::zero()));
            }
        }

        for _ in known..eligible {
            total.record(None);
        }

        total
    }

    fn breakdown_totals(requests: u64, input: u64, output: u64) -> UsageTotalsV1 {
        UsageTotalsV1 {
            logical_requests: requests,
            physical_attempts: u64_total(requests, 1, 1),
            retries: u64_total(0, 1, 1),
            failures: u64_total(0, 1, 1),
            billable_generations: u64_total(requests, 1, 1),
            input_tokens: u64_total(input, 1, 1),
            output_tokens: u64_total(output, 1, 1),
            cache_read_tokens: u64_total(64, 1, 1),
            cache_write_tokens: u64_total(16, 1, 1),
            reasoning_tokens: u64_total(12, 1, 1),
            charges: ChargesBySource {
                reported_usd: decimal_total("0.00042", 1, 1),
                ..ChargesBySource::default()
            },
        }
    }

    fn sample_snapshot() -> UsageSnapshotV1 {
        let mut totals = breakdown_totals(14, 42000, 3100);
        totals.input_tokens = u64_total(42000, 13, 14);

        UsageSnapshotV1 {
            schema_version: SCHEMA_VERSION,
            scope: UsageScope::Session {
                session_id: "session-alpha".to_owned(),
            },
            coverage: Coverage {
                generated_at: 1_797_249_600,
                sessions: 1,
                earliest_at: Some(1_797_206_400),
                latest_at: Some(1_797_249_600),
                complete: false,
                gap_reasons: BTreeMap::new(),
                unknown_timestamps: 2,
                unknown_agents: 1,
                metrics: BTreeMap::from([
                    (
                        "agents".to_owned(),
                        CoverageMetric {
                            known: 13,
                            eligible: 14,
                            gaps: 0,
                        },
                    ),
                    (
                        "requests".to_owned(),
                        CoverageMetric {
                            known: 14,
                            eligible: 14,
                            gaps: 0,
                        },
                    ),
                    (
                        "tokens".to_owned(),
                        CoverageMetric {
                            known: 13,
                            eligible: 14,
                            gaps: 1,
                        },
                    ),
                ]),
            },
            totals,
            by_model: vec![ModelBreakdown {
                route: Some("openrouter".to_owned()),
                model: "vendor/model".to_owned(),
                totals: breakdown_totals(14, 42000, 3100),
            }],
            by_agent: vec![
                AgentBreakdown {
                    agent: Some("root".to_owned()),
                    totals: breakdown_totals(10, 30000, 2000),
                },
                AgentBreakdown {
                    agent: None,
                    totals: breakdown_totals(4, 12000, 1100),
                },
            ],
            by_purpose: vec![
                PurposeBreakdown {
                    purpose: Purpose::Turn,
                    totals: breakdown_totals(12, 36000, 2600),
                },
                PurposeBreakdown {
                    purpose: Purpose::Report,
                    totals: breakdown_totals(2, 6000, 500),
                },
            ],
            tools: vec![ToolBreakdown {
                name: "read_file".to_owned(),
                direct: 4,
                nested: 3,
                blocked: 1,
                ok: 6,
                error: 1,
                cancelled: 1,
                denied: 0,
                unresolved: 0,
                not_executed: 0,
                other: 0,
                duration: DurationStats {
                    p50_ms: Some(8.0),
                    p95_ms: Some(12.0),
                    samples: 8,
                },
                argument_bytes: u64_total(310, 6, 6),
                result_bytes: u64_total(12800, 6, 6),
                truncated_results: 1,
            }],
            performance: Performance {
                request_duration: DurationStats {
                    p50_ms: Some(900.0),
                    p95_ms: Some(1200.0),
                    samples: 14,
                },
                tool_duration: DurationStats {
                    p50_ms: Some(8.0),
                    p95_ms: Some(12.0),
                    samples: 8,
                },
                time_to_first_delta: DurationStats {
                    p50_ms: Some(120.0),
                    p95_ms: Some(200.0),
                    samples: 14,
                },
                output_tokens_per_second: Some(30.0),
                output_speed_samples: 14,
                failure_rate: Some(0.0),
                terminal_requests: 14,
                cache_read_fraction: Some(0.5333333333333333),
                cache_samples: 14,
            },
            context_estimates: ContextEstimate {
                method: CONTEXT_METHOD_SERIALIZED_UTF8_BYTES_V1.to_owned(),
                version: CONTEXT_METHOD_VERSION,
                shares: vec![
                    ContextShare {
                        bucket: ContextBucket::Instructions,
                        bytes: 1000,
                        percent: Some(10.0),
                    },
                    ContextShare {
                        bucket: ContextBucket::Conversation,
                        bytes: 3000,
                        percent: Some(30.0),
                    },
                    ContextShare {
                        bucket: ContextBucket::Excluded,
                        bytes: 4096,
                        percent: None,
                    },
                ],
                covered_requests: 14,
                eligible_requests: 14,
            },
            trends: Trends {
                timezone: "UTC".to_owned(),
                coverage_start: Some(1_797_206_400),
                daily: vec![TrendBucket {
                    bucket: "2026-12-14".to_owned(),
                    starts_at: 1_797_206_400,
                    totals: breakdown_totals(14, 42000, 3100),
                }],
                weekly: vec![TrendBucket {
                    bucket: "2026-W51".to_owned(),
                    starts_at: 1_797_206_400,
                    totals: breakdown_totals(14, 42000, 3100),
                }],
            },
        }
    }

    fn bare_snapshot() -> UsageSnapshotV1 {
        UsageSnapshotV1 {
            schema_version: SCHEMA_VERSION,
            scope: UsageScope::AllTime,
            coverage: Coverage::default(),
            totals: UsageTotalsV1::default(),
            by_model: Vec::new(),
            by_agent: Vec::new(),
            by_purpose: Vec::new(),
            tools: Vec::new(),
            performance: Performance::default(),
            context_estimates: ContextEstimate::default(),
            trends: Trends::default(),
        }
    }

    fn all_sections_layout() -> ReportLayoutV1 {
        ReportLayoutV1::parse(ALL_SECTIONS_LAYOUT_JSON).expect("valid all-sections layout")
    }

    fn test_paths(dir: &TempDir) -> StatePaths {
        let root = dir.path().join("dx");

        StatePaths {
            sessions: root.join("sessions"),
            usage: root.join("usage"),
            root,
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::metadata(path).expect("metadata").permissions().mode() & 0o777
    }

    fn assert_invalid_layout(response: &str) {
        let error = ReportLayoutV1::parse(response).expect_err("invalid layout must be rejected");

        assert!(
            matches!(
                error,
                ReportError::InvalidLayoutJson(_)
                    | ReportError::InvalidLayout(_)
                    | ReportError::UnsupportedLayoutVersion(_)
                    | ReportError::LayoutTooLarge { .. }
            ),
            "unexpected error for invalid layout: {error}"
        );
    }

    #[test]
    fn metrics_report_is_inert() {
        let mut snapshot = sample_snapshot();
        let evil_tool = r#"<script>alert("tool")</script>"#;
        let evil_agent = r#""><img src="https://evil.example/x.png" onerror="alert(1)">"#;
        let evil_model = r#"<svg onload=alert(1)>"#;
        let evil_route = r#"javascript:alert(1)"#;
        let evil_scope = r#"<script>scope()</script>"#;
        let evil_coverage_key = r#"<iframe src="https://evil.example/frame"></iframe>"#;
        let evil_bucket = r#"<script>trend()</script>"#;
        let evil_method = r#"<b onmouseover="alert(1)">method</b>"#;
        let evil_zone = r#"<style>zone</style>"#;

        snapshot.scope = UsageScope::Session {
            session_id: evil_scope.to_owned(),
        };
        snapshot.coverage.metrics.insert(
            evil_coverage_key.to_owned(),
            CoverageMetric {
                known: 1,
                eligible: 2,
                gaps: 0,
            },
        );
        snapshot.by_model[0].model = evil_model.to_owned();
        snapshot.by_model[0].route = Some(evil_route.to_owned());
        snapshot.by_agent[0].agent = Some(evil_agent.to_owned());
        snapshot.tools[0].name = evil_tool.to_owned();
        snapshot.context_estimates.method = evil_method.to_owned();
        snapshot.trends.timezone = evil_zone.to_owned();
        snapshot.trends.daily[0].bucket = evil_bucket.to_owned();

        let layout = all_sections_layout();
        let html = render_report(&snapshot, &layout).expect("render inert report");

        // Required labels and values from the frozen snapshot.
        assert!(html.contains("<h2>Summary</h2>"));
        assert!(html.contains("<h2>Coverage</h2>"));
        assert!(html.contains("42000"));
        assert!(html.contains("13/14 known"));
        assert!(html.contains("0.00042"));
        assert!(html.contains("starts_at 1797206400"));

        // Every snapshot string is escaped as text, never raw markup.
        for raw in [
            evil_scope,
            evil_tool,
            evil_agent,
            evil_model,
            evil_coverage_key,
            evil_bucket,
            evil_method,
            evil_zone,
        ] {
            assert!(
                !html.contains(raw),
                "raw snapshot string leaked into HTML: {raw}"
            );
        }

        for raw_tag in [
            "<script",
            "<img",
            "<iframe",
            "<svg onload",
            "<object",
            "<embed",
            "<link",
            "<b onmouseover",
            "<style>zone",
        ] {
            assert!(
                !html.contains(raw_tag),
                "raw markup reached the report: {raw_tag}"
            );
        }

        assert!(html.contains("&lt;script&gt;alert(&quot;tool&quot;)&lt;/script&gt;"));
        assert!(html.contains(
            "&quot;&gt;&lt;img src=&quot;https://evil.example/x.png&quot; onerror=&quot;alert(1)&quot;&gt;"
        ));
        assert!(html.contains("&lt;svg onload=alert(1)&gt;"));
        assert!(
            html.contains(
                "&lt;iframe src=&quot;https://evil.example/frame&quot;&gt;&lt;/iframe&gt;"
            )
        );
        assert!(html.contains("&lt;b onmouseover=&quot;alert(1)&quot;&gt;method&lt;/b&gt;"));

        // Restrictive CSP, no scripts, no remote assets, no protocol handlers.
        assert!(html.contains(
            r#"<meta http-equiv="Content-Security-Policy" content="default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; img-src 'none'; connect-src 'none'; font-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none'">"#
        ));
        assert!(html.contains("script-src 'none'"));
        assert!(!html.contains("unsafe-eval"));
        assert!(!html.contains("script-src 'unsafe-inline'"));
        assert!(!html.contains("url("));
        assert!(!html.contains("@import"));
        assert!(!html.contains("=\"http"));
        assert!(!html.contains("='http"));
        assert!(!html.contains("href="));

        // Invalid responses never parse, and simulating the backend flow never
        // creates a report file.
        let dir = TempDir::new().expect("temp dir");
        let paths = test_paths(&dir);
        let minimal_sections = r#"[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"}]"#;
        let responses = [
            "not json".to_owned(),
            "".to_owned(),
            format!("{MINIMAL_LAYOUT_JSON} trailing"),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            format!(
                r#"{{"schema_version":1,"palette":"https://evil.example/x.css","sections":{minimal_sections}}}"#
            ),
            format!(
                r#"{{"schema_version":1,"palette":"ink","remote":"https://evil.example/a.css","sections":{minimal_sections}}}"#
            ),
            format!(
                r#"{{"schema_version":1,"palette":"ink","script":"alert(1)","sections":{minimal_sections}}}"#
            ),
            format!(
                r#"{{"schema_version":1,"palette":"ink","totals":{{"input_tokens":999999}},"sections":{minimal_sections}}}"#
            ),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":123,"grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":7,"chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none","html":"<script>alert(1)</script>"},{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            format!("{MINIMAL_LAYOUT_JSON}{}", " ".repeat(MAX_REPORT_LAYOUT_BYTES)),
            format!(
                r#"{{"schema_version":1,"palette":"ink","sections":[{}]}}"#,
                [r#"{"id":"summary","chart":"table","grouping":"none"}"#; 12].join(",")
            ),
        ];

        for response in &responses {
            assert_invalid_layout(response);

            let snapped = snapshot.clone();
            let flow = ReportLayoutV1::parse(response)
                .and_then(|parsed| render_report(&snapped, &parsed))
                .and_then(|rendered| publish_report(&paths, &rendered, &CancellationToken::new()));

            assert!(flow.is_err(), "invalid response unexpectedly succeeded");
            assert!(
                !paths.root.join("reports").exists(),
                "an invalid response created report state"
            );
        }

        // Numeric substitutions cannot alter the frozen snapshot values.
        assert!(!html.contains("999999"));
    }

    #[test]
    fn metrics_report_prompt_is_private_and_bounded() {
        let mut snapshot = sample_snapshot();

        snapshot.scope = UsageScope::Session {
            session_id: "SECRET-session-id".to_owned(),
        };
        snapshot.coverage.generated_at = 1_700_000_000;
        snapshot.coverage.earliest_at = Some(1_700_000_000);
        snapshot.coverage.latest_at = Some(1_700_000_000);
        snapshot.coverage.metrics.insert(
            "SECRET-coverage-key".to_owned(),
            CoverageMetric {
                known: 1,
                eligible: 1,
                gaps: 0,
            },
        );
        snapshot.by_model[0].model = "SECRET-model".to_owned();
        snapshot.by_model[0].route = Some("https://SECRET-route.invalid".to_owned());
        snapshot.by_agent[0].agent = Some("SECRET-agent".to_owned());
        snapshot.tools[0].name = "SECRET-tool".to_owned();
        snapshot.context_estimates.method = "SECRET-method".to_owned();
        snapshot.trends.timezone = "SECRET-zone".to_owned();
        snapshot.trends.daily[0].bucket = "SECRET-bucket".to_owned();
        snapshot.trends.daily[0].starts_at = 1_700_000_000;

        let tool_template = snapshot.tools[0].clone();

        for index in 0..200 {
            snapshot.by_model.push(ModelBreakdown {
                route: Some(format!("SECRET-route-{index}")),
                model: format!("SECRET-model-{index}"),
                totals: breakdown_totals(1, 10, 2),
            });
            snapshot.by_agent.push(AgentBreakdown {
                agent: Some(format!("SECRET-agent-{index}")),
                totals: breakdown_totals(1, 10, 2),
            });
            snapshot.tools.push(ToolBreakdown {
                name: format!("SECRET-tool-{index}-{}", "x".repeat(512)),
                ..tool_template.clone()
            });
            snapshot.trends.daily.push(TrendBucket {
                bucket: format!("SECRET-bucket-{index}"),
                starts_at: 1_700_000_000 + index,
                totals: breakdown_totals(1, 10, 2),
            });
            snapshot.trends.weekly.push(TrendBucket {
                bucket: format!("SECRET-week-{index}"),
                starts_at: 1_700_000_000 + index,
                totals: breakdown_totals(1, 10, 2),
            });
            snapshot.coverage.metrics.insert(
                format!("SECRET-key-{index}"),
                CoverageMetric {
                    known: 1,
                    eligible: 1,
                    gaps: 0,
                },
            );
        }

        let prompt = build_report_prompt(&snapshot).expect("bounded private prompt");
        let combined = format!("{}{}", prompt.system, prompt.user);

        assert!(combined.len() <= MAX_REPORT_PROMPT_BYTES);
        assert!(combined.contains("schema_version"));
        assert!(combined.contains("summary"));
        assert!(combined.contains("coverage"));
        assert!(combined.contains("Do not use tools"));
        assert!(combined.contains("scope=session"));
        assert!(combined.contains("model-1"));
        assert!(combined.contains("agent-1"));
        assert!(combined.contains("tool-1"));
        assert!(combined.contains("day-1"));
        assert!(combined.contains("42000"));
        assert!(combined.contains("other_metrics="));
        assert!(
            !combined.contains("SECRET"),
            "prompt leaked a snapshot string"
        );
        assert!(!combined.contains("https://"));
        assert!(!combined.contains("1700000000"));

        let messages = prompt.messages();

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].role, dx_core::message::Role::User);

        // Unsupported snapshot versions are refused before prompt construction.
        snapshot.schema_version = 2;

        assert!(matches!(
            build_report_prompt(&snapshot),
            Err(ReportError::UnsupportedSnapshotVersion(2))
        ));
    }

    #[test]
    fn metrics_report_layout_validation() {
        assert!(ReportLayoutV1::parse(MINIMAL_LAYOUT_JSON).is_ok());
        assert!(ReportLayoutV1::parse(ALL_SECTIONS_LAYOUT_JSON).is_ok());

        let alternate = r#"{
            "schema_version": 1,
            "palette": "mono",
            "sections": [
                {"id": "summary", "chart": "table", "grouping": "none"},
                {"id": "coverage", "chart": "table", "grouping": "none"},
                {"id": "models", "chart": "table", "grouping": "model"},
                {"id": "agents", "chart": "bar", "grouping": "agent"},
                {"id": "purposes", "chart": "bar", "grouping": "purpose"},
                {"id": "tools", "chart": "bar", "grouping": "tool"},
                {"id": "context", "chart": "table", "grouping": "bucket"},
                {"id": "trends", "chart": "bar", "grouping": "week"}
            ]
        }"#;

        assert!(ReportLayoutV1::parse(alternate).is_ok());

        let over_section_limit = format!(
            r#"{{"schema_version":1,"palette":"ink","sections":[{}]}}"#,
            [r#"{"id":"summary","chart":"table","grouping":"none"}"#; 12].join(",")
        );
        let oversized = format!(
            "{MINIMAL_LAYOUT_JSON}{}",
            " ".repeat(MAX_REPORT_LAYOUT_BYTES)
        );

        let invalid = [
            "".to_owned(),
            "not json".to_owned(),
            "null".to_owned(),
            "[]".to_owned(),
            "{".to_owned(),
            format!("{MINIMAL_LAYOUT_JSON} trailing"),
            r#"{"schema_version":2,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":"1","palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"neon","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","stylesheet":"https://evil.example/x.css","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none","label":"<b>x</b>"},{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"executive","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"bar","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"bar","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"source"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"charges","chart":"bar","grouping":"source"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"models","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"models","chart":"table","grouping":"agent"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"agents","chart":"table","grouping":"model"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"purposes","chart":"table","grouping":"tool"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"tools","chart":"table","grouping":"agent"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"performance","chart":"bar","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"context","chart":"line","grouping":"bucket"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"context","chart":"table","grouping":"none"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"trends","chart":"line","grouping":"bucket"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"trends","chart":"line","grouping":"day"},{"id":"trends","chart":"line","grouping":"week"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"trends","chart":"pie","grouping":"day"}]}"#.to_owned(),
            r#"{"schema_version":1,"palette":"ink","sections":{}}"#.to_owned(),
            oversized,
            over_section_limit,
        ];

        for response in &invalid {
            assert_invalid_layout(response);
        }

        // `render_report` re-validates layouts built programmatically.
        let mut missing_summary = all_sections_layout();
        missing_summary
            .sections
            .retain(|section| section.id != ReportSectionId::Summary);

        assert!(matches!(
            render_report(&sample_snapshot(), &missing_summary),
            Err(ReportError::InvalidLayout(_))
        ));
    }

    #[test]
    fn metrics_report_prompt_example_passes_validation() {
        let example = super::REPORT_SYSTEM_PROMPT
            .lines()
            .find(|line| line.starts_with('{'))
            .unwrap();
        ReportLayoutV1::parse(example).unwrap();
    }

    #[test]
    fn metrics_report_rejects_symlink_before_chmod_or_publication() {
        let dir = TempDir::new().unwrap();
        let paths = test_paths(&dir);
        fs::create_dir_all(&paths.root).unwrap();
        let outside = TempDir::new().unwrap();
        let before = mode(outside.path());
        std::os::unix::fs::symlink(outside.path(), paths.root.join("reports")).unwrap();
        assert!(publish_report(&paths, "private", &CancellationToken::new()).is_err());
        assert_eq!(mode(outside.path()), before);
        assert!(fs::read_dir(outside.path()).unwrap().next().is_none());
    }

    #[test]
    fn metrics_report_publication_is_owner_only_atomic_and_unique() {
        let dir = TempDir::new().expect("temp dir");
        let paths = test_paths(&dir);
        let cancel = CancellationToken::new();

        let first = publish_report(&paths, "<!DOCTYPE html><p>first</p>", &cancel)
            .expect("publish first report");
        let second = publish_report(&paths, "<!DOCTYPE html><p>second</p>", &cancel)
            .expect("publish second report");

        assert_ne!(first, second, "repeated saves must use unique names");

        let reports = paths.root.join("reports");

        assert_eq!(first.parent(), Some(reports.as_path()));
        assert_eq!(second.parent(), Some(reports.as_path()));

        let name = first
            .file_name()
            .and_then(|name| name.to_str())
            .expect("report file name");

        assert!(name.starts_with("usage-report-"));
        assert!(name.ends_with(".html"));

        assert_eq!(
            fs::read_to_string(&first).expect("read first"),
            "<!DOCTYPE html><p>first</p>"
        );
        assert_eq!(
            fs::read_to_string(&second).expect("read second"),
            "<!DOCTYPE html><p>second</p>"
        );
        assert_eq!(mode(&first), 0o600);
        assert_eq!(mode(&second), 0o600);
        assert_eq!(mode(&reports), 0o700);

        let entries = fs::read_dir(&reports)
            .expect("reports directory")
            .collect::<Result<Vec<_>, _>>()
            .expect("read reports entries");

        assert_eq!(entries.len(), 2, "temporary or duplicate files were left");
    }

    #[test]
    fn metrics_report_cancellation_and_errors_never_publish() {
        let dir = TempDir::new().expect("temp dir");
        let paths = test_paths(&dir);
        let cancelled = CancellationToken::new();

        cancelled.cancel();

        assert!(matches!(
            publish_report(&paths, "<!DOCTYPE html>", &cancelled),
            Err(ReportError::Cancelled)
        ));
        assert!(
            !paths.root.join("reports").exists(),
            "cancellation before publication created report state"
        );

        // Cancellation after a previous report still publishes nothing new.
        let ok = publish_report(
            &paths,
            "<!DOCTYPE html><p>existing</p>",
            &CancellationToken::new(),
        )
        .expect("publish valid report");

        assert!(matches!(
            publish_report(&paths, "<!DOCTYPE html><p>cancelled</p>", &cancelled),
            Err(ReportError::Cancelled)
        ));

        let reports = paths.root.join("reports");
        let entries = fs::read_dir(&reports)
            .expect("reports directory")
            .collect::<Result<Vec<_>, _>>()
            .expect("read report entries");

        assert_eq!(entries.len(), 1);
        assert_eq!(
            fs::read_to_string(&ok).expect("read existing"),
            "<!DOCTYPE html><p>existing</p>"
        );

        // A path collision where reports is a regular file is a write failure.
        let broken_dir = TempDir::new().expect("temp dir");
        let broken = test_paths(&broken_dir);

        fs::create_dir_all(&broken.root).expect("state root");
        fs::write(broken.root.join("reports"), b"not a directory").expect("blocking file");

        assert!(matches!(
            publish_report(&broken, "<!DOCTYPE html>", &CancellationToken::new()),
            Err(ReportError::ReportsDirectory(_))
        ));
        assert_eq!(
            fs::read(broken.root.join("reports")).expect("blocking file intact"),
            b"not a directory"
        );

        // Invalid layout responses and unsupported snapshots never publish.
        let flow_dir = TempDir::new().expect("temp dir");
        let flow_paths = test_paths(&flow_dir);
        let flow = ReportLayoutV1::parse("{not json")
            .and_then(|layout| render_report(&sample_snapshot(), &layout))
            .and_then(|html| publish_report(&flow_paths, &html, &CancellationToken::new()));

        assert!(flow.is_err());
        assert!(!flow_paths.root.join("reports").exists());

        let mut future = sample_snapshot();
        future.schema_version = 2;

        assert!(matches!(
            render_report(&future, &all_sections_layout()),
            Err(ReportError::UnsupportedSnapshotVersion(2))
        ));
    }

    #[test]
    fn metrics_report_missing_is_not_zero() {
        let layout = all_sections_layout();
        let snapshot = bare_snapshot();
        let html = render_report(&snapshot, &layout).expect("render empty snapshot");

        assert!(html.contains("—"));
        assert!(html.contains("Input tokens"));
        assert!(!html.contains("<th scope=\"row\">Input tokens</th><td class=\"num\">0</td>"));
        assert!(html.contains("<th scope=\"row\">Input tokens</th><td class=\"num\">—</td>"));
        assert!(html.contains("<th scope=\"row\">Reported USD</th><td class=\"num\">—</td>"));
        assert!(
            html.contains("<th scope=\"row\">Failure rate (0..1)</th><td class=\"num\">—</td>")
        );
        assert!(!html.contains("<th scope=\"row\">Failure rate (0..1)</th><td class=\"num\">0"));

        let mut zero = bare_snapshot();
        zero.totals.charges.reported_usd = decimal_total("0", 1, 1);

        let mut unavailable = Total::default();
        unavailable.record(None);
        zero.totals.charges.unavailable = unavailable;

        let html = render_report(&zero, &layout).expect("render zero and unavailable");

        assert!(html.contains("<th scope=\"row\">Reported USD</th><td class=\"num\">0</td>"));
        assert!(
            html.contains("<th scope=\"row\">Unavailable</th><td class=\"num\">— (0/1 known)</td>")
        );

        // The same layout renders values from whichever snapshot is frozen.
        let mut first = bare_snapshot();
        first.totals.input_tokens = u64_total(42000, 1, 1);

        let mut second = bare_snapshot();
        second.totals.input_tokens = u64_total(12345, 1, 1);

        let first_html = render_report(&first, &layout).expect("render first");
        let second_html = render_report(&second, &layout).expect("render second");

        assert!(first_html.contains("42000"));
        assert!(!first_html.contains("12345"));
        assert!(second_html.contains("12345"));
        assert!(!second_html.contains("42000"));
    }

    #[test]
    fn metrics_report_layout_controls_presentation_not_values() {
        let snapshot = sample_snapshot();
        let ink = ReportLayoutV1::parse(MINIMAL_LAYOUT_JSON).expect("valid ink layout");
        let ocean = ReportLayoutV1::parse(
            r#"{"schema_version":1,"palette":"ocean","sections":[{"id":"coverage","chart":"table","grouping":"none"},{"id":"summary","chart":"table","grouping":"none"}]}"#,
        )
        .expect("valid ocean layout");

        let ink_html = render_report(&snapshot, &ink).expect("render ink");
        let ocean_html = render_report(&snapshot, &ocean).expect("render ocean");

        let ink_summary = ink_html.find("id=\"summary\"").expect("ink summary");
        let ink_coverage = ink_html.find("id=\"coverage\"").expect("ink coverage");
        let ocean_summary = ocean_html.find("id=\"summary\"").expect("ocean summary");
        let ocean_coverage = ocean_html.find("id=\"coverage\"").expect("ocean coverage");

        assert!(ink_summary < ink_coverage);
        assert!(ocean_coverage < ocean_summary);
        assert_ne!(ink_html, ocean_html);
        assert!(ink_html.contains("#2d5f8b"));
        assert!(ocean_html.contains("#0e7490"));

        for html in [&ink_html, &ocean_html] {
            assert!(html.contains("<h2>Summary</h2>"));
            assert!(html.contains("<h2>Coverage</h2>"));
            assert!(html.contains("42000"));
            assert!(html.contains("0.00042"));
        }

        let all = render_report(&snapshot, &all_sections_layout()).expect("render all sections");

        assert!(all.contains("class=\"bar-fill\""));
        assert!(all.contains("<circle"));
        assert!(all.contains("<h2>Tools</h2>"));
        assert!(all.contains("<h2>Performance</h2>"));
        assert!(all.contains("Serialized UTF-8 bytes"));
        assert_eq!(
            all,
            render_report(&snapshot, &all_sections_layout()).expect("render again")
        );

        let weekly = ReportLayoutV1::parse(
            r#"{"schema_version":1,"palette":"mono","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"trends","chart":"bar","grouping":"week"}]}"#,
        )
        .expect("valid weekly layout");
        let weekly_html = render_report(&snapshot, &weekly).expect("render weekly bar");

        assert!(weekly_html.contains("2026-W51"));
        assert!(weekly_html.contains("class=\"bar-fill\""));
        assert!(!weekly_html.contains("2026-12-14"));
    }

    #[test]
    fn metrics_report_zero_trends_are_not_missing_and_titles_follow_timezone() {
        let line_layout = ReportLayoutV1::parse(
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"trends","chart":"line","grouping":"day"}]}"#,
        )
        .expect("valid line layout");
        let bar_layout = ReportLayoutV1::parse(
            r#"{"schema_version":1,"palette":"ink","sections":[{"id":"summary","chart":"table","grouping":"none"},{"id":"coverage","chart":"table","grouping":"none"},{"id":"trends","chart":"bar","grouping":"day"}]}"#,
        )
        .expect("valid bar layout");

        // Missing buckets stay missing, not a zero baseline.
        let missing = bare_snapshot();
        let missing_html = render_report(&missing, &line_layout).expect("render missing trends");
        assert!(
            missing_html.contains("No trend buckets recorded."),
            "{missing_html}"
        );
        assert!(!missing_html.contains("<polyline"), "{missing_html}");

        // A recorded all-zero bucket is a known zero: keep the inert chart and
        // its table row instead of reporting missing measurements.
        let mut zero = bare_snapshot();
        zero.trends.timezone = "America/New_York".to_owned();
        zero.trends.daily.push(TrendBucket {
            bucket: "2026-12-14".to_owned(),
            starts_at: 1_797_206_400,
            totals: UsageTotalsV1::default(),
        });

        let line_html = render_report(&zero, &line_layout).expect("render zero line");
        assert!(line_html.contains("<circle"), "{line_html}");
        assert!(
            line_html.contains("Daily America/New_York buckets"),
            "{line_html}"
        );
        assert!(!line_html.contains("Daily UTC buckets"), "{line_html}");
        assert!(
            !line_html.contains("No measured trend values."),
            "{line_html}"
        );
        assert!(line_html.contains("2026-12-14"), "{line_html}");

        let mut multiple = zero.clone();
        let mut next = multiple.trends.daily[0].clone();
        next.bucket = "2026-12-15".to_owned();
        next.starts_at += 86_400;
        multiple.trends.daily.push(next);
        assert!(
            render_report(&multiple, &line_layout)
                .unwrap()
                .contains("<polyline")
        );

        let bar_html = render_report(&zero, &bar_layout).expect("render zero bar");
        assert!(bar_html.contains("class=\"bar-fill\""), "{bar_html}");
        assert!(bar_html.contains(">0</span>"), "{bar_html}");

        // An empty timezone uses the same UTC label as the panel.
        let mut utc = bare_snapshot();
        utc.trends.daily.push(TrendBucket {
            bucket: "2026-12-14".to_owned(),
            starts_at: 1_797_206_400,
            totals: UsageTotalsV1::default(),
        });
        let utc_html = render_report(&utc, &line_layout).expect("render UTC fallback");
        assert!(utc_html.contains("Daily UTC buckets"), "{utc_html}");
        assert!(
            utc_html.contains("Time bucket timezone: <code>UTC</code>"),
            "{utc_html}"
        );
    }
}
