//! Read-only history scanning for the offline usage reducer.
//!
//! The scanner is deliberately more forgiving than session resume: historical
//! journals, child journals, the usage ledger and the measurement sidecar are
//! all append-only files that may end in a torn record after a crash or a
//! concurrent append. A malformed file records a coverage gap instead of
//! failing the whole snapshot, and historical files are never rewritten.
//!
//! The owning root session always comes from the directory path. Child
//! measurements live in the root session's one `metrics.v1.jsonl` file and are
//! attributed by their `agent` id. Ledger `recorded_at` is rebuild/append time,
//! never an original event time, so dates come only from journal `at` values
//! and measurement `timestamp` fields.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use dx_core::metrics::{GapMetric, GapReason, MeasurementV1, SCHEMA_VERSION, UsageScope};
use dx_core::usage::Usage;
use serde::Deserialize;

use crate::session::journal_read::lenient_records;
use crate::session::{SessionId, root_session_ids};
use crate::state::StatePaths;
use crate::usage::{LedgerEntry, RecordIdentity};

/// One usage record as read tolerantly from a root or child journal.
///
/// It matches `UsageRecord` for every field the billing projection and the
/// reducer need, but tolerates the empty/missing request id and agent legacy
/// journals can contain.
#[derive(Debug, Clone, Default)]
pub(crate) struct ScannedUsageRecord {
    pub(crate) request_id: String,
    pub(crate) model: String,
    pub(crate) agent: Option<String>,
    pub(crate) kind: String,
    pub(crate) usage: Usage,
}

#[derive(Debug, Clone)]
pub(crate) struct JournalUsage {
    pub(crate) root_session: String,
    pub(crate) timestamp: Option<u64>,
    pub(crate) record: ScannedUsageRecord,
}

#[derive(Debug, Clone)]
pub(crate) enum ToolFact {
    Dispatch {
        call_id: String,
        name: String,
        parent_call_id: Option<String>,
    },
    Result {
        call_id: String,
        name: String,
        status: String,
        parent_call_id: Option<String>,
        truncated: bool,
    },
}

#[derive(Debug, Clone)]
pub(crate) struct JournalToolEvent {
    pub(crate) root_session: String,
    /// The agent stream the journal belongs to (`root` or a child directory).
    pub(crate) agent: Option<String>,
    pub(crate) timestamp: Option<u64>,
    pub(crate) fact: ToolFact,
}

#[derive(Debug, Clone)]
pub(crate) struct OwnedMeasurement {
    pub(crate) root_session: String,
    pub(crate) measurement: MeasurementV1,
}

#[derive(Debug, Clone)]
pub(crate) struct ScanGap {
    pub(crate) metric: GapMetric,
    pub(crate) reason: GapReason,
    pub(crate) dropped: u64,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct HistoryScan {
    /// Agent IDs are local to the root session. Conflicting roles stay unknown.
    pub(crate) roles: BTreeMap<String, BTreeMap<String, Option<String>>>,
    /// Root session directories actually found in the selected scope.
    pub(crate) root_sessions: BTreeSet<String>,
    pub(crate) journal_usages: Vec<JournalUsage>,
    pub(crate) journal_tools: Vec<JournalToolEvent>,
    pub(crate) measurements: Vec<OwnedMeasurement>,
    pub(crate) ledger: Vec<LedgerEntry>,
    pub(crate) gaps: Vec<ScanGap>,
    /// A source file could not be read or a symlink was refused.
    pub(crate) unreadable: bool,
    bytes_scanned: u64,
    sidecars: BTreeSet<String>,
}

const METRICS_FILE: &str = "metrics.v1.jsonl";

impl HistoryScan {
    fn gap(&mut self, metric: GapMetric, reason: GapReason, dropped: u64) {
        self.gaps.push(ScanGap {
            metric,
            reason,
            dropped: dropped.max(1),
        });

        if !matches!(reason, GapReason::MissingMetrics) {
            self.unreadable = true;
        }
    }
}

fn roots_for_scope(paths: &StatePaths, scope: &UsageScope) -> Result<Vec<String>, String> {
    match scope {
        UsageScope::AllTime => Ok(root_session_ids(paths)?
            .into_iter()
            .map(|id| id.as_str().to_owned())
            .collect::<Vec<_>>()),
        UsageScope::Session { session_id } => {
            SessionId::parse(session_id).map_err(|error| error.to_string())?;

            Ok(vec![session_id.clone()])
        }
    }
}

/// Scan the roots in `scope` and the shared usage ledger.
pub(crate) fn scan_for_scope(
    paths: &StatePaths,
    scope: &UsageScope,
) -> Result<HistoryScan, String> {
    let roots = roots_for_scope(paths, scope)?;
    let mut scan = HistoryScan::default();

    for root in &roots {
        scan_root(&mut scan, paths, root, true);
    }

    scan_ledger(&mut scan, paths);

    let billed_roots = scan
        .journal_usages
        .iter()
        .map(|u| &u.root_session)
        .chain(scan.ledger.iter().map(|entry| &entry.session_id))
        .filter(|root| match scope {
            UsageScope::AllTime => true,
            UsageScope::Session { session_id } => session_id == *root,
        })
        .collect::<BTreeSet<_>>();
    let missing = billed_roots
        .into_iter()
        .filter(|root| !scan.sidecars.contains(*root))
        .count();
    if missing > 0 {
        scan.gap(GapMetric::All, GapReason::MissingMetrics, missing as u64);
    }

    Ok(scan)
}

/// Scan only journals, without reading sidecars or the existing ledger.
///
/// Ledger rebuild already holds the writer lock, so it must not scan files the
/// projection does not use.
pub(crate) fn scan_journals(paths: &StatePaths) -> Result<HistoryScan, String> {
    let roots = roots_for_scope(paths, &UsageScope::AllTime)?;
    let mut scan = HistoryScan::default();

    for root in &roots {
        scan_root(&mut scan, paths, root, false);
    }

    Ok(scan)
}

/// Scan journals to rebuild the usage ledger projection.
///
/// This uses the same tolerant reader as the snapshot so a torn tail or an
/// unlinked child journal does not silently drop historical billing records
/// from a rebuild.
pub(crate) fn rebuild_entries(paths: &StatePaths) -> Result<Vec<LedgerEntry>, String> {
    let mut scan = scan_journals(paths)?;
    scan_ledger(&mut scan, paths);
    if scan.unreadable {
        return Err("incomplete journal or ledger scan; existing ledger left unchanged".to_owned());
    }

    let recorded_at = now_seconds();
    let mut entries = Vec::with_capacity(scan.journal_usages.len());

    for usage in scan.journal_usages {
        entries.push(crate::usage::entry_from_usage(
            &usage.root_session,
            &usage.record.request_id,
            &usage.record.model,
            usage.record.agent.as_deref().unwrap_or_default(),
            &usage.record.kind,
            &usage.record.usage,
            recorded_at,
        ));
    }

    // Detached journals and complementary records for the same request
    // may now exist only in the ledger. Ignore append time when matching.
    let projected: HashSet<_> = entries.iter().map(RecordIdentity::from).collect();
    let projected_with_cache: HashSet<_> = entries
        .iter()
        .filter(|entry| entry.cache_read_tokens.is_some() || entry.cache_write_tokens.is_some())
        .map(|entry| RecordIdentity::from(entry).without_cache())
        .collect();
    scan.ledger.retain(|entry| {
        let identity = RecordIdentity::from(entry);
        if projected.contains(&identity) {
            return false;
        }
        // An older ledger line without cache fields is still the projection
        // of a journal record that now carries cache tokens. Keep the journal
        // entry and drop the stale line instead of duplicating the request.
        !(entry.cache_read_tokens.is_none()
            && entry.cache_write_tokens.is_none()
            && projected_with_cache.contains(&identity.without_cache()))
    });
    entries.extend(scan.ledger);
    Ok(entries)
}

fn scan_root(scan: &mut HistoryScan, paths: &StatePaths, root: &str, include_measurements: bool) {
    let directory = paths.session_dir(root);

    match std::fs::symlink_metadata(&directory) {
        Ok(metadata) if metadata.file_type().is_symlink() || !metadata.is_dir() => {
            scan.gap(GapMetric::All, GapReason::Other, 1);

            return;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            scan.gap(GapMetric::All, GapReason::Other, 1);

            return;
        }
    }

    scan.root_sessions.insert(root.to_owned());
    scan_journal(scan, &paths.journal_path(root), root, "root", false);

    if include_measurements {
        scan_metrics(scan, &directory.join(METRICS_FILE), root);
    }

    scan_children(scan, paths, root);
}

fn scan_children(scan: &mut HistoryScan, paths: &StatePaths, root: &str) {
    let agents = paths.session_dir(root).join("agents");

    let metadata = match std::fs::symlink_metadata(&agents) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
        Err(_) => {
            scan.gap(GapMetric::All, GapReason::Other, 1);

            return;
        }
    };

    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        if metadata.file_type().is_symlink() {
            scan.gap(GapMetric::All, GapReason::Other, 1);
        }

        return;
    }

    let entries = match std::fs::read_dir(&agents) {
        Ok(entries) => entries,
        Err(_) => {
            scan.gap(GapMetric::All, GapReason::Other, 1);

            return;
        }
    };
    let mut names = Vec::new();

    for entry in entries {
        let Ok(entry) = entry else {
            scan.gap(GapMetric::All, GapReason::Other, 1);

            continue;
        };
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let path = entry.path();
        let child_meta = match std::fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(_) => {
                scan.gap(GapMetric::All, GapReason::Other, 1);

                continue;
            }
        };

        if child_meta.file_type().is_symlink() || !child_meta.is_dir() {
            if child_meta.file_type().is_symlink() {
                scan.gap(GapMetric::All, GapReason::Other, 1);
            }

            continue;
        }

        names.push(name);
    }

    names.sort();

    for agent in names {
        let journal = agents.join(&agent).join("journal.jsonl");

        scan_journal(scan, &journal, root, &agent, true);
    }
}

fn scan_journal(
    scan: &mut HistoryScan,
    path: &Path,
    root: &str,
    stream_agent: &str,
    child_envelope: bool,
) {
    read_source(scan, path, |scan, line| {
        match decode_journal_line(line.bytes, child_envelope) {
            Ok((_, DecodedJournal::Ignore)) => {}
            Ok((_, DecodedJournal::Member(member))) => {
                let role = Some(member.role);
                let members = scan.roles.entry(root.to_owned()).or_default();
                let known = members.entry(member.id).or_insert_with(|| role.clone());
                if *known != role {
                    *known = None;
                }
            }
            Ok((timestamp, DecodedJournal::Usage(mut record))) => {
                if record.agent.is_none() && child_envelope {
                    record.agent = normalize_nonempty(stream_agent.to_owned());
                }

                scan.journal_usages.push(JournalUsage {
                    root_session: root.to_owned(),
                    timestamp: normalize_timestamp(timestamp.unwrap_or_default()),
                    record,
                });
            }
            Ok((timestamp, DecodedJournal::Tool(fact))) => {
                scan.journal_tools.push(JournalToolEvent {
                    root_session: root.to_owned(),
                    agent: normalize_nonempty(stream_agent.to_owned()),
                    timestamp: normalize_timestamp(timestamp.unwrap_or_default()),
                    fact,
                });
            }
            Err(reason) => {
                let reason = if !line.terminated && reason == GapReason::MalformedTail {
                    GapReason::TruncatedTail
                } else {
                    reason
                };

                scan.gap(GapMetric::All, reason, 1);
            }
        }
    });
}

fn scan_metrics(scan: &mut HistoryScan, path: &Path, root: &str) {
    let present = read_source(scan, path, |scan, line| {
        match serde_json::from_slice::<MeasurementV1>(line.bytes) {
            Ok(measurement) => {
                if measurement.schema_version() != SCHEMA_VERSION {
                    scan.gap(GapMetric::All, GapReason::Other, 1);

                    return;
                }

                scan.measurements.push(OwnedMeasurement {
                    root_session: root.to_owned(),
                    measurement,
                });
            }
            Err(_) => {
                let reason = if line.terminated {
                    GapReason::MalformedTail
                } else {
                    GapReason::TruncatedTail
                };

                scan.gap(GapMetric::All, reason, 1);
            }
        }
    });
    if present {
        scan.sidecars.insert(root.to_owned());
    }
}

fn scan_ledger(scan: &mut HistoryScan, paths: &StatePaths) {
    read_source(
        scan,
        &paths.usage_ledger(),
        |scan, line| match serde_json::from_slice::<LedgerEntry>(line.bytes) {
            Ok(entry) if entry.v == 1 => scan.ledger.push(entry),
            Ok(_) => scan.gap(GapMetric::All, GapReason::Other, 1),
            Err(_) => {
                let reason = if line.terminated {
                    GapReason::MalformedTail
                } else {
                    GapReason::TruncatedTail
                };

                scan.gap(GapMetric::All, reason, 1);
            }
        },
    );
}

const MAX_SCAN_BYTES: u64 = 256 * 1024 * 1024;
const MAX_LINE_BYTES: u64 = 16 * 1024 * 1024;

/// Return false only for an absent source. Pin each file before checking its
/// type and charge its initial length against the shared snapshot budget.
fn read_source(
    scan: &mut HistoryScan,
    path: &Path,
    mut visit: impl FnMut(&mut HistoryScan, crate::session::journal_read::LenientRecord<'_>),
) -> bool {
    let file = match std::fs::File::options()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return false,
        Err(_) => {
            scan.gap(GapMetric::All, GapReason::Other, 1);
            return true;
        }
    };
    let Some(metadata) = file.metadata().ok().filter(|m| m.is_file()) else {
        scan.gap(GapMetric::All, GapReason::Other, 1);
        return true;
    };
    let mut remaining = metadata.len();
    if remaining > MAX_SCAN_BYTES - scan.bytes_scanned {
        scan.gap(GapMetric::All, GapReason::Overflow, 1);
        return true;
    }
    scan.bytes_scanned += remaining;
    let mut reader = BufReader::new(file.take(remaining));
    let mut bytes = Vec::new();
    while remaining > 0 {
        bytes.clear();
        match reader
            .by_ref()
            .take(MAX_LINE_BYTES + 1)
            .read_until(b'\n', &mut bytes)
        {
            Ok(0) | Err(_) => {
                scan.gap(GapMetric::All, GapReason::Other, 1);
                break;
            }
            Ok(n) if n as u64 > MAX_LINE_BYTES => {
                scan.gap(GapMetric::All, GapReason::Overflow, 1);
                break;
            }
            Ok(n) => remaining -= n as u64,
        }
        for line in lenient_records(&bytes) {
            visit(scan, line);
        }
    }
    true
}

#[derive(Deserialize)]
struct Member {
    id: String,
    role: String,
}

enum DecodedJournal {
    Member(Member),
    Ignore,
    Usage(ScannedUsageRecord),
    Tool(ToolFact),
}

fn decode_journal_line(
    raw: &[u8],
    child_envelope: bool,
) -> Result<(Option<u64>, DecodedJournal), GapReason> {
    #[derive(Deserialize)]
    struct Envelope {
        #[serde(default = "journal_version")]
        v: u64,
        #[serde(default)]
        at: u64,
        kind: String,
    }

    fn journal_version() -> u64 {
        1
    }

    let envelope = serde_json::from_slice::<Envelope>(raw).map_err(|_| GapReason::MalformedTail)?;

    if envelope.v != 1 {
        return Err(GapReason::Other);
    }

    let timestamp = normalize_timestamp(envelope.at);

    let decoded = match envelope.kind.as_str() {
        "member_added" if !child_envelope => {
            #[derive(Deserialize)]
            struct Added {
                request: Member,
            }

            // Optional display metadata must not change accounting coverage.
            match serde_json::from_slice::<Added>(raw) {
                Ok(Added { request })
                    if !request.role.trim().is_empty()
                        && !request.role.contains(char::is_control) =>
                {
                    DecodedJournal::Member(request)
                }
                _ => DecodedJournal::Ignore,
            }
        }
        "usage" => DecodedJournal::Usage(decode_usage(raw)?),
        "dispatch" => DecodedJournal::Tool(decode_dispatch(raw, child_envelope)?),
        "tool_result" => DecodedJournal::Tool(decode_result(raw, child_envelope)?),
        _ => DecodedJournal::Ignore,
    };

    Ok((timestamp, decoded))
}

fn decode_usage(raw: &[u8]) -> Result<ScannedUsageRecord, GapReason> {
    #[derive(Deserialize)]
    struct RawUsage {
        #[serde(default)]
        request_id: String,
        #[serde(default)]
        model: String,
        #[serde(default)]
        agent: Option<String>,
        #[serde(default)]
        kind: String,
        usage: Usage,
    }

    #[derive(Deserialize)]
    struct UsageLine {
        record: RawUsage,
    }

    let line = serde_json::from_slice::<UsageLine>(raw).map_err(|_| GapReason::MalformedTail)?;
    let record = line.record;

    Ok(ScannedUsageRecord {
        request_id: record.request_id,
        model: record.model,
        agent: normalize_agent(record.agent),
        kind: record.kind,
        usage: record.usage,
    })
}

fn decode_dispatch(raw: &[u8], child_envelope: bool) -> Result<ToolFact, GapReason> {
    #[derive(Deserialize)]
    struct RawCall {
        id: String,
        #[serde(default)]
        name: String,
    }

    #[derive(Deserialize)]
    struct RawDispatchRecord {
        call: RawCall,
        #[serde(default)]
        parent_call_id: Option<String>,
    }

    #[derive(Deserialize)]
    struct DispatchLine {
        #[serde(default)]
        call: Option<RawCall>,
        #[serde(default)]
        parent_call_id: Option<String>,
        #[serde(default)]
        record: Option<RawDispatchRecord>,
    }

    let line = serde_json::from_slice::<DispatchLine>(raw).map_err(|_| GapReason::MalformedTail)?;
    let (call, parent) = if child_envelope {
        let record = line.record.ok_or(GapReason::MalformedTail)?;

        (record.call, record.parent_call_id)
    } else {
        (
            line.call.ok_or(GapReason::MalformedTail)?,
            line.parent_call_id,
        )
    };

    Ok(ToolFact::Dispatch {
        call_id: call.id,
        name: call.name,
        parent_call_id: normalize_nonempty_opt(parent),
    })
}

fn decode_result(raw: &[u8], child_envelope: bool) -> Result<ToolFact, GapReason> {
    #[derive(Deserialize)]
    struct RawResult {
        call_id: String,
        #[serde(default)]
        name: String,
        status: String,
        #[serde(default)]
        truncated: bool,
    }

    #[derive(Deserialize)]
    struct RawResultRecord {
        result: RawResult,
        #[serde(default)]
        parent_call_id: Option<String>,
    }

    #[derive(Deserialize)]
    struct ResultLine {
        #[serde(default)]
        result: Option<RawResult>,
        #[serde(default)]
        parent_call_id: Option<String>,
        #[serde(default)]
        record: Option<RawResultRecord>,
    }

    let line = serde_json::from_slice::<ResultLine>(raw).map_err(|_| GapReason::MalformedTail)?;
    let (result, parent) = if child_envelope {
        let record = line.record.ok_or(GapReason::MalformedTail)?;

        (record.result, record.parent_call_id)
    } else {
        (
            line.result.ok_or(GapReason::MalformedTail)?,
            line.parent_call_id,
        )
    };

    if result.status.trim().is_empty() {
        return Err(GapReason::MalformedTail);
    }

    Ok(ToolFact::Result {
        call_id: result.call_id,
        name: result.name,
        status: result.status,
        parent_call_id: normalize_nonempty_opt(parent),
        truncated: result.truncated,
    })
}

fn normalize_agent(agent: Option<String>) -> Option<String> {
    agent.and_then(normalize_nonempty)
}

fn normalize_nonempty_opt(value: Option<String>) -> Option<String> {
    value.and_then(normalize_nonempty)
}

fn normalize_nonempty(value: String) -> Option<String> {
    if value.is_empty() { None } else { Some(value) }
}

fn normalize_timestamp(timestamp: u64) -> Option<u64> {
    (timestamp > 0).then_some(timestamp)
}

fn now_seconds() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};

    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

/// Fingerprint the source files and directory membership that a snapshot for
/// `scope` reads. A rebuild or replacement changes inode/device/length/mtime,
/// and directory membership captures added or removed sessions and agents.
pub(crate) fn source_fingerprint(paths: &StatePaths, scope: &UsageScope) -> Result<String, String> {
    use std::fmt::Write as _;

    let roots: Vec<String> = match scope {
        UsageScope::AllTime => root_session_ids(paths)?
            .into_iter()
            .map(|id| id.as_str().to_owned())
            .collect(),
        UsageScope::Session { session_id } => {
            SessionId::parse(session_id).map_err(|error| error.to_string())?;

            vec![session_id.clone()]
        }
    };
    let mut fingerprint = String::new();

    let _ = writeln!(
        fingerprint,
        "schema={SCHEMA_VERSION};root={};scope={scope:?}",
        paths.root.display()
    );

    if matches!(scope, UsageScope::AllTime) {
        push_stamp(&mut fingerprint, "sessions-dir", &paths.sessions);
        let _ = writeln!(fingerprint, "session-count={}", roots.len());
    }

    for root in &roots {
        let directory = paths.session_dir(root);
        let _ = writeln!(fingerprint, "root-session={root}");

        push_stamp(&mut fingerprint, "dir", &directory);
        push_stamp(&mut fingerprint, "journal", &paths.journal_path(root));
        push_stamp(&mut fingerprint, "metrics", &directory.join(METRICS_FILE));

        let agents = directory.join("agents");

        push_stamp(&mut fingerprint, "agents-dir", &agents);

        if is_real_directory(&agents)
            && let Ok(entries) = sorted_entries(&agents)
        {
            for (name, path) in entries {
                push_stamp(&mut fingerprint, &format!("agent-entry:{name}"), &path);
                push_stamp(
                    &mut fingerprint,
                    &format!("agent-journal:{name}"),
                    &path.join("journal.jsonl"),
                );
            }
        }
    }

    push_stamp(&mut fingerprint, "ledger", &paths.usage_ledger());

    Ok(fingerprint)
}

fn push_stamp(fingerprint: &mut String, label: &str, path: &Path) {
    use std::fmt::Write as _;
    use std::os::unix::fs::MetadataExt;

    let _ = write!(fingerprint, "{label}=");

    match std::fs::symlink_metadata(path) {
        Ok(metadata) => {
            let kind = metadata.file_type();

            if kind.is_symlink() {
                let _ = writeln!(fingerprint, "symlink");
            } else if kind.is_dir() {
                let _ = writeln!(
                    fingerprint,
                    "dir:dev={}:ino={}:mtime={}:{}",
                    metadata.dev(),
                    metadata.ino(),
                    metadata.mtime(),
                    metadata.mtime_nsec()
                );
            } else {
                let _ = writeln!(
                    fingerprint,
                    "file:dev={}:ino={}:len={}:mtime={}:{}",
                    metadata.dev(),
                    metadata.ino(),
                    metadata.len(),
                    metadata.mtime(),
                    metadata.mtime_nsec()
                );
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let _ = writeln!(fingerprint, "missing");
        }
        Err(error) => {
            let _ = writeln!(fingerprint, "error:{error:?}");
        }
    }
}

fn is_real_directory(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|metadata| !metadata.file_type().is_symlink() && metadata.is_dir())
}

fn sorted_entries(directory: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    let mut entries = std::fs::read_dir(directory)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().into_string().ok()?;

            Some((name, entry.path()))
        })
        .collect::<Vec<_>>();

    entries.sort_by(|left, right| left.0.cmp(&right.0));

    Ok(entries)
}
