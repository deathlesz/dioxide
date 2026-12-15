//! Owner-only JSONL storage for local usage measurements.
//!
//! One root session file holds root and child records; the envelope's agent id
//! distinguishes members. Records are queued without I/O and written in
//! batches at explicit turn, session, stop, and shutdown boundaries.

use std::collections::{BTreeMap, VecDeque};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use dx_core::metrics::{
    GapMeasurement, GapMetric, GapReason, MeasurementEnvelope, MeasurementV1, MetricsSink, Outcome,
    SCHEMA_VERSION,
};

use crate::state::{open_private_append, unix_seconds};

/// Most queued records kept before new observations become an overflow gap.
const MAX_PENDING: usize = 1024;

struct SinkState {
    pending: VecDeque<MeasurementV1>,
    overflow: BTreeMap<GapMetric, u64>,
    flush_failed: BTreeMap<GapMetric, u64>,
    tail_checked: bool,
}

impl SinkState {
    fn new() -> Self {
        Self {
            pending: VecDeque::new(),
            overflow: BTreeMap::new(),
            flush_failed: BTreeMap::new(),
            tail_checked: false,
        }
    }
}

/// One session's append-only measurement sidecar.
pub(crate) struct SessionMetricsSink {
    path: PathBuf,
    session_id: String,
    capacity: usize,
    state: Mutex<SinkState>,
    flush: Mutex<()>,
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
        }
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

    fn latch_gap(&self, state: &mut SinkState, metric: GapMetric, dropped: u64) {
        let slot = state.overflow.entry(metric).or_default();

        *slot = slot.saturating_add(dropped.max(1));
    }

    fn existing_tail_is_torn(path: &Path) -> bool {
        let Ok(mut file) = File::open(path) else {
            return false;
        };
        let Ok(length) = file.metadata().map(|metadata| metadata.len()) else {
            return false;
        };

        if length == 0 {
            return false;
        }

        if file.seek(SeekFrom::End(-1)).is_err() {
            return false;
        }

        let mut last = [0_u8; 1];

        file.read_exact(&mut last).is_ok() && last[0] != b'\n'
    }

    fn write_batch(
        &self,
        events: &[MeasurementV1],
        gaps: &[GapMeasurement],
        torn: bool,
    ) -> std::io::Result<()> {
        let mut file = open_private_append(&self.path)?;
        let mut bytes = Vec::new();

        if torn {
            bytes.push(b'\n');
        }

        for gap in gaps {
            let mut line = serde_json::to_vec(&MeasurementV1::Gap(gap.clone()))
                .map_err(std::io::Error::other)?;
            line.push(b'\n');
            bytes.extend_from_slice(&line);
        }

        for event in events {
            let mut line = serde_json::to_vec(event).map_err(std::io::Error::other)?;
            line.push(b'\n');
            bytes.extend_from_slice(&line);
        }

        if !bytes.is_empty() {
            file.write_all(&bytes)?;
            file.flush()?;
            file.sync_data()?;
        }

        Ok(())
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
            self.latch_gap(&mut state, metric, 1);

            return;
        }

        state.pending.push_back(event);
    }

    fn flush(&self) {
        let _serial = self
            .flush
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (events, gaps, torn) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());

            if state.pending.is_empty()
                && state.overflow.is_empty()
                && state.flush_failed.is_empty()
            {
                return;
            }

            let torn = !state.tail_checked && Self::existing_tail_is_torn(&self.path);
            let events: Vec<_> = state.pending.drain(..).collect();
            let overflow = std::mem::take(&mut state.overflow);
            let flush_failed = std::mem::take(&mut state.flush_failed);
            let mut gaps = Vec::new();

            for (metric, dropped) in overflow {
                gaps.push(self.gap(metric, GapReason::Overflow, dropped));
            }

            for (metric, dropped) in flush_failed {
                gaps.push(self.gap(metric, GapReason::FlushFailed, dropped));
            }

            if torn {
                gaps.push(self.gap(GapMetric::All, GapReason::TruncatedTail, 1));
            }

            (events, gaps, torn)
        };

        match self.write_batch(&events, &gaps, torn) {
            Ok(()) => {
                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());
                state.tail_checked = true;
            }
            Err(_error) => {
                let mut failed: BTreeMap<GapMetric, u64> = BTreeMap::new();

                for event in &events {
                    if matches!(event, MeasurementV1::Gap(_)) {
                        continue;
                    }

                    let slot = failed.entry(metric_for(event)).or_default();

                    *slot = slot.saturating_add(1);
                }

                for gap in &gaps {
                    let slot = failed.entry(gap.metric).or_default();

                    *slot = slot.saturating_add(gap.dropped);
                }

                if failed.is_empty() {
                    failed.insert(GapMetric::All, 1);
                }

                let mut state = self
                    .state
                    .lock()
                    .unwrap_or_else(|poison| poison.into_inner());

                // Keep a bounded retry batch so a transient storage failure
                // does not lose measurements the journal still describes.
                for event in events.into_iter().rev() {
                    if state.pending.len() >= self.capacity {
                        let metric = metric_for(&event);
                        self.latch_gap(&mut state, metric, 1);
                    } else {
                        state.pending.push_front(event);
                    }
                }

                for (metric, dropped) in failed {
                    let slot = state.flush_failed.entry(metric).or_default();

                    *slot = slot.saturating_add(dropped);
                }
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

    #[test]
    fn metrics_sink_marks_failed_flush_and_recovers_on_the_next_barrier() {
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
        assert!(records.iter().any(|record| matches!(
            record,
            MeasurementV1::Gap(gap)
                if gap.reason == GapReason::FlushFailed && gap.metric == GapMetric::Tool
        )));
        assert!(records.contains(&tool("call-1")));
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
