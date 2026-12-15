//! Micro-benchmarks for measurement hooks on request and tool hot paths.
//!
//! The transport pump and the consumer both observe every generated delta;
//! after the first nonempty delta, duplicate observations take an atomic fast
//! path. The tool-argument length counter runs once per direct or nested tool
//! observation without allocating a serialized copy.

use std::sync::Arc;

use divan::counter::ItemsCount;
use divan::{Bencher, black_box};

use dx_core::metrics::{MeasurementContext, Purpose, RequestTracker, json_byte_len};

fn main() {
    divan::main();
}

const OBSERVATIONS: usize = 1024;

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .expect("benchmark runtime")
}

fn tracker() -> Arc<RequestTracker> {
    MeasurementContext::default().start_request(
        "req-1",
        "vendor/model",
        Purpose::Turn,
        Some(0),
        None,
    )
}

#[divan::bench]
fn observe_delta_empty(bencher: Bencher) {
    let runtime = runtime();
    let _guard = runtime.enter();
    let tracker = tracker();

    bencher
        .counter(ItemsCount::new(OBSERVATIONS))
        .bench_local(|| {
            for _ in 0..OBSERVATIONS {
                tracker.observe_delta(black_box(""));
            }
        });
}

#[divan::bench]
fn observe_delta_duplicate(bencher: Bencher) {
    let runtime = runtime();
    let _guard = runtime.enter();
    let tracker = tracker();
    tracker.observe_delta("first");

    bencher
        .counter(ItemsCount::new(OBSERVATIONS))
        .bench_local(|| {
            for _ in 0..OBSERVATIONS {
                black_box(tracker.as_ref()).observe_delta(black_box("duplicate token"));
            }
        });
}

#[divan::bench]
fn attempt_started(bencher: Bencher) {
    let runtime = runtime();
    let _guard = runtime.enter();
    let tracker = tracker();

    bencher
        .counter(ItemsCount::new(OBSERVATIONS))
        .bench_local(|| {
            for _ in 0..OBSERVATIONS {
                black_box(tracker.as_ref()).attempt_started();
            }
        });
}

#[divan::bench]
fn tool_argument_bytes(bencher: Bencher) {
    let arguments = serde_json::json!({
        "path": "src/main.rs",
        "offset": 20,
        "limit": 200,
    });

    bencher
        .counter(ItemsCount::new(OBSERVATIONS))
        .bench_local(|| {
            let mut total = 0_u64;

            for _ in 0..OBSERVATIONS {
                total += json_byte_len(black_box(&arguments)).expect("arguments serialize");
            }

            total
        });
}
