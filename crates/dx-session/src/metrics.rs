//! Usage measurements, limits reads, and the offline reducer.
//!
//! `load_snapshot` is a blocking, offline read of journals, the usage ledger
//! and each root session's one `metrics.v1.jsonl` sidecar. Callers on a render
//! or driver thread should invoke it through `tokio::task::spawn_blocking`.
//! The derived snapshot is cached per source fingerprint so repeated reads with
//! unchanged sources are cheap and a rebuild or file replacement invalidates it.

pub(crate) mod history;
pub(crate) mod reduce;

pub(crate) mod limits;
pub(crate) mod sink;

pub(crate) use sink::SessionMetricsSink;

use std::sync::Arc;

use crate::session::SessionJournal;

/// Flush the selected session's measurement sink and journal at a shutdown or
/// session-switch boundary.
///
/// The journal barrier is bounded: a stalled filesystem may delay exit only up
/// to this limit and a failure is reported rather than trapping the process.
const JOURNAL_SYNC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Flush the selected session's measurement sink and sync its journal.
///
/// Every shutdown path calls this after pausing members and stopping managed
/// work, so state records written through the buffered append (member pauses,
/// reports, rosters, and swarm records) are put on disk before exit.
pub(crate) async fn flush_journal(journal: Option<&Arc<SessionJournal>>) {
    if let Some(journal) = journal {
        dx_core::metrics::flush_sink(Some(journal.metrics_sink())).await;

        match tokio::time::timeout(JOURNAL_SYNC_TIMEOUT, journal.sync()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(
                    session = journal.id().as_str(),
                    "could not flush the session journal at shutdown: {error}"
                );
            }
            Err(_) => {
                tracing::warn!(
                    session = journal.id().as_str(),
                    "timed out flushing the session journal at shutdown"
                );
            }
        }
    }
}

#[cfg(test)]
mod sink_tests {
    use std::collections::VecDeque;
    use std::sync::Arc;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use dx_core::agent::AgentConfig;
    use dx_core::metrics::{GapMetric, GapReason, MeasurementV1, Outcome};
    use dx_core::policy::Policy;
    use dx_core::provider::{
        FinishReason, ModelInfo, Provider, ProviderEvent, ProviderRequest, ProviderStream,
    };
    use dx_core::tool::{
        Tool, ToolCall, ToolContext, ToolError, ToolOutput, ToolRegistry, ToolSpec,
    };
    use dx_core::{Agent, AgentError, Mode};

    use crate::session::SessionJournal;
    use crate::state::StatePaths;
    use crate::usage::UsageLedger;

    struct CountingTool {
        calls: Arc<AtomicUsize>,
    }

    #[async_trait]
    impl Tool for CountingTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "bash".to_owned(),
                description: "counts invocations".to_owned(),
                parameters: serde_json::json!({"type": "object"}),
            }
        }

        fn effect(&self) -> dx_core::tool::ToolEffect {
            dx_core::tool::ToolEffect::Process
        }

        async fn execute(
            &self,
            _call: &ToolCall,
            _context: &ToolContext,
        ) -> Result<ToolOutput, ToolError> {
            self.calls.fetch_add(1, Ordering::SeqCst);

            Ok(ToolOutput::text("done"))
        }
    }

    struct ScriptedProvider {
        steps: Mutex<VecDeque<Vec<Result<ProviderEvent, dx_core::ProviderError>>>>,
    }

    #[async_trait]
    impl Provider for ScriptedProvider {
        async fn list_models(&self) -> Result<Vec<ModelInfo>, dx_core::ProviderError> {
            Ok(Vec::new())
        }

        fn stream(&self, _request: ProviderRequest) -> ProviderStream {
            let step = self.steps.lock().unwrap().pop_front().unwrap_or_default();

            Box::pin(futures_util::stream::iter(step))
        }
    }

    #[tokio::test]
    async fn metrics_unwritable_sink_tool_executes_once_and_reports_gap() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("project");
        std::fs::create_dir_all(&project).unwrap();
        let paths = StatePaths {
            root: temp.path().join("state"),
            sessions: temp.path().join("state/sessions"),
            usage: temp.path().join("state/usage"),
        };
        let ledger = Arc::new(UsageLedger::open(&paths));
        let journal = Arc::new(
            SessionJournal::create(
                &paths,
                &project,
                Some("openrouter:test/model".into()),
                Mode::Coding,
                dx_core::ReasoningEffort::Default,
                ledger,
            )
            .await
            .unwrap(),
        );
        let session_id = journal.id().to_string();
        let metrics_path = paths.metrics_path(&session_id);

        std::fs::create_dir_all(&metrics_path).unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let mut tools = ToolRegistry::new();

        tools.register(CountingTool {
            calls: Arc::clone(&calls),
        });
        let provider = Arc::new(ScriptedProvider {
            steps: Mutex::new(VecDeque::from([
                vec![
                    Ok(ProviderEvent::ToolCallComplete(ToolCall::new(
                        "call-1",
                        "bash",
                        serde_json::json!({"command": "echo CANARY"}),
                    ))),
                    Ok(ProviderEvent::Finished(FinishReason::ToolCalls)),
                ],
                vec![
                    Ok(ProviderEvent::TextDelta("finished".to_owned())),
                    Ok(ProviderEvent::Finished(FinishReason::Stop)),
                ],
            ])),
        });
        let mut config = AgentConfig::new("test/model", "system");

        config.agent_id = "root".to_owned();
        config.session_id = session_id.clone();
        config.owning_session_id = session_id.clone();
        config.request_namespace = session_id.clone();

        let agent = Agent::builder(
            provider,
            Arc::new(tools),
            Policy::new(Mode::Coding),
            config,
            ToolContext::new(project.clone(), project.clone()),
        )
        .journal(Some(journal.clone() as Arc<dyn dx_core::AgentJournal>))
        .metrics_sink(Some(journal.metrics_sink()))
        .build();
        let (sink, _events) = dx_core::BoundedEventSink::new(256);
        let emitter = sink.emitter(tokio_util::sync::CancellationToken::new());
        let mut conversation = dx_core::Conversation::new();

        conversation.push_user_text("run bash");

        let outcome = agent
            .run(
                &mut conversation,
                &emitter,
                &tokio_util::sync::CancellationToken::new(),
            )
            .await;

        assert!(!matches!(outcome, Err(AgentError::Journal(_))));
        assert_eq!(calls.load(Ordering::SeqCst), 1, "the tool ran exactly once");

        std::fs::remove_dir(&metrics_path).unwrap();
        dx_core::metrics::flush_sink(Some(journal.metrics_sink())).await;

        let records = std::fs::read_to_string(&metrics_path)
            .expect("recovered metrics sidecar")
            .lines()
            .map(|line| serde_json::from_str::<MeasurementV1>(line).expect("measurement line"))
            .collect::<Vec<_>>();
        let tools: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                MeasurementV1::Tool(tool) => Some(tool.clone()),
                _ => None,
            })
            .collect();

        assert_eq!(tools.len(), 1, "one tool observation: {tools:?}");
        assert_eq!(tools[0].name, "bash");
        assert!(tools[0].dispatched);
        assert_eq!(tools[0].envelope.outcome, Outcome::Ok);
        let arguments = serde_json::json!({"command": "echo CANARY"});
        assert_eq!(
            tools[0].arguments_bytes,
            Some(serde_json::to_vec(&arguments).unwrap().len() as u64)
        );
        assert_eq!(tools[0].result_bytes, Some(4));
        assert_eq!(tools[0].truncated, Some(false));
        let gaps: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                MeasurementV1::Gap(gap) => Some(gap),
                _ => None,
            })
            .collect();
        assert_eq!(gaps.len(), 1, "the failed flush is observable once");
        assert_eq!(gaps[0].reason, GapReason::FlushFailed);
        assert_eq!(gaps[0].metric, GapMetric::All);
        assert_eq!(
            gaps[0].dropped, 0,
            "the recovered tool observation is retained, not counted dropped"
        );
        let rendered = serde_json::to_string(&records).unwrap();
        assert!(!rendered.contains("CANARY"));
    }
}
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use dx_core::metrics::{UsageScope, UsageSnapshotV1};

use crate::state::StatePaths;

struct CachedSnapshot {
    root: PathBuf,
    scope_key: String,
    fingerprint: String,
    snapshot: UsageSnapshotV1,
}

static SNAPSHOT_CACHE: OnceLock<Mutex<Vec<CachedSnapshot>>> = OnceLock::new();

fn cache() -> &'static Mutex<Vec<CachedSnapshot>> {
    SNAPSHOT_CACHE.get_or_init(|| Mutex::new(Vec::new()))
}

fn scope_key(scope: &UsageScope) -> String {
    match scope {
        UsageScope::AllTime => "all_time".to_owned(),
        UsageScope::Session { session_id } => format!("session:{session_id}"),
    }
}

fn lookup(paths: &StatePaths, scope: &UsageScope, fingerprint: &str) -> Option<UsageSnapshotV1> {
    let key = scope_key(scope);
    let cache = cache().lock().unwrap_or_else(|poison| poison.into_inner());

    cache
        .iter()
        .find(|entry| {
            entry.root == paths.root && entry.scope_key == key && entry.fingerprint == fingerprint
        })
        .map(|entry| entry.snapshot.clone())
}

fn store(paths: &StatePaths, scope: &UsageScope, fingerprint: &str, snapshot: &UsageSnapshotV1) {
    let key = scope_key(scope);
    let mut cache = cache().lock().unwrap_or_else(|poison| poison.into_inner());

    cache.retain(|entry| !(entry.root == paths.root && entry.scope_key == key));
    cache.push(CachedSnapshot {
        root: paths.root.clone(),
        scope_key: key,
        fingerprint: fingerprint.to_owned(),
        snapshot: snapshot.clone(),
    });

    while cache.len() > 32 {
        cache.remove(0);
    }
}

/// Clear every cached snapshot.
///
/// The ledger rebuild calls this after replacing the ledger file; external
/// replacements are also detected because the source fingerprint includes
/// inode, device, length and modification time.
pub(crate) fn invalidate_snapshots() {
    if let Some(cache) = SNAPSHOT_CACHE.get() {
        cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clear();
    }
}

/// Reduce local history in `scope` into one versioned offline snapshot.
///
/// A missing state directory or session yields a valid empty snapshot; only a
/// session id that fails validation or an unlistable sessions directory is an
/// error. Malformed or torn records become coverage gaps instead of failing
/// the export. This function performs blocking filesystem I/O.
pub fn load_snapshot(paths: &StatePaths, scope: UsageScope) -> Result<UsageSnapshotV1, String> {
    let mut fingerprint = history::source_fingerprint(paths, &scope)?;

    if let Some(snapshot) = lookup(paths, &scope, &fingerprint) {
        return Ok(snapshot);
    }

    for attempt in 0..2 {
        let scan = history::scan_for_scope(paths, &scope)?;
        let snapshot = reduce::reduce(&scan, scope.clone());
        let after = history::source_fingerprint(paths, &scope)?;

        if after == fingerprint {
            store(paths, &scope, &after, &snapshot);

            return Ok(snapshot);
        }

        if attempt == 1 {
            return Ok(snapshot);
        }

        if let Some(snapshot) = lookup(paths, &scope, &after) {
            return Ok(snapshot);
        }

        fingerprint = after;
    }

    unreachable!("the snapshot load loop returns on its second attempt")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};

    use dx_core::metrics::{Outcome, UsageScope, UsageSnapshotV1};
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{invalidate_snapshots, load_snapshot};
    use crate::state::StatePaths;
    use crate::usage::UsageLedger;

    fn state() -> (TempDir, StatePaths) {
        let dir = TempDir::new().expect("state directory");
        let root = dir.path().join("state");

        (
            dir,
            StatePaths {
                sessions: root.join("sessions"),
                usage: root.join("usage"),
                root,
            },
        )
    }

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);

        fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        fs::write(path, contents).expect("write state file");
    }

    fn lines(values: Vec<Value>) -> String {
        let mut text = values
            .into_iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .join("\n");

        text.push('\n');
        text
    }

    fn header(session: &str, at: u64) -> Value {
        json!({
            "v": 1,
            "at": at,
            "kind": "header",
            "session_id": session,
            "project_root": "/project",
            "created_at": at,
            "model": "vendor/model",
            "mode": "coding"
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn usage(
        session_request: &str,
        model: &str,
        agent: &str,
        input: u64,
        output: u64,
        cost: Option<&str>,
        source: Option<&str>,
        generation: &str,
        at: Option<u64>,
    ) -> Value {
        let mut usage = json!({
            "input_tokens": input,
            "output_tokens": output,
            "generation_id": generation
        });

        if let Some(cost) = cost {
            usage["cost_usd"] = json!(cost);
        }

        if let Some(source) = source {
            usage["charge_source"] = json!(source);
        }

        let mut line = json!({
            "v": 1,
            "kind": "usage",
            "record": {
                "request_id": session_request,
                "model": model,
                "agent": agent,
                "kind": "turn",
                "usage": usage
            }
        });

        if let Some(at) = at {
            line["at"] = json!(at);
        }

        line
    }

    #[allow(clippy::too_many_arguments)]
    fn request_measurement(
        session: &str,
        agent: &str,
        request_id: &str,
        attempts: u32,
        outcome: Outcome,
        elapsed_ms: Option<u64>,
        first_delta_ms: Option<u64>,
        generation_ms: Option<u64>,
        input: Option<u64>,
        output: Option<u64>,
        context: Option<Value>,
    ) -> Value {
        let mut value = json!({
            "schema_version": 1,
            "kind": "request",
            "session_id": session,
            "root_session_id": session,
            "agent": agent,
            "turn": 0,
            "timestamp": 1797206400,
            "outcome": outcome,
            "request_id": request_id,
            "attempts": attempts,
            "route": "openrouter",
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

        if let Some(input) = input {
            value["input_tokens"] = json!(input);
        }

        if let Some(output) = output {
            value["output_tokens"] = json!(output);
        }

        if let Some(context) = context {
            value["context"] = context;
        }

        value
    }

    fn single_session_journal(paths: &StatePaths, id: &str, input: u64) -> PathBuf {
        let session = format!("sessions/{id}/journal.jsonl");

        write(
            &paths.root,
            &session,
            &lines(vec![
                header(id, 1797206400),
                usage(
                    "r1",
                    "vendor/model",
                    "root",
                    input,
                    2,
                    Some("0.1"),
                    Some("reported_usd"),
                    "gen-1",
                    Some(1797206400),
                ),
            ]),
        );

        paths.root.join(session)
    }

    fn without_generated_at(mut snapshot: UsageSnapshotV1) -> UsageSnapshotV1 {
        snapshot.coverage.generated_at = 0;
        snapshot
    }

    #[test]
    fn metrics_export_roles_are_session_local_and_not_exported() {
        let (_dir, paths) = state();
        for (id, roles, input) in [
            ("session-a", vec!["general"], 10),
            ("session-b", vec!["reviewer"], 20),
            ("session-c", vec![], 30),
            ("session-d", vec!["general", "reviewer"], 40),
            ("session-e", vec!["general"], 50),
        ] {
            let mut records = vec![header(id, 1797206400)];
            for role in roles {
                records
                    .push(json!({"v":1, "kind":"member_added", "request":{"id":"a1","role":role}}));
            }
            records.push(usage(
                "r1",
                "vendor/model",
                "a1",
                input,
                2,
                None,
                None,
                id,
                Some(1797206400),
            ));
            write(
                &paths.root,
                &format!("sessions/{id}/journal.jsonl"),
                &lines(records),
            );
        }

        let snapshot = load_snapshot(&paths, UsageScope::AllTime).unwrap();
        assert_eq!(snapshot.by_agent[0].totals.input_tokens.value(), Some(150));
        assert_eq!(snapshot.by_role["general"].input_tokens.value(), Some(60));
        assert_eq!(snapshot.by_role["reviewer"].input_tokens.value(), Some(20));
        assert!(
            serde_json::to_value(&snapshot)
                .unwrap()
                .get("by_role")
                .is_none()
        );
        let session = load_snapshot(
            &paths,
            UsageScope::Session {
                session_id: "session-b".into(),
            },
        )
        .unwrap();
        assert_eq!(session.by_role.len(), 1);
        assert_eq!(session.by_role["reviewer"].logical_requests, 1);
    }

    #[test]
    fn metrics_export_cache_cold_and_warm_reads_match_and_invalidate() {
        let (_dir, paths) = state();
        let journal = single_session_journal(&paths, "session-a", 10);

        let cold = load_snapshot(&paths, UsageScope::AllTime).expect("cold snapshot");

        assert_eq!(cold.totals.logical_requests, 1);
        assert_eq!(cold.totals.input_tokens.value(), Some(10));
        // A legacy journal without a metrics sidecar still exports billing and
        // leaves performance unknown, never zero-filled or faster.
        assert_eq!(cold.performance.request_duration.samples, 0);
        assert_eq!(cold.performance.request_duration.p50_ms, None);
        assert!(!cold.coverage.complete);
        assert_eq!(json!(cold.coverage)["gap_reasons"]["missing_metrics"], 1);

        let warm = load_snapshot(&paths, UsageScope::AllTime).expect("warm snapshot");

        assert_eq!(
            without_generated_at(cold.clone()),
            without_generated_at(warm)
        );

        // Replace the journal with same-length content at a new inode: the
        // cache must not serve the stale snapshot.
        let original = fs::read_to_string(&journal).expect("journal");
        let replacement = original.replace("\"input_tokens\":10", "\"input_tokens\":20");

        assert_eq!(original.len(), replacement.len());
        let temporary = journal.with_extension("replacement");

        fs::write(&temporary, replacement).expect("replacement");
        fs::rename(&temporary, &journal).expect("replace journal");

        let replaced = load_snapshot(&paths, UsageScope::AllTime).expect("replaced snapshot");

        assert_eq!(replaced.totals.input_tokens.value(), Some(20));

        // Appending a record changes the length and must refresh the cache.
        let mut appended = fs::read_to_string(&journal).expect("journal");

        appended.push_str(
            &usage(
                "r2",
                "vendor/model",
                "root",
                5,
                1,
                None,
                None,
                "gen-2",
                Some(1797206401),
            )
            .to_string(),
        );
        appended.push('\n');
        fs::write(&journal, appended).expect("append record");

        let longer = load_snapshot(&paths, UsageScope::AllTime).expect("appended snapshot");

        assert_eq!(longer.totals.logical_requests, 2);
        assert_eq!(longer.totals.input_tokens.value(), Some(25));

        let rebuilt = UsageLedger::open(&paths)
            .rebuild(&paths)
            .expect("ledger rebuild");

        assert_eq!(rebuilt.len(), 2);
        let after_rebuild = load_snapshot(&paths, UsageScope::AllTime).expect("rebuilt snapshot");

        assert_eq!(after_rebuild.totals, longer.totals);

        invalidate_snapshots();
        let fresh = load_snapshot(&paths, UsageScope::AllTime).expect("fresh snapshot");

        assert_eq!(fresh.totals, after_rebuild.totals);
    }

    #[test]
    fn metrics_export_context_aggregates_buckets_before_dividing_and_counts_retries_once() {
        let (_dir, paths) = state();

        write(
            &paths.root,
            "sessions/session-a/journal.jsonl",
            &lines(vec![
                header("session-a", 1797206400),
                usage(
                    "r1",
                    "vendor/model",
                    "root",
                    100,
                    50,
                    None,
                    None,
                    "gen-1",
                    Some(1797206400),
                ),
                usage(
                    "r2",
                    "vendor/model",
                    "root",
                    50,
                    25,
                    None,
                    None,
                    "gen-2",
                    Some(1797206400),
                ),
                usage(
                    "r3",
                    "vendor/model",
                    "root",
                    10,
                    5,
                    None,
                    None,
                    "gen-3",
                    Some(1797206400),
                ),
            ]),
        );

        let r1 = request_measurement(
            "session-a",
            "root",
            "r1",
            2,
            Outcome::Ok,
            Some(100),
            Some(10),
            Some(80),
            Some(100),
            Some(50),
            Some(json!({
                "conversation": 900,
                "tool_results": 100,
                "excluded": 4096
            })),
        );
        let r2 = request_measurement(
            "session-a",
            "root",
            "r2",
            1,
            Outcome::Ok,
            Some(500),
            Some(80),
            Some(400),
            Some(50),
            Some(25),
            Some(json!({
                "conversation": 100,
                "tool_results": 300,
                "excluded": 500
            })),
        );

        // A duplicate line for the retried logical request is one submission:
        // attempts and context are not counted twice.
        write(
            &paths.root,
            "sessions/session-a/metrics.v1.jsonl",
            &lines(vec![r1.clone(), r1, r2]),
        );

        let snapshot = load_snapshot(&paths, UsageScope::AllTime).expect("snapshot");
        let estimate = &snapshot.context_estimates;

        assert_eq!(snapshot.totals.logical_requests, 3);
        assert_eq!(estimate.covered_requests, 2);
        assert_eq!(estimate.eligible_requests, 3);
        assert_eq!(snapshot.totals.physical_attempts.value(), Some(3));
        assert_eq!(snapshot.totals.physical_attempts.known(), 2);
        assert_eq!(snapshot.totals.physical_attempts.eligible(), 3);
        assert_eq!(snapshot.totals.retries.value(), Some(1));

        let conversation = estimate
            .shares
            .iter()
            .find(|share| share.bucket.as_str() == "conversation")
            .expect("conversation share");
        let tool_results = estimate
            .shares
            .iter()
            .find(|share| share.bucket.as_str() == "tool_results")
            .expect("tool results share");
        let excluded = estimate
            .shares
            .iter()
            .find(|share| share.bucket.as_str() == "excluded")
            .expect("excluded share");

        // Summed bytes: conversation 1000, tool_results 400, excluded 4596.
        // Averaging per-request percentages would give 57.5% instead of 71.43%.
        assert_eq!(conversation.bytes, 1000);
        assert_eq!(tool_results.bytes, 400);
        let conversation_percent = conversation.percent.expect("conversation percent");
        let tool_percent = tool_results.percent.expect("tool percent");

        assert!((conversation_percent - 1000.0 * 100.0 / 1400.0).abs() < 1e-9);
        assert!((tool_percent - 400.0 * 100.0 / 1400.0).abs() < 1e-9);
        assert!((conversation_percent + tool_percent - 100.0).abs() < 1e-9);
        assert_eq!(excluded.bytes, 4596);
        assert_eq!(excluded.percent, None);
    }

    #[test]
    fn metrics_export_empty_request_ids_each_count_as_an_attempt() {
        let (_dir, paths) = state();

        write(
            &paths.root,
            "sessions/session-a/journal.jsonl",
            &lines(vec![
                header("session-a", 1797206400),
                usage(
                    "",
                    "vendor/old",
                    "root",
                    4,
                    1,
                    None,
                    None,
                    "gen-journal",
                    None,
                ),
            ]),
        );
        write(
            &paths.root,
            "usage/ledger.jsonl",
            &lines(vec![
                json!({
                    "v": 1,
                    "session_id": "session-a",
                    "request_id": "",
                    "generation_id": "gen-ledger-1",
                    "model": "vendor/old",
                    "agent": "root",
                    "kind": "turn",
                    "input_tokens": 7,
                    "output_tokens": 2,
                    "recorded_at": 1900000000
                }),
                json!({
                    "v": 1,
                    "session_id": "session-a",
                    "request_id": "",
                    "generation_id": "gen-ledger-2",
                    "model": "vendor/old",
                    "agent": "root",
                    "kind": "turn",
                    "input_tokens": 9,
                    "output_tokens": 3,
                    "recorded_at": 1900000001
                }),
            ]),
        );

        let snapshot = load_snapshot(&paths, UsageScope::AllTime).expect("snapshot");

        assert_eq!(snapshot.totals.logical_requests, 3);
        assert_eq!(snapshot.totals.input_tokens.value(), Some(20));
        assert_eq!(snapshot.coverage.unknown_timestamps, 3);
        assert_eq!(snapshot.coverage.earliest_at, None);
        assert_eq!(snapshot.trends.daily.len(), 0);
    }

    #[test]
    fn legacy_ledger_copy_with_empty_request_id_merges_once() {
        let (_dir, paths) = state();
        let mut journal_with_cache = usage(
            "",
            "vendor/old",
            "root",
            4,
            1,
            Some("0.4"),
            Some("reported_usd"),
            "gen-journal-cache",
            Some(1797206400),
        );

        journal_with_cache["record"]["usage"]["cache_read_tokens"] = json!(3);
        journal_with_cache["record"]["usage"]["cache_write_tokens"] = json!(2);

        let journal_without_cache = usage(
            "",
            "vendor/old",
            "root",
            6,
            2,
            Some("0.6"),
            Some("reported_usd"),
            "gen-ledger-cache",
            Some(1797206401),
        );

        write(
            &paths.root,
            "sessions/session-a/journal.jsonl",
            &lines(vec![
                header("session-a", 1797206400),
                journal_with_cache,
                journal_without_cache,
            ]),
        );

        let ledger_entry =
            |generation: &str, input: u64, output: u64, cost: &str, cache: Option<(u64, u64)>| {
                let mut value = json!({
                    "v": 1,
                    "session_id": "session-a",
                    "request_id": "",
                    "generation_id": generation,
                    "model": "vendor/old",
                    "agent": "root",
                    "kind": "turn",
                    "input_tokens": input,
                    "output_tokens": output,
                    "cost_usd": cost,
                    "charge_source": "reported_usd",
                    "recorded_at": 1900000000
                });

                if let Some((read, write)) = cache {
                    value["cache_read_tokens"] = json!(read);
                    value["cache_write_tokens"] = json!(write);
                }

                value
            };

        // The journal line carries cache tokens while its legacy ledger copy
        // lacks them; the reverse holds for the second record.
        write(
            &paths.root,
            "usage/ledger.jsonl",
            &lines(vec![
                ledger_entry("gen-journal-cache", 4, 1, "0.4", None),
                ledger_entry("gen-ledger-cache", 6, 2, "0.6", Some((5, 1))),
            ]),
        );

        let snapshot = load_snapshot(&paths, UsageScope::AllTime).expect("snapshot");

        assert_eq!(snapshot.totals.logical_requests, 2);
        assert_eq!(snapshot.totals.input_tokens.value(), Some(10));
        assert_eq!(snapshot.totals.output_tokens.value(), Some(3));
        assert_eq!(snapshot.totals.cache_read_tokens.value(), Some(8));
        assert_eq!(snapshot.totals.cache_write_tokens.value(), Some(3));
        assert!(!snapshot.totals.cache_read_tokens.is_partial());
        assert!(!snapshot.totals.cache_write_tokens.is_partial());
        assert_eq!(
            snapshot
                .totals
                .charges
                .reported_usd
                .value()
                .map(dx_core::usage::Decimal::render),
            Some("1".to_owned())
        );
    }

    #[test]
    fn metrics_export_malformed_ledger_line_is_a_gap_without_losing_journal_totals() {
        let (_dir, paths) = state();
        single_session_journal(&paths, "session-a", 10);
        write(
            &paths.root,
            "usage/ledger.jsonl",
            "{\"v\":1,\"session_id\":\"session-a\",\"request_id\":\"r1\",\"model\":\"vendor/model\",\"agent\":\"root\",\"kind\":\"turn\",\"input_tokens\":10,\"output_tokens\":2,\"cost_usd\":\"0.1\",\"recorded_at\":1}\nnot-json\n{\"v\":1,\"session_id\":\"session-a\"",
        );

        let snapshot = load_snapshot(&paths, UsageScope::AllTime).expect("snapshot");

        assert_eq!(snapshot.totals.logical_requests, 1);
        assert_eq!(snapshot.totals.input_tokens.value(), Some(10));
        assert!(!snapshot.coverage.complete);
        assert!(snapshot.coverage.metrics["tokens"].gaps > 0);
    }

    #[test]
    fn metrics_export_duplicate_empty_request_id_ledger_copies_do_not_double_count() {
        use dx_core::usage::Decimal;

        let (_dir, paths) = state();

        write(
            &paths.root,
            "sessions/session-a/journal.jsonl",
            &lines(vec![
                header("session-a", 1797206400),
                usage(
                    "",
                    "vendor/old",
                    "root",
                    4,
                    1,
                    Some("0.4"),
                    Some("reported_usd"),
                    "gen-journal",
                    None,
                ),
                usage(
                    "",
                    "vendor/old",
                    "root",
                    5,
                    2,
                    Some("0.6"),
                    Some("reported_usd"),
                    "gen-journal-2",
                    None,
                ),
            ]),
        );

        let ledger_entry = |generation: &str, input: u64, output: u64, cost: &str, at: u64| {
            json!({
                "v": 1,
                "session_id": "session-a",
                "request_id": "",
                "generation_id": generation,
                "model": "vendor/old",
                "agent": "root",
                "kind": "turn",
                "input_tokens": input,
                "output_tokens": output,
                "cost_usd": cost,
                "charge_source": "reported_usd",
                "recorded_at": at
            })
        };

        write(
            &paths.root,
            "usage/ledger.jsonl",
            &lines(vec![
                ledger_entry("gen-journal", 4, 1, "0.4", 1900000000),
                ledger_entry("gen-journal", 4, 1, "0.4", 1900000001),
                ledger_entry("gen-journal-2", 5, 2, "0.6", 1900000002),
                ledger_entry("gen-journal-2", 5, 2, "0.6", 1900000003),
            ]),
        );

        let snapshot = load_snapshot(&paths, UsageScope::AllTime).expect("snapshot");

        assert_eq!(snapshot.totals.logical_requests, 2);
        assert_eq!(snapshot.totals.input_tokens.value(), Some(9));
        assert_eq!(snapshot.totals.output_tokens.value(), Some(3));
        assert_eq!(
            snapshot
                .totals
                .charges
                .reported_usd
                .value()
                .map(Decimal::render),
            Some("1".to_owned())
        );
        assert_eq!(snapshot.totals.charges.reported_usd.known(), 2);
        assert_eq!(snapshot.totals.charges.reported_usd.eligible(), 2);
    }

    #[test]
    fn metrics_export_ledger_only_empty_request_id_duplicates_collapse() {
        use dx_core::usage::Decimal;

        let (_dir, paths) = state();
        let ledger_entry = |generation: &str, input: u64, output: u64, cost: &str, at: u64| {
            json!({
                "v": 1,
                "session_id": "session-a",
                "request_id": "",
                "generation_id": generation,
                "model": "vendor/old",
                "agent": "root",
                "kind": "turn",
                "input_tokens": input,
                "output_tokens": output,
                "cost_usd": cost,
                "charge_source": "reported_usd",
                "recorded_at": at
            })
        };

        write(
            &paths.root,
            "usage/ledger.jsonl",
            &lines(vec![
                ledger_entry("gen-only", 7, 2, "0.2", 1900000000),
                ledger_entry("gen-only", 7, 2, "0.2", 1900000001),
                ledger_entry("gen-other", 9, 3, "0.3", 1900000002),
            ]),
        );

        let snapshot = load_snapshot(&paths, UsageScope::AllTime).expect("snapshot");

        assert_eq!(snapshot.totals.logical_requests, 2);
        assert_eq!(snapshot.totals.input_tokens.value(), Some(16));
        assert_eq!(snapshot.totals.output_tokens.value(), Some(5));
        assert_eq!(
            snapshot
                .totals
                .charges
                .reported_usd
                .value()
                .map(Decimal::render),
            Some("0.5".to_owned())
        );
        assert_eq!(snapshot.totals.charges.reported_usd.known(), 2);
        assert_eq!(snapshot.coverage.sessions, 1);
    }

    #[test]
    fn metrics_export_generation_collision_marks_coverage_incomplete() {
        let (_dir, paths) = state();

        write(
            &paths.root,
            "sessions/session-a/journal.jsonl",
            &lines(vec![
                header("session-a", 1797206400),
                usage(
                    "r1",
                    "vendor/model",
                    "root",
                    3,
                    1,
                    None,
                    None,
                    "gen-shared",
                    Some(1797206400),
                ),
                usage(
                    "r2",
                    "vendor/model",
                    "root",
                    4,
                    2,
                    None,
                    None,
                    "gen-shared",
                    Some(1797206400),
                ),
            ]),
        );

        let snapshot = load_snapshot(&paths, UsageScope::AllTime).expect("snapshot");

        assert_eq!(snapshot.totals.logical_requests, 2);
        assert_eq!(snapshot.totals.billable_generations.value(), Some(1));
        assert_eq!(snapshot.coverage.metrics["generation_collisions"].gaps, 1);
        assert!(!snapshot.coverage.complete);
    }

    #[test]
    fn metrics_export_malformed_complete_records_are_gaps_not_fabricated_outcomes() {
        let (_dir, paths) = state();

        write(
            &paths.root,
            "sessions/session-a/journal.jsonl",
            &lines(vec![
                header("session-a", 1797206400),
                json!({"v": 1, "at": 1797206400, "kind": "usage"}),
                json!({"v": 1, "at": 1797206400, "kind": "usage", "record": null}),
                json!({
                    "v": 1,
                    "at": 1797206400,
                    "kind": "tool_result",
                    "result": {"call_id": "call-bad", "name": "read_file"}
                }),
            ]),
        );
        write(
            &paths.root,
            "sessions/session-a/agents/a1/journal.jsonl",
            &lines(vec![json!({
                "v": 1,
                "at": 1797206400,
                "kind": "tool_result",
                "record": {
                    "result": {"call_id": "child-bad", "name": "read_file"}
                }
            })]),
        );

        let snapshot = load_snapshot(&paths, UsageScope::AllTime).expect("snapshot");

        assert_eq!(snapshot.totals.logical_requests, 0);
        assert!(snapshot.tools.is_empty());
        assert!(!snapshot.coverage.complete);
        assert!(snapshot.coverage.metrics["requests"].gaps >= 4);
        assert!(snapshot.coverage.metrics["tools"].gaps >= 4);
    }

    #[test]
    fn metrics_rebuild_preserves_unlinked_bills_and_refuses_incomplete_sources() {
        let (_dir, paths) = state();
        let journal = single_session_journal(&paths, "session-a", 10);
        let ledger = UsageLedger::open(&paths);
        ledger.rebuild(&paths).unwrap();
        fs::remove_dir_all(paths.session_dir("session-a")).unwrap();
        single_session_journal(&paths, "session-b", 20);
        for _ in 0..2 {
            assert_eq!(ledger.rebuild(&paths).unwrap().len(), 2);
            let snapshot = load_snapshot(&paths, UsageScope::AllTime).unwrap();
            assert_eq!(snapshot.totals.input_tokens.value(), Some(30));
        }

        fs::create_dir_all(journal.parent().unwrap()).unwrap();
        let before = fs::read(paths.usage_ledger()).unwrap();
        for bad in ["{", "invalid\n", r#"{"kind":"usage","record":{}}"#] {
            fs::write(&journal, bad).unwrap();
            assert!(ledger.rebuild(&paths).is_err());
            assert_eq!(fs::read(paths.usage_ledger()).unwrap(), before);
        }
    }

    #[test]
    fn metrics_invalid_bills_are_gaps_but_explicit_unknown_usage_counts() {
        let (_dir, paths) = state();
        write(
            &paths.root,
            "sessions/session-a/journal.jsonl",
            &lines(vec![
                json!({"kind":"usage","record":{"request_id":"missing"}}),
                json!({"kind":"usage","record":{"request_id":"null","usage":null}}),
                json!({"kind":"usage","record":{"request_id":"unknown","usage":{}}}),
            ]),
        );
        write(&paths.root, "sessions/session-a/metrics.v1.jsonl", "");
        write(
            &paths.root,
            "usage/ledger.jsonl",
            &lines(vec![
                json!({"v":2,"session_id":"session-a","request_id":"future","model":"m","input_tokens":42}),
            ]),
        );
        let snapshot = load_snapshot(&paths, UsageScope::AllTime).unwrap();
        assert_eq!(snapshot.totals.logical_requests, 1);
        assert_eq!(snapshot.coverage.metrics["requests"].gaps, 3);
        fs::remove_file(paths.journal_path("session-a")).unwrap();
        assert!(UsageLedger::open(&paths).rebuild(&paths).is_err());
    }

    #[test]
    fn metrics_oversized_source_is_not_partially_billed() {
        let (_dir, paths) = state();
        let journal = single_session_journal(&paths, "session-a", 10);
        fs::OpenOptions::new()
            .write(true)
            .open(journal)
            .unwrap()
            .set_len(268_435_457)
            .unwrap();
        let snapshot = load_snapshot(&paths, UsageScope::AllTime).unwrap();
        assert!(!snapshot.coverage.complete);
        assert_eq!(snapshot.totals.logical_requests, 0);
    }

    #[test]
    fn metrics_export_rebuild_scan_reads_journals_only() {
        let (_dir, paths) = state();

        write(
            &paths.root,
            "sessions/session-a/journal.jsonl",
            &lines(vec![
                header("session-a", 1797206400),
                usage(
                    "r1",
                    "vendor/model",
                    "root",
                    10,
                    2,
                    None,
                    None,
                    "gen-1",
                    Some(1797206400),
                ),
            ]),
        );
        write(
            &paths.root,
            "sessions/session-a/metrics.v1.jsonl",
            &lines(vec![request_measurement(
                "session-a",
                "root",
                "r1",
                1,
                Outcome::Ok,
                Some(10),
                None,
                None,
                Some(10),
                Some(2),
                None,
            )]),
        );
        write(
            &paths.root,
            "usage/ledger.jsonl",
            &lines(vec![json!({
                "v": 1,
                "session_id": "session-a",
                "request_id": "r1",
                "generation_id": "gen-1",
                "model": "vendor/model",
                "agent": "root",
                "kind": "turn",
                "input_tokens": 10,
                "output_tokens": 2,
                "recorded_at": 1900000000
            })]),
        );

        let scan = crate::metrics::history::scan_journals(&paths).expect("journal-only scan");

        assert_eq!(scan.journal_usages.len(), 1);
        assert!(scan.measurements.is_empty());
        assert!(scan.ledger.is_empty());
    }
}

#[cfg(test)]
mod fixture_tests {
    use std::fs;
    use std::path::Path;

    use dx_core::metrics::{Outcome, UsageScope, UsageSnapshotV1};
    use serde_json::{Value, json};

    use super::load_snapshot;
    use crate::state::StatePaths;

    fn write(root: &Path, relative: &str, contents: &str) {
        let path = root.join(relative);

        fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        fs::write(path, contents).expect("write state file");
    }

    fn lines(values: Vec<Value>) -> String {
        let mut text = values
            .into_iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .join("\n");

        text.push('\n');
        text
    }

    #[allow(clippy::too_many_arguments)]
    fn usage_line(
        request_id: &str,
        agent: &str,
        input: u64,
        output: u64,
        cost: Option<&str>,
        source: Option<&str>,
        generation: &str,
        at: Option<u64>,
        cache_read: Option<u64>,
        cache_write: Option<u64>,
        reasoning: Option<u64>,
    ) -> Value {
        let mut usage = json!({
            "input_tokens": input,
            "output_tokens": output,
            "generation_id": generation
        });

        if let Some(cost) = cost {
            usage["cost_usd"] = json!(cost);
        }

        if let Some(source) = source {
            usage["charge_source"] = json!(source);
        }

        if let Some(cache_read) = cache_read {
            usage["cache_read_tokens"] = json!(cache_read);
        }

        if let Some(cache_write) = cache_write {
            usage["cache_write_tokens"] = json!(cache_write);
        }

        if let Some(reasoning) = reasoning {
            usage["reasoning_tokens"] = json!(reasoning);
        }

        let mut line = json!({
            "v": 1,
            "kind": "usage",
            "record": {
                "request_id": request_id,
                "model": "vendor/model",
                "agent": agent,
                "kind": "turn",
                "usage": usage
            }
        });

        if let Some(at) = at {
            line["at"] = json!(at);
        }

        line
    }

    fn fixture_paths() -> (tempfile::TempDir, StatePaths) {
        let dir = tempfile::TempDir::new().expect("state directory");
        let root = dir.path().join("state");
        let paths = StatePaths {
            sessions: root.join("sessions"),
            usage: root.join("usage"),
            root,
        };
        let header = |session: &str, at: u64| {
            json!({
                "v": 1,
                "at": at,
                "kind": "header",
                "session_id": session,
                "project_root": "/project",
                "created_at": at,
                "model": "vendor/model",
                "mode": "coding"
            })
        };

        write(
            &paths.root,
            "sessions/fixture-old/journal.jsonl",
            &lines(vec![
                header("fixture-old", 0),
                usage_line(
                    "old-r1",
                    "root",
                    10,
                    5,
                    Some("0.25"),
                    None,
                    "gen-shared",
                    None,
                    None,
                    None,
                    None,
                ),
                usage_line(
                    "old-r2", "root", 7, 2, None, None, "gen-sub", None, None, None, None,
                ),
                json!({
                    "v": 1,
                    "kind": "dispatch",
                    "call": {
                        "id": "call-old",
                        "name": "read_file",
                        "arguments": { "path": "old.txt" }
                    }
                }),
                json!({
                    "v": 1,
                    "kind": "tool_result",
                    "result": {
                        "call_id": "call-old",
                        "name": "read_file",
                        "status": "ok",
                        "content": "legacy",
                        "truncated": false
                    }
                }),
            ]),
        );
        write(
            &paths.root,
            "sessions/fixture-old/agents/a1/journal.jsonl",
            &lines(vec![usage_line(
                "old-child-r1",
                "a1",
                20,
                4,
                Some("0.5"),
                None,
                "gen-child",
                None,
                None,
                None,
                None,
            )]),
        );

        write(
            &paths.root,
            "sessions/fixture-new/journal.jsonl",
            &lines(vec![
                header("fixture-new", 1797206400),
                usage_line(
                    "new-r1",
                    "root",
                    120,
                    30,
                    Some("0.00042"),
                    Some("reported_usd"),
                    "gen-shared",
                    Some(1797206400),
                    Some(64),
                    Some(16),
                    Some(12),
                ),
                usage_line(
                    "new-r1",
                    "root",
                    120,
                    30,
                    Some("0.00042"),
                    Some("reported_usd"),
                    "gen-shared",
                    Some(1797206401),
                    Some(64),
                    Some(16),
                    Some(12),
                ),
                json!({
                    "v": 1,
                    "at": 1797206400,
                    "kind": "dispatch",
                    "call": {
                        "id": "call-1",
                        "name": "read_file",
                        "arguments": { "path": "new.txt" }
                    }
                }),
                json!({
                    "v": 1,
                    "at": 1797206401,
                    "kind": "tool_result",
                    "result": {
                        "call_id": "call-1",
                        "name": "read_file",
                        "status": "ok",
                        "content": "new",
                        "truncated": false
                    }
                }),
                json!({
                    "v": 1,
                    "at": 1797206402,
                    "kind": "tool_result",
                    "result": {
                        "call_id": "call-denied",
                        "name": "write_file",
                        "status": "denied",
                        "content": "denied",
                        "truncated": false
                    }
                }),
            ]),
        );
        write(
            &paths.root,
            "sessions/fixture-new/agents/a1/journal.jsonl",
            &lines(vec![usage_line(
                "new-child-r1",
                "a1",
                40,
                10,
                Some("0.0001"),
                Some("reported_usd"),
                "gen-child-new",
                Some(1797206500),
                None,
                None,
                None,
            )]),
        );
        write(
            &paths.root,
            "sessions/fixture-new/metrics.v1.jsonl",
            &lines(vec![
                json!({
                    "schema_version": 1,
                    "kind": "request",
                    "session_id": "fixture-new",
                    "root_session_id": "fixture-new",
                    "agent": "root",
                    "turn": 0,
                    "timestamp": 1797206400,
                    "outcome": Outcome::Ok,
                    "elapsed_ms": 900,
                    "request_id": "new-r1",
                    "attempts": 2,
                    "generation_id": "gen-shared",
                    "route": "openrouter",
                    "model": "vendor/model",
                    "purpose": "turn",
                    "input_tokens": 120,
                    "output_tokens": 30,
                    "cache_read_tokens": 64,
                    "cache_write_tokens": 16,
                    "reasoning_tokens": 12,
                    "charge_usd": "0.00042",
                    "charge_source": "reported_usd",
                    "first_delta_ms": 120,
                    "generation_ms": 780,
                    "context": {
                        "instructions": 1000,
                        "tool_definitions": 2000,
                        "conversation": 3000,
                        "tool_calls": 1000,
                        "tool_results": 2500,
                        "summary": 500,
                        "other": 0,
                        "excluded": 4096
                    }
                }),
                json!({
                    "schema_version": 1,
                    "kind": "request",
                    "session_id": "fixture-new",
                    "root_session_id": "fixture-new",
                    "agent": "a1",
                    "timestamp": 1797206500,
                    "outcome": Outcome::Ok,
                    "elapsed_ms": 500,
                    "request_id": "new-child-r1",
                    "attempts": 1,
                    "generation_id": "gen-child-new",
                    "route": "openrouter",
                    "model": "vendor/model",
                    "purpose": "turn",
                    "input_tokens": 40,
                    "output_tokens": 10,
                    "charge_usd": "0.0001",
                    "charge_source": "reported_usd",
                    "first_delta_ms": 80,
                    "generation_ms": 400,
                    "context": {
                        "instructions": 0,
                        "tool_definitions": 0,
                        "conversation": 0,
                        "tool_calls": 0,
                        "tool_results": 1000,
                        "summary": 0,
                        "other": 0,
                        "excluded": 0
                    }
                }),
                json!({
                    "schema_version": 1,
                    "kind": "tool",
                    "session_id": "fixture-new",
                    "root_session_id": "fixture-new",
                    "agent": "root",
                    "timestamp": 1797206400,
                    "outcome": Outcome::Ok,
                    "elapsed_ms": 8,
                    "call_id": "call-1",
                    "parent_call_id": null,
                    "name": "read_file",
                    "dispatched": true,
                    "arguments_bytes": 25,
                    "result_bytes": 100,
                    "truncated": false
                }),
                json!({
                    "schema_version": 1,
                    "kind": "tool",
                    "session_id": "fixture-new",
                    "root_session_id": "fixture-new",
                    "agent": "root",
                    "timestamp": 1797206402,
                    "outcome": Outcome::Denied,
                    "call_id": "call-denied",
                    "name": "write_file",
                    "dispatched": false
                }),
            ]),
        );

        (dir, paths)
    }

    #[test]
    fn metrics_export_fixture_matches_real_reducer() {
        let (_dir, paths) = fixture_paths();
        let mut snapshot = load_snapshot(&paths, UsageScope::AllTime).expect("snapshot");

        assert!(!snapshot.coverage.complete);

        let fixture_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../dx/tests/fixtures/usage-v1.json");

        if std::env::var_os("DX_UPDATE_USAGE_FIXTURE").is_some() {
            snapshot.coverage.generated_at = 1797249600;
            let text = serde_json::to_string_pretty(&snapshot).expect("serialize fixture");

            fs::write(&fixture_path, format!("{text}\n")).expect("write fixture");

            return;
        }

        let fixture: UsageSnapshotV1 =
            serde_json::from_str(&fs::read_to_string(&fixture_path).expect("read fixture"))
                .expect("fixture decodes");

        snapshot.coverage.generated_at = fixture.coverage.generated_at;
        assert_eq!(snapshot, fixture);
    }
}

#[cfg(test)]
mod edge_tests {
    use std::fs;
    use std::io::Write as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use dx_core::metrics::UsageScope;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::load_snapshot;
    use crate::state::StatePaths;

    fn state() -> (TempDir, StatePaths) {
        let dir = TempDir::new().expect("state directory");
        let root = dir.path().join("state");

        (
            dir,
            StatePaths {
                sessions: root.join("sessions"),
                usage: root.join("usage"),
                root,
            },
        )
    }

    fn write(root: &std::path::Path, relative: &str, contents: &str) {
        let path = root.join(relative);

        fs::create_dir_all(path.parent().expect("parent")).expect("create parent");
        fs::write(path, contents).expect("write state file");
    }

    fn lines(values: Vec<Value>) -> String {
        let mut text = values
            .into_iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .join("\n");

        text.push('\n');
        text
    }

    fn header(session: &str, at: u64) -> Value {
        json!({
            "v": 1,
            "at": at,
            "kind": "header",
            "session_id": session,
            "project_root": "/project",
            "created_at": at,
            "model": "vendor/model",
            "mode": "coding"
        })
    }

    fn usage_line(request_id: &str, at: Option<u64>, agent: &str, kind: &str) -> Value {
        let mut line = json!({
            "v": 1,
            "kind": "usage",
            "record": {
                "request_id": request_id,
                "model": "vendor/model",
                "agent": agent,
                "kind": kind,
                "usage": {
                    "input_tokens": 5,
                    "output_tokens": 1,
                    "generation_id": format!("gen-{request_id}")
                }
            }
        });

        if let Some(at) = at {
            line["at"] = json!(at);
        }

        line
    }

    #[test]
    fn metrics_export_empty_state_and_missing_session_are_empty_snapshots() {
        let (_dir, paths) = state();

        let all_time = load_snapshot(&paths, UsageScope::AllTime).expect("empty all-time snapshot");

        assert_eq!(all_time.schema_version, 1);
        assert_eq!(all_time.scope, UsageScope::AllTime);
        assert_eq!(all_time.coverage.sessions, 0);
        assert!(all_time.coverage.complete);
        assert_eq!(all_time.coverage.earliest_at, None);
        assert_eq!(all_time.totals.logical_requests, 0);
        assert_eq!(all_time.totals.charges.reported_usd.value(), None);
        assert_eq!(all_time.performance.failure_rate, None);
        assert_eq!(all_time.performance.output_tokens_per_second, None);
        assert_eq!(all_time.context_estimates.covered_requests, 0);
        assert_eq!(all_time.context_estimates.eligible_requests, 0);
        assert_eq!(all_time.context_estimates.shares.len(), 8);
        assert_eq!(all_time.trends.timezone, "UTC");
        assert!(all_time.trends.daily.is_empty());
        assert!(all_time.trends.weekly.is_empty());

        let missing = UsageScope::Session {
            session_id: "missing-session".to_owned(),
        };
        let session = load_snapshot(&paths, missing).expect("missing session snapshot");

        assert_eq!(session.coverage.sessions, 0);
        assert!(session.coverage.complete);
        assert_eq!(session.totals.logical_requests, 0);
        assert!(session.trends.daily.is_empty());

        let invalid = UsageScope::Session {
            session_id: "../escape".to_owned(),
        };

        assert!(load_snapshot(&paths, invalid).is_err());
    }

    #[test]
    fn metrics_export_states_unknown_legacy_dates_agents_and_purpose() {
        let (_dir, paths) = state();

        write(
            &paths.root,
            "sessions/session-a/journal.jsonl",
            &lines(vec![
                header("session-a", 1797206400),
                usage_line("legacy-r1", None, "", "mystery"),
            ]),
        );

        let snapshot = load_snapshot(&paths, UsageScope::AllTime).expect("snapshot");

        assert_eq!(snapshot.totals.logical_requests, 1);
        assert_eq!(snapshot.coverage.unknown_timestamps, 1);
        assert_eq!(snapshot.coverage.unknown_agents, 1);
        assert_eq!(snapshot.coverage.metrics["dates"].known, 0);
        assert_eq!(snapshot.coverage.metrics["dates"].eligible, 1);
        assert_eq!(snapshot.coverage.metrics["agents"].known, 0);
        assert_eq!(snapshot.coverage.metrics["agents"].eligible, 1);
        assert_eq!(snapshot.by_agent.len(), 1);
        assert!(snapshot.by_agent[0].agent.is_none());
        assert_eq!(snapshot.by_purpose.len(), 1);
        assert_eq!(
            snapshot.by_purpose[0].purpose,
            dx_core::metrics::Purpose::LegacyUnknown
        );
        assert_eq!(snapshot.totals.charges.unavailable.value(), None);
        assert_eq!(snapshot.totals.charges.unavailable.eligible(), 1);
        assert_eq!(snapshot.trends.daily.len(), 0);
    }

    #[test]
    fn metrics_export_concurrent_append_is_tolerated_and_refreshes() {
        let (_dir, paths) = state();
        let session = "session-a";
        let journal_path = paths.journal_path(session);

        write(
            &paths.root,
            "sessions/session-a/journal.jsonl",
            &lines(vec![
                header(session, 1797206400),
                usage_line("r0", Some(1797206400), "root", "turn"),
            ]),
        );

        let initial = load_snapshot(&paths, UsageScope::AllTime).expect("initial snapshot");

        assert_eq!(initial.totals.logical_requests, 1);

        let stop = Arc::new(AtomicBool::new(false));
        let writer_stop = Arc::clone(&stop);
        let writer_path = journal_path.clone();
        let writer = std::thread::spawn(move || {
            let mut file = fs::OpenOptions::new()
                .append(true)
                .open(&writer_path)
                .expect("open journal");

            for index in 0..60_u64 {
                let line = usage_line(
                    &format!("r-{index}"),
                    Some(1797206400 + index + 1),
                    "root",
                    "turn",
                )
                .to_string();
                let bytes = line.as_bytes();
                let middle = bytes.len() / 2;

                // Two writes expose a torn tail to a concurrent reader
                // without ever writing an invalid complete record.
                file.write_all(&bytes[..middle]).expect("first half");
                std::thread::yield_now();
                file.write_all(&bytes[middle..]).expect("second half");
                file.write_all(b"\n").expect("newline");
                file.flush().expect("flush");
            }

            writer_stop.store(true, Ordering::Release);
        });

        let mut reads = 0_usize;

        loop {
            let snapshot = load_snapshot(&paths, UsageScope::AllTime).expect("concurrent snapshot");

            assert!(
                (1..=61).contains(&snapshot.totals.logical_requests),
                "unexpected request count during append: {}",
                snapshot.totals.logical_requests
            );
            reads += 1;

            if stop.load(Ordering::Acquire) && reads >= 3 {
                break;
            }

            if reads >= 250 {
                break;
            }
        }

        writer.join().expect("writer");

        let final_snapshot = load_snapshot(&paths, UsageScope::AllTime).expect("final snapshot");

        assert_eq!(final_snapshot.totals.logical_requests, 61);
        assert_eq!(
            json!(final_snapshot.coverage)["gap_reasons"],
            json!({"missing_metrics":1})
        );
        assert_eq!(final_snapshot.coverage.unknown_timestamps, 0);
    }
}
