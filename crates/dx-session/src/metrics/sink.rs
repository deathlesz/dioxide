//! Owner-only JSONL storage for local usage measurements.
//!
//! One root session file holds root and child records; the envelope's agent id
//! distinguishes members. Records are queued without I/O and written in
//! batches at explicit turn, session, stop, and shutdown boundaries.

use std::collections::{BTreeMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use dx_core::metrics::{
    GapMeasurement, GapMetric, GapReason, MeasurementEnvelope, MeasurementV1, MetricsSink, Outcome,
    SCHEMA_VERSION,
};

use crate::state::{ensure_private_dir, unix_seconds};

/// Most queued records kept before new observations become an overflow gap.
const MAX_PENDING: usize = 1024;

struct SinkState {
    pending: VecDeque<MeasurementV1>,
    overflow: BTreeMap<GapMetric, u64>,
    flush_failed: BTreeMap<GapMetric, u64>,
    /// Truncated-tail gaps whose repairing newline may already be durable.
    deferred_torn: u64,
    /// A pre-write flush failure with no known dropped records still has to
    /// surface incomplete coverage as a zero-dropped FlushFailed gap.
    flush_failure: bool,
}

impl SinkState {
    fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            overflow: BTreeMap::new(),
            flush_failed: BTreeMap::new(),
            deferred_torn: 0,
            flush_failure: false,
        }
    }
}

/// One drained flush batch, kept so a failure can restore exactly what was not
/// written or account for what may have been written.
struct Snapshot {
    events: Vec<MeasurementV1>,
    overflow: BTreeMap<GapMetric, u64>,
    flush_failed: BTreeMap<GapMetric, u64>,
    deferred_torn: u64,
    flush_failure: bool,
}

#[derive(Clone, Copy)]
enum GapOrigin {
    Overflow,
    FlushFailed,
    TruncatedTail,
    FailureMarker,
}

#[derive(Clone, Copy)]
enum LineKind {
    Event {
        index: usize,
    },
    Gap {
        origin: GapOrigin,
        metric: GapMetric,
        dropped: u64,
    },
}

/// One encoded batch line. `content_start` is the first byte of the record
/// itself; a torn-tail line may have one leading newline before it. Bytes at
/// or before `content_start` cannot form a readable record on their own.
struct EncodedLine {
    content_start: usize,
    end: usize,
    kind: LineKind,
}

struct EncodedBatch {
    bytes: Vec<u8>,
    lines: Vec<EncodedLine>,
}

enum WriteFailure {
    Complete,
    Failed { written: usize },
}

#[cfg(test)]
#[derive(Clone, Copy)]
enum WriteFault {
    /// Write this many bytes normally, then fail before writing the rest.
    Partial { bytes: usize },
    /// Write the full batch, then fail before durability is confirmed.
    SyncFailure,
}

/// One session's append-only measurement sidecar.
pub(crate) struct SessionMetricsSink {
    path: PathBuf,
    session_id: String,
    capacity: usize,
    state: Mutex<SinkState>,
    flush: Mutex<()>,
    #[cfg(test)]
    fault: Mutex<Option<WriteFault>>,
}

impl std::fmt::Debug for SessionMetricsSink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SessionMetricsSink")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

impl SessionMetricsSink {
    pub(crate) fn at(path: PathBuf, session_id: &str) -> Self {
        Self::with_capacity(path, session_id, MAX_PENDING)
    }

    fn with_capacity(path: PathBuf, session_id: &str, capacity: usize) -> Self {
        Self {
            path,
            session_id: session_id.to_owned(),
            capacity: capacity.max(1),
            state: Mutex::new(SinkState::new()),
            flush: Mutex::new(()),
            #[cfg(test)]
            fault: Mutex::new(None),
        }
    }

    #[cfg(test)]
    fn inject_fault(&self, fault: WriteFault) {
        let mut slot = self
            .fault
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        *slot = Some(fault);
    }

    fn envelope(&self, outcome: Outcome) -> MeasurementEnvelope {
        MeasurementEnvelope {
            schema_version: SCHEMA_VERSION,
            session_id: self.session_id.clone(),
            root_session_id: Some(self.session_id.clone()),
            agent: "root".to_owned(),
            turn: None,
            timestamp: Some(unix_seconds()),
            outcome,
            elapsed_ms: None,
        }
    }

    fn gap(&self, metric: GapMetric, reason: GapReason, dropped: u64) -> GapMeasurement {
        GapMeasurement {
            envelope: self.envelope(Outcome::Unresolved),
            metric,
            reason,
            dropped: dropped.max(1),
        }
    }

    fn flush_failure_gap(&self) -> GapMeasurement {
        GapMeasurement {
            envelope: self.envelope(Outcome::Unresolved),
            metric: GapMetric::All,
            reason: GapReason::FlushFailed,
            dropped: 0,
        }
    }

    fn latch_overflow(&self, state: &mut SinkState, metric: GapMetric, dropped: u64) {
        let slot = state.overflow.entry(metric).or_default();

        *slot = slot.saturating_add(dropped.max(1));
    }

    /// Inspect the tail through a descriptor that refuses symlinks and
    /// non-regular files. Callers run this without holding `state`.
    fn existing_tail_is_torn(path: &Path) -> bool {
        let Ok(mut file) = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
            .open(path)
        else {
            return false;
        };
        let Ok(metadata) = file.metadata() else {
            return false;
        };

        if !metadata.is_file() || metadata.len() == 0 {
            return false;
        }

        if file.seek(SeekFrom::End(-1)).is_err() {
            return false;
        }

        let mut last = [0_u8; 1];

        file.read_exact(&mut last).is_ok() && last[0] != b'\n'
    }

    /// Open the sidecar without following symlinks or accepting a FIFO,
    /// directory, or device, and tighten the descriptor to owner-only mode.
    fn open_append_regular(path: &Path) -> io::Result<File> {
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent)?;
        }

        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .read(true)
            .mode(0o600)
            .custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOFOLLOW)
            .open(path)?;
        let metadata = file.metadata()?;

        if !metadata.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "metrics sidecar is not a regular file",
            ));
        }

        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;

        Ok(file)
    }

    fn encode_batch(&self, snapshot: &Snapshot, torn_now: bool) -> io::Result<EncodedBatch> {
        let mut bytes = Vec::new();
        let mut lines = Vec::new();
        let torn_dropped = snapshot.deferred_torn.saturating_add(u64::from(torn_now));

        if torn_dropped > 0 {
            let measurement = MeasurementV1::Gap(self.gap(
                GapMetric::All,
                GapReason::TruncatedTail,
                torn_dropped,
            ));

            append_line(
                &mut bytes,
                &mut lines,
                if torn_now { b"\n" } else { b"" },
                &measurement,
                LineKind::Gap {
                    origin: GapOrigin::TruncatedTail,
                    metric: GapMetric::All,
                    dropped: torn_dropped,
                },
            )?;
        }

        for (index, event) in snapshot.events.iter().enumerate() {
            append_line(
                &mut bytes,
                &mut lines,
                b"",
                event,
                LineKind::Event { index },
            )?;
        }

        for (&metric, &dropped) in &snapshot.overflow {
            let measurement = MeasurementV1::Gap(self.gap(metric, GapReason::Overflow, dropped));

            append_line(
                &mut bytes,
                &mut lines,
                b"",
                &measurement,
                LineKind::Gap {
                    origin: GapOrigin::Overflow,
                    metric,
                    dropped,
                },
            )?;
        }

        for (&metric, &dropped) in &snapshot.flush_failed {
            let measurement = MeasurementV1::Gap(self.gap(metric, GapReason::FlushFailed, dropped));

            append_line(
                &mut bytes,
                &mut lines,
                b"",
                &measurement,
                LineKind::Gap {
                    origin: GapOrigin::FlushFailed,
                    metric,
                    dropped,
                },
            )?;
        }

        if snapshot.flush_failure && snapshot.flush_failed.is_empty() {
            let measurement = MeasurementV1::Gap(self.flush_failure_gap());

            append_line(
                &mut bytes,
                &mut lines,
                b"",
                &measurement,
                LineKind::Gap {
                    origin: GapOrigin::FailureMarker,
                    metric: GapMetric::All,
                    dropped: 0,
                },
            )?;
        }

        Ok(EncodedBatch { bytes, lines })
    }

    fn retain_events(&self, state: &mut SinkState, events: Vec<MeasurementV1>) {
        let room = self.capacity.saturating_sub(state.pending.len());
        let mut events = VecDeque::from(events);
        let retained = events.len().min(room);
        let dropped = events.split_off(retained);

        for event in dropped {
            if matches!(event, MeasurementV1::Gap(_)) {
                continue;
            }

            let slot = state.flush_failed.entry(metric_for(&event)).or_default();

            *slot = slot.saturating_add(1);
        }

        for event in events.into_iter().rev() {
            state.pending.push_front(event);
        }
    }

    fn restore_before_write(&self, snapshot: Snapshot) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        merge_counts(&mut state.overflow, snapshot.overflow);
        merge_counts(&mut state.flush_failed, snapshot.flush_failed);
        state.deferred_torn = state.deferred_torn.saturating_add(snapshot.deferred_torn);
        state.flush_failure = snapshot.flush_failure;
        self.retain_events(&mut state, snapshot.events);

        if state.flush_failed.is_empty() {
            state.flush_failure = true;
        }
    }

    /// Account for an ambiguous write or sync failure.
    ///
    /// Records whose bytes may have reached the file are never retried; they
    /// become a flush-failed gap so they are not silently lost or duplicated.
    /// Only lines whose record bytes were definitely untouched are restored.
    fn restore_ambiguous(&self, snapshot: &Snapshot, batch: &EncodedBatch, written: usize) {
        let mut overflow: BTreeMap<GapMetric, u64> = BTreeMap::new();
        let mut flush_failed: BTreeMap<GapMetric, u64> = BTreeMap::new();
        let mut deferred_torn = 0_u64;
        let mut flush_failure = false;
        let mut untouched = Vec::new();

        for line in &batch.lines {
            if let LineKind::Event { index } = line.kind {
                if written <= line.content_start {
                    untouched.push(snapshot.events[index].clone());
                } else {
                    let event = &snapshot.events[index];

                    if !matches!(event, MeasurementV1::Gap(_)) {
                        let slot = flush_failed.entry(metric_for(event)).or_default();

                        *slot = slot.saturating_add(1);
                    }
                }

                continue;
            }

            let LineKind::Gap {
                origin,
                metric,
                dropped,
            } = line.kind
            else {
                continue;
            };

            // An untouched line has no bytes in the file. A touched line whose
            // JSON is still incomplete cannot parse even after tail repair, so
            // its dropped count is safe to restore. A complete JSON body (or
            // only its trailing newline missing) may already be readable and
            // must not be emitted twice.
            let restore = written <= line.content_start || written < line.end.saturating_sub(1);

            if !restore {
                continue;
            }

            match origin {
                GapOrigin::Overflow => {
                    let slot = overflow.entry(metric).or_default();

                    *slot = slot.saturating_add(dropped);
                }
                GapOrigin::FlushFailed => {
                    let slot = flush_failed.entry(metric).or_default();

                    *slot = slot.saturating_add(dropped);
                }
                GapOrigin::TruncatedTail => {
                    deferred_torn = deferred_torn.saturating_add(dropped);
                }
                GapOrigin::FailureMarker => {
                    flush_failure = true;
                }
            }
        }

        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        merge_counts(&mut state.overflow, overflow);
        merge_counts(&mut state.flush_failed, flush_failed);
        state.deferred_torn = state.deferred_torn.saturating_add(deferred_torn);
        state.flush_failure |= flush_failure;
        self.retain_events(&mut state, untouched);
    }

    #[cfg(not(test))]
    fn write_batch(&self, file: &mut File, bytes: &[u8]) -> WriteFailure {
        let _ = self;
        write_and_sync(file, bytes)
    }

    #[cfg(test)]
    fn write_batch(&self, file: &mut File, bytes: &[u8]) -> WriteFailure {
        let fault = self
            .fault
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .take();
        let Some(fault) = fault else {
            return write_and_sync(file, bytes);
        };

        match fault {
            WriteFault::Partial { bytes: limit } => {
                let limit = limit.min(bytes.len());
                let (written, result) = write_prefix(file, &bytes[..limit]);

                if result.is_err() {
                    return WriteFailure::Failed { written };
                }

                if limit < bytes.len() {
                    let _ = file.flush();

                    return WriteFailure::Failed { written };
                }

                finish_sync(file, written)
            }
            WriteFault::SyncFailure => {
                let (written, result) = write_prefix(file, bytes);

                if result.is_err() {
                    return WriteFailure::Failed { written };
                }

                let _ = file.flush();

                WriteFailure::Failed { written }
            }
        }
    }
}

impl MetricsSink for SessionMetricsSink {
    fn record(&self, event: MeasurementV1) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());

        if state.pending.len() >= self.capacity {
            let metric = metric_for(&event);
            self.latch_overflow(&mut state, metric, 1);

            return;
        }

        state.pending.push_back(event);
    }

    fn flush(&self) {
        let _serial = self
            .flush
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let has_work = {
            let state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            !state.pending.is_empty()
                || !state.overflow.is_empty()
                || !state.flush_failed.is_empty()
                || state.deferred_torn > 0
                || state.flush_failure
        };

        if !has_work {
            return;
        }

        // Disk inspection stays outside the state lock so concurrent records
        // are never blocked behind file-system I/O.
        let torn_now = Self::existing_tail_is_torn(&self.path);
        let snapshot = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            if state.pending.is_empty()
                && state.overflow.is_empty()
                && state.flush_failed.is_empty()
                && state.deferred_torn == 0
                && !state.flush_failure
            {
                return;
            }

            Snapshot {
                events: state.pending.drain(..).collect(),
                overflow: std::mem::take(&mut state.overflow),
                flush_failed: std::mem::take(&mut state.flush_failed),
                deferred_torn: std::mem::take(&mut state.deferred_torn),
                flush_failure: std::mem::take(&mut state.flush_failure),
            }
        };

        let batch = match self.encode_batch(&snapshot, torn_now) {
            Ok(batch) => batch,
            Err(_error) => {
                self.restore_before_write(snapshot);

                return;
            }
        };
        let mut file = match Self::open_append_regular(&self.path) {
            Ok(file) => file,
            Err(_error) => {
                self.restore_before_write(snapshot);

                return;
            }
        };

        match self.write_batch(&mut file, &batch.bytes) {
            WriteFailure::Complete => {}
            WriteFailure::Failed { written: 0 } => self.restore_before_write(snapshot),
            WriteFailure::Failed { written } => {
                self.restore_ambiguous(&snapshot, &batch, written);
            }
        }
    }
}

fn metric_for(event: &MeasurementV1) -> GapMetric {
    match event {
        MeasurementV1::Request(_) => GapMetric::Request,
        MeasurementV1::Tool(_) => GapMetric::Tool,
        MeasurementV1::Gap(_) => GapMetric::All,
    }
}

fn append_line(
    bytes: &mut Vec<u8>,
    lines: &mut Vec<EncodedLine>,
    prefix: &[u8],
    value: &MeasurementV1,
    kind: LineKind,
) -> io::Result<()> {
    let mut encoded = serde_json::to_vec(value).map_err(io::Error::other)?;
    encoded.push(b'\n');
    bytes.extend_from_slice(prefix);
    let content_start = bytes.len();
    bytes.extend_from_slice(&encoded);
    let end = bytes.len();
    lines.push(EncodedLine {
        content_start,
        end,
        kind,
    });

    Ok(())
}

fn write_prefix(file: &mut File, bytes: &[u8]) -> (usize, io::Result<()>) {
    let mut written = 0;

    while written < bytes.len() {
        match file.write(&bytes[written..]) {
            Ok(0) => {
                return (
                    written,
                    Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "metrics batch made no write progress",
                    )),
                );
            }
            Ok(count) => written += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return (written, Err(error)),
        }
    }

    (written, Ok(()))
}

fn finish_sync(file: &mut File, written: usize) -> WriteFailure {
    if file.flush().is_err() || file.sync_data().is_err() {
        WriteFailure::Failed { written }
    } else {
        WriteFailure::Complete
    }
}

fn write_and_sync(file: &mut File, bytes: &[u8]) -> WriteFailure {
    let (written, result) = write_prefix(file, bytes);

    if result.is_err() {
        return WriteFailure::Failed { written };
    }

    finish_sync(file, written)
}

fn merge_counts(target: &mut BTreeMap<GapMetric, u64>, source: BTreeMap<GapMetric, u64>) {
    for (metric, dropped) in source {
        let slot = target.entry(metric).or_default();

        *slot = slot.saturating_add(dropped);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dx_core::metrics::RequestMeasurement;
    use serde_json::json;

    fn request(request_id: &str) -> MeasurementV1 {
        MeasurementV1::Request(Box::new(RequestMeasurement {
            envelope: MeasurementEnvelope::new("session-a", "root", Outcome::Ok),
            request_id: request_id.to_owned(),
            attempts: 1,
            generation_id: None,
            route: Some("openrouter".to_owned()),
            model: "vendor/model".to_owned(),
            purpose: dx_core::metrics::Purpose::Turn,
            usage: dx_core::metrics::MeasuredUsage::default(),
            first_delta_ms: None,
            generation_ms: None,
            context: None,
        }))
    }

    fn tool(call_id: &str) -> MeasurementV1 {
        MeasurementV1::Tool(dx_core::metrics::ToolMeasurement {
            envelope: MeasurementEnvelope::new("session-a", "root", Outcome::Ok),
            call_id: call_id.to_owned(),
            parent_call_id: None,
            name: "read_file".to_owned(),
            dispatched: true,
            arguments_bytes: Some(2),
            result_bytes: Some(4),
            truncated: Some(false),
        })
    }

    fn decoded(path: &Path) -> Vec<MeasurementV1> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| serde_json::from_str::<MeasurementV1>(line).ok())
            .collect()
    }

    #[test]
    fn metrics_sink_writes_private_batched_jsonl_lazily() {
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("sessions/session-a");
        let sink = SessionMetricsSink::at(session_dir.join("metrics.v1.jsonl"), "session-a");

        sink.record(request("req-1"));
        sink.record(tool("call-1"));
        assert!(
            !session_dir.join("metrics.v1.jsonl").exists(),
            "records stay queued until a barrier flush"
        );

        sink.flush();
        let path = session_dir.join("metrics.v1.jsonl");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        let dir_mode = std::fs::metadata(&session_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;

        assert_eq!(mode, 0o600);
        assert_eq!(dir_mode, 0o700);
        let records = decoded(&path);
        assert_eq!(records, vec![request("req-1"), tool("call-1")]);
        let rendered = std::fs::read_to_string(&path).unwrap();
        assert_eq!(rendered.lines().count(), 2);
    }

    #[test]
    fn metrics_sink_marks_overflow_and_keeps_the_bounded_batch() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("sessions/session-a");
        let sink =
            SessionMetricsSink::with_capacity(session_dir.join("metrics.v1.jsonl"), "session-a", 2);

        sink.record(request("req-1"));
        sink.record(request("req-2"));
        sink.record(request("req-3"));
        sink.flush();

        let records = decoded(&session_dir.join("metrics.v1.jsonl"));
        assert!(records.contains(&request("req-1")));
        assert!(records.contains(&request("req-2")));
        assert!(!records.contains(&request("req-3")));
        assert!(records.iter().any(|record| matches!(
            record,
            MeasurementV1::Gap(gap)
                if gap.reason == GapReason::Overflow
                    && gap.metric == GapMetric::Request
                    && gap.dropped == 1
        )));
    }

    fn gap_records(records: &[MeasurementV1]) -> Vec<(GapMetric, GapReason, u64)> {
        records
            .iter()
            .filter_map(|record| match record {
                MeasurementV1::Gap(gap) => Some((gap.metric, gap.reason, gap.dropped)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn metrics_sink_pre_write_failure_retains_and_marks_failed_flush() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("sessions/session-a");
        let path = session_dir.join("metrics.v1.jsonl");

        std::fs::create_dir_all(&path).unwrap();

        let sink = SessionMetricsSink::at(session_dir.join("metrics.v1.jsonl"), "session-a");
        sink.record(tool("call-1"));
        sink.flush();

        assert!(!path.is_file(), "the blocked path cannot receive a line");
        std::fs::remove_dir(&path).unwrap();

        sink.flush();

        let records = decoded(&path);
        assert_eq!(records[0], tool("call-1"));
        assert_eq!(
            gap_records(&records),
            vec![(GapMetric::All, GapReason::FlushFailed, 0)],
            "the failed flush stays observable without counting the retained record as dropped"
        );
    }

    #[test]
    fn metrics_sink_partial_write_does_not_retry_or_duplicate_and_recovers() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("sessions/session-a");
        let path = session_dir.join("metrics.v1.jsonl");
        let sink = SessionMetricsSink::at(path.clone(), "session-a");
        let first_line = serde_json::to_string(&request("req-1")).unwrap().len() + 1;

        sink.record(request("req-1"));
        sink.record(request("req-2"));
        sink.inject_fault(WriteFault::Partial {
            bytes: first_line + 8,
        });
        sink.flush();

        let first = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            first.lines().count(),
            2,
            "one complete line and a partial next line"
        );
        assert_eq!(decoded(&path), vec![request("req-1")]);

        sink.record(request("req-3"));
        sink.flush();

        let rendered = std::fs::read_to_string(&path).unwrap();
        let records = decoded(&path);
        let requests: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                MeasurementV1::Request(request) => Some(request.request_id.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(requests, vec!["req-1", "req-3"]);
        assert_eq!(
            rendered.matches("\"req-1\"").count(),
            1,
            "a possibly written record is never retried"
        );
        assert!(!rendered.contains("\"req-2\""));
        assert_eq!(
            gap_records(&records),
            vec![
                (GapMetric::All, GapReason::TruncatedTail, 1),
                (GapMetric::Request, GapReason::FlushFailed, 2),
            ]
        );
    }

    #[test]
    fn metrics_sink_ambiguous_failure_keeps_untouched_gaps_once() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("sessions/session-a");
        let path = session_dir.join("metrics.v1.jsonl");
        let sink = SessionMetricsSink::with_capacity(path.clone(), "session-a", 2);
        let first_line = serde_json::to_string(&request("req-1")).unwrap().len() + 1;

        sink.record(request("req-1"));
        sink.record(request("req-2"));
        sink.record(request("req-3"));
        sink.inject_fault(WriteFault::Partial {
            bytes: first_line + 8,
        });
        sink.flush();

        sink.record(request("req-4"));
        sink.flush();

        let records = decoded(&path);
        let requests: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                MeasurementV1::Request(request) => Some(request.request_id.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(requests, vec!["req-1", "req-4"]);
        assert_eq!(
            gap_records(&records),
            vec![
                (GapMetric::All, GapReason::TruncatedTail, 1),
                (GapMetric::Request, GapReason::Overflow, 1),
                (GapMetric::Request, GapReason::FlushFailed, 2),
            ],
            "the untouched overflow gap survives once and affected events are counted once"
        );
    }

    #[test]
    fn metrics_sink_partially_written_gap_restores_its_dropped_count() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("sessions/session-a");
        let path = session_dir.join("metrics.v1.jsonl");
        let sink = SessionMetricsSink::with_capacity(path.clone(), "session-a", 2);
        let first_line = serde_json::to_string(&request("req-1")).unwrap().len() + 1;
        let second_line = serde_json::to_string(&request("req-2")).unwrap().len() + 1;

        sink.record(request("req-1"));
        sink.record(request("req-2"));
        sink.record(request("req-3"));
        sink.inject_fault(WriteFault::Partial {
            bytes: first_line + second_line + 8,
        });
        sink.flush();

        sink.record(request("req-4"));
        sink.flush();

        let records = decoded(&path);
        let requests: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                MeasurementV1::Request(request) => Some(request.request_id.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(requests, vec!["req-1", "req-2", "req-4"]);
        assert_eq!(
            gap_records(&records),
            vec![
                (GapMetric::All, GapReason::TruncatedTail, 1),
                (GapMetric::Request, GapReason::Overflow, 1),
                (GapMetric::Request, GapReason::FlushFailed, 2),
            ],
            "the interrupted overflow gap keeps its dropped count once"
        );
    }

    #[test]
    fn metrics_sink_sync_failure_drops_ambiguity_once_without_duplication() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("sessions/session-a");
        let path = session_dir.join("metrics.v1.jsonl");
        let sink = SessionMetricsSink::at(path.clone(), "session-a");

        sink.record(request("req-1"));
        sink.record(request("req-2"));
        sink.inject_fault(WriteFault::SyncFailure);
        sink.flush();

        assert_eq!(
            decoded(&path),
            vec![request("req-1"), request("req-2")],
            "the full batch reached the file before the sync failure was reported"
        );

        sink.record(request("req-3"));
        sink.flush();

        let records = decoded(&path);
        let requests: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                MeasurementV1::Request(request) => Some(request.request_id.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(requests, vec!["req-1", "req-2", "req-3"]);
        assert_eq!(
            gap_records(&records),
            vec![(GapMetric::Request, GapReason::FlushFailed, 2)]
        );
    }

    #[test]
    fn metrics_sink_rejects_symlink_targets_without_touching_them() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("sessions/session-a");
        std::fs::create_dir_all(&session_dir).unwrap();
        let path = session_dir.join("metrics.v1.jsonl");
        let outside = temp.path().join("outside.log");
        std::fs::write(&outside, "outside\n").unwrap();
        symlink(&outside, &path).unwrap();

        let sink = SessionMetricsSink::at(path.clone(), "session-a");
        sink.record(request("req-1"));
        sink.flush();

        assert_eq!(
            std::fs::read_to_string(&outside).unwrap(),
            "outside\n",
            "a symlinked sidecar is never written through"
        );
        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );

        std::fs::remove_file(&path).unwrap();
        sink.flush();

        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "outside\n");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let records = decoded(&path);
        let requests: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                MeasurementV1::Request(request) => Some(request.request_id.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(requests, vec!["req-1"]);
        assert_eq!(
            gap_records(&records),
            vec![(GapMetric::All, GapReason::FlushFailed, 0)]
        );
    }

    #[test]
    fn metrics_sink_rejects_fifo_targets_without_blocking() {
        use std::os::unix::fs::FileTypeExt;

        use nix::sys::stat::Mode;

        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("sessions/session-a");
        std::fs::create_dir_all(&session_dir).unwrap();
        let path = session_dir.join("metrics.v1.jsonl");
        nix::unistd::mkfifo(&path, Mode::S_IRUSR | Mode::S_IWUSR).unwrap();

        let sink = SessionMetricsSink::at(path.clone(), "session-a");
        sink.record(request("req-1"));
        sink.flush();

        assert!(
            std::fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_fifo(),
            "the non-regular target was not replaced or written"
        );

        std::fs::remove_file(&path).unwrap();
        sink.flush();

        let records = decoded(&path);
        let requests: Vec<_> = records
            .iter()
            .filter_map(|record| match record {
                MeasurementV1::Request(request) => Some(request.request_id.as_str()),
                _ => None,
            })
            .collect();

        assert_eq!(requests, vec!["req-1"]);
        assert_eq!(
            gap_records(&records),
            vec![(GapMetric::All, GapReason::FlushFailed, 0)]
        );
    }

    #[test]
    fn metrics_sink_marks_a_truncated_tail_before_appending() {
        let temp = tempfile::tempdir().unwrap();
        let session_dir = temp.path().join("sessions/session-a");
        std::fs::create_dir_all(&session_dir).unwrap();
        let path = session_dir.join("metrics.v1.jsonl");
        let old = serde_json::to_string(&request("req-old")).unwrap();
        std::fs::write(&path, format!("{old}\n{{\"schema_version\":1")).unwrap();

        let sink = SessionMetricsSink::at(session_dir.join("metrics.v1.jsonl"), "session-a");
        sink.record(tool("call-new"));
        sink.flush();

        let rendered = std::fs::read_to_string(&path).unwrap();
        assert!(rendered.contains(r#""reason":"truncated_tail""#));
        let records = decoded(&path);
        assert!(records.contains(&request("req-old")));
        assert!(records.contains(&tool("call-new")));
        assert!(records.iter().any(|record| matches!(
            record,
            MeasurementV1::Gap(gap) if gap.reason == GapReason::TruncatedTail
        )));
        assert!(
            rendered
                .lines()
                .any(|line| serde_json::from_str::<serde_json::Value>(line)
                    .is_ok_and(|value| value["kind"] == json!("tool"))),
            "the new record lands on its own line"
        );
    }
}
