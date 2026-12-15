# Usage metrics schema (v1)

`dx` records local usage measurements in owner-only state under
`$XDG_STATE_HOME/dx`, reduces them into one offline `UsageSnapshotV1`, and uses
that same snapshot for the usage panel, saved HTML reports, and evaluation
exports. The existing journal and usage ledger remain authoritative for
dispatch and billing; measurements add correlation, timing, tool, coverage,
context, and trend detail without replacing them.

This document defines the public contract. Provider quota limits are separate
from the offline snapshot and are documented with the limits implementation.
`dx usage --format json [--session <id>]` is the offline export command: it
prints exactly one `UsageSnapshotV1` for all locally recorded sessions by
default, or for one session and its attributable children with `--session`.
`--json` is accepted as shorthand for `--format json` and emits the same
snapshot schema. `dx usage --rebuild` remains the separate ledger maintenance
action.

## Conventions

- **Schema version.** Every measurement line and snapshot carries
  `schema_version: 1`. Field names are `snake_case`.
- **Missing is not zero.** A missing value is `null` (or, for optional
  envelope fields, absent). An explicit zero reported by a provider is a known
  value. `Total<T>` keeps `value`, `partial`, `known`, and `eligible` so a
  partial subtotal is exact for the readings that were known.
- **Units.** Timestamps are Unix seconds in UTC. Durations and intervals are
  monotonic elapsed milliseconds (`*_ms`) measured with a monotonic clock,
  never reconstructed from wall-clock timestamps. Token counts are the
  provider-reported values. Byte counts are serialized UTF-8 byte lengths.
  Money is an exact decimal string in USD, never a floating-point number.
  Rates (`performance.failure_rate` and
  `performance.cache_read_fraction`) are fractions from `0.0` through `1.0`;
  context shares are percentages from `0` through `100`.
- **Empty denominators yield null.** A rate, average, percentile, or share
  with no eligible/known samples is `null`, not `0`. The sample count says how
  many readings contributed.
- **Additive compatibility.** Within `schema_version: 1`, new optional object
  fields and new object keys may be added; readers ignore unknown object
  fields and tolerate absent optional fields as null. Field order is never
  significant. Changing the meaning or unit of a field, removing a field, or
  changing the enum value sets requires a new `schema_version`.
- **Privacy.** Measurements store identifiers, provider/model/route names,
  counts, byte lengths, durations, and outcome words. They never store prompts,
  assistant text, tool arguments, tool results, commands, paths from arguments,
  headers, credentials, account ids, provider error bodies, or raw request
  payloads. Tool measurements carry serialized byte lengths only.
- **Local correlation identities.** Ids are local keys shared with the
  journal and ledger, never timestamps. A request key is
  `(session_id, request_id)`. A provider `generation_id` is the existing
  billing-deduplication identity and is separate from pump-visible transport
  attempts. For child-agent work, the ledger join uses the owning parent/root
  session id that holds the child journal and ledger entry, not the provider
  wire session id (`<session>-<agent>`); `agent` distinguishes the member.

### Counts are different units

Do not substitute one for another:

| Count | Identity | Meaning |
| --- | --- | --- |
| Logical request | `(session_id, request_id)` | One merged request identity in the journal/ledger, regardless of transport retries. |
| Pump-visible transport attempt | `request_id` plus attempt ordinal counted in `attempts` | One send attempt observed at dx's streaming response boundary, including each retry pass dx starts. `retries = max(attempts - 1, 0)` for a logical request. |
| Billable provider generation | non-empty `generation_id` | One provider-reported generation identity, counted separately by distinct id. |
| Tool call | `(session_id, call_id)` plus optional `parent_call_id` | One model tool call observation; direct when no parent, nested when a parent call exists, and blocked when `dispatched` is false. |

Billing keeps the existing `usage::summarize` merge rule: records merge by
`(session_id, request_id)`. Two distinct requests remain two distinct billable
requests even when the provider gives them the same `generation_id`; the
collision is surfaced as a duplicate generation, never by dropping a request.
A repeated record for the same request identity adds nothing. Generation
identities are counted separately from requests and pump-visible attempts.

`attempts` is counted at dx's streaming response boundary, after request-body
and credential preflight. Redirects or implicit resends performed inside the
HTTP client (for example a proxied client following a redirect or retrying a
transport error) happen below that boundary and are not counted as separate
attempts.

A failed attempt that is retried is not a terminal request failure. A missing
terminal record is `unresolved`, never a success.

## Charge provenance

`ChargeSource` is the source of a charge amount:

| Value | Meaning |
| --- | --- |
| `reported_usd` | The provider reported USD cost in the standard cost field (for example OpenRouter). A reported zero is a known `"0"`. |
| `go_allowance` | OpenCode Go's subscription `allowance` charge. This is the amount that moved against the allowance. |
| `go_list_cost_fallback` | OpenCode Go's pay-as-you-go `list_cost`, used only when the allowance was absent. |
| `legacy_unknown` | A historical record with a cost amount but no provenance. The amount is preserved but is not treated as reported cash. |
| `unavailable` | No charge was reported at all; for example ChatGPT responses carry no API cost. The amount is `null`. |

Existing Go budget behavior is unchanged: the provider selects the allowance,
falls back to list cost when allowance is absent, and a non-zero standard cost
still wins. The snapshot displays allowance and fallback separately under
`go_allowance` and `go_list_cost_fallback` instead of mixing them. Old journal
and ledger records without `charge_source` deserialize as provenance-free and
are classified as `legacy_unknown` (or `unavailable` when no cost exists), never
as `reported_usd`. A stored `unavailable` source paired with a non-null cost is
normalized to `legacy_unknown`; `unavailable` only ever carries a null amount.

## `Total<T>` objects

Every total field in a snapshot is serialized as:

```json
{"value": 42000, "partial": true, "known": 13, "eligible": 14}
```

- `value`: the exact known subtotal, or `null` if no reading was known.
- `partial`: `true` when `known < eligible`; a reading that should have counted
  was unknown or unparseable.
- `known`: number of readings that contributed a value.
- `eligible`: number of readings offered, including unknown ones.

All four fields are required. Deserialization rejects missing counts, a
`partial` flag that disagrees with `known < eligible`, `known > eligible`, or a
`value` whose presence disagrees with `known`; it never repairs inconsistent
counts by inventing evidence.

A token or charge subset is never added to an unrelated total. Cache read,
cache write, and reasoning tokens are reported in their own fields and are not
added to input/output totals. Tool observations have byte counts and durations,
never dollar allocations.

## `MeasurementV1`

One measurement is one JSONL line. It is tagged by `kind` and always carries
`schema_version: 1`:

```json
{"schema_version":1,"kind":"request","session_id":"session-a","root_session_id":"session-a","agent":"root","turn":0,"timestamp":1797249600,"outcome":"ok","elapsed_ms":900,"request_id":"run-0-1","attempts":1,"generation_id":"gen-a","route":"openrouter","model":"vendor/model","purpose":"turn","input_tokens":120,"output_tokens":30,"cache_read_tokens":64,"cache_write_tokens":16,"reasoning_tokens":12,"charge_usd":"0.00042","charge_source":"reported_usd","first_delta_ms":120,"generation_ms":780,"context":{"instructions":1000,"tool_definitions":2000,"conversation":3000,"tool_calls":1000,"tool_results":2500,"summary":500,"other":0,"excluded":4096}}
```

### Common envelope

All three `kind` variants flatten the same envelope fields at the top level:

| Field | Type | Nullable | Units / meaning |
| --- | --- | --- | --- |
| `schema_version` | integer | no | Always `1` in this contract. |
| `kind` | string | no | `request`, `tool`, or `gap`. |
| `session_id` | string | no | Session whose local state holds the measurement. |
| `root_session_id` | string | yes | Owning root session when known. For root session records this is normally the same as `session_id`; for child work it is the root; absent when unknown. |
| `agent` | string | no | Local agent id (`root` or a member id). |
| `turn` | integer | yes | Turn index within the session when the record belongs to a turn. |
| `timestamp` | integer | yes | Wall-clock start time in Unix seconds; absent when unknown. |
| `outcome` | string | no | Terminal outcome (`ok`, `error`, `cancelled`, `denied`, `unresolved`, `not_executed`, `other`). |
| `elapsed_ms` | integer | yes | Monotonic elapsed milliseconds; absent when timing was not measured. |

### `request` measurement

One record describes one logical request, including any permitted transport
retries. It correlates with the journal and ledger through
`RequestKey { session_id, request_id }`.

| Field | Type | Nullable | Units / meaning |
| --- | --- | --- | --- |
| `request_id` | string | no | Local logical request id shared with the journal and ledger. |
| `attempts` | integer | no | Pump-visible transport attempts made for this logical request (`0` if none were sent). |
| `generation_id` | string | yes | Provider generation identity for billing deduplication, when reported. |
| `route` | string | yes | Billing route id when known (`openrouter`, `opencode-go`, `chatgpt`). |
| `model` | string | no | Model id the request named. |
| `purpose` | string | no | `turn`, `compaction`, `warming`, `btw`, `report`, or `legacy_unknown`. |
| `input_tokens`, `output_tokens` | integer | yes | Provider-reported token counts. |
| `cache_read_tokens`, `cache_write_tokens` | integer | yes | Provider-reported cache subsets; never added to input/output totals. |
| `reasoning_tokens` | integer | yes | Provider-reported reasoning subset of output; never added to totals. |
| `charge_usd` | string | yes | Exact decimal USD charge; `"0"` is a reported zero and is distinct from `null`. |
| `charge_source` | string | no | Effective `ChargeSource`; `unavailable` when `charge_usd` is null. |
| `first_delta_ms` | integer | yes | Monotonic ms from request start to the first nonempty generated delta. |
| `generation_ms` | integer | yes | Monotonic ms from the first nonempty generated delta to terminal response. |
| `context` | object | yes | `ContextBucketCounts` for this logical submission, counted once even when transport retried. |

`first_delta_ms` and `generation_ms` are only present when measured; output
tokens/s is computed only over requests with a valid measured generation
window.

### `tool` measurement

```json
{"schema_version":1,"kind":"tool","session_id":"session-a","root_session_id":"session-a","agent":"root","turn":0,"timestamp":1797249600,"outcome":"ok","elapsed_ms":8,"call_id":"call-1","name":"read_file","dispatched":true,"arguments_bytes":25,"result_bytes":12800,"truncated":false}
```

| Field | Type | Nullable | Units / meaning |
| --- | --- | --- | --- |
| `call_id` | string | no | Local tool call identity shared with dispatch/result journals. |
| `parent_call_id` | string | yes | Present when nested under an outer codemode call; absent for direct calls. |
| `name` | string | no | Canonical tool name (`read_file`, `codemode`, `mcp__server__tool`, ...). |
| `dispatched` | boolean | no | `false` for a blocked/denied proposal that never reached a tool body; `true` after dispatch. |
| `arguments_bytes` | integer | yes | Serialized argument byte length, when known. |
| `result_bytes` | integer | yes | Serialized result byte length, when known. |
| `truncated` | boolean | yes | Whether the result was truncated, when known. |

A dispatched call with no terminal result is recorded as `outcome:
"unresolved"` (or synthesized during reduction from journal evidence), never
as `ok`. Cancelled, failed, denied, and unresolved calls retain distinct
outcomes. A blocked, denied, or otherwise not-executed call never started, so
its `timestamp` and `elapsed_ms` are absent rather than stamped with
cancellation or finalization time. A `bash` invocation is one tool call, not
its subprocesses.

### `gap` measurement

```json
{"schema_version":1,"kind":"gap","session_id":"session-a","root_session_id":"session-a","agent":"root","timestamp":1797249600,"outcome":"unresolved","metric":"tool","reason":"overflow","dropped":3}
```

| Field | Type | Nullable | Units / meaning |
| --- | --- | --- | --- |
| `metric` | string | no | `request`, `tool`, `context`, `usage`, or `all`. |
| `reason` | string | no | `overflow`, `flush_failed`, `truncated_tail`, `malformed_tail`, `missing_metrics`, or `other`. |
| `dropped` | integer | no | Number of affected records. A `flush_failed` marker can have `0` when the batch was retained and no loss is known. Each marker contributes at least one gap to the affected coverage counters and makes `complete` false; gap counts are not counts of lost requests. |

Offline scans stream up to 256 MiB across sources and accept lines up to
16 MiB. Exceeding either limit records an overflow gap. Rebuild refuses to
replace the ledger on incomplete journal or ledger reads, including unknown
versions, and preserves bills no longer backed by a journal. Legacy usage
lines without request IDs remain separate attempts even when identical;
there is no reliable way to distinguish retries from equal bills.

Gaps describe incomplete measurement coverage; they are not requests and add
nothing to request/token/charge totals. `outcome` is `unresolved` because the
missing measurements' outcomes are unknown.

### `ContextBucketCounts`

All fields are serialized UTF-8 byte counts (unsigned integers, default `0`):
`instructions`, `tool_definitions`, `conversation`, `tool_calls`,
`tool_results`, `summary`, `other`, and `excluded`. The buckets are disjoint.
`excluded` holds unsupported media or framing (for example image base64) and is
kept out of the share denominator. These are relative size estimates, not
provider token counts.

## `UsageSnapshotV1`

`UsageSnapshotV1` is the only external metrics format the evaluation runner
needs. Its top-level keys are stable for schema version 1:

| Key | Type | Meaning |
| --- | --- | --- |
| `schema_version` | integer | `1`. |
| `scope` | object | `{"kind":"session","session_id":"..."}` or `{"kind":"all_time"}`. |
| `coverage` | object | Snapshot time, session count, known date range, completeness, unknown dates/agents, and per-metric coverage counters. |
| `totals` | object | `UsageTotalsV1`: logical requests, physical attempts, retries, failures, billable generations, token totals, and charges by source. |
| `by_model` | array | `ModelBreakdown` rows (`route` optional, `model`, flattened `UsageTotalsV1`). |
| `by_agent` | array | `AgentBreakdown` rows (`agent` nullable for unknown legacy attribution, flattened `UsageTotalsV1`). |
| `by_purpose` | array | `PurposeBreakdown` rows (`purpose`, flattened `UsageTotalsV1`). Agents and purposes are different dimensions, not additive totals. |
| `tools` | array | `ToolBreakdown` rows. |
| `performance` | object | `Performance` speed and reliability. |
| `context_estimates` | object | `ContextEstimate` composition estimate. |
| `trends` | object | `Trends` daily and weekly UTC buckets. |

### `Coverage`

| Field | Type | Nullable | Meaning |
| --- | --- | --- | --- |
| `generated_at` | integer | no | Unix seconds when the snapshot was computed. |
| `sessions` | integer | no | Root sessions included in the scope. |
| `earliest_at`, `latest_at` | integer | yes | Earliest/latest known original record timestamp (Unix seconds). |
| `complete` | boolean | no | `false` when a source was unreadable or a gap/overflow/truncation was recorded. |
| `gap_reasons` | object | yes | Counts by reason, omitted when empty. Each billed root without a sidecar contributes one `missing_metrics` gap. |
| `unknown_timestamps` | integer | no | Included records whose original timestamp was unknown. |
| `unknown_agents` | integer | no | Included records whose agent attribution was unknown. |
| `metrics` | object | no | Per-metric `{"known","eligible","gaps"}` counters. Common keys are `requests`, `request_timing`, `tokens`, `charges`, `tools`, `context`, `dates`, and `agents`; readers ignore unknown metric names. |

Session scope includes resumed history and attributable children, with a
separate agent breakdown; a member is never counted in two roots. All-time scope
includes every locally recorded session across projects. Coverage distinguishes
missing timing or sidecar data from a known zero.

### `UsageTotalsV1` and `ChargesBySource`

`UsageTotalsV1` fields:

- `logical_requests` (integer): distinct merged logical requests.
- `physical_attempts`, `retries`, `failures`, `billable_generations`
  (`Total<u64>`): request counts in their own units. A reading without
  measurement data or without a generation id is unknown and makes the total
  partial instead of inventing a value.
- `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`,
  `reasoning_tokens` (`Total<u64>`): provider-reported token totals.
- `charges` (`ChargesBySource`): `reported_usd`, `go_allowance`,
  `go_list_cost_fallback`, `legacy_unknown`, and `unavailable`, each a
  `Total<Decimal>` with exact string values. An unavailable charge has `value:
  null` and records its count in `eligible`.

### `ToolBreakdown`

| Field | Type | Meaning |
| --- | --- | --- |
| `name` | string | Canonical tool name. |
| `direct`, `nested` | integer | Dispatched observations split by absent/present `parent_call_id`. |
| `blocked` | integer | Denied/blocked proposals that never dispatched. |
| `ok`, `error`, `cancelled`, `denied`, `unresolved`, `not_executed`, `other` | integer | Outcome counts over all observations; outcomes sum to `direct + nested + blocked`. |
| `duration` | object | `{"p50_ms": number|null, "p95_ms": number|null, "samples": integer}` over measured monotonic tool durations. |
| `argument_bytes`, `result_bytes` | `Total<u64>` | Serialized byte lengths; known partial subtotals preserved. |
| `truncated_results` | integer | Results marked truncated where truncation was known. |

### `Performance`

| Field | Type | Nullable | Meaning |
| --- | --- | --- | --- |
| `request_duration` | `DurationStats` | p50/p95 null with no samples | Measured request durations in ms, with `samples`. |
| `tool_duration` | `DurationStats` | p50/p95 null with no samples | Measured tool durations in ms, with `samples`. |
| `time_to_first_delta` | `DurationStats` | p50/p95 null with no samples | Measured time to first nonempty generated delta, with `samples`. |
| `output_tokens_per_second` | number | yes | Output tokens divided by valid measured generation windows; null with no samples. |
| `output_speed_samples` | integer | no | Number of valid generation windows. |
| `failure_rate` | number | yes | Failed terminal logical requests divided by terminal logical requests (0..1); null when no terminal requests. |
| `terminal_requests` | integer | no | Terminal logical requests in the denominator. |
| `cache_read_fraction` | number | yes | Known compatible cache-read tokens divided by known compatible input tokens (0..1); null with no samples or zero denominator. |
| `cache_samples` | integer | no | Requests with compatible known counts. |

Unmeasured durations are excluded from percentiles; old journals without
timings never make speed look faster. Nested or concurrent timings are never
summed into user wall time.

### `ContextEstimate`

```json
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
}
```

`method` identifies the estimator (`serialized_utf8_bytes_v1` in v1) and
`version` versions that method; a future tokenizer must use a distinct method
or version. In v1, text fields (message text, instructions, names,
descriptions, and tool-call arguments) count their raw UTF-8 byte length, not
JSON-escaped wire bytes, while tool schema `parameters` count their compact
serialized JSON byte length. Structural framing — message roles, part types,
call ids, tool wrapper flags, provider control fields such as model, stream,
reasoning, and caching keys, and ChatGPT namespace metadata — is omitted from
every bucket and is not added to `excluded`. `excluded` counts unsupported
media or non-text parts and unrecognized structures, such as images measured by
data-URL byte length without scanning base64. Bucket counts are summed across
covered requests before dividing, never averaged from per-request percentages.
Excluded bytes are outside the denominator; when covered bytes are zero every
non-excluded percent is null. The labels are **estimated context share by
serialized text size, not billed tokens**, and are never converted to dollars.

### `Trends`

`timezone` is `UTC` in v1 and `coverage_start` is the earliest known original
record timestamp (nullable). `daily` buckets use UTC dates `YYYY-MM-DD`;
`weekly` buckets use ISO-week labels `YYYY-Www` with Monday start. Each
`TrendBucket` has `bucket`, `starts_at` (Unix seconds at UTC midnight), and the
same flattened `UsageTotalsV1` fields as the snapshot. Dates derive from
original records, never from rebuild time.

### Pinned snapshot example

<!-- snapshot-example:start -->
```json
{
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
}
```
<!-- snapshot-example:end -->

## Reduction rules that consumers can rely on

- Share the existing `usage::summarize` billing rules instead of recomputing
  billing in UI or report code. Merge usage by `(session_id, request_id)`;
  preserve distinct billable requests even when provider generation ids
  collide, and count generation identities separately. Join measurements by
  stable identity (`RequestKey`, `call_id`, `parent_call_id`), never by
  position or timestamp. Child measurements join the ledger on the owning
  parent session id, not the wire session id.
- Repeated records for the same request identity are deduplicated once; distinct
  billable requests remain. Rebuild must produce the same totals from the same
  journals and measurements.
- Historical journals without timings or sidecars still contribute known
  tokens and charges; missing timing stays unknown and is excluded from
  percentile and speed windows. Old records without provenance stay
  `legacy_unknown` or `unavailable`, not cash.
- Daily and weekly trends derive dates from original records in UTC, never
  rebuild time. All-time scope includes child sessions without double-counting
  a member in two roots.
- `MeasurementV1` is stored in owner-only session state beside the journal;
  `UsageSnapshotV1` is the only format needed by the eval runner. Quota limits
  are not part of this snapshot and are never fetched during export or evals.

## Usage panel and saved HTML reports

### Panel scope

`/usage` opens a local, offline panel. **Session** is the default and covers
the current session including resumed history and attributable child agents;
**All time** covers every locally recorded session across projects. Child
records join the owning root session and are never counted in two roots. The
Models, Agents, Purpose, Tools, Performance, Context, and Trends sections are
different dimensions: agents and purposes are not additive totals, and a
report-origin request is labelled `report generation` rather than normal work.

The panel loads its snapshot from local state only. Opening it also asks the
selected subscription route for current limits, independently of the chosen
scope; limits never affect historical totals or trigger a snapshot refresh.
The panel shows missing values as `—`, partial known subtotals as marked (`+`
in the panel, with known/eligible counts in HTML), and reported zero as zero.

### Explicit `R` report flow

Pressing `R` in the panel is the only way to generate a saved HTML report. The
panel states that aggregate usage data goes to the active model and may incur
usage. `R` is ignored while the snapshot is loading and while a report request
is already in flight. Scope changes and closing the panel cancel an in-flight
report; a cancelled, invalid, or failed request creates no file.

The report uses the panel's frozen snapshot for the selected scope. The
snapshot is sent as a separate bounded request (24 KiB prompt cap, 8 KiB layout
response cap) with one user message, no conversation history, no session
correlation id, no tools, no local paths, no account details, no call IDs, and
no quota payloads. OpenCode Go requires a session header; each report gets a
fresh random value unrelated to the conversation. It asks for a report design only. Model, agent, tool, and
route labels are replaced by opaque pseudonyms before sending; only safe
aggregate counts, fixed labels, and allowlisted coverage names leave the
process.

Report generation is one-shot: automatic transport retries (including route
retry classes) are disabled, no fallback model is used, and a rejected or
cancelled request is never replayed. The request is accounted as report
generation after the snapshot was frozen: its usage record uses `kind:
"report"`, its measurement uses `purpose: "report"`, and observed usage is
preserved on failure or cancellation. The frozen snapshot itself does not
include this later report-generation request, and the flow creates no
conversation turn, transcript entry, or user-visible message.

### Local layout and HTML contract

The model returns only `ReportLayoutV1`: a schema version, one of the fixed
palettes, and an ordered list of allowed section IDs with chart type and
grouping. `summary` and `coverage` are required; unknown fields, labels,
numbers, HTML, CSS, URLs, scripts, duplicate sections, oversized layouts, and
invalid chart/grouping combinations are rejected. Every displayed value is
bound locally from the frozen snapshot, every snapshot string is HTML-escaped,
and no model-provided markup is rendered.

Saved reports are self-contained HTML with a restrictive CSP (`default-src 'none';` with scripts, images, connections, fonts, objects, bases, and forms denied; inline style allowed only for the local stylesheet), static local CSS, no scripts, links, forms, frames, remote assets, or images, and inert CSS-bar or inline-SVG line charts. A
recorded zero renders as a zero value and flat baseline; missing buckets render
as missing (`—` or a no-buckets notice), never as zero. The HTML contains only
aggregate snapshot data (including model, agent, tool, and route names from
the snapshot), never prompts, tool arguments, local paths, account details,
call IDs, or quota payloads.

Reports are written atomically under `$XDG_STATE_HOME/dx/reports/` as
`usage-report-<unix>-<uuid>.html`: the directory is created owner-only `0700`,
the temporary file is written and synced `0600`, published without
overwriting an existing name, and the directory entry is synced. Repeated
saves choose new names. The panel shows the saved path and never launches a
browser.

## Storage, privacy, estimation limits, and export compatibility

- **Storage.** State lives under `$XDG_STATE_HOME/dx`: session journals,
owner-only measurement sidecars `sessions/<id>/metrics.v1.jsonl`, the usage
ledger `usage/ledger.jsonl`, and saved reports `reports/usage-report-*.html`.
Measurement sidecars and report files are created lazily on first use with
owner-only permissions; a malformed or truncated measurement tail is recorded
as a gap, never guessed away.
- **Privacy.** Measurements store identifiers, names, counts, byte lengths,
durations, and outcome words only — never prompts, assistant text, tool
arguments, results, commands, paths from arguments, headers, credentials,
account IDs, provider error bodies, or raw request payloads. Report prompts
carry only safe aggregate numbers, fixed labels, and pseudonyms, and report
inputs or outputs are never logged. Report failures shown in the panel use
fixed messages rather than raw provider bodies.
- **Costs and estimation limits.** Charges remain exact decimal strings grouped
by source (`reported_usd`, `go_allowance`, `go_list_cost_fallback`,
`legacy_unknown`, `unavailable`); cache read/write and reasoning tokens are
never added to input/output totals, and tools never receive dollar
allocations. Context shares estimate relative serialized UTF-8 text size, not
provider tokens, and excluded bytes stay outside the denominator. Output speed
counts only measured generation windows; missing timings stay unknown, so old
journals without timings never make speed look faster. Failure rate and cache
fraction use only their stated terminal or compatible denominators; all
empty denominators are null, not zero.
- **Quota support.** Quota limits are not part of `UsageSnapshotV1` and are
never fetched for snapshots, saved reports, exports, or evals. Only the
selected subscription route is queried, and only when the panel opens; the
capability matrix below records what is documented for each route. OpenRouter
is pay-as-you-go and its key endpoint is not a subscription allowance, so it
is not queried; ChatGPT has no documented plan-usage endpoint, so no request is
made. Neither route falls back to a provider request to discover capacity.
- **Export compatibility.** `UsageSnapshotV1` is the single versioned snapshot
schema used by the panel, saved reports, the evaluation runner, and machine
JSON export (`dx usage --json`/`--format json`); there is no legacy JSON
renderer. Within `schema_version: 1`, only additive optional object fields and
new open metric keys are compatible; field order is never significant, while
changing a field's meaning or unit, removing a field, or changing enum value
sets requires a new `schema_version`. Old journals and ledger data remain
readable: historical backfill and `dx usage --rebuild` preserve old records and
classify records without provenance as `legacy_unknown` or `unavailable`, never
as reported cash.

## Subscription limits and capability matrix

Verified against public provider documentation on 2026-12-14. No live API
requests were made. The `/usage` panel queries only the currently selected
subscription route, on explicit panel open; it never polls, never queries
limits during export or evals, and never treats a model catalog, a per-request
charge, or an error response as remaining capacity.

| Route | Subscription? | Read-only quota source | Authorization scope | Rate limits | Reset semantics | Panel behavior |
| --- | --- | --- | --- | --- | --- | --- |
| OpenCode Go | Yes | `GET https://opencode.ai/inference/go/v1/usage` (`## Usage` and `## Usage limits` in <https://opencode.ai/docs/console/go/>) | `Authorization: Bearer <token>` using the same key as Go chat: on Go and Go Plus, the subscriber's personal API key or a service-account key; on Go Teams, any member's personal API key. Missing or invalid keys return `401`; keys Go does not cover return `403` (for example a workspace with no active Go subscription). | No endpoint-specific rate limit is documented. `429` is still handled; when it carries `Retry-After` delta-seconds, dx refuses to start another read until that wait has passed. Reads happen only on panel open; there is no polling and duplicate in-flight reads are shared. | One `rolling` meter for the 5-hour limit (20% of monthly allowance; the window starts on first use and lasts five hours; before it starts `resetsAt` is five hours from now), one `weekly` meter (50% of monthly allowance; resets Monday 00:00 UTC), and one `monthly` meter (resets every month of the billing cycle). `percent` is a whole number 0–100 of the limit used; `status` is `ok` or `rate-limited`; `resetsAt` is ISO 8601. | Available: one window per reported meter with unit `percent`, used percentage as reported, remaining percentage (`100 - used`, so zero remaining is explicit), optional reset instant parsed to Unix seconds (absent or unparseable stays absent), provider status, and fetch timestamp. |
| ChatGPT | Yes | None documented. The public documentation points users to the usage dashboard at <https://chatgpt.com/codex/settings/usage> or Codex `/status` (<https://learn.chatgpt.com/docs/pricing>, <https://learn.chatgpt.com/docs/sign-in-with-chatgpt>). The sign-in grant carries `openid profile email offline_access resource.invoke chatgpt.tokens.use.direct`, which authorizes inference and catalog access, not a documented usage endpoint. | Not applicable: no documented, authorized quota endpoint exists for this subscription. dx does not probe undocumented/private endpoints or issue a generation to discover capacity. | Not applicable. | Not applicable. | Unavailable, explicitly labelled, with zero network requests. |
| OpenRouter | No (pay-as-you-go API credits) | A read-only key endpoint is documented at `GET https://openrouter.ai/api/v1/key` (<https://openrouter.ai/docs/api_reference/limits>) returning `limit`, `limit_reset`, `limit_remaining`, `budgets`, and `effective_budget`, with `X-RateLimit-*` headers on some free-model/key-management errors. It is not a subscription allowance and this panel is scoped to subscription limits, so it is not queried. | Not queried. | Not queried. | Not queried (`limit_reset` is the key's own reset period when its per-key cap applies). | Unavailable, explicitly labelled, with zero network requests; `provider.base_url` is never contacted for limits. |

### Limits request safety

- Requests use the existing credential and proxy policy. The OpenCode Go base
  URL is fixed (`https://opencode.ai/inference/go`); its usage client uses the
  fixed-origin policy (no redirects, no implicit retries), so a credential
  cannot follow a redirect to another host.
- The encoded request token contains only the panel generation, canonical route
  id, and current authentication generation. No secret is part of the token,
  diagnostics, logs, or snapshot.
- Unsupported routes (OpenRouter and ChatGPT) and unconnected credentials make
  zero requests. 401, 403, 429, timeout, transport, and malformed-response
  failures carry fixed messages only: raw response bodies and provider error
  text are never shown, logged, or stored.
- A response is published only while its panel generation, route, and
  authentication generation still match. Closing the panel, switching the
  model/route, logging out, or changing credentials discards an in-flight read
  and labels the open view unavailable instead of showing stale data.
