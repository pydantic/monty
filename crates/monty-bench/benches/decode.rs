//! Benchmarks for host-side decoding of worker frames: how long one frame can
//! occupy a thread in `Worker::recv`. Three payload shapes exercise bulk copy
//! and UTF-8 validation (one big string), mixed values (row dicts), and shared
//! references (a DAG of small lists).

use std::cell::LazyCell;

#[cfg(feature = "codspeed")]
use codspeed_criterion_compat::{BenchmarkId, Criterion, Throughput, black_box, criterion_group, criterion_main};
#[cfg(not(feature = "codspeed"))]
use criterion::{BenchmarkId, Criterion, Throughput, black_box, criterion_group, criterion_main};
use monty_proto::{decode_frame, encode_to_capped_vec, pb};
use monty_types::{
    MontyObject,
    unstable::{self, MontyGraph, MontyNode},
};
#[cfg(all(not(feature = "codspeed"), unix))]
use pprof::criterion::{Output, PProfProfiler};

const KIB: usize = 1024;
const MIB: usize = 1024 * 1024;

/// Decodes one pre-encoded frame per iteration; `iter_with_large_drop` keeps
/// the decoded value's drop untimed (in `recv` the value moves onward).
fn decode_benchmark(c: &mut Criterion) {
    let mut group = c.benchmark_group("decode_frame");
    // large frames take up to ~1s per iteration: keep sampling small
    group.sample_size(10);
    let mut bench_frames = |shape: &str, sizes: &[usize], build: fn(usize) -> Vec<u8>| {
        for &size in sizes {
            // CodSpeed starts a process per case and filters inside bench_function.
            // Only Criterion needs the encoded length up front to report throughput.
            let frame = LazyCell::new(|| build(size));
            if !cfg!(codspeed) {
                group.throughput(Throughput::Bytes(frame.len() as u64));
            }
            group.bench_function(BenchmarkId::new(shape, size_label(size)), |bench| {
                let frame = frame.as_slice();
                bench.iter_with_large_drop(|| decode_frame::<pb::WorkerEvent>(black_box(frame)).unwrap());
            });
        }
    };
    bench_frames("str", &[64 * KIB, 4 * MIB, 64 * MIB, 192 * MIB], str_frame);
    bench_frames("rows", &[64 * KIB, 4 * MIB, 64 * MIB], rows_frame);
    // A DAG level amplifies ~15x on decode, so 64 MiB would exceed DEFAULT_MAX_DECODE_BYTES.
    bench_frames("dag", &[64 * KIB, 4 * MIB, 32 * MIB], dag_frame);
    group.finish();
}

/// Encodes a `Complete` turn event carrying `value` — byte-identical to the
/// frame body `Worker::recv` hands to `decode_frame`.
fn complete_frame(value: MontyObject) -> Vec<u8> {
    let event = pb::WorkerEvent {
        traceparent: None,
        total_execution_micros: 0,
        max_suspensions: None,
        restored_script_name: None,
        session_id: None,
        execution_clock: None,
        feed_suspended: None,
        feed_execution_micros: 0,
        max_feed_duration_micros: None,
        max_turn_duration_micros: None,
        max_total_sleep_micros: None,
        kind: Some(pb::worker_event::Kind::Complete(pb::Complete::from(value))),
    };
    encode_to_capped_vec(&event).expect("frame within MAX_FRAME_LEN")
}

/// A frame whose payload is a single string of roughly `target` bytes.
fn str_frame(target: usize) -> Vec<u8> {
    complete_frame(MontyObject::string("x".repeat(target)))
}

/// A frame of roughly `target` bytes of row dicts, sized by measuring the
/// encoded cost of a small batch first.
fn rows_frame(target: usize) -> Vec<u8> {
    let per_row = complete_frame(rows(1024)).len() / 1024;
    complete_frame(rows((target / per_row).try_into().expect("row count fits i64")))
}

/// A frame of roughly `target` bytes of shared structure: `[0]` wrapped in
/// `[x, x]` levels, one node per level. A tree would be exponential in the
/// levels; the arena decodes in one pass over its nodes.
fn dag_frame(target: usize) -> Vec<u8> {
    let per_level = complete_frame(dag(1024)).len() / 1024;
    complete_frame(dag(target / per_level))
}

/// `[0]` wrapped in `levels` `[x, x]` lists, every level sharing the one below.
fn dag(levels: usize) -> MontyObject {
    let mut graph = MontyGraph::new();
    let zero = graph.push(MontyNode::Int(0));
    let mut root = graph.push(MontyNode::List(vec![zero]));
    for _ in 0..levels {
        root = graph.push(MontyNode::List(vec![root, root]));
    }
    unstable::object_from_graph(graph, root).expect("the last node pushed is the root")
}

/// A list of `n` dicts shaped like a SQL tool reply (short string keys,
/// mixed str/int values) — same shape as `pool.rs`'s `make_rows`, scaled.
fn rows(n: i64) -> MontyObject {
    MontyObject::list(
        (0..n)
            .map(|i| {
                MontyObject::dict([
                    (MontyObject::string("order_id".to_owned()), MontyObject::int(i)),
                    (
                        MontyObject::string("customer".to_owned()),
                        MontyObject::string(format!("customer-{i}@example.com")),
                    ),
                    (
                        MontyObject::string("region".to_owned()),
                        MontyObject::string("north".to_owned()),
                    ),
                    (
                        MontyObject::string("amount".to_owned()),
                        MontyObject::int((i * 37) % 500 + 1),
                    ),
                    (MontyObject::string("quantity".to_owned()), MontyObject::int(i % 7 + 1)),
                ])
            })
            .collect::<Vec<_>>(),
    )
}

/// Renders a byte count as the "64KiB" / "4MiB" style benchmark id suffix.
fn size_label(bytes: usize) -> String {
    if bytes >= MIB {
        format!("{}MiB", bytes / MIB)
    } else {
        format!("{}KiB", bytes / KIB)
    }
}

// Use pprof flamegraph profiler when running locally on Unix (not on CodSpeed or Windows)
#[cfg(all(not(feature = "codspeed"), unix))]
criterion_group!(
    name = benches;
    config = Criterion::default().with_profiler(PProfProfiler::new(100, Output::Flamegraph(None)));
    targets = decode_benchmark
);

// Use default config on CodSpeed or Windows (pprof is Unix-only)
#[cfg(any(feature = "codspeed", not(unix)))]
criterion_group!(benches, decode_benchmark);

criterion_main!(benches);
